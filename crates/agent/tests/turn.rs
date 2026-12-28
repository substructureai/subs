mod support;

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use axum::Router;
use axum::http::{HeaderMap, StatusCode, Uri};
use axum::response::Redirect;
use serde_json::{Value, json};
use substructure::{Action, BRANCH, Close, Command, Event, Outcome, Position};
use substructure_agent::{
    Agent, Catalog, Headers, Input, Llm, MCP, MODEL, Manifest, McpServer, Message, Part, Profile,
    Provider, RemoteExecutor, RemoteWorker, Role, Secret, Toolset, Volume, Worker,
};
use substructure_host::{Blob, Executor, Host, Owner, Run, Update, Updates};
use support::host::*;
use support::llm;
use support::provider::{Answer, serve};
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

/// An agent on model block `llm`, with the tools of servers `mcp`.
fn agent(llm: &str, model: &str, mcp: &[&str]) -> Agent {
    let settings = config(Provider::Anthropic);
    Agent {
        effort: settings.effort,
        system: Some(settings.system),
        max_tokens: settings.max_tokens,
        mcp: Some(mcp.iter().map(|name| name.to_string()).collect()),
        ..Agent::new(llm, model)
    }
}

/// Agent `default` on an Anthropic model block at `url`.
fn manifest(url: &str) -> Manifest {
    let agent = agent("claude", "claude-opus-5-5", &[]);
    support::manifest(url, vec![("default", agent)], vec![])
}

/// Agent `default` with the tools of the test MCP server, whose calls go to
/// `tools`.
async fn start(dir: &Path, url: &str, tools: impl Executor + 'static) -> Arc<Host> {
    let manifest = on_mcp(url, &mcp::serve().await, &["disk"]);
    host(dir, Arc::new(manifest), Some(Arc::new(tools)))
}

/// A host on `catalog`, whose `mcp` calls go to `tools`, or else to MCP
/// servers.
fn host(dir: &Path, catalog: Arc<dyn Catalog>, tools: Option<Arc<dyn Executor>>) -> Arc<Host> {
    let tools = tools.map(|tools| (MCP, tools));
    host_with(
        dir,
        catalog,
        |t| Arc::new(Worker(t)),
        tools.into_iter().collect(),
    )
}

/// Starts `main` and sends it a turn.
async fn turn(host: &Arc<Host>, text: &str) -> Updates {
    turn_in(host, SESSION, "default", json!(text)).await
}

