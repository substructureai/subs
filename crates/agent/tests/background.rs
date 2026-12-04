//! Background subagents, and blocking ones that run beside them. Each
//! model has its own script, as the lead and its subagents run at once.

mod support;

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use actor_host::{Host, Update, Updates};
use axum::http::StatusCode;
use serde_json::{Value, json};
use substructure::{
    Action, BRANCH, CallId, Close, Command, DECIDE, Event, NewCall, Outcome, Reset,
};
use substructure_agent::{
    Agent, CLIENT, Context, MODEL, Manifest, Message, Part, Provider, Role, Subagent, Worker,
    background,
};
use support::host::*;
use support::provider::{Answer, Live, serve_live};
use support::{assert_extends, llm, sse, tools};
use tempfile::tempdir;
use tokio::sync::Notify;

const LEAD: &str = "claude-opus-5-5";
const RESEARCHER: &str = "claude-sonnet-5-5";
const TOO_LONG: &str = r#"{"type":"error","error":{"type":"invalid_request_error","message":"prompt is too long: 208310 tokens > 200000 maximum"}}"#;

fn agent(model: &str, description: &str) -> Agent {
    Agent {
        description: Some(description.into()),
        max_tokens: Some(64_000),
        ..Agent::new("claude", model)
    }
}

fn subagent(agent: &str, context: Context) -> Subagent {
    Subagent {
        agent: agent.into(),
        description: None,
        context,
    }
}

/// `lead` with `subagents` and its default worker's `settings`, and
/// `researcher`, on `live`.
fn host(dir: &Path, live: &Live, subagents: Vec<Subagent>, settings: Value) -> Arc<Host> {
    let mut lead = Agent {
        subagents,
        ..agent(LEAD, "Leads.")
    };
    lead.workers.insert("default".into(), settings);
    let agents = HashMap::from([
        ("lead".into(), lead),
        ("researcher".into(), agent(RESEARCHER, "Finds sources.")),
    ]);
    let manifest = Manifest {
        agents,
        llms: HashMap::from([("claude".into(), llm(Provider::Anthropic, &live.url))]),
        ..Manifest::default()
    };
    host_with(dir, Arc::new(manifest), |t| Arc::new(Worker(t)), vec![])
}

fn researches(host: &Path, live: &Live) -> Arc<Host> {
    let subagents = vec![subagent("researcher", Context::Fresh)];
    self::host(host, live, subagents, json!({}))
}

/// Tool call `id` giving `agent` `task` in the background.
fn in_background(index: usize, id: &str, agent: &str, task: &str) -> [Value; 2] {
    let asked = json!({"agent": agent, "task": task, "background": true});
    tool_use(index, id, "subagent", asked)
}

/// Waits for the next event `matches` picks something from.
async fn until<T>(updates: &mut Updates, matches: impl Fn(Event) -> Option<T>) -> T {
    loop {
        if let Update::Event { event, .. } = next(updates).await
            && let Some(found) = matches(*event)
        {
            return found;
        }
    }
}

/// The name of the next branch forked: a subagent's handle.
async fn forked(updates: &mut Updates) -> String {
    until(updates, |event| match event {
        Event::BranchForked { branch, .. } if branch.0 != "main" => Some(branch.0),
        _ => None,
    })
    .await
}

/// Waits for subagent `handle`'s request to close.
async fn done(updates: &mut Updates, handle: &str) -> Outcome {
    until(updates, |event| match event {
        Event::CallClosed { call, outcome, .. }
            if call.kind == BRANCH && call.branch.0 == handle =>
        {
            Some(outcome)
        }
        _ => None,
    })
    .await
}

/// Waits for request `id` to close.
async fn ended(updates: &mut Updates, id: &str) -> (Outcome, Option<Value>) {
    until(updates, |event| match event {
        Event::CallClosed {
            call,
            outcome,
            body,
            ..
        } if call.id.0 == id => Some((outcome, body)),
        _ => None,
    })
    .await
}

/// Waits for the next decision on `main` to close.
async fn decided(updates: &mut Updates) {
    until(updates, |event| match event {
        Event::CallClosed { call, .. } if call.kind == DECIDE && call.branch.0 == "main" => {
            Some(())
        }
        _ => None,
    })
    .await
}

/// `handle`'s answer, as the lead hears it.
fn heard(path: &[Message], text: &str) -> Message {
    let heard = path.iter().find(|message| message.call_id.is_some());
    Message {
        call_id: heard.and_then(|message| message.call_id.clone()),
        ..Message::user(text)
    }
}

