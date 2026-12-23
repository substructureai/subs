//! Workers and executors in other services, over HTTP. Each remote here is
//! a local server, and reads the session through the host's router.

mod support;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::post;
use axum::{Json, Router};
use serde_json::{Map, Value, json};
use substructure::{
    Action, BRANCH, BranchName, CallId, Close, Command, DECIDE, Decision, Event, Fork, NewCall,
    Node, NodeId, Outcome, Reset,
};
use substructure_agent::{
    Actions, Agent, Config, FILES, Headers, Manifest, Message, Part, Provider, RemoteExecutor,
    RemoteWorker, Role, Tool, Turn, command, said,
};
use substructure_host::{Executor, Run, Update};
use support::host::*;
use support::provider::serve;
use support::{Changing, assert_extends, listen, masked, model, system_of};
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

/// A config patch, with `read_file` for the file tools in its tools.
fn with_read_file(mut patch: Value) -> Value {
    let mut tools: Vec<Tool> = serde_json::from_value(patch["tools"].take()).unwrap();
    tools.retain(|tool| tool.server.as_deref() != Some(FILES));
    tools.push(read_file());
    tools.sort_by(|a, b| a.name.cmp(&b.name));
    patch["tools"] = json!(tools);
    patch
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
/// offers its own `read_file` in place of the file tools.
async fn files_worker(State(remote): State<Remote>, Json(asked): Json<Value>) -> Json<Value> {
    remote.asked.lock().unwrap().push(asked.clone());
    let proposal: Vec<Action> = serde_json::from_value(asked["proposal"].clone()).unwrap();
    let mut actions = Vec::new();
    for action in proposal {
        actions.push(match action {
            Action::Append { node, mut body } if body["config"].get("tools").is_some() => {
                body["config"] = with_read_file(body["config"].take());
                Action::Append { node, body }
            }
            Action::Append { node, body } if body.get("config").is_some() => {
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
    let path = format!("/sessions/{session}/nodes?node={from}");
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

/// Keeps a config of its own on the path, which the default worker can't
/// read, and closes every request with a fixed text.
async fn own_worker(State(remote): State<Remote>, Json(asked): Json<Value>) -> Json<Value> {
    remote.asked.lock().unwrap().push(asked.clone());
    let request: CallId = serde_json::from_value(asked["decision"]["current"].clone()).unwrap();
    let mine = Action::Append {
        node: NodeId(format!("mine-{}", request.0)),
        body: json!({"config": "mine"}),
    };
    let close = Close {
        body: Some(json!("Fixed.")),
        ..Close::new(request, Outcome::Ok)
    };
    Json(json!({ "actions": [mine, Action::Close(close)] }))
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
                let task = body["content"].as_str().unwrap();
                actions.extend([
                    Action::Append {
                        node: "asked".into(),
                        body: json!(Message::user(task)),
                    },
                    Action::Fork(Fork {
                        branch: "helper".into(),
                        tip: None,
                        worker: "default".into(),
                    }),
                    Action::Call(NewCall {
                        id: "task".into(),
                        kind: BRANCH.into(),
                        branch: "helper".into(),
                        body: json!({"agent": "helper", "content": task, "depth": 1, "background": true}),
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

/// A remote worker's copies of its branches' paths, how many times it read
/// a path whole, and for each decision what it was sent, its branch as it
/// read it, and the copy it decided from.
#[derive(Clone)]
struct Copier {
    remote: Remote,
    kept: Arc<Mutex<Kept>>,
}

#[derive(Default)]
struct Kept {
    copies: HashMap<BranchName, Vec<Node>>,
    reads: u32,
    seen: Vec<(Value, Value, Vec<Node>)>,
}

/// Keeps its own copy of each branch's path: extends it from the events it
/// is sent, and reads the path again only when the copy doesn't end at the
/// branch's tip. Appends `<request>-said` and finishes.
async fn copying_worker(State(copier): State<Copier>, Json(asked): Json<Value>) -> Json<Value> {
    let decision: Decision = serde_json::from_value(asked["decision"].clone()).unwrap();
    let events: Vec<Event> = serde_json::from_value(asked["events"].clone()).unwrap();
    let tip: Option<NodeId> = serde_json::from_value(asked["branch"]["tip"].clone()).unwrap();
    let read: Value = copier
        .remote
        .get(&format!("/sessions/{SESSION}"))
        .await
        .json()
        .await
        .unwrap();
    let branches = read["branches"].as_array().unwrap();
    let named = |branch: &&Value| branch["name"] == decision.branch.0.as_str();
    let branch = branches.iter().find(named).unwrap().clone();
    let copy = copier.kept.lock().unwrap().copies.remove(&decision.branch);
    let copy = match (copy.and_then(|copy| extended(copy, events)), &tip) {
        (Some(copy), tip) if copy.last().map(|node| &node.id) == tip.as_ref() => copy,
        (_, None) => Vec::new(),
        (_, Some(tip)) => {
            copier.kept.lock().unwrap().reads += 1;
            let path = format!("/sessions/{SESSION}/nodes?node={tip}");
            copier.remote.get(&path).await.json().await.unwrap()
        }
    };
    let said = format!("{}-said", decision.current);
    let mut kept = copier.kept.lock().unwrap();
    kept.seen.push((asked, branch, copy.clone()));
    kept.copies.insert(decision.branch, copy);
    let actions = [
        Action::Append {
            node: said.as_str().into(),
            body: json!(Message::user(&said)),
        },
        Action::Close(Close::new(decision.current, Outcome::Ok)),
    ];
    Json(json!({ "actions": actions }))
}

/// `path` with `events` applied, or none if a reset or fork moved its tip
/// off it.
fn extended(mut path: Vec<Node>, events: Vec<Event>) -> Option<Vec<Node>> {
    for event in events {
        match event {
            Event::NodeAppended { node, .. } => path.push(node),
            Event::BranchReset { tip, .. } | Event::BranchForked { tip, .. } => {
                let kept = match tip {
                    Some(tip) => path.iter().position(|node| node.id == tip)? + 1,
                    None => 0,
                };
                path.truncate(kept);
            }
            _ => {}
        }
    }
    Some(path)
}

/// Decides from events alone, reading its request's earlier events from
/// `current_since`. On the request's first decision it makes `slow`,
/// `nudge-1` and `nudge-2`, which are answered from outside, and it
/// finishes with `slow`'s answer once it hears it. Records each decision's
/// post and the calls it found open.
async fn stateless_worker(State(remote): State<Remote>, Json(asked): Json<Value>) -> Json<Value> {
    let decision: Decision = serde_json::from_value(asked["decision"].clone()).unwrap();
    let (opened, branch) = (&asked["current_since"], &decision.branch);
    let earlier = format!(
        "/sessions/{SESSION}/events?since={opened}&until={}&branch={branch}",
        decision.since
    );
    let mut events: Vec<Event> = remote.get(&earlier).await.json().await.unwrap();
    events.extend(serde_json::from_value::<Vec<Event>>(asked["events"].clone()).unwrap());
    let (mut made, mut open, mut answer) = (false, Vec::new(), None);
    for event in events {
        match event {
            Event::CallOpened { call, .. }
                if call.parent.as_ref() == Some(&decision.current) && call.kind != DECIDE =>
            {
                made = true;
                open.push(call.id);
            }
            Event::CallClosed { call, body, .. } => {
                open.retain(|id| id != &call.id);
                if call.id.0 == "slow" {
                    answer = body;
                }
            }
            _ => {}
        }
    }
    let call = |id: &str| {
        Action::Call(NewCall {
            id: id.into(),
            kind: "outside".into(),
            branch: decision.branch.clone(),
            body: json!({}),
            ..Default::default()
        })
    };
    let actions = match (made, answer) {
        (false, _) => vec![call("slow"), call("nudge-1"), call("nudge-2")],
        (true, Some(answer)) => vec![Action::Close(Close {
            body: Some(answer),
            ..Close::new(decision.current.clone(), Outcome::Ok)
        })],
        (true, None) => Vec::new(),
    };
    remote
        .asked
        .lock()
        .unwrap()
        .push(json!({"asked": asked, "open": open}));
    Json(json!({ "actions": actions }))
}

/// Sends progress through the host, then closes.
async fn counter(State(remote): State<Remote>, Json(asked): Json<Value>) -> Json<Value> {
    let (session, call) = (&asked["session"], &asked["call"]["id"]);
    let (session, call) = (session.as_str().unwrap(), call.as_str().unwrap());
    let progress = json!({"type": "progress", "call": call, "body": {"step": 1}});
    let sent = remote
        .http
        .post(format!("{}/sessions/{session}", remote.host));
    assert_eq!(
        sent.json(&progress).send().await.unwrap().status(),
        StatusCode::OK
    );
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

/// Agent `default` on a model block at `llm`, whose decisions `worker`
/// makes, and whose text the default worker shows up to 1 MB.
fn manifest(llm: &str, worker: &str) -> Manifest {
    let agent = Agent {
        system: Some("You read files.".into()),
        worker: Some(worker.into()),
        max_attachment_in_context: Some(1 << 20),
        max_result_in_context: Some(1 << 20),
        ..Agent::new("claude", model(Provider::Anthropic))
    };
    support::manifest(llm, vec![("default", agent)], vec![])
}

fn worker(url: &str) -> RemoteWorker {
    RemoteWorker {
        url: url.into(),
        bearer_token: None,
        http_headers: Default::default(),
        headers: Headers([("authorization".into(), "Bearer worker".into())].into()),
        timeout: Duration::from_secs(10),
    }
}

fn executor(url: &str) -> RemoteExecutor {
    RemoteExecutor {
        url: url.into(),
        bearer_token: None,
        http_headers: Default::default(),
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
    manifest.workers = HashMap::from([("files".into(), worker(&files))]);
    manifest.executors = HashMap::from([("read_file".into(), executor(&read_file))]);
    let host = host(dir.path(), Arc::new(manifest));
    serve_on(listener, routes(&host, dir.path()));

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
    let sent = provider.sent();
    assert_eq!(sent[0]["tools"][0]["name"], "read_file");
    assert_eq!(sent[0]["tools"].as_array().unwrap().len(), 1);
    let content = sent[0]["messages"][0]["content"].as_array().unwrap();
    let named =
        format!("<file id=\"{hash}\" name=\"notes.txt\"/> Too long to show. Use read_file.");
    assert_eq!(content.len(), 3);
    assert_eq!(content[1]["text"], named);
    let added = "The file above is attachments/notes.txt, at ref REF.";
    assert_eq!(masked(content[2]["text"].as_str().unwrap()), added);
    let result = &sent[1]["messages"][2]["content"][0];
    assert_eq!(result["content"][0]["text"], "line 00002\nline 00003");
    for asked in remote.asked() {
        let mut keys: Vec<&String> = asked.as_object().unwrap().keys().collect();
        keys.sort();
        let sent = [
            "branch",
            "current_since",
            "decision",
            "events",
            "owner",
            "proposal",
            "session",
        ];
        assert_eq!(keys, sent);
    }
    let read = &reads.asked()[0];
    let owner = json!({"tenant": "tenant", "id": "alex", "connections": {}});
    assert_eq!(
        (&read["session"], &read["owner"], &read["attempt"]),
        (&json!(SESSION), &owner, &json!(1))
    );
    assert_eq!(read["call"]["kind"], "read_file");
}

/// A path's config from its nodes alone, each config node's patch applied
/// as RFC 7386 says.
fn folded(path: &[Node]) -> Value {
    fn merge_patch(target: Value, patch: &Value) -> Value {
        let Value::Object(patch) = patch else {
            return patch.clone();
        };
        let mut target = match target {
            Value::Object(target) => target,
            _ => Map::new(),
        };
        for (key, value) in patch {
            let field = target.remove(key).unwrap_or(Value::Null);
            if !value.is_null() {
                target.insert(key.clone(), merge_patch(field, value));
            }
        }
        Value::Object(target)
    }
    let patches = path.iter().filter_map(|node| node.body.get("config"));
    patches.fold(json!({}), merge_patch)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_remote_worker_folds_a_paths_config_from_the_path_alone() {
    let dir = tempdir().unwrap();
    let provider = serve(vec![answer("One.")]).await;
    let manifest = Arc::new(manifest(&provider.url, "default"));
    let host = host(dir.path(), manifest);
    let (listener, host_url) = bind().await;
    serve_on(listener, routes(&host, dir.path()));
    let mut updates = turn_in(&host, SESSION, "default", json!("One?")).await;
    assert_eq!(closed(&mut updates, BRANCH).await.0, Outcome::Ok);
    let change = json!({"config": {"effort": "low", "max_result_in_context": null}});
    send(&host, SESSION, "less", change).await;
    assert_eq!(closed(&mut updates, BRANCH).await.0, Outcome::Ok);

    let path = format!("/sessions/{SESSION}/nodes?branch=main");
    let path: Vec<Node> = Remote::new(&host_url)
        .get(&path)
        .await
        .json()
        .await
        .unwrap();
    let config: Config = serde_json::from_value(folded(&path)).unwrap();

    assert_eq!(config.system, "You read files.");
    assert_eq!(config.effort.as_deref(), Some("low"));
    assert_eq!(config.max_result_in_context, None);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_remote_worker_keeps_its_own_copy_of_the_path_from_its_events_and_the_branchs_tip() {
    let dir = tempdir().unwrap();
    let (listener, host_url) = bind().await;
    let copier = Copier {
        remote: Remote::new(&host_url),
        kept: Arc::default(),
    };
    let copying = Router::new().route("/", post(copying_worker));
    let copying = listen(copying.with_state(copier.clone())).await;
    let mut manifest = manifest("http://127.0.0.1:1", "copying");
    manifest.workers = HashMap::from([("copying".into(), worker(&copying))]);
    let catalog = Changing::new(manifest);
    let hold = catalog.hold.clone();
    let host = host(dir.path(), catalog);
    serve_on(listener, routes(&host, dir.path()));
    let act = async |branch: &str, action: Action| {
        let command = Command::Act(action);
        host.apply(SESSION, &branch.into(), command).await.unwrap();
    };
    let reset = |tip: &str| {
        Action::Reset(Reset {
            branch: "main".into(),
            tip: Some(tip.into()),
        })
    };

    let mut updates = turn_in(&host, SESSION, "default", json!("One.")).await;
    assert_eq!(closed(&mut updates, BRANCH).await.0, Outcome::Ok);
    send(&host, SESSION, "two", json!("Two.")).await;
    assert_eq!(closed(&mut updates, BRANCH).await.0, Outcome::Ok);
    let fork = Fork {
        branch: "side".into(),
        tip: Some("turn-said".into()),
        worker: "copying".into(),
    };
    act("side", Action::Fork(fork)).await;
    let aside = NewCall {
        id: "aside".into(),
        kind: BRANCH.into(),
        branch: "side".into(),
        body: json!("Aside."),
        ..Default::default()
    };
    act("side", Action::Send(aside)).await;
    assert_eq!(closed(&mut updates, BRANCH).await.0, Outcome::Ok);
    act("main", reset("aside-said")).await;
    for (id, text) in [("three", "Three."), ("four", "Four.")] {
        send(&host, SESSION, id, json!(text)).await;
        assert_eq!(closed(&mut updates, BRANCH).await.0, Outcome::Ok);
    }
    act("main", reset("turn-said")).await;
    send(&host, SESSION, "five", json!("Five.")).await;
    assert_eq!(closed(&mut updates, BRANCH).await.0, Outcome::Ok);
    hold.arm();
    send(&host, SESSION, "six", json!("Six.")).await;
    hold.held().await;
    act("main", reset("three-said")).await;
    hold.release();
    assert_eq!(closed(&mut updates, BRANCH).await.0, Outcome::Ok);
    send(&host, SESSION, "seven", json!("Seven.")).await;
    assert_eq!(closed(&mut updates, BRANCH).await.0, Outcome::Ok);

    let (reads, seen) = {
        let kept = copier.kept.lock().unwrap();
        (kept.reads, kept.seen.clone())
    };
    let tips: Vec<&Value> = seen
        .iter()
        .map(|(asked, ..)| &asked["branch"]["tip"])
        .collect();
    let tips: Vec<Option<&str>> = tips.into_iter().map(Value::as_str).collect();
    assert_eq!(
        tips,
        [
            None,
            Some("turn-said"),
            Some("turn-said"),
            Some("aside-said"),
            Some("three-said"),
            Some("turn-said"),
            Some("three-said"),
            Some("six-said"),
        ]
    );
    assert_eq!(
        reads, 3,
        "the side's first decision, main's after the reset to it, and six's, \
         whose reset came after its events"
    );
    let resets = |asked: &Value| {
        let events: Vec<Event> = serde_json::from_value(asked["events"].clone()).unwrap();
        let resets = events.iter();
        resets
            .filter(|event| matches!(event, Event::BranchReset { .. }))
            .count()
    };
    assert_eq!(resets(&seen[6].0), 0, "six's reset is not in its events");
    for (asked, branch, copy) in seen {
        let mut keys: Vec<&String> = asked.as_object().unwrap().keys().collect();
        keys.retain(|key| *key != "proposal_error");
        keys.sort();
        let sent = [
            "branch",
            "current_since",
            "decision",
            "events",
            "owner",
            "proposal",
            "session",
        ];
        assert_eq!(keys, sent);
        let read =
            json!({"tip": branch["tip"], "worker": branch["worker"], "state": branch["state"]});
        assert_eq!(asked["branch"], read);
        let current: CallId = serde_json::from_value(asked["decision"]["current"].clone()).unwrap();
        let opened = host.opened(SESSION, &current).await.unwrap();
        assert_eq!(asked["current_since"], json!(opened.unwrap().0));
        let path = match asked["branch"]["tip"].as_str() {
            Some(tip) => host.path(SESSION, &tip.into()).await.unwrap(),
            None => Vec::new(),
        };
        assert_eq!(copy, path);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stateless_remote_worker_reads_its_request_from_where_it_opened_and_hears_late_closes() {
    let dir = tempdir().unwrap();
    let (listener, host_url) = bind().await;
    let remote = Remote::new(&host_url);
    let stateless = Router::new().route("/", post(stateless_worker));
    let stateless = listen(stateless.with_state(remote.clone())).await;
    let mut manifest = manifest("http://127.0.0.1:1", "stateless");
    manifest.workers = HashMap::from([("stateless".into(), worker(&stateless))]);
    let catalog = Changing::new(manifest);
    let hold = catalog.hold.clone();
    let host = host(dir.path(), catalog);
    serve_on(listener, routes(&host, dir.path()));
    let answer = async |id: &str, body: &str| {
        let close = Close {
            body: Some(json!(body)),
            ..Close::new(id.into(), Outcome::Ok)
        };
        let close = Command::Act(Action::Close(close));
        host.apply(SESSION, &"main".into(), close).await.unwrap();
    };

    let mut updates = turn_in(&host, SESSION, "default", json!("Go.")).await;
    assert_eq!(closed(&mut updates, DECIDE).await.0, Outcome::Ok);
    answer("nudge-1", "One.").await;
    assert_eq!(closed(&mut updates, DECIDE).await.0, Outcome::Ok);
    hold.arm();
    answer("nudge-2", "Two.").await;
    hold.held().await;
    answer("slow", "Late.").await;
    hold.release();

    assert_eq!(
        closed(&mut updates, BRANCH).await,
        (Outcome::Ok, Some(json!("Late.")))
    );
    let asked = remote.asked();
    let open: Vec<&Value> = asked.iter().map(|asked| &asked["open"]).collect();
    let open_then = [
        json!([]),
        json!(["slow", "nudge-2"]),
        json!(["slow"]),
        json!([]),
    ];
    assert_eq!(open, open_then.iter().collect::<Vec<_>>());
    let slow = |asked: &Value| {
        let events: Vec<Event> = serde_json::from_value(asked["asked"]["events"].clone()).unwrap();
        let slow = events.into_iter().filter_map(|event| match event {
            Event::CallOpened { call, .. } if call.id.0 == "slow" => Some("opened"),
            Event::CallClosed { call, .. } if call.id.0 == "slow" => Some("closed"),
            _ => None,
        });
        slow.collect::<Vec<_>>()
    };
    let sent: Vec<Vec<&str>> = asked.iter().map(slow).collect();
    assert_eq!(
        sent,
        [vec![], vec!["opened"], vec![], vec!["closed"]],
        "the third decision found slow open before its since, and heard it close only next"
    );
    let opened = host.opened(SESSION, &"turn".into()).await.unwrap();
    for asked in &asked {
        assert_eq!(
            asked["asked"]["current_since"],
            json!(opened.as_ref().unwrap().0)
        );
    }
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
    manifest.workers = HashMap::from([("delegates".into(), worker(&delegates))]);
    let host = host(dir.path(), Arc::new(manifest));
    serve_on(listener, routes(&host, dir.path()));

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
        assert_eq!(
            keys,
            [
                "branch",
                "current_since",
                "decision",
                "events",
                "owner",
                "proposal",
                "session"
            ]
        );
        let owner = json!({"tenant": "tenant", "id": "alex", "connections": {}});
        assert_eq!(asked["owner"], owner);
    }
    let path = path(&host, SESSION).await;
    assert_eq!(path[1].call_id.as_deref(), Some("task"));
    assert_eq!(
        provider.sent()[0]["messages"][0]["content"][0]["text"],
        "Find sources."
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_remote_worker_is_sent_the_default_proposal_or_why_there_is_none() {
    let dir = tempdir().unwrap();
    let remote = Remote::new("");
    let own = Router::new().route("/", post(own_worker));
    let own = listen(own.with_state(remote.clone())).await;
    let mut manifest = manifest("http://127.0.0.1:1", "own");
    manifest.workers = HashMap::from([("own".into(), worker(&own))]);
    let host = host(dir.path(), Arc::new(manifest));

    let mut updates = turn_in(&host, SESSION, "default", json!("Hi.")).await;
    let first = closed(&mut updates, BRANCH).await;
    send(&host, SESSION, "again", json!("Hi again.")).await;
    let again = closed(&mut updates, BRANCH).await;

    let fixed = (Outcome::Ok, Some(json!("Fixed.")));
    assert_eq!((first, again), (fixed.clone(), fixed));
    let asked = remote.asked();
    assert_eq!(asked.len(), 2);
    assert!(asked[0]["proposal"].is_array());
    assert_eq!(asked[0].get("proposal_error"), None);
    assert_eq!(asked[1]["decision"]["current"], "again");
    let unread = json!("the path's config: invalid type: string \"mine\", expected struct Config");
    assert_eq!(
        (&asked[1]["proposal"], &asked[1]["proposal_error"]),
        (&Value::Null, &unread)
    );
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
    serve_on(listener, routes(&host, dir.path()));

    let mut updates = begin(&host, SESSION, json!("Count.")).await;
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
    manifest.workers = HashMap::from([("fixed".into(), worker(&fixed))]);
    let host = host(dir.path(), Arc::new(manifest));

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
    let catalog = Changing::new(Manifest {
        executors: HashMap::from([("count".into(), executor(&a))]),
        ..Manifest::default()
    });
    let host = host_with(
        dir.path(),
        catalog.clone(),
        |_| Arc::new(CallsOnce("count")),
        vec![],
    );

    let mut updates = begin(&host, SESSION, json!("Count.")).await;
    let first = closed(&mut updates, BRANCH).await;
    let b = executor(&b);
    catalog
        .manifest
        .lock()
        .unwrap()
        .executors
        .insert("count".into(), b);
    send(&host, SESSION, "again", json!("Count again.")).await;
    let again = closed(&mut updates, BRANCH).await;

    assert_eq!(first, (Outcome::Ok, Some(text("a"))));
    assert_eq!(again, (Outcome::Ok, Some(text("b"))));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_call_whose_executor_the_catalog_cant_look_up_stays_open() {
    let dir = tempdir().unwrap();
    let catalog = Arc::new(Changing {
        executors_down: true,
        ..Changing::default()
    });
    let host = host_with(
        dir.path(),
        catalog,
        |_| Arc::new(CallsOnce("external")),
        vec![],
    );

    let mut updates = begin(&host, SESSION, json!("Go.")).await;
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
    let mut updates = begin(&host, SESSION, json!("Go.")).await;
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
        ..worker(&slow)
    };
    manifest.workers = HashMap::from([("slow".into(), slow)]);
    let host = host(dir.path(), Arc::new(manifest));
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
        let mut state = asked["branch"]["state"].clone();
        state["mine"] = json!(1);
        Json(json!({"actions": asked["proposal"], "state": state}))
    };
    let mine = listen(Router::new().route("/", post(mine))).await;
    let mut manifest = manifest(&provider.url, "mine");
    manifest.workers = HashMap::from([("mine".into(), worker(&mine))]);
    let host = host(dir.path(), Arc::new(manifest));

    let change = json!({"config": {"system": "Changed system."}});
    let mut updates = turn_in(&host, SESSION, "default", change).await;
    assert_eq!(closed(&mut updates, BRANCH).await.0, Outcome::Ok);
    send(&host, SESSION, "again", json!("Hi.")).await;
    assert_eq!(closed(&mut updates, BRANCH).await.0, Outcome::Ok);

    assert!(system_of(&provider.sent()[0]).starts_with("Changed system."));
    let asked = asked.lock().unwrap();
    assert_eq!(asked[1]["branch"]["state"]["mine"], 1);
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

    let mut updates = begin(&host, SESSION, json!("Go.")).await;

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

    let mut updates = begin(&host, SESSION, json!("Go.")).await;

    let refused = json!({"message": "executor go answered 307 Temporary Redirect"});
    assert_eq!(
        closed(&mut updates, "go").await,
        (Outcome::Error, Some(refused))
    );
    assert!(seen.lock().unwrap().is_none());
}
