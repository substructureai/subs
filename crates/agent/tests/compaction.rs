//! Compaction: a branch whose model calls near or pass its context starts
//! again from a summary.

mod support;

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use actor_host::{Executor, Host, Run, Update, Updates};
use async_trait::async_trait;
use axum::http::StatusCode;
use serde_json::{Value, json};
use substructure::{Action, Close, Command, Event, Node, NodeId, Outcome};
use substructure_agent::{
    Actions, Agent, AgentExecutor, Config, Context, Llm, MODEL, Manifest, McpExecutor, Message,
    ModelCall, Part, Profile, Provider, SUMMARISE, Subagent, Toolbox, Turn, Worker, command,
    compacted, summarise, summarises, user,
};
use support::host::*;
use support::provider::{Answer, serve, serve_live};
use support::{assert_extends, llm, sse};
use tempfile::tempdir;
use tokio::sync::Notify;

const LEAD: &str = "claude-opus-5-5";
const RESEARCHER: &str = "claude-sonnet-5-5";
const NOTES: &[u8] = b"one\ntwo\nthree\nfour\n";

const ANTHROPIC: &str = r#"{"type":"error","error":{"type":"invalid_request_error","message":"prompt is too long: 208310 tokens > 200000 maximum"}}"#;
const OPENAI: &str = r#"{"error":{"message":"Your input exceeds the context window of this model. Please adjust your input and try again.","type":"invalid_request_error","param":"input","code":"context_length_exceeded"}}"#;
const OPENROUTER: &str = r#"{"error":{"message":"This endpoint's maximum context length is 128000 tokens. However, you requested about 129782 tokens (928 of text input, 854 of tool input, 128000 in the output). Please reduce the length of either one, or use the \"middle-out\" transform to compress your prompt automatically.","code":400}}"#;
/// Anthropic's, for input and `max_tokens` over the window, on models
/// before 4.5.
const ANTHROPIC_OLD: &str = r#"{"type":"error","error":{"type":"invalid_request_error","message":"input length and `max_tokens` exceed context limit: 197202 + 64000 > 200000, decrease input length or `max_tokens` and try again"}}"#;
/// OpenRouter passing on the upstream provider's error.
const OPENROUTER_RAW: &str = r#"{"error":{"message":"Provider returned error","code":400,"metadata":{"raw":"{\"type\":\"error\",\"error\":{\"type\":\"invalid_request_error\",\"message\":\"prompt is too long: 208310 tokens > 200000 maximum\"}}","provider_name":"Anthropic"}}}"#;
const TOO_LONG: &str = "400 Bad Request: prompt is too long: 208310 tokens > 200000 maximum";

fn overflow(body: &str) -> Answer {
    Answer::Status(StatusCode::BAD_REQUEST, body.into())
}

/// The model answering with `blocks`, having read `input` tokens.
fn reply(input: u64, blocks: &[[Value; 2]], stop: &str) -> Answer {
    let start = json!({"type": "message_start", "message": {"usage": {"input_tokens": input}}});
    let stop = json!({"type": "message_delta", "delta": {"stop_reason": stop}, "usage": {"output_tokens": 5}});
    let mut events = vec![start];
    events.extend(blocks.iter().flatten().cloned());
    events.push(stop);
    Answer::Stream(sse(&events))
}

/// The model saying `text`, having read `input` tokens.
fn says(text: &str, input: u64) -> Answer {
    let block = [
        json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
        json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": text}}),
    ];
    reply(input, &[block], "end_turn")
}

/// Agents on block `claude` at `url`, whose models have a context of
/// 1,000 tokens.
fn manifest(url: &str, agents: HashMap<String, Agent>) -> Manifest {
    let small = Profile {
        context: Some(1000),
        ..Profile::default()
    };
    let models = [LEAD, RESEARCHER].map(|model| (model.to_owned(), small.clone()));
    let claude = Llm {
        models: BTreeMap::from(models),
        ..llm(Provider::Anthropic, url)
    };
    Manifest {
        agents,
        llms: HashMap::from([("claude".into(), claude)]),
        ..Manifest::default()
    }
}