/// Waits for a call of `kind` to be dispatched.
async fn dispatched(updates: &mut Updates, kind: &str) {
    until(updates, |event| match event {
        Event::CallDispatched { call, .. } if call.kind == kind => Some(()),
        _ => None,
    })
    .await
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
    assert_eq!(body, Some(finished("Both are small.")));
    let path = path(&host, SESSION).await;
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

    let reason = "400 Bad Request: max_tokens is too large";
    assert_eq!(
        closed(&mut updates, MODEL).await,
        (Outcome::Error, Some(json!({ "message": reason })))
    );
    assert_eq!(
        closed(&mut updates, BRANCH).await,
        (Outcome::Error, Some(json!({ "message": reason })))
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_redirected_model_call_fails_and_its_key_goes_nowhere_else() {
    let keys = Arc::new(Mutex::new(Vec::new()));
    let heard = keys.clone();
    let elsewhere = listen(
        Router::new().fallback(move |headers: HeaderMap| async move {
            heard
                .lock()
                .unwrap()
                .push(headers.get("x-api-key").cloned());
        }),
    )
    .await;
    let to = |uri: Uri| async move { Redirect::temporary(&format!("{elsewhere}{uri}")) };
    let provider = listen(Router::new().fallback(to)).await;
    let dir = tempdir().unwrap();
    let host = host(dir.path(), Arc::new(manifest(&provider)), None);

    let mut updates = turn(&host, "Hi.").await;

    assert_eq!(closed(&mut updates, MODEL).await.0, Outcome::Error);
    assert!(keys.lock().unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_model_call_sends_the_blocks_headers_and_its_key_or_else_only_its_headers() {
    let headers = Headers([("HTTP-Referer".into(), "https://my-app.example".into())].into());
    let keyed = model_call_headers(Some("key"), headers.clone()).await;
    assert_eq!(
        keyed,
        [Some("key"), None, Some("https://my-app.example")].map(|h| h.map(str::to_owned))
    );

    let mut headers = headers;
    headers.0.insert("authorization".into(), "Bearer t1".into());
    let tokened = model_call_headers(None, headers).await;
    let sent = [None, Some("Bearer t1"), Some("https://my-app.example")];
    assert_eq!(tokened, sent.map(|h| h.map(str::to_owned)));
}

/// The `x-api-key`, `authorization` and `http-referer` the provider hears
/// when the model block has `key` and `headers`.
async fn model_call_headers(key: Option<&str>, headers: Headers) -> [Option<String>; 3] {
    let heard = Arc::new(Mutex::new(Vec::new()));
    let hearing = heard.clone();
    let provider = listen(Router::new().fallback(move |sent: HeaderMap| async move {
        let header = |name| {
            sent.get(name)
                .map(|value| value.to_str().unwrap().to_owned())
        };
        let sent = ["x-api-key", "authorization", "http-referer"].map(header);
        hearing.lock().unwrap().push(sent);
    }))
    .await;
    let mut manifest = manifest(&provider);
    let claude = manifest.llms.get_mut("claude").unwrap();
    claude.key = key.map(|key| Secret(key.into()));
    claude.headers = headers;
    let dir = tempdir().unwrap();
    let host = host(dir.path(), Arc::new(manifest), None);

    let mut updates = turn(&host, "Hi.").await;

    closed(&mut updates, MODEL).await;
    heard.lock().unwrap()[0].clone()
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
fn reads_path(index: usize, id: &str, path: &str) -> Vec<Value> {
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

    let (one, two) = (finished("one"), finished("two"));
    assert_eq!(closed(&mut updates, BRANCH).await, (Outcome::Ok, Some(one)));
    assert_eq!(closed(&mut updates, BRANCH).await, (Outcome::Ok, Some(two)));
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
        json!({"restart": true}),
        json!({"restart": true}),
        json!({"text": "Hel"}),
        json!({"restart": true}),
        json!({"text": "Hello."}),
    ];
    assert_eq!(progress, restarted);
    let events = host.events(SESSION, 0, Position::MAX, None).await.unwrap();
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
    let sent = provider.sent().into_iter();
    let asked = sent.map(|sent| {
        (
            sent["model"].clone(),
            sent["output_config"]["effort"].clone(),
        )
    });
    asked.collect()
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
        llms: HashMap::from([
            ("one".into(), llm(Provider::Anthropic, &one.url)),
            ("two".into(), llm(Provider::Anthropic, &two.url)),
        ]),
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

/// Each tenant's own settings.
struct Tenants(HashMap<String, Manifest>);

impl Tenants {
    fn of(&self, tenant: &str) -> Result<&Manifest, String> {
        self.0
            .get(tenant)
            .ok_or_else(|| format!("no tenant {tenant}"))
    }
}

#[async_trait]
impl Catalog for Tenants {
    async fn agent(&self, tenant: &str, name: &str) -> Result<Option<Agent>, String> {
        self.of(tenant)?.agent(tenant, name).await
    }

    async fn llm(&self, tenant: &str, name: &str) -> Result<Option<Llm>, String> {
        self.of(tenant)?.llm(tenant, name).await
    }

    async fn mcp(&self, tenant: &str, name: &str) -> Result<Option<McpServer>, String> {
        self.of(tenant)?.mcp(tenant, name).await
    }

    async fn servers(&self, tenant: &str) -> Result<Vec<String>, String> {
        self.of(tenant)?.servers(tenant).await
    }

    async fn model(&self, tenant: &str, llm: &str, model: &str) -> Result<Profile, String> {
        self.of(tenant)?.model(tenant, llm, model).await
    }

    async fn worker(&self, tenant: &str, name: &str) -> Result<Option<RemoteWorker>, String> {
        self.of(tenant)?.worker(tenant, name).await
    }

    async fn volume(&self, tenant: &str, name: &str) -> Result<Option<Volume>, String> {
        self.of(tenant)?.volume(tenant, name).await
    }

    async fn toolset(&self, tenant: &str, name: &str) -> Result<Option<Toolset>, String> {
        self.of(tenant)?.toolset(tenant, name).await
    }

    async fn executor(&self, tenant: &str, kind: &str) -> Result<Option<RemoteExecutor>, String> {
        self.of(tenant)?.executor(tenant, kind).await
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn each_session_runs_on_its_owners_tenants_agent() {
    let (one, two) = (
        serve(vec![answer("One.")]).await,
        serve(vec![answer("Two.")]).await,
    );
    let other = Owner {
        tenant: "other".into(),
        id: "bea".into(),
    };
    let tenants = HashMap::from([
        (owner().tenant, manifest(&one.url)),
        (other.tenant.clone(), manifest(&two.url)),
    ]);
    let dir = tempdir().unwrap();
    let host = host(dir.path(), Arc::new(Tenants(tenants)), None);

    let mut first = turn(&host, "Hi.").await;
    let mut second = turn_as(&host, &other, "theirs", "default", json!("Hi.")).await;

    assert_eq!(closed(&mut first, BRANCH).await.1, Some(finished("One.")));
    assert_eq!(closed(&mut second, BRANCH).await.1, Some(finished("Two.")));
    assert_eq!((one.sent().len(), two.sent().len()), (1, 1));
}

#[tokio::test(flavor = "multi_thread")]
async fn two_sessions_of_one_agent_share_its_config_and_keep_their_own_cache_key() {
    let provider = serve(vec![answer("One."), answer("Two.")]).await;
    let dir = tempdir().unwrap();
    let host = start(dir.path(), &provider.url, Files).await;

    for session in ["a", "b"] {
        let mut updates = turn_in(&host, session, "default", json!("Hi.")).await;
        assert_eq!(closed(&mut updates, BRANCH).await.0, Outcome::Ok);
    }

    let call = async |session: &str| {
        let events = host.events(session, 0, Position::MAX, None).await.unwrap();
        let body = events.into_iter().find_map(|event| match event {
            Event::CallOpened { call, body, .. } if call.kind == MODEL => Some(body),
            _ => None,
        });
        body.unwrap()
    };
    let (a, b) = (call("a").await, call("b").await);
    assert_eq!(configs(&host, "a").await, configs(&host, "b").await);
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

    let sonnet = json!({"config": {"llm": "claude", "model": "claude-sonnet-5"}});
    let changed = request("sonnet", sonnet).await;
    request("next", json!("Hi again.")).await;
    let low = request("low", json!({"config": {"effort": "low"}})).await;
    request("last", json!("Bye.")).await;
    let back = json!({"config": {"llm": "claude", "model": "claude-opus-5-5"}});
    let back = request("back", back).await;
    request("again", json!("Back?")).await;
    let gone = refused(&host, SESSION, json!({"config": {"model": null}})).await;

    let changed = changed.1.unwrap();
    assert_eq!(changed["model"], "claude-sonnet-5");
    assert_eq!(changed["limits"]["system_messages"], false);
    assert_eq!(low, (Outcome::Ok, Some(json!({"effort": "low"}))));
    assert_eq!(back.0, Outcome::Ok);
    assert_eq!(gone, "a config that names llm or model names both");
    let configs = configs(&host, SESSION).await;
    let whole: Vec<bool> = configs.iter().map(whole).collect();
    assert_eq!(whole, [true, false, false, false, false, false, false]);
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

/// The MCP server at `url` as each of `names`, and agent `default` with the
/// tools of all of them.
fn on_mcp(provider: &str, url: &str, names: &[&str]) -> Manifest {
    let server = McpServer {
        headers: Headers([("authorization".into(), "Bearer secret".into())].into()),
        ..McpServer::new(url)
    };
    let mcp = names.iter().map(|name| (name.to_string(), server.clone()));
    let agent = agent("claude", "claude-opus-5-5", names);
    Manifest {
        agents: HashMap::from([("default".into(), agent)]),
        mcp: mcp.collect(),
        ..manifest(provider)
    }
}

/// A turn that reads `path` with the MCP server's `read`, how the read
/// closed, the path it leaves, and the second request.
async fn read_over_mcp(path: &str) -> ((Outcome, Option<Value>), Vec<Message>, Value) {
    let provider = serve(vec![asks_to_read(path), answer("Done.")]).await;
    let manifest = on_mcp(&provider.url, &mcp::serve().await, &["disk"]);
    let dir = tempdir().unwrap();
    let host = host(dir.path(), Arc::new(manifest), None);

    let mut updates = turn(&host, "Read it.").await;

    let read = closed(&mut updates, MCP).await;
    assert_eq!(closed(&mut updates, BRANCH).await.0, Outcome::Ok);
    let mut sent = provider.sent();
    let tools = sent[0]["tools"].as_array().unwrap().iter();
    let tools: Vec<&Value> = tools
        .filter(|tool| !FILE_TOOLS.contains(&tool["name"].as_str().unwrap()))
        .collect();
    assert_eq!(tools[0]["name"], "ls");
    assert_eq!(tools[1]["name"], "read");
    assert_eq!(
        tools[1]["input_schema"]["properties"]["path"]["type"],
        "string"
    );
    (
        read,
        support::host::path(&host, SESSION).await,
        sent.remove(1),
    )
}

#[tokio::test(flavor = "multi_thread")]
async fn a_turn_uses_a_tool_from_an_mcp_server_and_sees_its_image() {
    let ((outcome, _), path, second) = read_over_mcp("a").await;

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
    let ((outcome, _), path, second) = read_over_mcp("all").await;

    assert_eq!(outcome, Outcome::Ok);
    let blob = |part: &Part| match part {
        Part::Blob {
            mime, size, name, ..
        } => (mime.clone(), *size, name.clone()),
        part => panic!("a blob: {part:?}"),
    };
    let result = &path[2].content;
    assert_eq!(blob(&result[3]), ("audio/mpeg".into(), 3, None));
    assert_eq!(
        blob(&result[5]),
        ("text/plain".into(), 8, Some("notes.txt".into()))
    );
    assert_eq!(blob(&result[8]), ("text/plain".into(), 6, None));
    let link = json!({"type": "resource_link", "uri": "file:///big.log", "name": "big.log"});
    let Part::Text { text, .. } = &result[7] else {
        panic!("text: {:?}", result[7]);
    };
    assert_eq!(serde_json::from_str::<Value>(text).unwrap(), link);
    let sent = &bare(&second["messages"][2]["content"][0]["content"]);
    let types: Vec<&str> = sent
        .as_array()
        .unwrap()
        .iter()
        .map(|b| b["type"].as_str().unwrap())
        .collect();
    assert_eq!(
        types,
        [
            "text", "image", "text", "text", "document", "text", "text", "document", "text"
        ]
    );
    assert_eq!(
        sent[2]["text"],
        "The file above is results/read.png, at ref REF."
    );
    let named = sent[3]["text"].as_str().unwrap();
    let read = "Read it with file_read.";
    assert_eq!(
        named,
        format!("results/read (audio/mpeg, 3 bytes, 1 line), at ref REF, is not shown. {read}")
    );
    assert_eq!(sent[4]["source"]["data"], "one\ntwo\n");
    assert_eq!(
        sent[5]["text"],
        "The file above is results/notes.txt, at ref REF."
    );
    assert_eq!(
        sent[8]["text"],
        "The file above is results/read.txt, at ref REF."
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_mcp_tool_error_fails_its_call() {
    let ((outcome, _), path, _) = read_over_mcp("missing").await;

    assert_eq!(outcome, Outcome::Error);
    let failed = Message {
        error: true,
        ..Message::tool("t1", "no such file")
    };
    assert_eq!(path[2], failed);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_mcp_error_keeps_its_code_and_data_and_the_model_sees_only_its_message() {
    let ((outcome, body), path, _) = read_over_mcp("locked").await;

    assert_eq!(outcome, Outcome::Error);
    let body = body.unwrap();
    assert_eq!(body["mcp"], json!({"code": -32042, "data": mcp::sign_in()}));
    let message = body["message"].as_str().unwrap();
    assert!(
        message.contains("This request requires more information."),
        "{message}"
    );
    let failed = Message {
        error: true,
        ..Message::tool("t1", message)
    };
    assert_eq!(path[2], failed);
}

#[tokio::test(flavor = "multi_thread")]
async fn subs_takes_url_elicitation_and_cancels_one_asked_during_a_call() {
    let ((outcome, _), path, _) = read_over_mcp("elsewhere").await;

    assert_eq!(outcome, Outcome::Ok);
    let said = "url elicitation: true, answer: \"cancel\"";
    assert_eq!(path[2], Message::tool("t1", said));
}

#[tokio::test(flavor = "multi_thread")]
async fn two_servers_of_one_agent_may_not_offer_one_tool() {
    let manifest = on_mcp("", &mcp::serve().await, &["two", "one"]);
    let dir = tempdir().unwrap();
    let host = host(dir.path(), Arc::new(manifest), None);

    let mut updates = turn(&host, "Hi.").await;

    let refused = json!({"message": "one and two both offer tool ls"});
    assert_eq!(
        closed(&mut updates, BRANCH).await,
        (Outcome::Error, Some(refused))
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_server_whose_list_fails_is_left_out_of_the_request() {
    let provider = serve(vec![answer("Hi.")]).await;
    let mut manifest = on_mcp(&provider.url, &mcp::serve().await, &["disk"]);
    manifest
        .mcp
        .insert("down".into(), McpServer::new("http://127.0.0.1:1/mcp"));
    let agent = manifest.agents.get_mut("default").unwrap();
    agent.mcp.as_mut().unwrap().push("down".into());
    let dir = tempdir().unwrap();
    let host = host(dir.path(), Arc::new(manifest), None);

    let mut updates = turn(&host, "Hi.").await;

    assert_eq!(closed(&mut updates, BRANCH).await.0, Outcome::Ok);
    assert_eq!(tools(&provider.sent()[0]), ["ls", "read"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_request_naming_an_unknown_agent_is_refused_and_nothing_enters() {
    let dir = tempdir().unwrap();
    let host = start(dir.path(), "", Files).await;
    host.own(SESSION, &owner()).await.unwrap();

    let refused = refused(&host, SESSION, with_agent("asistant", json!("Hi."))).await;

    assert_eq!(refused, "no agent is named asistant");
    assert_eq!(host.head(SESSION).await.unwrap(), 0);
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
    let image = &provider.sent()[0]["messages"][0]["content"][1];
    assert_eq!(image["type"], "image");
    let source = json!({"type": "base64", "media_type": "image/png", "data": "iVBORw0KGgo="});
    assert_eq!(image["source"], source);
    let first = bare(&json!(path(&host, SESSION).await[0].content));
    let added =
        json!({"type": "text", "text": "The file above is attachments/cat.png, at ref REF."});
    let mut kept = asked["content"].as_array().unwrap().clone();
    kept.push(added);
    assert_eq!(first, json!(kept));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_file_is_shown_as_the_model_takes_it_and_otherwise_named() {
    let provider = serve(vec![answer("ok")]).await;
    let dir = tempdir().unwrap();
    let mut manifest = manifest(&provider.url);
    manifest.agents.get_mut("default").unwrap().max_tokens = None;
    let small = Profile {
        context: Some(100),
        max_output: Some(128_000),
        inputs: Some(vec![Input::Text, Input::Image]),
        max_image: Some(100),
        ..Profile::default()
    };
    let claude = manifest.llms.get_mut("claude").unwrap();
    claude.models.insert("claude-opus-5-5".into(), small);
    let host = host(dir.path(), Arc::new(manifest), Some(Arc::new(Files)));
    let file = async |bytes: &[u8], mime, name| attach(dir.path(), bytes, mime, name).await;
    let log = "a line of the log\n".repeat(3);
    let mut long = file(log.as_bytes(), "text/plain", "long.txt").await;
    if let Part::Blob { size, .. } = &mut long {
        *size = 1;
    }
    let files = vec![
        file(PNG, "image/png", "shot.png").await,
        file(b"one line", "text/plain", "short.txt").await,
        long,
        file(b"", "text/plain", "empty.txt").await,
        file(&[b"GIF89a", &[0xff][..]].concat(), "image/png", "fake.png").await,
        file(&[PNG, &[0; 100]].concat(), "image/png", "big.png").await,
        file(b"%PDF-1.7", "application/pdf", "spec.pdf").await,
        file(b"ID3\0", "audio/mpeg", "song.mp3").await,
    ];

    let asked = asking("What are these?", files);
    let mut updates = turn_in(&host, SESSION, "default", asked).await;

    assert_eq!(closed(&mut updates, BRANCH).await.0, Outcome::Ok);
    let request = provider.sent().remove(0);
    assert_eq!(request["max_tokens"], 128_000);
    let tools = request["tools"].as_array().unwrap();
    assert!(tools.iter().any(|tool| tool["name"] == "file_read"));
    let content = bare(&request["messages"][0]["content"]);
    let content = content.as_array().unwrap();
    let said = content[1..].iter().map(|block| match &block["text"] {
        Value::Null => &block["type"],
        text => text,
    });
    assert_eq!(
        said.cloned().collect::<Vec<_>>(),
        [
            json!("image"),
            json!("The file above is attachments/shot.png, at ref REF."),
            json!("document"),
            json!("The file above is attachments/short.txt, at ref REF."),
            json!(
                "attachments/long.txt (text/plain, 54 bytes, 3 lines), at ref REF, is not shown. Read it with \
                 file_read."
            ),
            json!("attachments/empty.txt is empty."),
            json!(
                "attachments/fake.png (image/png, 7 bytes), at ref REF, is not shown: it is not a valid \
                 image/png file."
            ),
            json!(
                "attachments/big.png (image/png, 108 bytes), at ref REF, is not shown: it is too large for \
                 this model. Inform the user."
            ),
            json!(
                "attachments/spec.pdf (application/pdf, 8 bytes, 1 line), at ref REF, is not shown: this \
                 model does not support PDF input. Inform the user."
            ),
            json!("attachments/song.mp3 (audio/mpeg, 4 bytes), at ref REF, is not shown."),
        ]
    );
}

/// `value` with each snapshot's id as `REF`.
fn bare(value: &Value) -> Value {
    serde_json::from_str(&masked(&value.to_string())).unwrap()
}

/// A `file_read` of `arguments` at the last ref, as the `index`th block.
fn reads(index: usize, id: &str, mut arguments: Value) -> Vec<Value> {
    arguments["ref"] = json!("$REF");
    tool_use(index, id, "file_read", arguments)
}

/// The texts and error flag of each tool result of `message`, by id.
fn results(message: &Value) -> Vec<(String, Vec<Value>, Value)> {
    let results = message["content"].as_array().unwrap().iter();
    let mut results: Vec<_> = results
        .map(|result| {
            let content = result["content"].as_array().unwrap().iter();
            let texts = content.map(|block| block["text"].clone()).collect();
            let id = result["tool_use_id"].as_str().unwrap().to_owned();
            (id, texts, result["is_error"].clone())
        })
        .collect();
    results.sort_by(|a, b| a.0.cmp(&b.0));
    results
}

#[tokio::test(flavor = "multi_thread")]
async fn a_big_text_attachment_is_saved_and_read_with_file_read() {
    let dir = tempdir().unwrap();
    let notes = attach(
        dir.path(),
        b"one\ntwo\nthree\nfour\n",
        "text/plain",
        "notes.txt",
    )
    .await;
    let image = attach(dir.path(), PNG, "image/png", "cat.png").await;
    let notes_hash = hash(&notes);
    let notes_path = "attachments/notes.txt";
    let asks = asks(&[
        reads(
            0,
            "t1",
            json!({"path": notes_path, "start_line": 2, "end_line": 3}),
        ),
        reads(
            1,
            "t2",
            json!({"path": notes_path, "start_line": 3, "end_line": 2}),
        ),
        reads(2, "t3", json!({"path": "attachments/cat.png"})),
    ]);
    let provider = serve(vec![asks, answer("Two and three.")]).await;
    let mut manifest = manifest(&provider.url);
    manifest
        .agents
        .get_mut("default")
        .unwrap()
        .max_attachment_in_context = Some(10);
    let host = host(dir.path(), Arc::new(manifest), Some(Arc::new(Files)));

    let asked = asking("What do my notes say?", vec![notes, image]);
    let mut updates = turn_in(&host, SESSION, "default", asked).await;

    assert_eq!(closed(&mut updates, BRANCH).await.0, Outcome::Ok);
    let sent = provider.sent();
    let named = "attachments/notes.txt (text/plain, 19 bytes, 4 lines), at ref REF, is not shown. Read it with \
                 file_read.";
    let content = &bare(&sent[0]["messages"][0]["content"]);
    assert_eq!(content[1]["text"], named);
    assert_eq!(content[2]["type"], "image");
    assert_eq!(
        content[3]["text"],
        "The file above is attachments/cat.png, at ref REF."
    );
    let first = json!(path(&host, SESSION).await[0]);
    assert_eq!(first["content"][1]["hash"], json!(notes_hash));
    assert_eq!(first["content"][1]["shown"], json!(false));
    assert_eq!(
        results(&sent[1]["messages"][2]),
        [
            ("t1".into(), vec![json!("two\nthree\n")], Value::Null),
            (
                "t2".into(),
                vec![json!("end_line is before start_line")],
                json!(true)
            ),
            ("t3".into(), vec![Value::Null], Value::Null),
        ]
    );
    let events = host.events(SESSION, 0, Position::MAX, None).await.unwrap();
    let reads = events.iter().filter(|event| match event {
        Event::CallOpened { body, .. } => body["name"] == "file_read",
        _ => false,
    });
    assert_eq!(reads.count(), 3, "each read is a call on the log");
}

/// A request that must not be appended, then one that is.
async fn refused_then_answered(body: Value) -> (Outcome, Option<Value>) {
    let provider = serve(vec![answer("hi")]).await;
    let dir = tempdir().unwrap();
    let host = start(dir.path(), &provider.url, Files).await;
    let mut updates = turn_in(&host, SESSION, "default", json!({})).await;
    assert_eq!(closed(&mut updates, BRANCH).await.0, Outcome::Ok);
    send(&host, SESSION, "refused", body).await;
    let refused = closed(&mut updates, BRANCH).await;

    send(&host, SESSION, "next", json!("Hi.")).await;

    assert_eq!(closed(&mut updates, BRANCH).await.0, Outcome::Ok);
    assert_eq!(path(&host, SESSION).await.len(), 2);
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
    assert_eq!(
        refused,
        (Outcome::Error, Some(json!({ "message": reason })))
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_request_that_is_not_text_and_files_fails_and_the_branch_goes_on() {
    let content = "a request's content is text, or a list of text and file parts";
    let tool_call = asking("Call it.", vec![call("c1", "x")]);
    for (body, reason) in [
        (tool_call, content),
        (json!({"content": []}), content),
        (json!({"content": 7}), content),
        (json!(7), "a request is an object"),
    ] {
        let refused = refused_then_answered(body).await;
        assert_eq!(
            refused,
            (Outcome::Error, Some(json!({ "message": reason })))
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_big_tool_result_is_saved_and_read_with_file_read() {
    let big = mcp::big();
    let hash = Blob::new(big.as_bytes()).hash;
    let path = "results/read.txt";
    let read = asks(&[
        reads(
            0,
            "t2",
            json!({"path": path, "start_line": 2, "end_line": 3}),
        ),
        reads(1, "t3", json!({"path": path})),
    ]);
    let provider = serve(vec![asks_to_read("big"), read, answer("Done.")]).await;
    let mut manifest = on_mcp(&provider.url, &mcp::serve().await, &["disk"]);
    manifest
        .agents
        .get_mut("default")
        .unwrap()
        .max_result_in_context = Some(4096);
    let dir = tempdir().unwrap();
    let host = host(dir.path(), Arc::new(manifest), None);

    let mut updates = turn(&host, "Read big.").await;

    let (_, body) = closed(&mut updates, MCP).await;
    assert_eq!(closed(&mut updates, BRANCH).await.0, Outcome::Ok);
    let kept = json!({"type": "text", "blob": hash, "size": big.len()});
    assert_eq!(body, Some(json!([kept])));
    let events = host.events(SESSION, 0, Position::MAX, None).await.unwrap();
    let longest = events.iter().map(|event| json!(event).to_string().len());
    assert!(longest.max().unwrap() < MAX_TEXT_PART as usize);
    let sent = provider.sent();
    let named = &bare(&sent[1]["messages"][2]["content"][0]["content"]);
    let words = "results/read.txt (text/plain, 204800 bytes, 2048 lines), at ref REF, is not shown. Read it \
                 with file_read.";
    assert_eq!(named, &json!([{"type": "text", "text": words}]));
    let lines: Vec<&str> = big.lines().collect();
    let two = format!("{}\n", lines[1..3].join("\n"));
    let most = format!(
        "{}\n[Lines 1-40 of 2048. Read on from start_line 41.]",
        lines[..40].join("\n")
    );
    assert_eq!(
        results(&sent[2]["messages"][4]),
        [
            ("t2".into(), vec![json!(two)], Value::Null),
            ("t3".into(), vec![json!(most)], Value::Null),
        ]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn model_calls_render_their_paths_config_and_share_the_cache() {
    let both = [reads_path(0, "t1", "a"), reads_path(1, "t2", "b")];
    let provider = serve(vec![asks(&both), answer("Both.")]).await;
    let names = (0..50).map(|n| format!("tool_{n:02}")).collect();
    let mut manifest = on_mcp(&provider.url, &mcp::serve().await, &["disk"]);
    let many = McpServer::new(&mcp::serve_tools(names).await);
    manifest.mcp.insert("many".into(), many);
    let agent = manifest.agents.get_mut("default").unwrap();
    agent.mcp.as_mut().unwrap().push("many".into());
    agent.system = Some("You help. ".repeat(2000));
    let dir = tempdir().unwrap();
    let host = host(dir.path(), Arc::new(manifest), None);

    let mut updates = turn(&host, "Read a and b.").await;

    assert_eq!(closed(&mut updates, BRANCH).await.0, Outcome::Ok);
    let events = host.events(SESSION, 0, Position::MAX, None).await.unwrap();
    let bodies = events.into_iter().filter_map(|event| match event {
        Event::CallOpened { call, body, .. } if call.kind == MODEL => Some(body),
        _ => None,
    });
    let bodies: Vec<Value> = bodies.collect();
    assert_eq!(bodies.len(), 2);
    assert_eq!(bodies[0], bodies[1]);
    assert!(bodies[0].to_string().len() < 1024, "{}", bodies[0]);
    assert_eq!(bodies[0]["cache_key"], SESSION);
    let config = config_of(&host, SESSION).await;
    assert_eq!((config.system.len(), config.tools.len()), (20_000, 62));
    let requests = provider.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    assert_extends(&requests[1], &requests[0]);
}
