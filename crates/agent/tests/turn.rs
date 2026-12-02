mod support;

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use actor_host::{Blob, Executor, Host, Run, Update, Updates};
use async_trait::async_trait;
use axum::http::StatusCode;
use serde_json::{Value, json};
use substructure::{Action, BRANCH, Close, Command, DECIDE, Event, Outcome, Position};
use substructure_agent::{
    Agent, Catalog, FILES, FilesExecutor, Llm, MCP, MODEL, Manifest, McpExecutor, McpServer,
    Message, ModelExecutor, Part, Profile, Provider, Role, Settings, Toolbox, Worker,
};
use support::host::*;
use support::provider::{Answer, serve, serve_models};
use support::*;
use tempfile::tempdir;
use tokio::sync::Notify;

const PNG: &[u8] = b"\x89PNG\r\n\x1a\n";

/// Reads a file at once, except `a`, which waits for another tool to close
/// first.
struct Files;

#[async_trait]
impl Executor for Files {
    async fn run(&self, run: Run) -> Command {
        let path = run.body["arguments"]["path"].as_str().unwrap().to_owned();
        if path == "a" {
            let mut updates = run.host.subscribe(&run.session, 0).await.unwrap();
            closed(&mut updates, MCP).await;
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

/// A catalog whose settings may change while it is used.
struct Changing(Mutex<Manifest>);

#[async_trait]
impl Catalog for Changing {
    async fn agent(&self, name: &str) -> Result<Option<Agent>, String> {
        let manifest = self.0.lock().unwrap().clone();
        manifest.agent(name).await
    }

    async fn llm(&self, name: &str) -> Result<Option<Llm>, String> {
        let manifest = self.0.lock().unwrap().clone();
        manifest.llm(name).await
    }

    async fn mcp(&self, name: &str) -> Result<Option<McpServer>, String> {
        let manifest = self.0.lock().unwrap().clone();
        manifest.mcp(name).await
    }

    async fn model(&self, llm: &str, model: &str) -> Result<Option<Profile>, String> {
        let manifest = self.0.lock().unwrap().clone();
        manifest.model(llm, model).await
    }
}

fn llm(url: &str) -> Llm {
    Llm {
        base_url: Some(url.into()),
        key: "key".into(),
        ..Llm::new(Provider::Anthropic)
    }
}

/// An agent on model block `llm`, with the tools of servers `mcp`.
fn agent(llm: &str, model: &str, mcp: &[&str]) -> Agent {
    let settings = settings(Provider::Anthropic);
    Agent {
        llm: llm.into(),
        model: model.into(),
        effort: settings.effort,
        system: settings.system,
        max_tokens: settings.max_tokens,
        cache_ttl: None,
        mcp: mcp.iter().map(|name| name.to_string()).collect(),
        workers: Default::default(),
    }
}

/// Agent `default` on an Anthropic model block at `url`.
fn manifest(url: &str) -> Manifest {
    Manifest {
        agents: HashMap::from([("default".into(), agent("claude", "claude-opus-5-5", &[]))]),
        llms: HashMap::from([("claude".into(), llm(url))]),
        ..Manifest::default()
    }
}

/// Agent `default` with the tools of the test MCP server, whose calls go to
/// `tools`.
async fn start(dir: &Path, url: &str, tools: impl Executor + 'static) -> Arc<Host> {
    let manifest = on_mcp(url, &mcp::serve().await, &["files"]);
    host(dir, Arc::new(manifest), Some(Arc::new(tools)))
}

/// A host on `catalog`, whose `mcp` calls go to `tools`, or else to MCP
/// servers.
fn host(dir: &Path, catalog: Arc<dyn Catalog>, tools: Option<Arc<dyn Executor>>) -> Arc<Host> {
    let mcp = Arc::new(McpExecutor::new(catalog.clone(), blobs(dir), MAX_TEXT_PART));
    let profiles = profiles(catalog.clone());
    let toolbox = Toolbox::new(catalog.clone(), blobs(dir), mcp.clone(), profiles.clone());
    let model = Arc::new(ModelExecutor::new(catalog, blobs(dir), profiles));
    let executors = HashMap::from([
        (MODEL.to_owned(), model as Arc<dyn Executor>),
        (MCP.to_owned(), tools.unwrap_or(mcp)),
        (
            FILES.to_owned(),
            Arc::new(FilesExecutor::new(blobs(dir), MAX_TEXT_PART)),
        ),
        (DECIDE.to_owned(), Arc::new(Worker(toolbox))),
    ]);
    Host::start(dir.join("sessions.db"), executors).unwrap()
}

/// Starts `main` and sends it a turn.
async fn turn(host: &Arc<Host>, text: &str) -> Updates {
    turn_in(host, SESSION, "default", json!(text)).await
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

#[tokio::test(flavor = "multi_thread")]
async fn a_turn_calls_two_tools_and_answers() {
    let [a, b] = [reads_path(0, "t1", "a"), reads_path(1, "t2", "b")];
    let provider = serve(vec![asks(&[a, b]), answer("Both are small.")]).await;
    let dir = tempdir().unwrap();
    let host = start(dir.path(), &provider.url, Files).await;

    let mut updates = turn(&host, "Read a and b.").await;

    let (outcome, body) = closed(&mut updates, BRANCH).await;
    assert_eq!(outcome, Outcome::Ok);
    assert_eq!(
        body,
        Some(serde_json::to_value(Message::assistant("Both are small.")).unwrap())
    );
    let path = path(&host, SESSION);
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
async fn a_provider_error_fails_the_model_call_and_the_turn() {
    let error = json!({"type": "error", "error": {"type": "invalid_request_error", "message": "max_tokens is too large"}});
    let provider = serve(vec![Answer::Status(
        StatusCode::BAD_REQUEST,
        error.to_string(),
    )])
    .await;
    let dir = tempdir().unwrap();
    let host = start(dir.path(), &provider.url, Files).await;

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
    let host = start(dir.path(), &provider.url, Files).await;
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

/// The model calling `read` on `path`, as the `index`th block.
fn reads_path(index: usize, id: &str, path: &str) -> [Value; 2] {
    tool_use(index, id, "read", json!({ "path": path }))
}

fn asks_to_read(path: &str) -> Answer {
    asks(&[reads_path(0, "t1", path)])
}

#[tokio::test(flavor = "multi_thread")]
async fn a_request_sent_during_a_turn_runs_after_it() {
    let provider = serve(vec![asks_to_read("a"), answer("one"), answer("two")]).await;
    let dir = tempdir().unwrap();
    let gate = Arc::new(Notify::new());
    let host = start(dir.path(), &provider.url, Gate(gate.clone())).await;
    let mut updates = turn(&host, "Read a.").await;
    dispatched(&mut updates, MCP).await;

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
    let host = start(dir.path(), &provider.url, Gate(Arc::new(Notify::new()))).await;
    let mut updates = turn(&host, "Read a.").await;
    dispatched(&mut updates, MCP).await;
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
    assert_eq!((made(MCP), made(MODEL)), (1, 2));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_busy_overloaded_or_cut_off_provider_is_sent_the_same_request_again() {
    let busy = Answer::Status(StatusCode::TOO_MANY_REQUESTS, String::new());
    let overloaded = Answer::Stream(sse(&[
        json!({"type": "message_start", "message": {"usage": {"input_tokens": 10}}}),
        json!({"type": "error", "error": {"type": "overloaded_error", "message": "Overloaded"}}),
    ]));
    let cut_off = Answer::Stream(sse(&[
        json!({"type": "message_start", "message": {"usage": {"input_tokens": 10}}}),
        json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
        json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "Hel"}}),
    ]));
    let provider = serve(vec![busy, overloaded, cut_off, answer("Hello.")]).await;
    let dir = tempdir().unwrap();
    let host = start(dir.path(), &provider.url, Files).await;

    let mut updates = turn(&host, "Hi.").await;

    let mut progress = Vec::new();
    loop {
        match next(&mut updates).await {
            Update::Progress { body, .. } => progress.push(body),
            Update::Event { event, .. } => match *event {
                Event::CallClosed { call, outcome, .. } if call.kind == MODEL => {
                    assert_eq!(outcome, Outcome::Ok);
                    break;
                }
                _ => {}
            },
        }
    }
    let restarted = [
        json!({"text": "Hel"}),
        json!({"restart": true}),
        json!({"text": "Hello."}),
    ];
    assert_eq!(progress, restarted);
    let events = host.events(SESSION, 0, Position::MAX, None).unwrap();
    let attempts = events
        .iter()
        .filter(|event| matches!(event, Event::CallDispatched { call, .. } if call.kind == MODEL));
    assert_eq!(attempts.count(), 1);
    let requests = provider.requests.lock().unwrap();
    assert_eq!(requests.len(), 4);
    assert!(requests.iter().all(|request| *request == requests[0]));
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
    let manifest = Manifest {
        agents: HashMap::from([
            ("first".into(), agent("one", "claude-opus-5-5", &[])),
            ("second".into(), agent("two", "claude-sonnet-5", &[])),
        ]),
        llms: HashMap::from([("one".into(), llm(&one.url)), ("two".into(), llm(&two.url))]),
        ..Manifest::default()
    };
    let host = host(dir.path(), Arc::new(manifest), Some(Arc::new(Files)));

    for (session, agent) in [("a", "first"), ("b", "second")] {
        let mut updates = turn_in(&host, session, agent, json!("Hi.")).await;
        assert_eq!(closed(&mut updates, BRANCH).await.0, Outcome::Ok);
    }

    assert_eq!(asked_for(&one), [(json!("claude-opus-5-5"), json!("high"))]);
    assert_eq!(asked_for(&two), [(json!("claude-sonnet-5"), json!("high"))]);
}

#[tokio::test(flavor = "multi_thread")]
async fn two_sessions_of_one_agent_share_its_settings_and_keep_their_own_cache_key() {
    let provider = serve(vec![answer("One."), answer("Two.")]).await;
    let dir = tempdir().unwrap();
    let host = start(dir.path(), &provider.url, Files).await;

    for session in ["a", "b"] {
        let mut updates = turn_in(&host, session, "default", json!("Hi.")).await;
        assert_eq!(closed(&mut updates, BRANCH).await.0, Outcome::Ok);
    }

    let call = |session: &str| {
        let events = host.events(session, 0, Position::MAX, None).unwrap();
        let body = events.into_iter().find_map(|event| match event {
            Event::CallOpened { call, body, .. } if call.kind == MODEL => Some(body),
            _ => None,
        });
        body.unwrap()
    };
    let (a, b) = (call("a"), call("b"));
    assert_eq!(a["settings"], b["settings"]);
    assert_eq!(
        (&a["cache_key"], &b["cache_key"]),
        (&json!("a"), &json!("b"))
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_config_request_changes_the_agent_from_the_next_turn_on() {
    let answers = ["One.", "Two.", "Three.", "Four."].map(answer);
    let provider = serve(answers.into()).await;
    let dir = tempdir().unwrap();
    let host = start(dir.path(), &provider.url, Files).await;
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
    let back = request("back", json!({"config": {"model": null}})).await;
    request("again", json!("Back?")).await;

    assert_eq!(
        changed,
        (Outcome::Ok, Some(json!({"model": "claude-sonnet-5"})))
    );
    let merged = json!({"model": "claude-sonnet-5", "effort": "low"});
    assert_eq!(low, (Outcome::Ok, Some(merged)));
    assert_eq!(back, (Outcome::Ok, Some(json!({"effort": "low"}))));
    assert_eq!(
        asked_for(&provider),
        [
            (json!("claude-opus-5-5"), json!("high")),
            (json!("claude-sonnet-5"), json!("high")),
            (json!("claude-sonnet-5"), json!("low")),
            (json!("claude-opus-5-5"), json!("low")),
        ]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_agent_changed_in_the_catalog_runs_as_changed_from_the_next_turn() {
    let provider = serve(vec![answer("One."), answer("Two.")]).await;
    let dir = tempdir().unwrap();
    let catalog = Arc::new(Changing(Mutex::new(manifest(&provider.url))));
    let host = host(dir.path(), catalog.clone(), Some(Arc::new(Files)));
    let mut updates = turn(&host, "Hi.").await;
    closed(&mut updates, BRANCH).await;

    let sonnet = agent("claude", "claude-sonnet-5", &[]);
    catalog
        .0
        .lock()
        .unwrap()
        .agents
        .insert("default".into(), sonnet);
    send(&host, SESSION, "next", json!("Hi again.")).await;
    closed(&mut updates, BRANCH).await;

    assert_eq!(
        asked_for(&provider),
        [
            (json!("claude-opus-5-5"), json!("high")),
            (json!("claude-sonnet-5"), json!("high")),
        ]
    );
}

/// The MCP server at `url` as each of `names`, and agent `default` with the
/// tools of all of them.
fn on_mcp(provider: &str, url: &str, names: &[&str]) -> Manifest {
    let server = McpServer {
        url: url.into(),
        headers: [("authorization".into(), "Bearer secret".into())].into(),
        timeout: Duration::from_secs(10),
    };
    let mcp = names.iter().map(|name| (name.to_string(), server.clone()));
    let agent = agent("claude", "claude-opus-5-5", names);
    Manifest {
        agents: HashMap::from([("default".into(), agent)]),
        mcp: mcp.collect(),
        ..manifest(provider)
    }
}

/// A turn that reads `path` with the MCP server's `read`, the path it
/// leaves, and the second request.
async fn read_over_mcp(path: &str) -> (Outcome, Vec<Message>, Value) {
    let provider = serve(vec![asks_to_read(path), answer("Done.")]).await;
    let manifest = on_mcp(&provider.url, &mcp::serve().await, &["files"]);
    let dir = tempdir().unwrap();
    let host = host(dir.path(), Arc::new(manifest), None);

    let mut updates = turn(&host, "Read it.").await;

    let (outcome, _) = closed(&mut updates, MCP).await;
    assert_eq!(closed(&mut updates, BRANCH).await.0, Outcome::Ok);
    let requests = provider.requests.lock().unwrap().clone();
    let tools = serde_json::from_slice::<Value>(&requests[0]).unwrap()["tools"].take();
    assert_eq!(tools[0]["name"], "ls");
    assert_eq!(tools[1]["name"], "read");
    assert_eq!(
        tools[1]["input_schema"]["properties"]["path"]["type"],
        "string"
    );
    let tip = host.branch(SESSION, &"main".into()).unwrap().unwrap().tip;
    let path = host.path(SESSION, &tip.unwrap()).unwrap().into_iter();
    let path = path.map(|node| serde_json::from_value(node.body).unwrap());
    let second = serde_json::from_slice(&requests[1]).unwrap();
    (outcome, path.collect(), second)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_turn_uses_a_tool_from_an_mcp_server_and_sees_its_image() {
    let (outcome, path, second) = read_over_mcp("a").await;

    assert_eq!(outcome, Outcome::Ok);
    assert_eq!(path.len(), 4);
    let Part::Blob { mime, size, .. } = &path[2].content[1] else {
        panic!("the image is a blob: {:?}", path[2]);
    };
    assert_eq!((mime.as_str(), *size), ("image/png", 8));
    let result = &second["messages"][2]["content"][0];
    assert_eq!(result["content"][0]["text"], "contents of a");
    assert_eq!(result["content"][1]["type"], "image");
    assert_eq!(result["content"][1]["source"]["data"], "iVBORw0KGgo=");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_mcp_result_is_kept_whole_and_the_worker_names_what_it_does_not_show() {
    let (outcome, path, second) = read_over_mcp("all").await;

    assert_eq!(outcome, Outcome::Ok);
    let blob = |part: &Part| match part {
        Part::Blob {
            mime, size, name, ..
        } => (mime.clone(), *size, name.clone()),
        part => panic!("a blob: {part:?}"),
    };
    let result = &path[2].content;
    assert_eq!(blob(&result[2]), ("audio/mpeg".into(), 3, None));
    assert_eq!(
        blob(&result[4]),
        ("text/plain".into(), 8, Some("notes.txt".into()))
    );
    assert_eq!(blob(&result[6]), ("text/plain".into(), 6, None));
    let link = json!({"type": "resource_link", "uri": "file:///big.log", "name": "big.log"});
    let Part::Text { text, .. } = &result[5] else {
        panic!("text: {:?}", result[5]);
    };
    assert_eq!(serde_json::from_str::<Value>(text).unwrap(), link);
    let sent = &second["messages"][2]["content"][0]["content"];
    let types: Vec<&str> = sent
        .as_array()
        .unwrap()
        .iter()
        .map(|b| b["type"].as_str().unwrap())
        .collect();
    assert_eq!(
        types,
        ["text", "image", "text", "document", "text", "document"]
    );
    let named = sent[2]["text"].as_str().unwrap();
    assert!(
        named.ends_with(" (audio/mpeg, 3 bytes) is not shown."),
        "{named}"
    );
    assert_eq!(sent[3]["source"]["data"], "one\ntwo\n");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_mcp_tool_error_fails_its_call() {
    let (outcome, path, _) = read_over_mcp("missing").await;

    assert_eq!(outcome, Outcome::Error);
    let failed = Message {
        error: true,
        ..Message::tool("t1", "no such file")
    };
    assert_eq!(path[2], failed);
}

#[tokio::test(flavor = "multi_thread")]
async fn two_servers_of_one_agent_may_not_offer_one_tool() {
    let manifest = on_mcp("", &mcp::serve().await, &["two", "one"]);
    let dir = tempdir().unwrap();
    let host = host(dir.path(), Arc::new(manifest), None);

    let mut updates = turn(&host, "Hi.").await;

    let refused = json!("one and two both offer tool ls");
    assert_eq!(
        closed(&mut updates, BRANCH).await,
        (Outcome::Error, Some(refused))
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_config_request_needs_no_mcp_server_but_a_turn_does() {
    let manifest = on_mcp("", "http://127.0.0.1:1/mcp", &["files"]);
    let dir = tempdir().unwrap();
    let host = host(dir.path(), Arc::new(manifest), None);

    let mut updates = turn(&host, "Hi.").await;
    let (outcome, body) = closed(&mut updates, BRANCH).await;
    send(&host, SESSION, "low", json!({"config": {"effort": "low"}})).await;

    assert_eq!(outcome, Outcome::Error);
    let reason = body.unwrap();
    assert!(
        reason.as_str().unwrap().starts_with("server files: "),
        "{reason}"
    );
    assert_eq!(closed(&mut updates, BRANCH).await.0, Outcome::Ok);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_request_to_an_unknown_agent_fails_saying_so() {
    let dir = tempdir().unwrap();
    let host = start(dir.path(), "", Files).await;

    let mut updates = turn_in(&host, SESSION, "asistant", json!("Hi.")).await;

    let reason = json!("no agent is named asistant");
    assert_eq!(
        closed(&mut updates, BRANCH).await,
        (Outcome::Error, Some(reason))
    );
}

/// The messages of each request the provider was sent.
fn sent(provider: &support::provider::Provider) -> Vec<Value> {
    let requests = provider.requests.lock().unwrap();
    let requests = requests.iter().map(|request| {
        let mut request: Value = serde_json::from_slice(request).unwrap();
        request["messages"].take()
    });
    requests.collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn an_attached_image_is_sent_inline_and_kept_by_its_hash() {
    let provider = serve(vec![answer("A cat.")]).await;
    let dir = tempdir().unwrap();
    let host = start(dir.path(), &provider.url, Files).await;
    let image = attach(dir.path(), PNG, "image/png", "cat.png").await;
    let asked = asking("What is this?", vec![image]);

    let mut updates = turn_in(&host, SESSION, "default", asked.clone()).await;

    assert_eq!(closed(&mut updates, BRANCH).await.0, Outcome::Ok);
    let image = &sent(&provider)[0][0]["content"][1];
    assert_eq!(image["type"], "image");
    let source = json!({"type": "base64", "media_type": "image/png", "data": "iVBORw0KGgo="});
    assert_eq!(image["source"], source);
    let tip = host.branch(SESSION, &"main".into()).unwrap().unwrap().tip;
    let first = host.path(SESSION, &tip.unwrap()).unwrap()[0].body.clone();
    assert_eq!(first, asked);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_file_is_sized_by_the_store_and_named_unless_it_is_what_it_says() {
    let provider = serve(vec![answer("ok")]).await;
    let dir = tempdir().unwrap();
    let mut manifest = manifest(&provider.url);
    manifest.agents.get_mut("default").unwrap().workers = max_inline(10);
    let small = Profile {
        max_image: Some(100),
        ..Profile::default()
    };
    manifest.models.insert("claude-opus-5-5".into(), small);
    let host = host(dir.path(), Arc::new(manifest), Some(Arc::new(Files)));
    let mut notes = attach(
        dir.path(),
        b"one\ntwo\nthree\nfour\n",
        "text/plain",
        "notes.txt",
    )
    .await;
    if let Part::Blob { size, .. } = &mut notes {
        *size = 1;
    }
    let fake = attach(dir.path(), b"GIF89a", "image/png", "fake.png").await;
    let big = attach(
        dir.path(),
        &[PNG, &[0; 100]].concat(),
        "image/png",
        "big.png",
    )
    .await;
    let song = attach(dir.path(), b"ID3", "audio/mpeg", "song.mp3").await;
    let asked = asking("What are these?", vec![notes.clone(), fake, big, song]);

    let mut updates = turn_in(&host, SESSION, "default", asked).await;

    assert_eq!(closed(&mut updates, BRANCH).await.0, Outcome::Ok);
    let content = sent(&provider)[0][0]["content"].take();
    let texts: Vec<&str> = (1..5)
        .map(|i| content[i]["text"].as_str().unwrap())
        .collect();
    let notes = hash(&notes);
    assert_eq!(
        texts,
        [
            format!(
                "File notes.txt (text/plain, 19 bytes) is not shown. Read it with read_attachment, blob {notes}."
            ),
            "File fake.png (image/png, 6 bytes) is not shown.".to_owned(),
            "File big.png (image/png, 108 bytes) is not shown.".to_owned(),
            "File song.mp3 (audio/mpeg, 3 bytes) is not shown.".to_owned(),
        ]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn what_a_model_is_sent_follows_its_profile() {
    let opus = json!({"id": "claude-opus-5-5", "max_input_tokens": 100, "max_tokens": 128_000,
        "capabilities": {"image_input": {"supported": false}}});
    let provider = serve_models(vec![answer("ok")], vec![opus]).await;
    let dir = tempdir().unwrap();
    let mut manifest = manifest(&provider.url);
    manifest.agents.get_mut("default").unwrap().max_tokens = None;
    let host = host(dir.path(), Arc::new(manifest), Some(Arc::new(Files)));
    let shot = attach(dir.path(), PNG, "image/png", "shot.png").await;
    let short = attach(dir.path(), b"one line", "text/plain", "short.txt").await;
    let long = "a line of the log\n".repeat(3);
    let long = attach(dir.path(), long.as_bytes(), "text/plain", "long.txt").await;
    let asked = asking("What are these?", vec![shot, short, long.clone()]);

    let mut updates = turn_in(&host, SESSION, "default", asked).await;

    assert_eq!(closed(&mut updates, BRANCH).await.0, Outcome::Ok);
    let request: Value = serde_json::from_slice(&provider.requests.lock().unwrap()[0]).unwrap();
    assert_eq!(request["max_tokens"], 128_000);
    let tools = request["tools"].as_array().unwrap();
    assert!(tools.iter().any(|tool| tool["name"] == "read_attachment"));
    let content = &request["messages"][0]["content"];
    let long = hash(&long);
    assert_eq!(
        content[1]["text"],
        "File shot.png (image/png, 8 bytes) is not shown."
    );
    assert_eq!(content[2]["source"]["data"], "one line");
    assert_eq!(
        content[3]["text"],
        format!(
            "File long.txt (text/plain, 54 bytes) is not shown. Read it with read_attachment, blob {long}."
        )
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_request_over_what_the_model_takes_is_refused_unsent() {
    let provider = serve(Vec::new()).await;
    let dir = tempdir().unwrap();
    let mut manifest = manifest(&provider.url);
    let small = Profile {
        max_request: Some(100),
        ..Profile::default()
    };
    manifest.models.insert("claude-opus-5-5".into(), small);
    let host = host(dir.path(), Arc::new(manifest), Some(Arc::new(Files)));

    let mut updates = turn(&host, "Hi.").await;

    let (outcome, reason) = closed(&mut updates, MODEL).await;
    assert_eq!(outcome, Outcome::Error);
    let reason = reason.unwrap();
    let reason = reason.as_str().unwrap();
    assert!(reason.starts_with("the request is "), "{reason}");
    assert!(
        reason.ends_with(" bytes, and claude-opus-5-5 takes at most 100"),
        "{reason}"
    );
    assert!(provider.requests.lock().unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn files_shown_on_a_branch_leave_room_in_what_the_model_takes() {
    let provider = serve(vec![answer("One."), answer("Two.")]).await;
    let dir = tempdir().unwrap();
    let host = host(
        dir.path(),
        Arc::new(manifest(&provider.url)),
        Some(Arc::new(Files)),
    );
    let pdf = [b"%PDF-".to_vec(), vec![b'.'; 20_000_000 - 5]].concat();
    let one = attach(dir.path(), &pdf, "application/pdf", "one.pdf").await;
    let two = attach(dir.path(), &pdf, "application/pdf", "two.pdf").await;

    let mut updates = turn_in(&host, SESSION, "default", asking("Read it.", vec![one])).await;
    assert_eq!(closed(&mut updates, BRANCH).await.0, Outcome::Ok);
    send(&host, SESSION, "next", asking("And this?", vec![two])).await;
    assert_eq!(closed(&mut updates, BRANCH).await.0, Outcome::Ok);

    let sent = sent(&provider);
    assert_eq!(sent[0][0]["content"][1]["type"], "document");
    assert_eq!(sent[1][0]["content"][1]["type"], "document");
    let named = "File two.pdf (application/pdf, 20000000 bytes) is not shown.";
    assert_eq!(sent[1][2]["content"][1]["text"], named);
}

/// A tool call reading `arguments`, as the `index`th block.
fn reads(index: usize, id: &str, arguments: Value) -> [Value; 2] {
    tool_use(index, id, "read_attachment", arguments)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_big_text_attachment_is_named_and_read_with_read_attachment() {
    let dir = tempdir().unwrap();
    let notes = attach(
        dir.path(),
        b"one\ntwo\nthree\nfour\n",
        "text/plain",
        "notes.txt",
    )
    .await;
    let image = attach(dir.path(), PNG, "image/png", "cat.png").await;
    let (notes_hash, image_hash) = (hash(&notes), hash(&image));
    let asks = asks(&[
        reads(
            0,
            "t1",
            json!({"blob": notes_hash, "start_line": 2, "end_line": 3}),
        ),
        reads(
            1,
            "t2",
            json!({"blob": notes_hash, "start_line": 3, "end_line": 2}),
        ),
        reads(2, "t3", json!({"blob": image_hash})),
    ]);
    let provider = serve(vec![asks, answer("Two and three.")]).await;
    let mut manifest = manifest(&provider.url);
    manifest.agents.get_mut("default").unwrap().workers = max_inline(10);
    let host = host(dir.path(), Arc::new(manifest), Some(Arc::new(Files)));

    let asked = asking("What do my notes say?", vec![notes, image]);
    let mut updates = turn_in(&host, SESSION, "default", asked).await;

    assert_eq!(closed(&mut updates, BRANCH).await.0, Outcome::Ok);
    let sent = sent(&provider);
    let named = sent[0][0]["content"][1]["text"].as_str().unwrap();
    assert!(named.ends_with(&format!("read_attachment, blob {notes_hash}.")));
    let tip = host.branch(SESSION, &"main".into()).unwrap().unwrap().tip;
    let first = host.path(SESSION, &tip.unwrap()).unwrap()[0].body.clone();
    assert_eq!(first["content"][1]["hash"], json!(notes_hash));
    assert_eq!(first["content"][1]["shown"], json!(false));
    assert_eq!(first["content"][2]["text"], json!(named));
    let results = sent[1][2]["content"].as_array().unwrap().iter();
    let results = results.map(|result| {
        let content = result["content"].as_array().unwrap().iter();
        let texts: Vec<Value> = content.map(|block| block["text"].clone()).collect();
        (texts, result["is_error"].clone())
    });
    let mut results: Vec<(Vec<Value>, Value)> = results.collect();
    results.sort_by_key(|(texts, _)| texts[0].to_string());
    let refused = "the file is image/png, not text";
    assert_eq!(
        results,
        [
            (vec![json!("start_line is after end_line")], json!(true)),
            (vec![json!(refused)], json!(true)),
            (
                vec![json!("two\nthree"), json!("[lines 2-3 of 4]")],
                Value::Null
            ),
        ]
    );
    let first = &provider.requests.lock().unwrap()[0];
    let tools = serde_json::from_slice::<Value>(first).unwrap()["tools"].take();
    assert_eq!(tools[0]["name"], "read_attachment");
}

/// A request that must not be appended, then one that is.
async fn refused_then_answered(body: Value) -> (Outcome, Option<Value>) {
    let provider = serve(vec![answer("hi")]).await;
    let dir = tempdir().unwrap();
    let host = start(dir.path(), &provider.url, Files).await;
    let mut updates = turn_in(&host, SESSION, "default", body).await;
    let refused = closed(&mut updates, BRANCH).await;

    send(&host, SESSION, "next", json!("Hi.")).await;

    assert_eq!(closed(&mut updates, BRANCH).await.0, Outcome::Ok);
    let tip = host.branch(SESSION, &"main".into()).unwrap().unwrap().tip;
    let path = host.path(SESSION, &tip.unwrap()).unwrap();
    assert_eq!(path.len(), 2);
    refused
}

#[tokio::test(flavor = "multi_thread")]
async fn a_request_naming_an_unstored_blob_fails_and_the_branch_goes_on() {
    let unstored = Part::Blob {
        hash: "0".repeat(64),
        size: 3,
        mime: "text/plain".into(),
        name: None,
        shown: true,
    };

    let refused = refused_then_answered(asking("Read it.", vec![unstored])).await;

    let reason = format!("blob {} is not stored", "0".repeat(64));
    assert_eq!(refused, (Outcome::Error, Some(json!(reason))));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_request_that_is_not_text_and_files_fails_and_the_branch_goes_on() {
    let reason = json!("a request is text, or a user message of text and files");
    let tool_call = asking("Call it.", vec![call("c1", "x")]);
    let assistant = json!(Message::assistant("Hi."));
    for body in [tool_call, assistant, json!(7)] {
        let refused = refused_then_answered(body).await;
        assert_eq!(refused, (Outcome::Error, Some(reason.clone())));
    }
}

/// The default worker's settings with `max_inline`.
fn max_inline(bytes: u64) -> BTreeMap<String, Value> {
    BTreeMap::from([("default".into(), json!({ "max_inline": bytes }))])
}

#[tokio::test(flavor = "multi_thread")]
async fn a_big_tool_result_is_kept_in_a_blob_named_and_read_with_read_attachment() {
    let big = mcp::big();
    let hash = Blob::new(big.as_bytes()).hash;
    let read = asks(&[
        reads(
            0,
            "t2",
            json!({"blob": hash, "start_line": 2, "end_line": 3}),
        ),
        reads(1, "t3", json!({"blob": hash})),
    ]);
    let provider = serve(vec![asks_to_read("big"), read, answer("Done.")]).await;
    let mut manifest = on_mcp(&provider.url, &mcp::serve().await, &["files"]);
    manifest.agents.get_mut("default").unwrap().workers = max_inline(4096);
    let dir = tempdir().unwrap();
    let host = host(dir.path(), Arc::new(manifest), None);

    let mut updates = turn(&host, "Read big.").await;

    let (_, body) = closed(&mut updates, MCP).await;
    assert_eq!(closed(&mut updates, BRANCH).await.0, Outcome::Ok);
    let kept = json!({"type": "text", "blob": hash, "size": big.len()});
    assert_eq!(body, Some(json!([kept])));
    let events = host.events(SESSION, 0, Position::MAX, None).unwrap();
    let longest = events.iter().map(|event| json!(event).to_string().len());
    assert!(longest.max().unwrap() < MAX_TEXT_PART as usize);
    let sent = sent(&provider);
    let named = &sent[1][2]["content"][0]["content"];
    let words = format!(
        "A file (text/plain, 204800 bytes) is not shown. Read it with read_attachment, blob {hash}."
    );
    assert_eq!(named, &json!([{"type": "text", "text": words}]));
    let results = sent[2][4]["content"].as_array().unwrap();
    let result = |id: &str| {
        let result = results.iter().find(|result| result["tool_use_id"] == id);
        result.unwrap()["content"].clone()
    };
    let lines: Vec<&str> = big.lines().collect();
    let two = json!([
        {"type": "text", "text": lines[1..3].join("\n")},
        {"type": "text", "text": "[lines 2-3 of 2048]"},
    ]);
    assert_eq!(result("t2"), two);
    let most = json!([
        {"type": "text", "text": lines[..2000].join("\n")},
        {"type": "text", "text": "[lines 1-2000 of 2048]"},
    ]);
    assert_eq!(result("t3"), most);
}

/// A turn of an agent with a 20 KB prompt and 52 tools whose model calls
/// two of them: the bodies of its model calls in the log, the settings the
/// first names, and the requests the provider was sent.
async fn many_tools() -> (Vec<Value>, Settings, Vec<Vec<u8>>) {
    let both = [reads_path(0, "t1", "a"), reads_path(1, "t2", "b")];
    let provider = serve(vec![asks(&both), answer("Both.")]).await;
    let names = (0..50).map(|n| format!("tool_{n:02}")).collect();
    let mut manifest = on_mcp(&provider.url, &mcp::serve().await, &["files"]);
    let many = McpServer {
        url: mcp::serve_tools(names).await,
        headers: Default::default(),
        timeout: Duration::from_secs(10),
    };
    manifest.mcp.insert("many".into(), many);
    let agent = manifest.agents.get_mut("default").unwrap();
    agent.mcp.push("many".into());
    agent.system = "You help. ".repeat(2000);
    let dir = tempdir().unwrap();
    let host = host(dir.path(), Arc::new(manifest), None);

    let mut updates = turn(&host, "Read a and b.").await;

    assert_eq!(closed(&mut updates, BRANCH).await.0, Outcome::Ok);
    let events = host.events(SESSION, 0, Position::MAX, None).unwrap();
    let bodies = events.into_iter().filter_map(|event| match event {
        Event::CallOpened { call, body, .. } if call.kind == MODEL => Some(body),
        _ => None,
    });
    let bodies: Vec<Value> = bodies.collect();
    let hash = bodies[0]["settings"].as_str().unwrap();
    let settings = blobs(dir.path()).get(hash).await.unwrap().unwrap();
    let requests = provider.requests.lock().unwrap();
    let requests = requests.iter().map(|request| request.to_vec());
    (
        bodies,
        serde_json::from_slice(&settings).unwrap(),
        requests.collect(),
    )
}

#[tokio::test(flavor = "multi_thread")]
async fn a_model_call_in_the_log_names_its_settings_and_is_small() {
    let (bodies, settings, _) = many_tools().await;

    assert_eq!(bodies.len(), 2);
    for body in &bodies {
        assert!(body.to_string().len() < 1024, "{body}");
    }
    assert_eq!(settings.system.len(), 20_000);
    assert_eq!(settings.tools.len(), 52);
}

#[tokio::test(flavor = "multi_thread")]
async fn model_calls_with_the_same_settings_share_a_hash_and_the_cache() {
    let (bodies, _, requests) = many_tools().await;

    assert_eq!(bodies[0], bodies[1]);
    assert_eq!(bodies[0]["cache_key"], SESSION);
    assert_eq!(requests.len(), 2);
    assert_extends(&requests[1], &requests[0]);
}
