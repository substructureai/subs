mod support;

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use actor_host::{Executor, Host, Run, Update, Updates};
use async_trait::async_trait;
use axum::http::StatusCode;
use futures_util::StreamExt;
use serde_json::{Value, json};
use substructure::{Action, BRANCH, Close, Command, Event, Fork, NewCall, Outcome, Position};
use substructure_agent::{
    Connection, Error, Llm, MODEL, McpExecutor, Message, ModelCall, ModelExecutor, Provider, Role,
    TOOL, Worker,
};
use support::provider::{Answer, serve};
use support::*;
use tempfile::tempdir;
use tokio::sync::Notify;

const SESSION: &str = "session";

/// Reads a file at once, except `a`, which waits for another tool to close
/// first.
struct Files;

#[async_trait]
impl Executor for Files {
    async fn run(&self, run: Run) -> Command {
        let path = run.body["arguments"]["path"].as_str().unwrap().to_owned();
        if path == "a" {
            let mut updates = run.host.subscribe(&run.session, 0).await.unwrap();
            closed(&mut updates, TOOL).await;
        }
        Command::Act(Action::Close(Close {
            body: Some(json!(format!("contents of {path}"))),
            ..Close::new(run.call.id, Outcome::Ok)
        }))
    }
}

/// Answers once it is let through.
struct Gate(Arc<Notify>);

#[async_trait]
impl Executor for Gate {
    async fn run(&self, run: Run) -> Command {
        self.0.notified().await;
        Command::Act(Action::Close(Close {
            body: Some(json!("done")),
            ..Close::new(run.call.id, Outcome::Ok)
        }))
    }
}

fn start(dir: &Path, url: &str, tools: impl Executor + 'static) -> Arc<Host> {
    let agent = ("default", model_call(Provider::Anthropic));
    host(dir, &[("claude", url)], vec![agent], tools)
}

/// A host with an Anthropic model block at each of `llms`, and each of
/// `agents`.
fn host(
    dir: &Path,
    llms: &[(&str, &str)],
    agents: Vec<(&str, ModelCall)>,
    tools: impl Executor + 'static,
) -> Arc<Host> {
    let llms = llms.iter().map(|(name, url)| {
        let llm = Llm {
            provider: Provider::Anthropic,
            base_url: url.to_string(),
            key: "key".into(),
        };
        (name.to_string(), llm)
    });
    let model = ModelExecutor::new(llms.collect());
    let executors = HashMap::from([
        (MODEL.to_owned(), Arc::new(model) as Arc<dyn Executor>),
        (TOOL.to_owned(), Arc::new(tools) as Arc<dyn Executor>),
    ]);
    let workers = agents.into_iter().map(|(name, template)| {
        let worker = Arc::new(worker(template)) as Arc<dyn Executor>;
        (name.to_owned(), worker)
    });
    Host::start(dir.join("sessions.db"), executors, workers.collect()).unwrap()
}

/// Starts `main` and sends it a turn.
async fn turn(host: &Arc<Host>, text: &str) -> Updates {
    turn_in(host, SESSION, "default", text).await
}

/// Starts `main` in `session` with `agent`, and sends it a turn.
async fn turn_in(host: &Arc<Host>, session: &str, agent: &str, text: &str) -> Updates {
    let fork = Action::Fork(Fork {
        branch: "main".into(),
        tip: None,
        worker: agent.into(),
    });
    host.apply(session, &"main".into(), Command::Act(fork))
        .await
        .unwrap();
    let updates = host.subscribe(session, 0).await.unwrap();
    send(host, session, "turn", json!(text)).await;
    updates
}

async fn send(host: &Arc<Host>, session: &str, id: &str, body: Value) {
    let send = Action::Send(NewCall {
        id: id.into(),
        kind: BRANCH.into(),
        branch: "main".into(),
        body,
        ..Default::default()
    });
    let send = Command::Act(send);
    host.apply(session, &"main".into(), send).await.unwrap();
}

