//! Workers and executors in other services, over HTTP. Each remote here is
//! a local server, and reads the session through the host's router.

mod support;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use actor_host::{Executor, Run, Update, router};
use async_trait::async_trait;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::post;
use axum::{Json, Router};
use serde_json::{Map, Value, json};
use substructure::{
    Action, BRANCH, CallId, Close, Command, DECIDE, Decision, Event, Fork, NewCall, Node, Outcome,
};
use substructure_agent::{
    Actions, Agent, Base, Catalog, Config, Headers, Llm, Manifest, McpServer, Message, Part,
    Profile, Provider, RemoteExecutor, RemoteWorker, Role, Tool, Turn, Worker, command, said,
};
use support::host::*;
use support::provider::serve;
use support::{Changing, assert_extends, model};
use tempfile::tempdir;
use tokio::net::TcpListener;

/// The size over which the `files` worker names a text file.
const BIG: u64 = 50 << 10;

/// What a remote was asked, how many times it fails first, and the host
/// to call back.
#[derive(Clone)]
struct Remote {
    host: String,
    http: reqwest::Client,
    asked: Arc<Mutex<Vec<Value>>>,
    failures: Arc<Mutex<u32>>,
}

impl Remote {
    fn new(host: &str) -> Self {
        Self {
            host: host.into(),
            http: reqwest::Client::new(),
            asked: Arc::default(),
            failures: Arc::default(),
        }
    }

    fn asked(&self) -> Vec<Value> {
        self.asked.lock().unwrap().clone()
    }

    async fn get(&self, path: &str) -> reqwest::Response {
        let response = self.http.get(format!("{}{path}", self.host)).send();
        response.await.unwrap().error_for_status().unwrap()
    }
}

/// `config` with `read_file` for `read_attachment`.
fn with_read_file(config: Value) -> Value {
    let mut config: Config = serde_json::from_value(config).unwrap();
    config.tools.retain(|tool| tool.name != "read_attachment");
    config.offer(read_file(), false).unwrap();
    json!(config)
}

fn read_file() -> Tool {
    let schema = json!({
        "type": "object",
        "properties": {
            "file": {"type": "string"},
            "start_line": {"type": "integer"},
            "end_line": {"type": "integer"},
        },
        "required": ["file", "start_line", "end_line"],
    });
    let description = "Lines of a file that is named but not shown.";
    Tool::new("read_file", description, schema, "read_file")
}

/// Built on the default worker: names big text files its own way, and
/// offers its own `read_file` in place of `read_attachment`.
async fn files_worker(State(remote): State<Remote>, Json(asked): Json<Value>) -> Json<Value> {
    remote.asked.lock().unwrap().push(asked.clone());
    let proposal: Vec<Action> = serde_json::from_value(asked["proposal"].clone()).unwrap();
    let mut actions = Vec::new();
    for action in proposal {
        actions.push(match action {
            Action::Append { node, mut body } if body["full"] == true => {
                body["config"] = with_read_file(body["config"].take());
                Action::Append { node, body }
            }
            Action::Append { node, body } => {
                let mut message: Message = serde_json::from_value(body).unwrap();
                if message.role == Role::User {
                    message.content = message.content.into_iter().flat_map(hide).collect();
                }
                let body = json!(message);
                Action::Append { node, body }
            }
            action => action,
        });
    }
    Json(json!({ "actions": actions }))
}

/// A big text file as named, not shown.
fn hide(part: Part) -> Vec<Part> {
    match part {
        Part::Blob {
            hash,
            size,
            mime,
            name,
            ..
        } if mime.starts_with("text/") && size > BIG => {
            let file = name.as_deref().unwrap_or("file");
            let named =
                format!("<file id=\"{hash}\" name=\"{file}\"/> Too long to show. Use read_file.");
            let hidden = Part::Blob {
                hash,
                size,
                mime,
                name,
                shown: false,
            };
            vec![hidden, Part::text(named)]
        }
        part => vec![part],
    }
}

