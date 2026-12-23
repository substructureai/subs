//! Compaction: a branch whose model calls near or pass its context starts
//! again from a summary.

mod support;

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use axum::http::StatusCode;
use serde_json::{Value, json};
use substructure::{Action, Close, Command, Event, Node, NodeId, Outcome};
use substructure_agent::{
    Actions, Agent, Config, MODEL, Manifest, Message, ModelCall, Part, Profile, Provider,
    SUMMARISE, Subagent, Toolbox, Turn, Worker, command, compacted, user,
};
use substructure_host::{Executor, Host, Run, Update};
use support::host::*;
use support::provider::{Answer, serve, serve_live};
use support::{LEAD, RESEARCHER, TOO_LONG, agent, assert_extends, last_said, llm, masked, sse};
use tempfile::tempdir;
use tokio::sync::Notify;

const NOTES: &[u8] = b"one\ntwo\nthree\nfour\n";

const OPENAI: &str = r#"{"error":{"message":"Your input exceeds the context window of this model. Please adjust your input and try again.","type":"invalid_request_error","param":"input","code":"context_length_exceeded"}}"#;
const OPENROUTER: &str = r#"{"error":{"message":"This endpoint's maximum context length is 128000 tokens. However, you requested about 129782 tokens (928 of text input, 854 of tool input, 128000 in the output). Please reduce the length of either one, or use the \"middle-out\" transform to compress your prompt automatically.","code":400}}"#;
/// Anthropic's, for input and `max_tokens` over the window, on models
/// before 4.5.
const ANTHROPIC_OLD: &str = r#"{"type":"error","error":{"type":"invalid_request_error","message":"input length and `max_tokens` exceed context limit: 197202 + 64000 > 200000, decrease input length or `max_tokens` and try again"}}"#;
/// OpenRouter passing on the upstream provider's error.
const OPENROUTER_RAW: &str = r#"{"error":{"message":"Provider returned error","code":400,"metadata":{"raw":"{\"type\":\"error\",\"error\":{\"type\":\"invalid_request_error\",\"message\":\"prompt is too long: 208310 tokens > 200000 maximum\"}}","provider_name":"Anthropic"}}}"#;
const REFUSED: &str = "400 Bad Request: prompt is too long: 208310 tokens > 200000 maximum";

fn overflow(body: &str) -> Answer {
    Answer::Status(StatusCode::BAD_REQUEST, body.into())
}

/// The model saying `words`, having read `input` tokens.
fn says(words: &str, input: u64) -> Answer {
    reply(
        json!({ "input_tokens": input }),
        &[text(0, words)],
        "end_turn",
    )
}

/// Agents on block `claude` at `url`, whose models have a context of
/// 1,000 tokens.
fn manifest(url: &str, agents: Vec<(&str, Agent)>) -> Manifest {
    let small = Profile {
        context: Some(1000),
        ..Profile::default()
    };
    let models = [LEAD, RESEARCHER].map(|model| (model.to_owned(), small.clone()));
    let mut manifest = support::manifest(url, agents, vec![]);
    let claude = manifest.llms.get_mut("claude").unwrap();
    claude.models = BTreeMap::from(models);
    manifest
}

/// Agent `lead` alone, decided by the default worker.
fn host(dir: &Path, url: &str) -> Arc<Host> {
    let manifest = manifest(url, vec![("lead", agent(LEAD))]);
    support::host::host(dir, Arc::new(manifest))
}

fn texts(message: &Message) -> Vec<&str> {
    let texts = message.content.iter().filter_map(|part| match part {
        Part::Text { text, .. } => Some(text.as_str()),
        _ => None,
    });
    texts.collect()
}

fn summary(text: &str) -> String {
    format!("The conversation so far, in summary:\n\n{text}")
}

/// A summary of a path cut short by an overflow.
fn cut_short(text: &str) -> String {
    let left_out =
        "It leaves out the last steps, which made the conversation too long for the model.";
    format!("{}\n\n{left_out}", summary(text))
}

/// The bodies of the nodes on `main`.
async fn nodes(host: &Host) -> Vec<Value> {
    let tip = host
        .branch(SESSION, &"main".into())
        .await
        .unwrap()
        .unwrap()
        .tip;
    let nodes = host.path(SESSION, &tip.unwrap()).await.unwrap();
    nodes.into_iter().map(|node| node.body).collect()
}