/// Waits for a call of `kind` to be dispatched.
async fn dispatched(updates: &mut Updates, kind: &str) {
    loop {
        if let Update::Event { event, .. } = next(updates).await
            && let Event::CallDispatched { call, .. } = *event
            && call.kind == kind
        {
            return;
        }
    }
}

async fn next(updates: &mut Updates) -> Update {
    let next = tokio::time::timeout(Duration::from_secs(10), updates.next());
    next.await
        .expect("an update in time")
        .expect("the stream goes on")
}

/// Waits for the next call of `kind` to close.
async fn closed(updates: &mut Updates, kind: &str) -> (Outcome, Option<Value>) {
    loop {
        if let Update::Event { event, .. } = next(updates).await
            && let Event::CallClosed {
                call,
                outcome,
                body,
                ..
            } = *event
            && call.kind == kind
        {
            return (outcome, body);
        }
    }
}

fn answer(text: &str) -> Answer {
    Answer::Stream(sse(&[
        json!({"type": "message_start", "message": {"usage": {"input_tokens": 10}}}),
        json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
        json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": text}}),
        json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"}, "usage": {"output_tokens": 5}}),
        json!({"type": "message_stop"}),
    ]))
}

fn tool_use(index: usize, id: &str, path: &str) -> [Value; 2] {
    let input = json!({ "path": path }).to_string();
    [
        json!({"type": "content_block_start", "index": index, "content_block": {"type": "tool_use", "id": id, "name": "read", "input": {}}}),
        json!({"type": "content_block_delta", "index": index, "delta": {"type": "input_json_delta", "partial_json": input}}),
    ]
}