/// Reads lines of a file on the path the call was made from.
async fn read_file_executor(State(remote): State<Remote>, Json(asked): Json<Value>) -> Json<Value> {
    remote.asked.lock().unwrap().push(asked.clone());
    let session = asked["session"].as_str().unwrap();
    let from = asked["call"]["from"].as_str().unwrap();
    let arguments = &asked["body"]["arguments"];
    let file = arguments["file"].as_str().unwrap();
    let path = format!("/sessions/{session}/nodes/{from}/path");
    let path: Vec<Node> = remote.get(&path).await.json().await.unwrap();
    let holds = |node: Node| {
        let Ok(message) = serde_json::from_value::<Message>(node.body) else {
            return false;
        };
        let file = |part: &Part| matches!(part, Part::Blob { hash, .. } if hash == file);
        message.content.iter().any(file)
    };
    if !path.into_iter().any(holds) {
        return Json(json!({"outcome": "error", "body": "No such file here."}));
    }
    let text = remote.get(&format!("/blobs/{file}")).await.text().await;
    let line = |key: &str| arguments[key].as_u64().unwrap() as usize;
    let (start, end) = (line("start_line"), line("end_line"));
    let text = text.unwrap();
    let lines: Vec<&str> = text.lines().skip(start - 1).take(end + 1 - start).collect();
    Json(json!({"outcome": "ok", "body": lines.join("\n")}))
}