fn failed(reason: &str) -> (Outcome, Option<Value>) {
    (Outcome::Error, Some(json!({ "message": reason })))
}

#[tokio::test(flavor = "multi_thread")]
async fn an_answer_over_compact_at_compacts_before_the_next_ask_after_a_restart() {
    let provider = serve(vec![
        answer("Hello."),
        says("Fine.", 900),
        answer("They said hi."),
        answer("Done."),
    ])
    .await;
    let dir = tempdir().unwrap();
    let first = host(dir.path(), &provider.url);
    let mut updates = turn_in(&first, SESSION, "lead", json!("Hi.")).await;
    assert_eq!(ended(&mut updates, "turn").await.0, Outcome::Ok);
    send(&first, SESSION, "next", json!("Next.")).await;
    assert_eq!(ended(&mut updates, "next").await.0, Outcome::Ok);
    let tokens: Vec<Value> = nodes(&first)
        .await
        .iter()
        .map(|n| n["tokens"].clone())
        .collect();
    assert_eq!(
        tokens,
        [
            json!(null),
            json!(null),
            json!(null),
            json!(15),
            json!(null),
            json!(905)
        ]
    );

    let host = host(dir.path(), &provider.url);
    let mut updates = host.subscribe(SESSION, 0).await.unwrap();
    send(&host, SESSION, "again", json!("Again.")).await;

    assert_eq!(ended(&mut updates, "again").await.0, Outcome::Ok);
    let requests = provider.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 4);
    assert_extends(&requests[2], &requests[1]);
    assert_eq!(last_said(&provider.sent()[2]), SUMMARISE);
    assert_eq!(
        path(&host, SESSION).await,
        [
            Message::user("Hi."),
            Message::user("Next."),
            Message::note(summary("They said hi.")),
            Message::user("Again."),
            Message::assistant("Done."),
        ]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_summary_runs_with_the_configs_compaction_patch_and_a_bad_one_never_enters() {
    let provider = serve(vec![
        answer("Hello."),
        says("Fine.", 900),
        answer("They said hi."),
        answer("Done."),
    ])
    .await;
    let dir = tempdir().unwrap();
    let patch = json!({"llm": "claude", "model": RESEARCHER, "max_tokens": 500});
    let lead = Agent {
        compaction: patch.as_object().cloned(),
        ..agent(LEAD)
    };
    let manifest = manifest(&provider.url, vec![("lead", lead)]);
    let host = support::host::host(dir.path(), Arc::new(manifest));
    let mut updates = turn_in(&host, SESSION, "lead", json!("Hi.")).await;
    assert_eq!(ended(&mut updates, "turn").await.0, Outcome::Ok);
    send(&host, SESSION, "next", json!("Next.")).await;
    assert_eq!(ended(&mut updates, "next").await.0, Outcome::Ok);

    send(&host, SESSION, "again", json!("Again.")).await;

    assert_eq!(ended(&mut updates, "again").await.0, Outcome::Ok);
    let sent = provider.sent();
    let models: Vec<&str> = sent.iter().map(|r| r["model"].as_str().unwrap()).collect();
    assert_eq!(models, [LEAD, LEAD, RESEARCHER, LEAD]);
    assert_eq!(
        (last_said(&sent[2]), &sent[2]["max_tokens"]),
        (SUMMARISE, &json!(500))
    );
    assert_eq!(
        path(&host, SESSION).await,
        [
            Message::user("Hi."),
            Message::user("Next."),
            Message::note(summary("They said hi.")),
            Message::user("Again."),
            Message::assistant("Done."),
        ]
    );
    for (compaction, reason) in [
        (json!({"colour": "red"}), "a compaction has no field colour"),
        (
            json!({"model": RESEARCHER}),
            "a compaction that names llm or model names both",
        ),
        (
            json!({"limits": {}}),
            "limits are the model's, read with it",
        ),
        (json!("short"), "a compaction is a config's patch"),
    ] {
        let body = json!({"config": {"compaction": compaction}});
        let refused = refused(&host, SESSION, body).await;
        assert!(refused.contains(reason), "{refused}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_overflow_summarises_to_the_last_answers_parent_and_asks_again() {
    let provider = serve(vec![
        answer("Hello."),
        answer("Fine."),
        overflow(TOO_LONG),
        answer("They said hi."),
        answer("Done."),
    ])
    .await;
    let dir = tempdir().unwrap();
    let host = host(dir.path(), &provider.url);
    let mut updates = turn_in(&host, SESSION, "lead", json!("Hi.")).await;
    assert_eq!(ended(&mut updates, "turn").await.0, Outcome::Ok);
    send(&host, SESSION, "next", json!("Next.")).await;
    assert_eq!(ended(&mut updates, "next").await.0, Outcome::Ok);

    send(&host, SESSION, "again", json!("Again.")).await;

    assert_eq!(ended(&mut updates, "again").await.0, Outcome::Ok);
    let requests = provider.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 5);
    assert_extends(&requests[3], &requests[1]);
    assert_eq!(last_said(&provider.sent()[3]), SUMMARISE);
    assert_eq!(
        path(&host, SESSION).await,
        [
            Message::user("Hi."),
            Message::user("Next."),
            Message::note(cut_short("They said hi.")),
            Message::user("Again."),
            Message::assistant("Done."),
        ]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_path_whose_compact_at_is_0_never_compacts() {
    let provider = serve(vec![
        answer("Hello."),
        says("Fine.", 900),
        overflow(TOO_LONG),
    ])
    .await;
    let dir = tempdir().unwrap();
    let host = host(dir.path(), &provider.url);
    let never = json!({"agent": "lead", "config": {"compact_at": 0}, "content": "Hi."});
    let mut updates = begin(&host, SESSION, never).await;
    assert_eq!(ended(&mut updates, "turn").await.0, Outcome::Ok);
    send(&host, SESSION, "next", json!("Next.")).await;
    assert_eq!(ended(&mut updates, "next").await.0, Outcome::Ok);

    send(&host, SESSION, "again", json!("Again.")).await;

    assert_eq!(ended(&mut updates, "again").await, failed(REFUSED));
    assert_eq!(provider.requests.lock().unwrap().len(), 3);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_overflow_with_fewer_than_two_answers_on_the_path_fails() {
    let provider = serve(vec![
        answer("Hello."),
        answer("Fine."),
        overflow(TOO_LONG),
        answer("They said hi."),
        overflow(TOO_LONG),
        answer("Hello."),
        overflow(TOO_LONG),
    ])
    .await;
    let dir = tempdir().unwrap();
    let host = host(dir.path(), &provider.url);
    let mut updates = turn_in(&host, SESSION, "lead", json!("Hi.")).await;
    assert_eq!(ended(&mut updates, "turn").await.0, Outcome::Ok);
    send(&host, SESSION, "next", json!("Next.")).await;
    assert_eq!(ended(&mut updates, "next").await.0, Outcome::Ok);

    send(&host, SESSION, "again", json!("Again.")).await;

    assert_eq!(ended(&mut updates, "again").await, failed(REFUSED));
    assert_eq!(provider.requests.lock().unwrap().len(), 5);

    let mut updates = turn_in(&host, "fresh", "lead", json!("Hi.")).await;
    assert_eq!(ended(&mut updates, "turn").await.0, Outcome::Ok);
    send(&host, "fresh", "again", json!("Again.")).await;
    assert_eq!(ended(&mut updates, "again").await, failed(REFUSED));
    assert_eq!(provider.requests.lock().unwrap().len(), 7);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_copy_of_the_caller_compacts_from_its_inherited_path() {
    let provider = serve(vec![
        answer("Hello."),
        answer("Fine."),
        copies("Check it."),
        overflow(TOO_LONG),
        answer("They said hi."),
        answer("Checked."),
        answer("Done."),
    ])
    .await;
    let lead = Agent {
        subagents: Some(vec![Subagent {
            name: "lead".into(),
            description: "Works on a part.".into(),
            agent: Some("lead".into()),
            config: None,
        }]),
        ..agent(LEAD)
    };
    let dir = tempdir().unwrap();
    let manifest = Arc::new(manifest(&provider.url, vec![("lead", lead)]));
    let host = support::host::host(dir.path(), manifest);
    let mut updates = turn_in(&host, SESSION, "lead", json!("Hi.")).await;
    assert_eq!(ended(&mut updates, "turn").await.0, Outcome::Ok);
    send(&host, SESSION, "next", json!("Next.")).await;
    assert_eq!(ended(&mut updates, "next").await.0, Outcome::Ok);

    send(&host, SESSION, "again", json!("Delegate.")).await;

    assert_eq!(ended(&mut updates, "again").await.0, Outcome::Ok);
    let requests = provider.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 7);
    assert_extends(&requests[4], &requests[1]);
    let sent = provider.sent();
    assert_eq!(last_said(&sent[4]), SUMMARISE);
    let child = sent[5]["messages"].as_array().unwrap();
    let given = child[0]["content"].as_array().unwrap().iter();
    let given: Vec<&Value> = given.map(|block| &block["text"]).collect();
    let start = ["Hi.", "Next.", "Delegate.", &cut_short("They said hi.")];
    assert_eq!(given[..4], start);
    assert_eq!(last_said(&sent[5]), "Check it.");
    assert_eq!(
        path(&host, SESSION).await[6],
        Message::tool("t1", "Checked.")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_compacted_path_reads_a_file_at_the_ref_its_summary_gives() {
    let dir = tempdir().unwrap();
    let notes = attach(dir.path(), NOTES, "text/plain", "notes.txt").await;
    let read = json!({"ref": "$REF", "path": "attachments/notes.txt"});
    let provider = serve(vec![
        answer("Noted."),
        says("Fine.", 900),
        answer("They shared attachments/notes.txt, at ref $REF."),
        asks(&[tool_use(0, "r1", "file_read", read)]),
        answer("Two."),
    ])
    .await;
    let host = host(dir.path(), &provider.url);
    let asked = asking("Keep my notes.", vec![notes.clone()]);
    let mut updates = turn_in(&host, SESSION, "lead", asked).await;
    assert_eq!(ended(&mut updates, "turn").await.0, Outcome::Ok);
    send(&host, SESSION, "next", json!("Next.")).await;
    assert_eq!(ended(&mut updates, "next").await.0, Outcome::Ok);

    send(&host, SESSION, "again", json!("What is line two?")).await;

    assert_eq!(ended(&mut updates, "again").await.0, Outcome::Ok);
    let path = path(&host, SESSION).await;
    let start = path[..3].iter().flat_map(texts).map(masked);
    let shared = summary("They shared attachments/notes.txt, at ref REF.");
    let named = "The file above is attachments/notes.txt, at ref REF.";
    assert_eq!(
        start.collect::<Vec<_>>(),
        ["Keep my notes.", named, "Next.", &shared]
    );
    assert_eq!(path[3], Message::user("What is line two?"));
    assert_eq!(texts(&path[5]), ["one\ntwo\nthree\nfour\n"]);
    assert_eq!(path.len(), 7);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_background_answer_still_arrives_after_a_compaction() {
    let live = serve_live().await;
    let task = json!({"agent": "researcher", "task": "Find sources.", "background": true});
    let nothing = [tool_use(0, "t2", "nothing", json!({}))];
    live.push(LEAD, asks(&[tool_use(0, "t1", "subagent", task)]));
    live.push(
        LEAD,
        reply(json!({"input_tokens": 900}), &nothing, "tool_use"),
    );
    live.push(LEAD, answer("A researcher is on it."));
    live.push(LEAD, answer("Waiting."));
    live.push(LEAD, answer("Done."));
    let lead = Agent {
        subagents: Some(vec![Subagent {
            name: "researcher".into(),
            description: "Finds sources.".into(),
            agent: Some("researcher".into()),
            config: None,
        }]),
        ..agent(LEAD)
    };
    let agents = vec![("lead", lead), ("researcher", agent(RESEARCHER))];
    let dir = tempdir().unwrap();
    let host = support::host::host(dir.path(), Arc::new(manifest(&live.url, agents)));

    let mut updates = turn_in(&host, SESSION, "lead", json!("Research.")).await;
    let mut handle = None;
    loop {
        match next(&mut updates).await {
            Update::Event { event, .. } => match *event {
                Event::BranchForked { branch, .. } if branch.0 != "main" => {
                    handle.get_or_insert(branch.0);
                }
                Event::BranchReset { .. } => break,
                _ => {}
            },
            Update::Progress { .. } => {}
        }
    }
    live.push(RESEARCHER, answer("Two papers."));

    assert_eq!(ended(&mut updates, "turn").await.0, Outcome::Ok);
    let handle = handle.unwrap();
    let path = path(&host, SESSION).await;
    let heard = path[3].call_id.clone();
    assert_eq!(
        path,
        [
            Message::user("Research."),
            Message::note(summary("A researcher is on it.")),
            Message::assistant("Waiting."),
            Message {
                call_id: heard,
                ..Message::user(format!("{handle} answered: Two papers."))
            },
            Message::assistant("Done."),
        ]
    );
    assert!(path[3].call_id.is_some());
}

#[tokio::test(flavor = "multi_thread")]
async fn cancelling_during_the_summary_cancels_it_and_keeps_the_branch() {
    let dropped = Arc::new(Notify::new());
    let start = sse(&[
        json!({"type": "message_start", "message": {"usage": {"input_tokens": 10}}}),
        json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
        json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "Summing"}}),
    ]);
    let provider = serve(vec![
        answer("Hello."),
        says("Fine.", 900),
        Answer::Hang(start, dropped.clone()),
    ])
    .await;
    let dir = tempdir().unwrap();
    let host = host(dir.path(), &provider.url);
    let mut updates = turn_in(&host, SESSION, "lead", json!("Hi.")).await;
    assert_eq!(ended(&mut updates, "turn").await.0, Outcome::Ok);
    send(&host, SESSION, "next", json!("Next.")).await;
    assert_eq!(ended(&mut updates, "next").await.0, Outcome::Ok);
    send(&host, SESSION, "again", json!("Again.")).await;
    loop {
        if let Update::Progress { body, .. } = next(&mut updates).await {
            assert_eq!(body, json!({"text": "Summing"}));
            break;
        }
    }

    let cancel = Close::new("again".into(), Outcome::Cancelled);
    let cancel = Command::Act(Action::Close(cancel));
    host.apply(SESSION, &"main".into(), cancel).await.unwrap();

    assert_eq!(closed(&mut updates, MODEL).await.0, Outcome::Cancelled);
    assert_eq!(ended(&mut updates, "again").await.0, Outcome::Cancelled);
    let stopped = tokio::time::timeout(Duration::from_secs(10), dropped.notified());
    stopped.await.expect("the summary's stream is dropped");
    assert_eq!(
        path(&host, SESSION).await,
        [
            Message::user("Hi."),
            Message::assistant("Hello."),
            Message::user("Next."),
            Message::assistant("Fine."),
            Message::user("Again.")
        ]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn each_providers_overflow_closes_the_model_call_with_its_code() {
    let cases = [
        (Provider::Anthropic, TOO_LONG),
        (Provider::Anthropic, ANTHROPIC_OLD),
        (Provider::Openai, OPENAI),
        (Provider::Openai, OPENROUTER),
        (Provider::Openai, OPENROUTER_RAW),
    ];
    for (provider, body) in cases {
        let error = serde_json::from_str::<Value>(body).unwrap();
        let message = format!(
            "400 Bad Request: {}",
            error["error"]["message"].as_str().unwrap()
        );
        let served = serve(vec![overflow(body)]).await;
        let dir = tempdir().unwrap();
        let lead = Agent {
            max_tokens: Some(64_000),
            ..Agent::new("block", "a-model")
        };
        let manifest = Manifest {
            agents: [("lead".into(), lead)].into(),
            llms: [("block".into(), llm(provider, &served.url))].into(),
            ..Manifest::default()
        };
        let host = support::host::host(dir.path(), Arc::new(manifest));

        let mut updates = turn_in(&host, SESSION, "lead", json!("Hi.")).await;

        let code = json!({"code": "context_overflow", "message": message});
        assert_eq!(
            closed(&mut updates, MODEL).await,
            (Outcome::Error, Some(code)),
            "{body}"
        );
        assert_eq!(ended(&mut updates, "turn").await, failed(&message));
    }
}

/// Compacts at the start of each request but the first, unless its
/// config never compacts, in its own words, and keeps the files on the
/// path as they were.
struct Compacts(Toolbox);

#[async_trait]
impl Executor for Compacts {
    async fn run(&self, run: Run) -> Command {
        command(&run, self.decide(&run).await)
    }
}

impl Compacts {
    async fn decide(&self, run: &Run) -> Result<Actions, String> {
        let turn = Turn::read(run).await?;
        let Some(request) = &turn.request else {
            return Ok(Actions::new(&turn));
        };
        let mut actions = Actions::new(&turn);
        let worker = Worker(self.0.clone());
        let Some(config) = worker.config(run, &turn, &mut actions).await? else {
            return Ok(actions);
        };
        let call = ModelCall::default();
        if !turn.model_asked() && !turn.compacted() {
            actions.append(&user(request)?.ok_or("a request has a message")?)?;
            let compacts = config.compact_at > 0.0;
            if let (Some(_), Some(at), true) = (&turn.branch.tip, actions.tip(), compacts) {
                actions.compact("Sum up in one line.", at, &config);
            }
        }
        for closed in &turn.closed {
            match (closed.answer(), closed.summary()) {
                (Some(Ok(answer)), _) => {
                    actions.follow(&answer, &config)?;
                }
                (Some(Err(reason)), _) | (_, Some(Err(reason))) => actions.fail(reason),
                (_, Some(Ok(summary))) => {
                    let before = Message::user(format!("Before: {summary}"));
                    let path = substructure_agent::path(&turn.nodes)?;
                    actions.reset(None);
                    actions.config(&config)?;
                    for message in compacted(before, &path, 0) {
                        actions.append(&message)?;
                    }
                }
                (None, None) => {}
            }
        }
        if actions.idle() {
            actions.ask_model(&call)?;
        }
        Ok(actions)
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_custom_worker_compacts_its_own_way_with_the_toolbox() {
    let provider = serve(vec![
        answer("Hello."),
        answer("They said hi."),
        answer("Hello again."),
    ])
    .await;
    let dir = tempdir().unwrap();
    let manifest = Arc::new(manifest(&provider.url, vec![("lead", agent(LEAD))]));
    let host = host_with(dir.path(), manifest, |t| Arc::new(Compacts(t)), vec![]);
    let mut updates = turn_in(&host, SESSION, "lead", json!("Hi.")).await;
    assert_eq!(ended(&mut updates, "turn").await.0, Outcome::Ok);

    send(&host, SESSION, "again", json!("Again.")).await;

    assert_eq!(ended(&mut updates, "again").await.0, Outcome::Ok);
    let requests = provider.requests.lock().unwrap().clone();
    assert_extends(&requests[1], &requests[0]);
    assert_eq!(last_said(&provider.sent()[1]), "Sum up in one line.");
    assert_eq!(
        path(&host, SESSION).await,
        [
            Message::user("Before: They said hi."),
            Message::user("Again."),
            Message::assistant("Hello again."),
        ]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_path_over_compact_at_since_a_summary_compacts_again_once_grown_by_a_quarter() {
    let provider = serve(vec![
        answer("Hello."),
        says("Fine.", 900),
        answer("They said hi."),
        says("Still.", 900),
        says("Over.", 950),
        says("Grown.", 1150),
        answer("Summed again."),
        answer("Done."),
    ])
    .await;
    let dir = tempdir().unwrap();
    let host = host(dir.path(), &provider.url);
    let mut updates = turn_in(&host, SESSION, "lead", json!("Hi.")).await;
    assert_eq!(ended(&mut updates, "turn").await.0, Outcome::Ok);

    for (id, text) in [
        ("2", "Next."),
        ("3", "More."),
        ("4", "Again."),
        ("5", "Last."),
        ("6", "Final."),
    ] {
        send(&host, SESSION, id, json!(text)).await;
        assert_eq!(ended(&mut updates, id).await.0, Outcome::Ok);
    }

    let said: Vec<_> = provider
        .sent()
        .iter()
        .map(|r| last_said(r).to_owned())
        .collect();
    let asked = [
        "Hi.", "Next.", SUMMARISE, "More.", "Again.", "Last.", SUMMARISE, "Final.",
    ];
    assert_eq!(said, asked);
    assert_eq!(
        path(&host, SESSION).await,
        [
            Message::user("Hi."),
            Message::user("Next."),
            Message::user("More."),
            Message::user("Again."),
            Message::user("Last."),
            Message::note(summary("Summed again.")),
            Message::user("Final."),
            Message::assistant("Done."),
        ]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_summary_with_no_text_or_cut_off_fails_and_keeps_the_branch() {
    let summary = |said, stop| reply(json!({"input_tokens": 10}), &[text(0, said)], stop);
    let cases = [
        (
            [summary(" ", "end_turn"), summary(" ", "end_turn")],
            "the model returned an empty response",
        ),
        (
            [summary("They", "max_tokens"), answer("Unasked.")],
            "the summary was cut off at the output token limit",
        ),
    ];
    for (summaries, reason) in cases {
        let mut answers = vec![answer("Hello."), says("Hi.", 900)];
        answers.extend(summaries);
        let provider = serve(answers).await;
        let dir = tempdir().unwrap();
        let host = host(dir.path(), &provider.url);
        let mut updates = turn_in(&host, SESSION, "lead", json!("My name is Ada.")).await;
        assert_eq!(ended(&mut updates, "turn").await.0, Outcome::Ok);
        send(&host, SESSION, "next", json!("Hello?")).await;
        assert_eq!(ended(&mut updates, "next").await.0, Outcome::Ok);

        send(&host, SESSION, "again", json!("What is my name?")).await;

        assert_eq!(ended(&mut updates, "again").await, failed(reason));
        assert_eq!(
            path(&host, SESSION).await,
            [
                Message::user("My name is Ada."),
                Message::assistant("Hello."),
                Message::user("Hello?"),
                Message::assistant("Hi."),
                Message::user("What is my name?"),
            ]
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn compact_at_is_a_share_at_most_1_or_0_never() {
    let read = async |compact_at: f64| {
        let lead = Agent {
            compact_at: Some(compact_at),
            ..agent(LEAD)
        };
        let catalog = Arc::new(manifest("", vec![("lead", lead)]));
        started(catalog, "lead").await
    };
    for refused in [-1.0, 1.5] {
        let reason = read(refused).await.err().unwrap_or_default();
        assert!(reason.contains("compact_at"), "{refused}: {reason}");
    }
    assert_eq!(read(0.0).await.unwrap().compact_at, 0.0);
    assert_eq!(read(1.0).await.unwrap().compact_at, 1.0);
}

#[test]
fn a_first_answer_without_tokens_does_not_stop_compaction() {
    let config: Config = serde_json::from_value(json!({
        "llm": "claude", "model": LEAD, "limits": {"context": 1000}
    }))
    .unwrap();
    let bodies = [
        json!(Message::user("Hi.")),
        json!(Message::assistant("Hello.")),
        json!(Message::user("Next.")),
        json!({"role": "assistant", "content": [{"type": "text", "text": "Fine."}], "tokens": 950}),
    ];
    let mut nodes: Vec<Node> = Vec::new();
    for (depth, body) in bodies.into_iter().enumerate() {
        nodes.push(Node {
            id: NodeId(depth.to_string()),
            parent: nodes.last().map(|n| n.id.clone()),
            body,
            depth,
        });
    }
    assert_eq!(config.compacts(&nodes, false), Some(NodeId("3".into())));
}

#[test]
fn compacted_keeps_the_users_latest_words_and_a_last_message_whole() {
    let heard = Message {
        call_id: Some("c1".into()),
        ..Message::user("r1 answered: Two papers.")
    };
    let picture = || Part::Blob {
        hash: "h".into(),
        size: 1_000_000,
        mime: "image/png".into(),
        name: None,
        shown: true,
    };
    let with = |text: &str| Message {
        content: vec![Part::text(text), picture()],
        ..Message::user("")
    };
    let path = [
        Message::user("Oldest."),
        Message::note("Summary, the first."),
        with("Research."),
        Message::assistant("On it."),
        heard.clone(),
        Message::user("Hurry."),
        Message::assistant("Yes."),
    ];
    let summary = Message::note("Summary.");
    let after = |path: &[Message], room| compacted(summary.clone(), path, room);

    let kept = [
        Message::user("Research."),
        Message::user("Hurry."),
        summary.clone(),
    ];
    assert_eq!(after(&path, 15), kept);
    assert_eq!(after(&path, 14), kept[1..]);
    assert_eq!(
        after(&path[..5], 9),
        [kept[0].clone(), summary.clone(), heard]
    );
    assert_eq!(after(&path[2..3], 0), [summary.clone(), with("Research.")]);
}