#[tokio::test(flavor = "multi_thread")]
async fn a_turn_calls_two_tools_and_answers() {
    let [a, b] = [tool_use(0, "t1", "a"), tool_use(1, "t2", "b")];
    let asks = sse(&[
        &[json!({"type": "message_start", "message": {"usage": {"input_tokens": 10}}})][..],
        &a,
        &b,
        &[json!({"type": "message_delta", "delta": {"stop_reason": "tool_use"}, "usage": {"output_tokens": 5}})],
    ]
    .concat());
    let provider = serve(vec![Answer::Stream(asks), answer("Both are small.")]).await;
    let dir = tempdir().unwrap();
    let host = start(dir.path(), &provider.url, Files);

    let mut updates = turn(&host, "Read a and b.").await;

    let (outcome, body) = closed(&mut updates, BRANCH).await;
    assert_eq!(outcome, Outcome::Ok);
    assert_eq!(
        body,
        Some(serde_json::to_value(Message::assistant("Both are small.")).unwrap())
    );
    let tip = host
        .branch(SESSION, &"main".into())
        .unwrap()
        .unwrap()
        .tip
        .unwrap();
    let path: Vec<Message> = host
        .path(SESSION, &tip)
        .unwrap()
        .into_iter()
        .map(|node| serde_json::from_value(node.body).unwrap())
        .collect();
    let roles: Vec<Role> = path.iter().map(|m| m.role).collect();
    use Role::*;
    assert_eq!(roles, [User, Assistant, Tool, Tool, Assistant]);
    assert_eq!(path[2], Message::tool("t2", "contents of b"));
    assert_eq!(path[3], Message::tool("t1", "contents of a"));
    let requests = provider.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    assert_extends(&requests[1], &requests[0]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_busy_provider_is_tried_again_within_one_attempt() {
    let busy = Answer::Status(StatusCode::TOO_MANY_REQUESTS, String::new());
    let provider = serve(vec![busy, answer("Hello.")]).await;
    let dir = tempdir().unwrap();
    let host = start(dir.path(), &provider.url, Files);

    let mut updates = turn(&host, "Hi.").await;

    assert_eq!(closed(&mut updates, MODEL).await.0, Outcome::Ok);
    let events = host.events(SESSION, 0, Position::MAX, None).unwrap();
    let attempts: Vec<u32> = events
        .iter()
        .filter_map(|event| match event {
            Event::CallDispatched { call, attempt, .. } if call.kind == MODEL => Some(*attempt),
            _ => None,
        })
        .collect();
    assert_eq!(attempts, [1]);
    assert_eq!(provider.requests.lock().unwrap().len(), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_provider_error_fails_the_model_call_and_the_turn() {
    let error = json!({"type": "error", "error": {"type": "invalid_request_error", "message": "max_tokens is too large"}});
    let provider = serve(vec![Answer::Status(
        StatusCode::BAD_REQUEST,
        error.to_string(),
    )])
    .await;
    let dir = tempdir().unwrap();
    let host = start(dir.path(), &provider.url, Files);

    let mut updates = turn(&host, "Hi.").await;

    let reason = json!("400 Bad Request: max_tokens is too large");
    assert_eq!(
        closed(&mut updates, MODEL).await,
        (Outcome::Error, Some(reason.clone()))
    );
    assert_eq!(
        closed(&mut updates, BRANCH).await,
        (Outcome::Error, Some(reason))
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn cancelling_a_turn_stops_the_model_mid_stream() {
    let dropped = Arc::new(Notify::new());
    let start_of = sse(&[
        json!({"type": "message_start", "message": {"usage": {"input_tokens": 10}}}),
        json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
        json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "Once"}}),
    ]);
    let provider = serve(vec![Answer::Hang(start_of, dropped.clone())]).await;
    let dir = tempdir().unwrap();
    let host = start(dir.path(), &provider.url, Files);
    let mut updates = turn(&host, "Tell me a story.").await;
    loop {
        if let Update::Progress { body, .. } = next(&mut updates).await {
            assert_eq!(body, json!({"text": "Once"}));
            break;
        }
    }

    let cancel = Close::new("turn".into(), Outcome::Cancelled);
    let cancel = Command::Act(Action::Close(cancel));
    host.apply(SESSION, &"main".into(), cancel).await.unwrap();

    assert_eq!(closed(&mut updates, MODEL).await.0, Outcome::Cancelled);
    let stopped = tokio::time::timeout(Duration::from_secs(10), dropped.notified());
    stopped.await.expect("the provider's stream is dropped");
}

fn asks_to_read(path: &str) -> Answer {
    Answer::Stream(sse(&[
        &[json!({"type": "message_start", "message": {"usage": {"input_tokens": 10}}})][..],
        &tool_use(0, "t1", path),
        &[json!({"type": "message_delta", "delta": {"stop_reason": "tool_use"}, "usage": {"output_tokens": 5}})],
    ]
    .concat()))
}

#[tokio::test(flavor = "multi_thread")]
async fn a_request_sent_during_a_turn_runs_after_it() {
    let provider = serve(vec![asks_to_read("a"), answer("one"), answer("two")]).await;
    let dir = tempdir().unwrap();
    let gate = Arc::new(Notify::new());
    let host = start(dir.path(), &provider.url, Gate(gate.clone()));
    let mut updates = turn(&host, "Read a.").await;
    dispatched(&mut updates, TOOL).await;

    send(&host, SESSION, "second", json!("And then?")).await;
    closed(&mut updates, substructure::DECIDE).await;
    gate.notify_one();

    let one = serde_json::to_value(Message::assistant("one")).unwrap();
    let two = serde_json::to_value(Message::assistant("two")).unwrap();
    assert_eq!(closed(&mut updates, BRANCH).await, (Outcome::Ok, Some(one)));
    assert_eq!(closed(&mut updates, BRANCH).await, (Outcome::Ok, Some(two)));
}

#[tokio::test(flavor = "multi_thread")]
async fn after_a_reset_to_the_question_the_turn_asks_again_and_finishes() {
    let provider = serve(vec![asks_to_read("a"), answer("Again.")]).await;
    let dir = tempdir().unwrap();
    let host = start(dir.path(), &provider.url, Gate(Arc::new(Notify::new())));
    let mut updates = turn(&host, "Read a.").await;
    dispatched(&mut updates, TOOL).await;
    let main = "main".into();
    let tip = host.branch(SESSION, &main).unwrap().unwrap().tip.unwrap();
    let question = host.path(SESSION, &tip).unwrap()[0].id.clone();

    let reset = substructure::Reset {
        branch: main.clone(),
        tip: Some(question),
    };
    host.apply(SESSION, &main, Command::Act(Action::Reset(reset)))
        .await
        .unwrap();

    let again = serde_json::to_value(Message::assistant("Again.")).unwrap();
    assert_eq!(
        closed(&mut updates, BRANCH).await,
        (Outcome::Ok, Some(again))
    );
    let tip = host.branch(SESSION, &main).unwrap().unwrap().tip.unwrap();
    let roles: Vec<Value> = host
        .path(SESSION, &tip)
        .unwrap()
        .into_iter()
        .map(|node| node.body["role"].clone())
        .collect();
    assert_eq!(roles, [json!("user"), json!("assistant")]);
    let events = host.events(SESSION, 0, Position::MAX, None).unwrap();
    let made = |kind: &str| {
        let opens =
            |event: &&Event| matches!(event, Event::CallOpened { call, .. } if call.kind == kind);
        events.iter().filter(opens).count()
    };
    assert_eq!((made(TOOL), made(MODEL)), (1, 2));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stream_that_is_overloaded_or_cut_off_is_tried_again() {
    let overloaded = Answer::Stream(sse(&[
        json!({"type": "message_start", "message": {"usage": {"input_tokens": 10}}}),
        json!({"type": "error", "error": {"type": "overloaded_error", "message": "Overloaded"}}),
    ]));
    let cut_off = Answer::Stream(sse(&[
        json!({"type": "message_start", "message": {"usage": {"input_tokens": 10}}}),
        json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
    ]));
    let provider = serve(vec![overloaded, cut_off, answer("Hello.")]).await;
    let dir = tempdir().unwrap();
    let host = start(dir.path(), &provider.url, Files);

    let mut updates = turn(&host, "Hi.").await;

    let hello = serde_json::to_value(Message::assistant("Hello.")).unwrap();
    assert_eq!(
        closed(&mut updates, BRANCH).await,
        (Outcome::Ok, Some(hello))
    );
    assert_eq!(provider.requests.lock().unwrap().len(), 3);
}

/// The model and effort of each request the provider was sent.
fn asked_for(provider: &support::provider::Provider) -> Vec<(Value, Value)> {
    let requests = provider.requests.lock().unwrap();
    let requests = requests.iter().map(|request| {
        let request: Value = serde_json::from_slice(request).unwrap();
        (
            request["model"].clone(),
            request["output_config"]["effort"].clone(),
        )
    });
    requests.collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn each_agent_runs_on_its_own_model_block() {
    let (one, two) = (
        serve(vec![answer("One.")]).await,
        serve(vec![answer("Two.")]).await,
    );
    let dir = tempdir().unwrap();
    let agent = |llm: &str, model: &str| ModelCall {
        llm: llm.into(),
        model: model.into(),
        ..model_call(Provider::Anthropic)
    };
    let llms = [("one", one.url.as_str()), ("two", two.url.as_str())];
    let agents = vec![
        ("first", agent("one", "claude-opus-5-5")),
        ("second", agent("two", "claude-sonnet-5")),
    ];
    let host = host(dir.path(), &llms, agents, Files);

    for (session, agent) in [("a", "first"), ("b", "second")] {
        let mut updates = turn_in(&host, session, agent, "Hi.").await;
        assert_eq!(closed(&mut updates, BRANCH).await.0, Outcome::Ok);
    }

    assert_eq!(asked_for(&one), [(json!("claude-opus-5-5"), json!("high"))]);
    assert_eq!(asked_for(&two), [(json!("claude-sonnet-5"), json!("high"))]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_config_request_changes_the_agent_from_the_next_turn_on() {
    let provider = serve(vec![answer("One."), answer("Two."), answer("Three.")]).await;
    let dir = tempdir().unwrap();
    let host = start(dir.path(), &provider.url, Files);
    let mut updates = turn(&host, "Hi.").await;
    closed(&mut updates, BRANCH).await;
    let mut request = async |id: &str, body: Value| {
        send(&host, SESSION, id, body).await;
        closed(&mut updates, BRANCH).await
    };

    let sonnet = json!({"config": {"model": "claude-sonnet-5"}});
    let changed = request("sonnet", sonnet).await;
    request("next", json!("Hi again.")).await;
    let low = request("low", json!({"config": {"effort": "low"}})).await;
    request("last", json!("Bye.")).await;

    assert_eq!(
        changed,
        (Outcome::Ok, Some(json!({"model": "claude-sonnet-5"})))
    );
    let merged = json!({"model": "claude-sonnet-5", "effort": "low"});
    assert_eq!(low, (Outcome::Ok, Some(merged)));
    assert_eq!(
        asked_for(&provider),
        [
            (json!("claude-opus-5-5"), json!("high")),
            (json!("claude-sonnet-5"), json!("high")),
            (json!("claude-sonnet-5"), json!("low")),
        ]
    );
}

fn connection(name: &str, url: &str) -> Connection {
    Connection {
        name: name.into(),
        url: url.into(),
        headers: vec![("authorization".into(), "Bearer secret".into())],
    }
}

/// A turn that reads `path` with the MCP server's `read`, and the path it
/// leaves.
async fn read_over_mcp(path: &str) -> (Outcome, Vec<Message>) {
    let (mcp, tools) = McpExecutor::connect(vec![connection("files", &mcp::serve().await)])
        .await
        .unwrap();
    let tools = &tools["files"];
    let names: Vec<&str> = tools.iter().map(|tool| tool.name.as_str()).collect();
    assert_eq!(names, ["ls", "read"]);
    assert_eq!(
        tools[1].input_schema["properties"]["path"]["type"],
        "string"
    );
    let provider = serve(vec![asks_to_read(path), answer("Done.")]).await;
    let dir = tempdir().unwrap();
    let host = start(dir.path(), &provider.url, mcp);

    let mut updates = turn(&host, "Read it.").await;

    let (outcome, _) = closed(&mut updates, TOOL).await;
    assert_eq!(closed(&mut updates, BRANCH).await.0, Outcome::Ok);
    let tip = host.branch(SESSION, &"main".into()).unwrap().unwrap().tip;
    let path = host.path(SESSION, &tip.unwrap()).unwrap().into_iter();
    let path = path.map(|node| serde_json::from_value(node.body).unwrap());
    (outcome, path.collect())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_turn_uses_a_tool_from_an_mcp_server() {
    let (outcome, path) = read_over_mcp("a").await;

    assert_eq!(outcome, Outcome::Ok);
    assert_eq!(path.len(), 4);
    assert_eq!(path[2], Message::tool("t1", "contents of a\n[image]"));
}

#[tokio::test(flavor = "multi_thread")]
async fn an_mcp_tool_error_fails_its_call() {
    let (outcome, path) = read_over_mcp("missing").await;

    assert_eq!(outcome, Outcome::Error);
    let failed = Message {
        error: true,
        ..Message::tool("t1", "no such file")
    };
    assert_eq!(path[2], failed);
}

#[tokio::test(flavor = "multi_thread")]
async fn two_servers_of_one_agent_may_not_offer_one_tool() {
    let url = mcp::serve().await;
    let connections = vec![connection("one", &url), connection("two", &url)];
    let (_, tools) = McpExecutor::connect(connections).await.unwrap();
    let agent = |servers: &[&str]| {
        let servers = servers
            .iter()
            .map(|name| (name.to_string(), tools[*name].clone()));
        let template = ModelCall {
            tools: Vec::new(),
            ..model_call(Provider::Anthropic)
        };
        Worker::new(template, servers.collect())
    };

    assert!(agent(&["one"]).is_ok() && agent(&["two"]).is_ok());
    let error = agent(&["one", "two"]).err().unwrap();

    assert_eq!(
        error,
        Error::SameTool {
            tool: "ls".into(),
            first: "one".into(),
            second: "two".into(),
        }
    );
}