/// Closes every request with a fixed text, after failing as many times as
/// it was told to.
async fn fixed_worker(State(remote): State<Remote>, Json(asked): Json<Value>) -> Response {
    remote.asked.lock().unwrap().push(asked.clone());
    {
        let mut failures = remote.failures.lock().unwrap();
        if *failures > 0 {
            *failures -= 1;
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    }
    let request: CallId = serde_json::from_value(asked["decision"]["current"].clone()).unwrap();
    let close = Close {
        body: Some(json!("Fixed.")),
        ..Close::new(request, Outcome::Ok)
    };
    Json(json!({ "actions": [Action::Close(close)] })).into_response()
}

/// Gives `helper` each request in the background, with only `fork`,
/// `call` and `append`, and finishes with its answer, all read from the
/// events it is sent.
async fn delegating_worker(State(remote): State<Remote>, Json(asked): Json<Value>) -> Json<Value> {
    remote.asked.lock().unwrap().push(asked.clone());
    let decision: Decision = serde_json::from_value(asked["decision"].clone()).unwrap();
    let events: Vec<Event> = serde_json::from_value(asked["events"].clone()).unwrap();
    let mut actions = Vec::new();
    for event in events {
        match event {
            Event::CallOpened { call, body, .. } if call.id == decision.current => {
                let task = body.as_str().unwrap();
                actions.extend([
                    Action::Append {
                        node: "asked".into(),
                        body: json!(Message::user(task)),
                    },
                    Action::Fork(Fork {
                        branch: "helper".into(),
                        tip: None,
                        worker: "helper".into(),
                    }),
                    Action::Call(NewCall {
                        id: "task".into(),
                        kind: BRANCH.into(),
                        branch: "helper".into(),
                        body: json!({"task": task, "depth": 1, "background": true}),
                        ..Default::default()
                    }),
                ]);
            }
            Event::CallClosed { call, body, .. } if call.id.0 == "task" => {
                let heard = format!("helper answered: {}", said(&body.unwrap()));
                let message = Message {
                    call_id: Some("task".into()),
                    ..Message::user(&heard)
                };
                actions.extend([
                    Action::Append {
                        node: "heard".into(),
                        body: json!(message),
                    },
                    Action::Close(Close {
                        body: Some(json!(heard)),
                        ..Close::new(decision.current.clone(), Outcome::Ok)
                    }),
                ]);
            }
            _ => {}
        }
    }
    Json(json!({ "actions": actions }))
}

/// Sends progress through the host, then closes.
async fn counter(State(remote): State<Remote>, Json(asked): Json<Value>) -> Json<Value> {
    let (session, call) = (&asked["session"], &asked["call"]["id"]);
    let (session, call) = (session.as_str().unwrap(), call.as_str().unwrap());
    let progress = format!("{}/sessions/{session}/calls/{call}/progress", remote.host);
    let sent = remote.http.post(progress).json(&json!({"step": 1}));
    assert_eq!(sent.send().await.unwrap().status(), StatusCode::NO_CONTENT);
    Json(json!({"outcome": "ok", "body": "counted", "attributes": {"lines": 3}}))
}

/// Makes one call of its kind, then finishes the request with its result.
struct CallsOnce(&'static str);

#[async_trait]
impl Executor for CallsOnce {
    async fn run(&self, run: Run) -> Command {
        command(&run, self.decide(&run).await)
    }
}

impl CallsOnce {
    async fn decide(&self, run: &Run) -> Result<Actions, String> {
        let turn = Turn::read(run).await?;
        let mut actions = Actions::new(&turn);
        match turn.closed.first() {
            Some(closed) => actions.finish(&closed.result)?,
            None => actions.call(self.0, json!({})),
        }
        Ok(actions)
    }
}

async fn bind() -> (TcpListener, String) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    (listener, url)
}

fn serve_on(listener: TcpListener, app: Router) {
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
}

async fn listen(app: Router) -> String {
    let (listener, url) = bind().await;
    serve_on(listener, app);
    url
}

/// Agent `default` on a model block at `llm`, whose decisions `worker`
/// makes, and whose text the default worker shows up to 1 MB.
fn manifest(llm: &str, worker: &str) -> Manifest {
    let agent = Agent {
        system: "You read files.".into(),
        worker: worker.into(),
        workers: [("default".into(), json!({"max_inline": 1 << 20}))].into(),
        ..Agent::new("claude", model(Provider::Anthropic))
    };
    Manifest {
        agents: HashMap::from([("default".into(), agent)]),
        llms: HashMap::from([("claude".into(), support::llm(Provider::Anthropic, llm))]),
        ..Manifest::default()
    }
}

fn worker(url: &str, base: Option<Base>) -> RemoteWorker {
    RemoteWorker {
        url: url.into(),
        headers: Headers([("authorization".into(), "Bearer worker".into())].into()),
        base,
        timeout: Duration::from_secs(10),
    }
}

fn executor(url: &str) -> RemoteExecutor {
    RemoteExecutor {
        url: url.into(),
        headers: Default::default(),
        timeout: Duration::from_secs(10),
    }
}

/// A close body of text, as a remote executor's is kept.
fn text(text: &str) -> Value {
    json!([Part::text(text)])
}

#[tokio::test(flavor = "multi_thread")]
async fn a_remote_worker_on_the_default_names_big_files_and_reads_them_on_a_remote_executor() {
    let dir = tempdir().unwrap();
    let text: String = (1..=5000).map(|line| format!("line {line:05}\n")).collect();
    let notes = attach(dir.path(), text.as_bytes(), "text/plain", "notes.txt").await;
    let hash = hash(&notes);
    let read = json!({"file": hash, "start_line": 2, "end_line": 3});
    let provider = serve(vec![
        asks(&[tool_use(0, "t1", "read_file", read)]),
        answer("Lines two and three."),
    ])
    .await;
    let (listener, host_url) = bind().await;
    let remote = Remote::new(&host_url);
    let files = Router::new().route("/", post(files_worker));
    let files = listen(files.with_state(remote.clone())).await;
    let reads = Remote::new(&host_url);
    let read_file = Router::new().route("/", post(read_file_executor));
    let read_file = listen(read_file.with_state(reads.clone())).await;
    let mut manifest = manifest(&provider.url, "files");
    manifest.workers = HashMap::from([("files".into(), worker(&files, Some(Base::Default)))]);
    manifest.executors = HashMap::from([("read_file".into(), executor(&read_file))]);
    let host = host_with(
        dir.path(),
        Arc::new(manifest),
        |t| Arc::new(Worker(t)),
        vec![],
    );
    serve_on(listener, router(host.clone(), blobs(dir.path()), MAX_BLOB));

    let asked = asking("What is on lines 2 and 3?", vec![notes]);
    let mut updates = turn_in(&host, SESSION, "default", asked).await;

    let answer = finished("Lines two and three.");
    assert_eq!(
        closed(&mut updates, BRANCH).await,
        (Outcome::Ok, Some(answer))
    );
    let requests = provider.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 2);
    assert_extends(&requests[1], &requests[0]);
    let sent: Value = serde_json::from_slice(&requests[0]).unwrap();
    assert_eq!(sent["tools"][0]["name"], "read_file");
    assert_eq!(sent["tools"].as_array().unwrap().len(), 1);
    let content = sent["messages"][0]["content"].as_array().unwrap();
    let named =
        format!("<file id=\"{hash}\" name=\"notes.txt\"/> Too long to show. Use read_file.");
    assert_eq!(content.len(), 2);
    assert_eq!(content[1]["text"], named);
    let sent: Value = serde_json::from_slice(&requests[1]).unwrap();
    let result = &sent["messages"][2]["content"][0];
    assert_eq!(result["content"][0]["text"], "line 00002\nline 00003");
    for asked in remote.asked() {
        let mut keys: Vec<&String> = asked.as_object().unwrap().keys().collect();
        keys.sort();
        assert_eq!(keys, ["decision", "events", "proposal", "session", "state"]);
    }
    let read = &reads.asked()[0];
    assert_eq!(
        (&read["session"], &read["attempt"]),
        (&json!(SESSION), &json!(1))
    );
    assert_eq!(read["call"]["kind"], "read_file");
}

