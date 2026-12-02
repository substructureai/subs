//! Workers and executors in other services, over HTTP. Each remote here is
//! a local server, and reads the session through the host's router.

mod support;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use actor_host::{Blob, Executor, Run, Update, router};
use async_trait::async_trait;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use serde_json::{Value, json};
use substructure::{
    Action, BRANCH, BranchName, CallId, Close, Command, DECIDE, Event, NewCall, Node, Outcome,
};
use substructure_agent::{
    Actions, Agent, Base, Llm, MODEL, Manifest, Message, Part, Provider, RemoteExecutor,
    RemoteWorker, Role, Settings, Tool, Turn, Worker, command,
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

    /// The settings stored as `hash`, with `read_file` for
    /// `read_attachment`, stored: the same settings give the same hash.
    async fn with_read_file(&self, hash: &str) -> String {
        let bytes = self.get(&format!("/blobs/{hash}")).await.bytes().await;
        let mut settings: Settings = serde_json::from_slice(&bytes.unwrap()).unwrap();
        settings.tools.retain(|tool| tool.name != "read_attachment");
        settings.offer(read_file()).unwrap();
        let stored = self.http.post(format!("{}/blobs", self.host));
        let stored = stored.body(settings.bytes()).send().await.unwrap();
        stored.json::<Blob>().await.unwrap().hash
    }
}

fn read_file() -> Tool {
    Tool {
        name: "read_file".into(),
        description: "Lines of a file that is named but not shown.".into(),
        input_schema: json!({
            "type": "object",
            "properties": {
                "file": {"type": "string"},
                "start_line": {"type": "integer"},
                "end_line": {"type": "integer"},
            },
            "required": ["file", "start_line", "end_line"],
        }),
        kind: "read_file".into(),
        server: None,
    }
}

/// Built on the default worker: names big text files its own way, and
/// reads them with its own `read_file`, which it runs as calls of that
/// kind in place of the default's failed results and its next model call.
async fn files_worker(State(remote): State<Remote>, Json(asked): Json<Value>) -> Json<Value> {
    remote.asked.lock().unwrap().push(asked.clone());
    let branch: BranchName = serde_json::from_value(asked["decision"]["branch"].clone()).unwrap();
    let proposal: Vec<Action> = serde_json::from_value(asked["proposal"].clone()).unwrap();
    let mut actions = Vec::new();
    let mut reading: Vec<String> = Vec::new();
    for action in proposal {
        match action {
            Action::Append { node, body } => {
                let mut message: Message = serde_json::from_value(body).unwrap();
                let id = message.tool_call_id.as_ref();
                if id.is_some_and(|id| reading.contains(id)) {
                    continue;
                }
                if message.role == Role::User {
                    message.content = message.content.into_iter().flat_map(hide).collect();
                }
                let mut reads = Vec::new();
                for (id, name, arguments) in message.tool_calls() {
                    if name == "read_file" {
                        reading.push(id.to_owned());
                        reads.push(Action::Call(NewCall {
                            id: CallId(format!("read-{id}")),
                            kind: "read_file".into(),
                            branch: branch.clone(),
                            from: Some(node.clone()),
                            body: json!({"name": name, "arguments": arguments, "tool_call_id": id}),
                            ..Default::default()
                        }));
                    }
                }
                actions.push(Action::Append {
                    node,
                    body: json!(message),
                });
                actions.extend(reads);
            }
            Action::Call(call) if call.kind == MODEL && !reading.is_empty() => {}
            Action::Call(mut call) if call.kind == MODEL => {
                let settings = call.body["settings"].as_str().unwrap().to_owned();
                call.body["settings"] = json!(remote.with_read_file(&settings).await);
                actions.push(Action::Call(call));
            }
            action => actions.push(action),
        }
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
        let message: Message = serde_json::from_value(node.body).unwrap();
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
        command(&run, self.decide(&run))
    }
}

impl CallsOnce {
    fn decide(&self, run: &Run) -> Result<Actions, String> {
        let turn = Turn::read(run)?;
        let mut actions = Actions::new(&turn);
        match turn.closed.first() {
            Some(closed) => actions.finish(&closed.result),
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
        llm: "claude".into(),
        model: model(Provider::Anthropic).into(),
        effort: None,
        system: "You read files.".into(),
        max_tokens: None,
        cache_ttl: None,
        mcp: Vec::new(),
        worker: worker.into(),
        workers: [("default".into(), json!({"max_inline": 1 << 20}))].into(),
    };
    let llm = Llm {
        base_url: Some(llm.into()),
        key: "key".into(),
        ..Llm::new(Provider::Anthropic)
    };
    Manifest {
        agents: HashMap::from([("default".into(), agent)]),
        llms: HashMap::from([("claude".into(), llm)]),
        ..Manifest::default()
    }
}

fn worker(url: &str, base: Option<Base>) -> RemoteWorker {
    RemoteWorker {
        url: url.into(),
        headers: [("authorization".into(), "Bearer worker".into())].into(),
        base,
        timeout: std::time::Duration::from_secs(10),
    }
}

fn executor(url: &str) -> RemoteExecutor {
    RemoteExecutor {
        url: url.into(),
        headers: Default::default(),
    }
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

    let answer = json!(Message::assistant("Lines two and three."));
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
        assert_eq!(keys, ["decision", "proposal", "session"]);
    }
    let read = &reads.asked()[0];
    assert_eq!(
        (&read["session"], &read["attempt"]),
        (&json!(SESSION), &json!(1))
    );
    assert_eq!(read["call"]["kind"], "read_file");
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
                    assert_eq!(body, Some(json!("counted")));
                    break;
                }
                _ => {}
            },
        }
    }

    let closed = json!({"closed": "counted", "attributes": {"lines": 3}});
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
    let failed = json!("worker fixed answered 500 Internal Server Error");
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

    assert_eq!(first, (Outcome::Ok, Some(json!("a"))));
    assert_eq!(again, (Outcome::Ok, Some(json!("b"))));
}