fn started(handle: &str) -> Message {
    Message::tool("t1", format!("researcher is working as {handle}."))
}

/// The bytes of each request sent for `model`, in order.
fn sent_bytes(live: &Live, model: &str) -> Vec<Vec<u8>> {
    let requests = live.requests.lock().unwrap();
    let requests = requests.iter().filter(|bytes| {
        let request: Value = serde_json::from_slice(bytes).unwrap();
        request["model"] == model
    });
    requests.map(|bytes| bytes.to_vec()).collect()
}

/// The text of the last block of `request`.
fn last_said(request: &Value) -> &str {
    let messages = request["messages"].as_array().unwrap();
    let content = messages.last().unwrap()["content"].as_array().unwrap();
    let last = content.last().unwrap();
    last["text"]
        .as_str()
        .or(last["content"][0]["text"].as_str())
        .unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn the_request_stays_open_until_a_background_answer_is_in() {
    let live = serve_live().await;
    live.push(
        LEAD,
        asks(&[in_background(0, "t1", "researcher", "Find sources.")]),
    );
    live.push(LEAD, answer("Started."));
    let dir = tempdir().unwrap();
    let host = researches(dir.path(), &live);

    let mut updates = turn_in(&host, SESSION, "lead", json!("Research.")).await;
    let handle = forked(&mut updates).await;
    closed(&mut updates, MODEL).await;
    decided(&mut updates).await;
    let main = host.branch(SESSION, &"main".into()).await.unwrap().unwrap();
    assert_eq!(main.current.map(|call| call.id.0).as_deref(), Some("turn"));
    live.push(RESEARCHER, answer("Two papers."));
    live.push(LEAD, answer("Done."));

    let ok = (Outcome::Ok, Some(finished("Done.")));
    assert_eq!(ended(&mut updates, "turn").await, ok);
    let path = path(&host, SESSION).await;
    let answered = format!("{handle} answered: Two papers.");
    assert_eq!(path[2], started(&handle));
    assert_eq!(path[3], Message::assistant("Started."));
    assert_eq!(path[4], heard(&path, &answered));
    assert_eq!(path[5], Message::assistant("Done."));
    let sent = live.sent(LEAD);
    assert_eq!(sent.len(), 3);
    assert_eq!(last_said(&sent[2]), answered);
    assert_eq!(tools(&sent[0]), ["subagent"]);
    let background = &sent[0]["tools"][0]["input_schema"]["properties"]["background"];
    assert_eq!(background["type"], "boolean");
    let bytes = sent_bytes(&live, LEAD);
    assert_extends(&bytes[1], &bytes[0]);
    assert_extends(&bytes[2], &bytes[1]);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_answer_during_a_model_call_is_appended_after_its_results() {
    let live = serve_live().await;
    live.push(
        LEAD,
        asks(&[in_background(0, "t1", "researcher", "Find sources.")]),
    );
    live.push(RESEARCHER, answer("Two papers."));
    let dir = tempdir().unwrap();
    let host = researches(dir.path(), &live);

    let mut updates = turn_in(&host, SESSION, "lead", json!("Research.")).await;
    let handle = forked(&mut updates).await;
    assert_eq!(done(&mut updates, &handle).await, Outcome::Ok);
    decided(&mut updates).await;
    live.push(LEAD, asks(&[tool_use(0, "t2", "nothing", json!({}))]));
    live.push(LEAD, answer("Done."));

    assert_eq!(ended(&mut updates, "turn").await.0, Outcome::Ok);
    let path = path(&host, SESSION).await;
    let answered = format!("{handle} answered: Two papers.");
    assert_eq!(path[4], Message::failed("t2", "no tool is named nothing"));
    assert_eq!(path[5], heard(&path, &answered));
    assert_eq!(path.len(), 7);
    let sent = live.sent(LEAD);
    assert_eq!(
        last_said(&sent[1]),
        format!("researcher is working as {handle}.")
    );
    assert_eq!(last_said(&sent[2]), answered);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_background_subagent_is_heard_as_failed() {
    let error = json!({"type": "error", "error": {"type": "invalid_request_error", "message": "no such model"}});
    let live = serve_live().await;
    live.push(
        LEAD,
        asks(&[in_background(0, "t1", "researcher", "Find sources.")]),
    );
    live.push(LEAD, answer("Started."));
    live.push(
        RESEARCHER,
        Answer::Status(StatusCode::BAD_REQUEST, error.to_string()),
    );
    live.push(LEAD, answer("It failed."));
    let dir = tempdir().unwrap();
    let host = researches(dir.path(), &live);

    let mut updates = turn_in(&host, SESSION, "lead", json!("Research.")).await;
    let handle = forked(&mut updates).await;

    assert_eq!(ended(&mut updates, "turn").await.0, Outcome::Ok);
    let path = path(&host, SESSION).await;
    let failed = format!("{handle} failed: 400 Bad Request: no such model");
    assert!(path.contains(&heard(&path, &failed)), "{path:?}");
    assert_eq!(path.last(), Some(&Message::assistant("It failed.")));
}

/// The lead's decision that sees the answer is not idle, as a client's
/// tool call is open. The client answers it through another host.
#[tokio::test(flavor = "multi_thread")]
async fn a_pending_answer_is_found_after_a_restart() {
    let live = serve_live().await;
    let ask = tool_use(1, "t2", "ask", json!({}));
    live.push(
        LEAD,
        asks(&[in_background(0, "t1", "researcher", "Find sources."), ask]),
    );
    live.push(RESEARCHER, answer("Two papers."));
    let dir = tempdir().unwrap();
    let first = researches(dir.path(), &live);
    let tools = json!({"config": {"tools": [{"name": "ask", "input_schema": {"type": "object"}}]}});
    let mut updates = turn_in(&first, SESSION, "lead", tools).await;
    assert_eq!(ended(&mut updates, "turn").await.0, Outcome::Ok);
    send(&first, SESSION, "go", json!("Research.")).await;
    let handle = forked(&mut updates).await;
    let asked: CallId = until(&mut updates, |event| match event {
        Event::CallOpened { call, .. } if call.kind == CLIENT => Some(call.id),
        _ => None,
    })
    .await;
    assert_eq!(done(&mut updates, &handle).await, Outcome::Ok);
    decided(&mut updates).await;

    let host = researches(dir.path(), &live);
    let mut updates = host.subscribe(SESSION, 0).await.unwrap();
    live.push(LEAD, answer("Done."));
    let yes = Close {
        body: Some(json!("Yes.")),
        ..Close::new(asked, Outcome::Ok)
    };
    let yes = Command::Act(Action::Close(yes));
    host.apply(SESSION, &"main".into(), yes).await.unwrap();

    assert_eq!(ended(&mut updates, "go").await.0, Outcome::Ok);
    let path = path(&host, SESSION).await;
    let answered = format!("{handle} answered: Two papers.");
    assert_eq!(path[2], started(&handle));
    assert_eq!(path[3], Message::tool("t2", "Yes."));
    assert_eq!(path[4], heard(&path, &answered));
    assert_eq!(path[5], Message::assistant("Done."));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_forked_child_neither_sees_nor_waits_for_its_callers_background_subagent() {
    let live = serve_live().await;
    live.push(
        LEAD,
        asks(&[in_background(0, "t1", "researcher", "Find sources.")]),
    );
    let check = json!({"agent": "lead", "task": "Check."});
    live.push(LEAD, asks(&[tool_use(0, "t2", "subagent", check)]));
    live.push(LEAD, answer("Checked."));
    live.push(LEAD, answer("Done."));
    live.push(LEAD, answer("All done."));
    let dir = tempdir().unwrap();
    let subagents = vec![
        subagent("researcher", Context::Fresh),
        subagent("lead", Context::Fork),
    ];
    let host = host(dir.path(), &live, subagents, json!({}));

    let mut updates = turn_in(&host, SESSION, "lead", json!("Research.")).await;
    let handle = forked(&mut updates).await;
    let child = forked(&mut updates).await;
    assert_eq!(done(&mut updates, &child).await, Outcome::Ok);
    live.push(RESEARCHER, answer("Two papers."));

    assert_eq!(ended(&mut updates, "turn").await.0, Outcome::Ok);
    let sent = live.sent(LEAD);
    assert_eq!(last_said(&sent[2]), "Check.");
    assert!(!sent[2].to_string().contains("answered"));
    let path = path(&host, SESSION).await;
    assert_eq!(path[4], Message::tool("t2", "Checked."));
    let answered = format!("{handle} answered: Two papers.");
    assert_eq!(path[6], heard(&path, &answered));
}

#[tokio::test(flavor = "multi_thread")]
async fn stopping_the_request_cancels_its_background_subagents() {
    let dropped = Arc::new(Notify::new());
    let start = sse(&[
        json!({"type": "message_start", "message": {"usage": {"input_tokens": 10}}}),
        json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
        json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "Searching"}}),
    ]);
    let live = serve_live().await;
    live.push(
        LEAD,
        asks(&[in_background(0, "t1", "researcher", "Find sources.")]),
    );
    live.push(LEAD, answer("Started."));
    live.push(RESEARCHER, Answer::Hang(start, dropped.clone()));
    let dir = tempdir().unwrap();
    let host = researches(dir.path(), &live);
    let mut updates = turn_in(&host, SESSION, "lead", json!("Research.")).await;
    let handle = forked(&mut updates).await;
    loop {
        if let Update::Progress { body, .. } = next(&mut updates).await
            && body == json!({"text": "Searching"})
        {
            break;
        }
    }

    let cancel = Close::new("turn".into(), Outcome::Cancelled);
    let cancel = Command::Act(Action::Close(cancel));
    host.apply(SESSION, &"main".into(), cancel).await.unwrap();

    assert_eq!(done(&mut updates, &handle).await, Outcome::Cancelled);
    assert_eq!(ended(&mut updates, "turn").await.0, Outcome::Cancelled);
    let stopped = tokio::time::timeout(Duration::from_secs(10), dropped.notified());
    stopped.await.expect("the researcher's stream is dropped");
}

/// A long answer is kept in a blob and named, as `max_inline` says.
#[tokio::test(flavor = "multi_thread")]
async fn a_long_blocking_answer_is_kept_and_named() {
    let live = serve_live().await;
    live.push(LEAD, delegates("researcher", "Go."));
    live.push(RESEARCHER, answer(&"x".repeat(200)));
    live.push(LEAD, answer("Done."));
    let dir = tempdir().unwrap();
    let subagents = vec![subagent("researcher", Context::Fresh)];
    let host = host(dir.path(), &live, subagents, json!({"max_inline": 20}));

    let mut updates = turn_in(&host, SESSION, "lead", json!("Research.")).await;

    assert_eq!(ended(&mut updates, "turn").await.0, Outcome::Ok);
    let path = path(&host, SESSION).await;
    let result = path.iter().rev().find(|m| m.role == Role::Tool).unwrap();
    let kept = matches!(
        &result.content[0],
        Part::Text {
            blob: Some(_),
            shown: false,
            ..
        }
    );
    assert!(kept, "{result:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_reset_that_keeps_a_running_subagent_call_keeps_its_result() {
    let live = serve_live().await;
    live.push(LEAD, delegates("researcher", "Go."));
    let dir = tempdir().unwrap();
    let host = researches(dir.path(), &live);
    let mut updates = turn_in(&host, SESSION, "lead", json!("Research.")).await;
    forked(&mut updates).await;

    let tip = host
        .branch(SESSION, &"main".into())
        .await
        .unwrap()
        .unwrap()
        .tip;
    let reset = Action::Reset(Reset {
        branch: "main".into(),
        tip,
    });
    host.apply(SESSION, &"main".into(), Command::Act(reset))
        .await
        .unwrap();
    live.push(RESEARCHER, answer("Two papers."));
    live.push(LEAD, answer("Done."));

    assert_eq!(ended(&mut updates, "turn").await.0, Outcome::Ok);
    assert_eq!(
        path(&host, SESSION).await[2],
        Message::tool("t1", "Two papers.")
    );
}

/// A subagent at `max_depth` is offered none, and a later request from
/// outside keeps it so.
#[tokio::test(flavor = "multi_thread")]
async fn a_branchs_depth_is_fixed_by_its_first_request() {
    let live = serve_live().await;
    live.push(LEAD, delegates("lead", "Go."));
    live.push(LEAD, answer("Child done."));
    live.push(LEAD, answer("Lead done."));
    let dir = tempdir().unwrap();
    let subagents = vec![subagent("lead", Context::Fresh)];
    let host = host(dir.path(), &live, subagents, json!({"max_depth": 1}));
    let mut updates = turn_in(&host, SESSION, "lead", json!("Dig.")).await;
    let child = forked(&mut updates).await;
    assert_eq!(ended(&mut updates, "turn").await.0, Outcome::Ok);

    live.push(LEAD, answer("Again."));
    let again = Action::Send(NewCall {
        id: "again".into(),
        kind: BRANCH.into(),
        branch: child.as_str().into(),
        body: json!("Once more."),
        ..Default::default()
    });
    host.apply(SESSION, &child.as_str().into(), Command::Act(again))
        .await
        .unwrap();
    ended(&mut updates, "again").await;

    let offered: Vec<usize> = live.sent(LEAD).iter().map(|r| tools(r).len()).collect();
    assert_eq!(offered, [1, 0, 1, 0]);
}

#[test]
fn a_branch_call_is_a_background_subagents_only_if_it_says_so() {
    assert!(background(
        BRANCH,
        &json!({"task": "x", "depth": 1, "background": true})
    ));
    assert!(!background(BRANCH, &json!({"task": "x", "depth": 1})));
    assert!(!background(
        BRANCH,
        &json!({"task": "x", "tool_call_id": "t"})
    ));
    assert!(!background(BRANCH, &json!({"review": true})));
    assert!(!background(MODEL, &json!({"background": true})));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_long_background_answer_is_kept_and_named() {
    let live = serve_live().await;
    live.push(
        LEAD,
        asks(&[in_background(0, "t1", "researcher", "Find sources.")]),
    );
    live.push(LEAD, answer("Started."));
    live.push(RESEARCHER, answer(&"x".repeat(200)));
    live.push(LEAD, answer("Done."));
    let dir = tempdir().unwrap();
    let subagents = vec![subagent("researcher", Context::Fresh)];
    let host = host(dir.path(), &live, subagents, json!({"max_inline": 20}));

    let mut updates = turn_in(&host, SESSION, "lead", json!("Research.")).await;

    assert_eq!(ended(&mut updates, "turn").await.0, Outcome::Ok);
    let path = path(&host, SESSION).await;
    let heard = path.iter().find(|m| m.call_id.is_some()).unwrap();
    let kept = heard.content.iter().any(|part| {
        matches!(
            part,
            Part::Text {
                blob: Some(_),
                shown: false,
                ..
            }
        )
    });
    assert!(kept, "{heard:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_overflow_after_a_background_answer_keeps_it() {
    let live = serve_live().await;
    live.push(
        LEAD,
        asks(&[in_background(0, "t1", "researcher", "Find sources.")]),
    );
    live.push(LEAD, answer("Started."));
    live.push(RESEARCHER, answer("Two papers."));
    live.push(
        LEAD,
        Answer::Status(StatusCode::BAD_REQUEST, TOO_LONG.into()),
    );
    live.push(LEAD, answer("Summary."));
    live.push(LEAD, answer("Done."));
    let dir = tempdir().unwrap();
    let host = researches(dir.path(), &live);

    let mut updates = turn_in(&host, SESSION, "lead", json!("Research.")).await;
    let handle = forked(&mut updates).await;

    assert_eq!(ended(&mut updates, "turn").await.0, Outcome::Ok);
    let sent = live.sent(LEAD);
    let answered = format!("{handle} answered: Two papers.");
    assert_eq!(last_said(sent.last().unwrap()), answered);
}

/// A reset to an earlier answer while the model runs leaves the request
/// with nothing working: it finishes with that answer.
#[tokio::test(flavor = "multi_thread")]
async fn a_reset_to_an_answer_while_the_model_runs_finishes_the_request() {
    let live = serve_live().await;
    live.push(LEAD, answer("Hello."));
    let dir = tempdir().unwrap();
    let host = researches(dir.path(), &live);
    let mut updates = turn_in(&host, SESSION, "lead", json!("Hi.")).await;
    assert_eq!(ended(&mut updates, "turn").await.0, Outcome::Ok);
    let main = host.branch(SESSION, &"main".into()).await.unwrap().unwrap();
    let start = sse(&[json!({"type": "message_start", "message": {"usage": {"input_tokens": 1}}})]);
    live.push(LEAD, Answer::Hang(start, Arc::new(Notify::new())));
    send(&host, SESSION, "next", json!("Next.")).await;
    until(&mut updates, |event| match event {
        Event::CallOpened { call, .. } if call.kind == MODEL => Some(()),
        _ => None,
    })
    .await;

    let reset = Action::Reset(Reset {
        branch: "main".into(),
        tip: main.tip,
    });
    host.apply(SESSION, &"main".into(), Command::Act(reset))
        .await
        .unwrap();

    let next = tokio::time::timeout(Duration::from_secs(8), ended(&mut updates, "next"));
    let ended = next.await.expect("the request finishes");
    assert_eq!(ended, (Outcome::Ok, Some(finished("Hello."))));
}