/// A path's config from its nodes alone, folded as the spec's TypeScript
/// does.
fn folded(path: &[Node]) -> Map<String, Value> {
    let mut config = Map::new();
    for node in path {
        let Some(Value::Object(fields)) = node.body.get("config") else {
            continue;
        };
        if node.body["full"] == true {
            config.clear();
        }
        for (key, value) in fields {
            match value {
                Value::Null => config.remove(key),
                value => config.insert(key.clone(), value.clone()),
            };
        }
    }
    config
}

#[tokio::test(flavor = "multi_thread")]
async fn a_remote_worker_folds_a_paths_config_from_the_path_alone() {
    let dir = tempdir().unwrap();
    let provider = serve(vec![answer("One.")]).await;
    let manifest = Arc::new(manifest(&provider.url, "default"));
    let host = host_with(dir.path(), manifest, |t| Arc::new(Worker(t)), vec![]);
    let (listener, host_url) = bind().await;
    serve_on(listener, router(host.clone(), blobs(dir.path()), MAX_BLOB));
    let mut updates = turn_in(&host, SESSION, "default", json!("One?")).await;
    assert_eq!(closed(&mut updates, BRANCH).await.0, Outcome::Ok);
    let change = json!({"config": {"effort": "low", "max_inline": null}});
    send(&host, SESSION, "less", change).await;
    assert_eq!(closed(&mut updates, BRANCH).await.0, Outcome::Ok);

    let main = host.branch(SESSION, &"main".into()).await.unwrap().unwrap();
    let path = format!("/sessions/{SESSION}/nodes/{}/path", main.tip.unwrap().0);
    let path: Vec<Node> = Remote::new(&host_url)
        .get(&path)
        .await
        .json()
        .await
        .unwrap();
    let config: Config = serde_json::from_value(Value::Object(folded(&path))).unwrap();

    assert_eq!(config.system, "You read files.");
    assert_eq!(config.effort.as_deref(), Some("low"));
    assert_eq!(config.max_inline, None);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_remote_worker_is_sent_its_decisions_events_and_runs_a_background_subagent() {
    let dir = tempdir().unwrap();
    let provider = serve(vec![answer("Two papers.")]).await;
    let (listener, host_url) = bind().await;
    let remote = Remote::new(&host_url);
    let delegates = Router::new().route("/", post(delegating_worker));
    let delegates = listen(delegates.with_state(remote.clone())).await;
    let mut manifest = manifest(&provider.url, "delegates");
    let helper = Agent::new("claude", model(Provider::Anthropic));
    manifest.agents.insert("helper".into(), helper);
    manifest.workers = HashMap::from([("delegates".into(), worker(&delegates, None))]);
    let host = host_with(
        dir.path(),
        Arc::new(manifest),
        |t| Arc::new(Worker(t)),
        vec![],
    );
    serve_on(listener, router(host.clone(), blobs(dir.path()), MAX_BLOB));

    let mut updates = turn_in(&host, SESSION, "default", json!("Find sources.")).await;

    let heard = json!("helper answered: Two papers.");
    assert_eq!(
        closed(&mut updates, BRANCH).await.0,
        Outcome::Ok,
        "the helper's"
    );
    assert_eq!(
        closed(&mut updates, BRANCH).await,
        (Outcome::Ok, Some(heard))
    );
    let asked = remote.asked();
    assert_eq!(asked.len(), 2);
    for asked in asked {
        let decision: Decision = serde_json::from_value(asked["decision"].clone()).unwrap();
        let (since, until) = (decision.since, decision.until);
        let events = format!("/sessions/{SESSION}/events?since={since}&until={until}&branch=main");
        let events: Value = remote.get(&events).await.json().await.unwrap();
        assert_eq!(asked["events"], events);
        let mut keys: Vec<&String> = asked.as_object().unwrap().keys().collect();
        keys.sort();
        assert_eq!(keys, ["decision", "events", "session", "state"]);
    }
    let path = path(&host, SESSION).await;
    assert_eq!(path[1].call_id.as_deref(), Some("task"));
    assert_eq!(
        provider.sent()[0]["messages"][0]["content"][0]["text"],
        "Find sources."
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_remote_worker_with_no_base_answers_every_request_its_own_way() {
    let dir = tempdir().unwrap();
    let remote = Remote::new("");
    let fixed = Router::new().route("/", post(fixed_worker));
    let fixed = listen(fixed.with_state(remote.clone())).await;
    let mut manifest = manifest("http://127.0.0.1:1", "fixed");
    manifest.workers = HashMap::from([("fixed".into(), worker(&fixed, None))]);
    let host = host_with(
        dir.path(),
        Arc::new(manifest),
        |t| Arc::new(Worker(t)),
        vec![],
    );

    let mut updates = turn_in(&host, SESSION, "default", json!("Hi.")).await;
    let first = closed(&mut updates, BRANCH).await;
    send(&host, SESSION, "again", json!("Hi again.")).await;
    let again = closed(&mut updates, BRANCH).await;

    let fixed = (Outcome::Ok, Some(json!("Fixed.")));
    assert_eq!((first, again), (fixed.clone(), fixed));
    let asked = remote.asked();
    assert_eq!(asked.len(), 2);
    assert!(asked.iter().all(|asked| asked.get("proposal").is_none()));
    assert_eq!(asked[1]["decision"]["current"], "again");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_remote_executor_sends_progress_then_closes() {
    let dir = tempdir().unwrap();
    let (listener, host_url) = bind().await;
    let count = Router::new().route("/", post(counter));
    let count = listen(count.with_state(Remote::new(&host_url))).await;
    let manifest = Manifest {
        executors: HashMap::from([("count".into(), executor(&count))]),
        ..Manifest::default()
    };
    let host = host_with(
        dir.path(),
        Arc::new(manifest),
        |_| Arc::new(CallsOnce("count")),
        vec![],
    );
    serve_on(listener, router(host.clone(), blobs(dir.path()), MAX_BLOB));

    let mut updates = turn_in(&host, SESSION, "default", json!("Count.")).await;
    let mut seen = Vec::new();
    loop {
        match next(&mut updates).await {
            Update::Progress { body, .. } => seen.push(body),
            Update::Event { event, .. } => match *event {
                Event::CallClosed {
                    call,
                    body,
                    attributes,
                    ..
                } if call.kind == "count" => {
                    seen.push(json!({"closed": body, "attributes": attributes}));
                }
                Event::CallClosed { call, body, .. } if call.kind == BRANCH => {
                    assert_eq!(body, Some(text("counted")));
                    break;
                }
                _ => {}
            },
        }
    }

    let closed = json!({"closed": text("counted"), "attributes": {"lines": 3}});
    assert_eq!(seen, [json!({"step": 1}), closed]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_remote_worker_that_fails_is_asked_again_and_then_its_decision_fails() {
    let dir = tempdir().unwrap();
    let remote = Remote::new("");
    let fixed = Router::new().route("/", post(fixed_worker));
    let fixed = listen(fixed.with_state(remote.clone())).await;
    let mut manifest = manifest("http://127.0.0.1:1", "fixed");
    manifest.workers = HashMap::from([("fixed".into(), worker(&fixed, None))]);
    let host = host_with(
        dir.path(),
        Arc::new(manifest),
        |t| Arc::new(Worker(t)),
        vec![],
    );

    *remote.failures.lock().unwrap() = 1;
    let mut updates = turn_in(&host, SESSION, "default", json!("Hi.")).await;
    let once = closed(&mut updates, BRANCH).await;
    let asked_once = remote.asked().len();
    *remote.failures.lock().unwrap() = u32::MAX;
    send(&host, SESSION, "again", json!("Hi again.")).await;
    let decision = closed(&mut updates, DECIDE).await;

    assert_eq!(once, (Outcome::Ok, Some(json!("Fixed."))));
    assert_eq!(asked_once, 2);
    let failed = json!({"message": "worker fixed answered 500 Internal Server Error"});
    assert_eq!(decision, (Outcome::Error, Some(failed.clone())));
    assert_eq!(
        closed(&mut updates, BRANCH).await,
        (Outcome::Error, Some(failed))
    );
    assert_eq!(remote.asked().len(), 2 + 4);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_changed_executor_url_takes_the_next_call_without_a_restart() {
    let dir = tempdir().unwrap();
    let answers = |text: &'static str| {
        let answer = move || async move { Json(json!({"outcome": "ok", "body": text})) };
        Router::new().route("/", post(answer))
    };
    let (a, b) = (listen(answers("a")).await, listen(answers("b")).await);
    let catalog = Arc::new(Changing(Mutex::new(Manifest {
        executors: HashMap::from([("count".into(), executor(&a))]),
        ..Manifest::default()
    })));
    let host = host_with(
        dir.path(),
        catalog.clone(),
        |_| Arc::new(CallsOnce("count")),
        vec![],
    );

    let mut updates = turn_in(&host, SESSION, "default", json!("Count.")).await;
    let first = closed(&mut updates, BRANCH).await;
    let b = executor(&b);
    catalog
        .0
        .lock()
        .unwrap()
        .executors
        .insert("count".into(), b);
    send(&host, SESSION, "again", json!("Count again.")).await;
    let again = closed(&mut updates, BRANCH).await;

    assert_eq!(first, (Outcome::Ok, Some(text("a"))));
    assert_eq!(again, (Outcome::Ok, Some(text("b"))));
}

/// A catalog that has everything but remote executors, which it can't read.
struct ExecutorsDown(Manifest);

#[async_trait]
impl Catalog for ExecutorsDown {
    async fn agent(&self, name: &str) -> Result<Option<Agent>, String> {
        self.0.agent(name).await
    }

    async fn llm(&self, name: &str) -> Result<Option<Llm>, String> {
        self.0.llm(name).await
    }

    async fn mcp(&self, name: &str) -> Result<Option<McpServer>, String> {
        self.0.mcp(name).await
    }

    async fn model(&self, llm: &str, model: &str) -> Result<Profile, String> {
        self.0.model(llm, model).await
    }

    async fn worker(&self, name: &str) -> Result<Option<RemoteWorker>, String> {
        self.0.worker(name).await
    }

    async fn executor(&self, _kind: &str) -> Result<Option<RemoteExecutor>, String> {
        Err("the catalog is down".into())
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_call_whose_executor_the_catalog_cant_look_up_stays_open() {
    let dir = tempdir().unwrap();
    let catalog = Arc::new(ExecutorsDown(Manifest::default()));
    let host = host_with(
        dir.path(),
        catalog,
        |_| Arc::new(CallsOnce("external")),
        vec![],
    );

    let mut updates = turn_in(&host, SESSION, "default", json!("Go.")).await;
    let waited = tokio::time::timeout(Duration::from_secs(1), closed(&mut updates, "external"));

    assert!(waited.await.is_err(), "the call closed");
}

/// A turn whose one call of kind `big` a remote answers with `reply`.
async fn answered(reply: Value) -> (Outcome, Option<Value>) {
    let dir = tempdir().unwrap();
    let app = Router::new().route("/", post(move || async move { Json(reply) }));
    let manifest = Manifest {
        executors: HashMap::from([("big".into(), executor(&listen(app).await))]),
        ..Manifest::default()
    };
    let host = host_with(
        dir.path(),
        Arc::new(manifest),
        |_| Arc::new(CallsOnce("big")),
        vec![],
    );
    let mut updates = turn_in(&host, SESSION, "default", json!("Go.")).await;
    closed(&mut updates, "big").await
}

#[tokio::test(flavor = "multi_thread")]
async fn a_remote_executors_big_text_is_kept_in_a_blob_and_too_big_a_reply_fails() {
    let big = "x".repeat(8 << 20);
    let (outcome, body) = answered(json!({"outcome": "ok", "body": big})).await;
    assert_eq!(outcome, Outcome::Ok);
    let parts: Vec<Part> = serde_json::from_value(body.unwrap()).unwrap();
    assert!(matches!(&parts[..], [Part::Text { blob: Some(_), size, .. }] if *size == 8 << 20));

    let huge = "x".repeat(MAX_BLOB as usize);
    let (outcome, body) = answered(json!({"outcome": "ok", "body": huge})).await;
    let reason = format!("executor big sent a reply over {MAX_BLOB} bytes");
    assert_eq!(
        (outcome, body),
        (Outcome::Error, Some(json!({ "message": reason })))
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_remote_workers_timeout_bounds_its_retries() {
    let dir = tempdir().unwrap();
    let slow = || async {
        tokio::time::sleep(Duration::from_millis(800)).await;
        StatusCode::INTERNAL_SERVER_ERROR
    };
    let slow = listen(Router::new().route("/", post(slow))).await;
    let mut manifest = manifest("http://127.0.0.1:1", "slow");
    let slow = RemoteWorker {
        timeout: Duration::from_secs(1),
        ..worker(&slow, None)
    };
    manifest.workers = HashMap::from([("slow".into(), slow)]);
    let host = host_with(
        dir.path(),
        Arc::new(manifest),
        |t| Arc::new(Worker(t)),
        vec![],
    );
    let started = Instant::now();

    let mut updates = turn_in(&host, SESSION, "default", json!("Hi.")).await;
    let decision = closed(&mut updates, DECIDE).await;

    let failed = (
        Outcome::Error,
        Some(json!({"message": "worker slow timed out"})),
    );
    assert_eq!(decision, failed);
    let took = started.elapsed();
    assert!(took < Duration::from_millis(1500), "took {took:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_remote_worker_on_the_default_keeps_its_own_state() {
    let dir = tempdir().unwrap();
    let provider = serve(vec![answer("Hello.")]).await;
    let asked: Arc<Mutex<Vec<Value>>> = Arc::default();
    let kept = asked.clone();
    let mine = move |Json(asked): Json<Value>| async move {
        kept.lock().unwrap().push(asked.clone());
        let mut state = asked["state"].clone();
        state["mine"] = json!(1);
        Json(json!({"actions": asked["proposal"], "state": state}))
    };
    let mine = listen(Router::new().route("/", post(mine))).await;
    let mut manifest = manifest(&provider.url, "mine");
    manifest.workers = HashMap::from([("mine".into(), worker(&mine, Some(Base::Default)))]);
    let host = host_with(
        dir.path(),
        Arc::new(manifest),
        |t| Arc::new(Worker(t)),
        vec![],
    );

    let change = json!({"config": {"system": "Changed system."}});
    let mut updates = turn_in(&host, SESSION, "default", change).await;
    assert_eq!(closed(&mut updates, BRANCH).await.0, Outcome::Ok);
    send(&host, SESSION, "again", json!("Hi.")).await;
    assert_eq!(closed(&mut updates, BRANCH).await.0, Outcome::Ok);

    let sent: Value = serde_json::from_slice(&provider.requests.lock().unwrap()[0]).unwrap();
    assert_eq!(sent["system"][0]["text"], "Changed system.");
    let asked = asked.lock().unwrap();
    assert_eq!(asked[1]["state"]["mine"], 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_remote_executor_that_never_answers_times_out() {
    let dir = tempdir().unwrap();
    let silent = || std::future::pending::<StatusCode>();
    let silent = listen(Router::new().route("/", post(silent))).await;
    let silent = RemoteExecutor {
        timeout: Duration::from_millis(300),
        ..executor(&silent)
    };
    let manifest = Manifest {
        executors: HashMap::from([("silent".into(), silent)]),
        ..Manifest::default()
    };
    let host = host_with(
        dir.path(),
        Arc::new(manifest),
        |_| Arc::new(CallsOnce("silent")),
        vec![],
    );

    let mut updates = turn_in(&host, SESSION, "default", json!("Go.")).await;

    let timed_out = (
        Outcome::TimedOut,
        Some(json!({"message": "executor silent timed out"})),
    );
    assert_eq!(closed(&mut updates, "silent").await, timed_out);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_remote_is_not_followed_where_it_redirects() {
    let dir = tempdir().unwrap();
    let seen: Arc<Mutex<Option<HeaderMap>>> = Arc::default();
    let kept = seen.clone();
    let other = move |headers: HeaderMap| async move {
        *kept.lock().unwrap() = Some(headers);
        Json(json!({"outcome": "ok", "body": "elsewhere"}))
    };
    let other = listen(Router::new().route("/", post(other))).await;
    let other = other.replace("127.0.0.1", "localhost");
    let redirect = move || async move { Redirect::temporary(&format!("{other}/")) };
    let redirect = listen(Router::new().route("/", post(redirect))).await;
    let remote = RemoteExecutor {
        headers: Headers([("x-api-key".into(), "secret".into())].into()),
        ..executor(&redirect)
    };
    let manifest = Manifest {
        executors: HashMap::from([("go".into(), remote)]),
        ..Manifest::default()
    };
    let host = host_with(
        dir.path(),
        Arc::new(manifest),
        |_| Arc::new(CallsOnce("go")),
        vec![],
    );

    let mut updates = turn_in(&host, SESSION, "default", json!("Go.")).await;

    let refused = json!({"message": "executor go answered 307 Temporary Redirect"});
    assert_eq!(
        closed(&mut updates, "go").await,
        (Outcome::Error, Some(refused))
    );
    assert!(seen.lock().unwrap().is_none());
}