fn agent(model: &str) -> Agent {
    Agent {
        max_tokens: Some(64_000),
        ..Agent::new("claude", model)
    }
}

/// Agent `lead` alone, decided by the default worker.
fn host(dir: &Path, url: &str) -> Arc<Host> {
    let agents = HashMap::from([("lead".into(), agent(LEAD))]);
    let manifest = Arc::new(manifest(url, agents));
    host_with(dir, manifest, |t| Arc::new(Worker(t)), vec![])
}

/// Waits for call `id` to close.
async fn ended(updates: &mut Updates, id: &str) -> (Outcome, Option<Value>) {
    loop {
        if let Update::Event { event, .. } = next(updates).await
            && let Event::CallClosed {
                call,
                outcome,
                body,
                ..
            } = *event
            && call.id.0 == id
        {
            return (outcome, body);
        }
    }
}

fn texts(message: &Message) -> Vec<&str> {
    let texts = message.content.iter().filter_map(|part| match part {
        Part::Text { text, .. } => Some(text.as_str()),
        _ => None,
    });
    texts.collect()
}

/// The text of the last block of `request`.
fn last_said(request: &Value) -> &str {
    let messages = request["messages"].as_array().unwrap();
    let content = messages.last().unwrap()["content"].as_array().unwrap();
    content.last().unwrap()["text"].as_str().unwrap()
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
        [json!(null), json!(null), json!(15), json!(null), json!(905)]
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
            Message::user(summary("They said hi.")),
            Message::user("Again."),
            Message::assistant("Done."),
        ]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_overflow_summarises_to_the_last_answers_parent_and_asks_again() {
    let provider = serve(vec![
        answer("Hello."),
        answer("Fine."),
        overflow(ANTHROPIC),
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
            Message::user(cut_short("They said hi.")),
            Message::user("Again."),
            Message::assistant("Done."),
        ]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_overflow_with_fewer_than_two_answers_on_the_path_fails() {
    let provider = serve(vec![
        answer("Hello."),
        answer("Fine."),
        overflow(ANTHROPIC),
        answer("They said hi."),
        overflow(ANTHROPIC),
        answer("Hello."),
        overflow(ANTHROPIC),
    ])
    .await;
    let dir = tempdir().unwrap();
    let host = host(dir.path(), &provider.url);
    let mut updates = turn_in(&host, SESSION, "lead", json!("Hi.")).await;
    assert_eq!(ended(&mut updates, "turn").await.0, Outcome::Ok);
    send(&host, SESSION, "next", json!("Next.")).await;
    assert_eq!(ended(&mut updates, "next").await.0, Outcome::Ok);

    send(&host, SESSION, "again", json!("Again.")).await;

    assert_eq!(ended(&mut updates, "again").await, failed(TOO_LONG));
    assert_eq!(provider.requests.lock().unwrap().len(), 5);

    let mut updates = turn_in(&host, "fresh", "lead", json!("Hi.")).await;
    assert_eq!(ended(&mut updates, "turn").await.0, Outcome::Ok);
    send(&host, "fresh", "again", json!("Again.")).await;
    assert_eq!(ended(&mut updates, "again").await, failed(TOO_LONG));
    assert_eq!(provider.requests.lock().unwrap().len(), 7);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_forked_subagent_compacts_from_its_inherited_path() {
    let provider = serve(vec![
        answer("Hello."),
        answer("Fine."),
        delegates("lead", "Check it."),
        overflow(ANTHROPIC),
        answer("They said hi."),
        answer("Checked."),
        answer("Done."),
    ])
    .await;
    let lead = Agent {
        subagents: vec![Subagent {
            agent: "lead".into(),
            description: None,
            context: Context::Fork,
        }],
        ..agent(LEAD)
    };
    let dir = tempdir().unwrap();
    let manifest = Arc::new(manifest(
        &provider.url,
        HashMap::from([("lead".into(), lead)]),
    ));
    let host = host_with(dir.path(), manifest, |t| Arc::new(Worker(t)), vec![]);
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
    assert_eq!(child[0]["content"][0]["text"], cut_short("They said hi."));
    assert_eq!(last_said(&sent[5]), "Check it.");
    assert_eq!(
        path(&host, SESSION).await[6],
        Message::tool("t1", "Checked.")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_compacted_path_names_the_old_files_and_reads_them() {
    let dir = tempdir().unwrap();
    let notes = attach(dir.path(), NOTES, "text/plain", "notes.txt").await;
    let blob = hash(&notes);
    let read = json!({"blob": blob});
    let provider = serve(vec![
        answer("Noted."),
        says("Fine.", 900),
        answer("They shared notes.txt."),
        asks(&[tool_use(0, "r1", "read_attachment", read)]),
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
    let named = format!(
        "File notes.txt (text/plain, 19 bytes) is not shown. Read it with read_attachment, blob {blob}."
    );
    let Part::Blob { size, mime, .. } = &notes else {
        unreachable!()
    };
    let not_shown = Part::Blob {
        hash: blob.clone(),
        size: *size,
        mime: mime.clone(),
        name: Some("notes.txt".into()),
        shown: false,
    };
    let start = Message::user(summary("They shared notes.txt."));
    assert_eq!(
        path[0].content,
        [start.content[0].clone(), not_shown, Part::text(named)]
    );
    assert_eq!(path[1], Message::user("What is line two?"));
    assert_eq!(texts(&path[3]), ["one\ntwo\nthree\nfour"]);
    assert_eq!(path.len(), 5);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_background_answer_still_arrives_after_a_compaction() {
    let live = serve_live().await;
    let task = json!({"agent": "researcher", "task": "Find sources.", "background": true});
    let nothing = [tool_use(0, "t2", "nothing", json!({}))];
    live.push(
        LEAD,
        reply(10, &[tool_use(0, "t1", "subagent", task)], "tool_use"),
    );
    live.push(LEAD, reply(900, &nothing, "tool_use"));
    live.push(LEAD, answer("A researcher is on it."));
    live.push(LEAD, answer("Waiting."));
    live.push(LEAD, answer("Done."));
    let lead = Agent {
        subagents: vec![Subagent {
            agent: "researcher".into(),
            description: None,
            context: Context::Fresh,
        }],
        ..agent(LEAD)
    };
    let agents = HashMap::from([
        ("lead".into(), lead),
        ("researcher".into(), agent(RESEARCHER)),
    ]);
    let dir = tempdir().unwrap();
    let manifest = Arc::new(manifest(&live.url, agents));
    let host = host_with(dir.path(), manifest, |t| Arc::new(Worker(t)), vec![]);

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
    let heard = path[2].call_id.clone();
    assert_eq!(
        path,
        [
            Message::user(summary("A researcher is on it.")),
            Message::assistant("Waiting."),
            Message {
                call_id: heard,
                ..Message::user(format!("{handle} answered: Two papers."))
            },
            Message::assistant("Done."),
        ]
    );
    assert!(path[2].call_id.is_some());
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
        (Provider::Anthropic, ANTHROPIC),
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
            agents: HashMap::from([("lead".into(), lead)]),
            llms: HashMap::from([("block".into(), llm(provider, &served.url))]),
            ..Manifest::default()
        };
        let host = host_with(
            dir.path(),
            Arc::new(manifest),
            |t| Arc::new(Worker(t)),
            vec![],
        );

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

/// Compacts at the start of each request but the first, in its own words,
/// and keeps the files on the path as they were.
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
        if summarises(request) {
            return Ok(summarise(&turn));
        }
        let mut actions = Actions::new(&turn);
        let worker = Worker(self.0.clone());
        let Some(config) = worker.config(run, &turn, &mut actions).await? else {
            return Ok(actions);
        };
        let call = ModelCall::default();
        if !turn.model_asked() && !turn.compacted() {
            actions.append(&user(request)?)?;
            if turn.branch.tip.is_some() {
                let task = "Sum up in one line.";
                actions.compact(&turn.branch.worker, &call, task, actions.tip())?;
            }
        }
        for closed in &turn.closed {
            match (closed.answer(), closed.summary()) {
                (Some(Ok(answer)), _) => {
                    let follow = self.0.follow(&mut actions, &answer, &config);
                    follow.await?;
                }
                (Some(Err(reason)), _) | (_, Some(Err(reason))) => actions.fail(reason),
                (_, Some(Ok(summary))) => {
                    let before = Message::user(format!("Before: {summary}"));
                    let path = substructure_agent::path(run, turn.branch.tip.as_ref()).await?;
                    let (before, last) = compacted(before, &path);
                    actions.reset(None);
                    actions.config(&config, true)?;
                    actions.append(&before)?;
                    actions.append(&last.ok_or("the request is last")?)?;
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
    let agents = HashMap::from([("lead".into(), agent(LEAD))]);
    let manifest = Arc::new(manifest(&provider.url, agents));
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
            Message::user(summary("Summed again.")),
            Message::user("Final."),
            Message::assistant("Done."),
        ]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_summary_with_no_text_or_cut_short_fails_and_keeps_the_branch() {
    let text = |text: &str| {
        [
            json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
            json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": text}}),
        ]
    };
    let read = tool_use(0, "r1", "read_attachment", json!({"blob": "x"}));
    let cases = [
        (asks(&[read]), "the summary stopped early, for tool_use"),
        (
            reply(10, &[text("They said")], "max_tokens"),
            "the summary stopped early, for max_tokens",
        ),
        (
            reply(10, &[text(" ")], "end_turn"),
            "the summary has no text",
        ),
    ];
    for (summary, reason) in cases {
        let provider = serve(vec![answer("Hello."), says("Hi.", 900), summary]).await;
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

#[test]
fn compacted_carries_tool_outputs_kept_in_blobs_as_files() {
    let kept = Part::Text {
        text: String::new(),
        blob: Some("abc".into()),
        size: 200_000,
        shown: false,
    };
    let named = "Text (200000 bytes) is not shown. Read it with read_attachment, blob abc.";
    let result = Message {
        content: vec![kept, Part::text(named)],
        ..Message::tool("t1", "")
    };
    let path = [Message::user("Read the log."), result];

    let (summary, last) = compacted(Message::user("Summary."), &path);

    let file = Part::Blob {
        hash: "abc".into(),
        size: 200_000,
        mime: "text/plain".into(),
        name: None,
        shown: false,
    };
    assert_eq!(summary.content, [Part::text("Summary."), file]);
    assert_eq!(last, None);
}

#[tokio::test]
async fn compact_at_is_a_share_above_0_and_at_most_1() {
    let read = async |compact_at: f64| {
        let lead = Agent {
            workers: BTreeMap::from([("default".into(), json!({ "compact_at": compact_at }))]),
            ..agent(LEAD)
        };
        let catalog = Arc::new(manifest("", HashMap::from([("lead".into(), lead)])));
        let dir = tempdir().unwrap();
        let blobs = blobs(dir.path());
        let mcp = McpExecutor::new(catalog.clone(), blobs.clone(), MAX_TEXT_PART);
        let mcp = Arc::new(mcp);
        let reader = AgentExecutor { catalog, mcp };
        reader.read(&json!({"agent": "lead"})).await
    };
    for refused in [-1.0, 0.0, 1.5] {
        let reason = read(refused).await.err().unwrap_or_default();
        assert!(reason.contains("compact_at"), "{refused}: {reason}");
    }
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
fn compacted_carries_a_last_background_answer() {
    let heard = Message {
        call_id: Some("c1".into()),
        ..Message::user("r1 answered: Two papers.")
    };
    let path = [Message::user("Research."), heard.clone()];

    let (_, last) = compacted(Message::user("Summary."), &path);

    assert_eq!(last, Some(heard));
}
