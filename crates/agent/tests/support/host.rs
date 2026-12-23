use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use axum::{Extension, Router};
use futures_util::StreamExt;
use serde_json::{Value, json};
use substructure::{Action, BRANCH, Command, Event, NewCall, Outcome};
use substructure_agent::{
    AgentExecutors, Catalog, Config, FILES, MCP, MODEL, Message, Part, SignIns, Toolbox, Worker,
    executors, fold,
};
use substructure_host::{
    Blobs, Caller, Executor, Executors, Host, Owner, Registry, Run, SqliteBlobs, Update, Updates,
    router,
};

use substructure_volumes::Volumes;

use super::provider::Answer;
use super::sse;

pub const SESSION: &str = "session";
pub const MAX_TEXT_PART: u64 = 16 * 1024;
pub const MAX_BLOB: u64 = 32 << 20;

/// Whose every session is.
pub fn owner() -> Owner {
    Owner {
        tenant: "tenant".into(),
        id: "alex".into(),
    }
}

/// The host's routes, every request the owner's.
pub fn routes(host: &Arc<Host>, dir: &Path) -> Router {
    let app = router(host.clone(), blobs(dir), MAX_BLOB);
    app.layer(Extension(Caller::Owner(owner())))
}

/// The blobs in the database in `dir`.
pub fn blobs(dir: &Path) -> Arc<dyn Blobs> {
    Arc::new(SqliteBlobs::open(dir.join("sessions.db"), MAX_BLOB).unwrap())
}

/// The sessions' files in `dir`.
pub fn volumes(dir: &Path) -> Volumes {
    Volumes::open(dir.join("files.db"), MAX_BLOB).unwrap()
}

/// A host in `dir` on `catalog`, whose decisions the default worker makes.
pub fn host(dir: &Path, catalog: Arc<dyn Catalog>) -> Arc<Host> {
    host_with(dir, catalog, |t| Arc::new(Worker(t)), vec![])
}

/// A host in `dir` on `catalog`, whose owners sign in through `sign_ins`.
pub fn host_signing(dir: &Path, catalog: Arc<dyn Catalog>, sign_ins: Arc<SignIns>) -> Arc<Host> {
    let worker = |toolbox| Arc::new(Worker(toolbox)) as Arc<dyn Executor>;
    let max = (MAX_TEXT_PART, MAX_BLOB);
    let executors = executors(
        catalog,
        blobs(dir),
        volumes(dir),
        max.0,
        max.1,
        Some(sign_ins),
        worker,
    );
    Host::start(dir.join("sessions.db"), executors.unwrap()).unwrap()
}

/// A host in `dir` on `catalog`, whose decisions `worker` makes, with the
/// executors of `more` over the usual ones.
pub fn host_with(
    dir: &Path,
    catalog: Arc<dyn Catalog>,
    worker: impl FnOnce(Toolbox) -> Arc<dyn Executor>,
    more: Vec<(&str, Arc<dyn Executor>)>,
) -> Arc<Host> {
    let usual = executors(
        catalog,
        blobs(dir),
        volumes(dir),
        MAX_TEXT_PART,
        MAX_BLOB,
        None,
        worker,
    )
    .unwrap();
    let more = more.into_iter().map(|(kind, run)| (kind.to_owned(), run));
    let executors = Over(more.collect(), usual);
    Host::start(dir.join("sessions.db"), executors).unwrap()
}

/// Some executors over others.
struct Over(Executors, AgentExecutors);

#[async_trait]
impl Registry for Over {
    /// An `mcp` executor over the usual one runs servers' tool calls.
    async fn executor(&self, tenant: &str, kind: &str) -> Option<Arc<dyn Executor>> {
        let usual = self.1.executor(tenant, kind).await;
        match (self.0.get(kind), usual) {
            (Some(tools), Some(lists)) if kind == MCP => {
                Some(Arc::new(Split(tools.clone(), lists)))
            }
            (Some(executor), _) => Some(executor.clone()),
            (None, usual) => usual,
        }
    }

    async fn enter(
        &self,
        tenant: &str,
        empty: bool,
        action: Action,
    ) -> Result<Vec<Action>, String> {
        self.1.enter(tenant, empty, action).await
    }
}

/// Runs `mcp` tool calls on one executor, but for the file tools', and the
/// rest on another.
struct Split(Arc<dyn Executor>, Arc<dyn Executor>);

#[async_trait]
impl Executor for Split {
    async fn run(&self, run: Run) -> Command {
        match run.body.get("method").is_some() || run.body["server"] == FILES {
            true => self.1.run(run).await,
            false => self.0.run(run).await,
        }
    }
}

/// The config a session's path starts with when a request names preset
/// `agent` of `catalog`, or why the request failed, or was refused.
pub async fn started(catalog: Arc<dyn Catalog>, agent: &str) -> Result<Config, String> {
    let dir = tempfile::tempdir().unwrap();
    let host = host(dir.path(), catalog);
    host.own(SESSION, &owner()).await.unwrap();
    let mut updates = host.subscribe(SESSION, 0).await.unwrap();
    let start = Action::Send(NewCall {
        id: "start".into(),
        kind: BRANCH.into(),
        branch: "main".into(),
        body: json!({ "agent": agent }),
        ..Default::default()
    });
    let entered = host.act(SESSION, start).await;
    entered.map_err(|refused| refused.to_string())?;
    match closed(&mut updates, BRANCH).await {
        (Outcome::Ok, _) => Ok(config_of(&host, SESSION).await),
        (_, body) => Err(body.unwrap()["message"].as_str().unwrap().to_owned()),
    }
}

/// The config of `main`'s path in `session`.
pub async fn config_of(host: &Host, session: &str) -> Config {
    let branch = host.branch(session, &"main".into()).await.unwrap();
    let tip = branch.unwrap().tip.unwrap();
    let path = host.path(session, &tip).await.unwrap();
    fold(&path).unwrap().unwrap()
}

/// Puts `bytes` in the blobs in `dir`, as a file of type `mime` named
/// `name`.
pub async fn attach(dir: &Path, bytes: &[u8], mime: &str, name: &str) -> Part {
    let blob = blobs(dir)
        .put(&owner().tenant, bytes.to_vec())
        .await
        .unwrap();
    Part::Blob {
        hash: blob.hash,
        size: blob.size,
        mime: mime.into(),
        name: Some(name.into()),
        shown: true,
    }
}

pub fn hash(file: &Part) -> String {
    let Part::Blob { hash, .. } = file else {
        panic!("a file: {file:?}")
    };
    hash.clone()
}

/// A request whose content is `text`, then `attached`.
pub fn asking(text: &str, attached: Vec<Part>) -> Value {
    let mut content = Message::user(text).content;
    content.extend(attached);
    json!({ "content": content })
}

/// `body`, a request, or as text, the request whose content it is.
pub fn request(body: Value) -> Value {
    match body {
        Value::String(text) => json!({ "content": text }),
        body => body,
    }
}

/// Starts `session` with a turn, `body`, of preset `agent`.
pub async fn turn_in(host: &Arc<Host>, session: &str, agent: &str, body: Value) -> Updates {
    turn_as(host, &owner(), session, agent, body).await
}

/// [`turn_in`] a session of `owner`'s.
pub async fn turn_as(
    host: &Arc<Host>,
    owner: &Owner,
    session: &str,
    agent: &str,
    body: Value,
) -> Updates {
    begin_as(host, owner, session, with_agent(agent, body)).await
}

/// Starts `session` with a turn, `body`, as it is.
pub async fn begin(host: &Arc<Host>, session: &str, body: Value) -> Updates {
    begin_as(host, &owner(), session, body).await
}

async fn begin_as(host: &Arc<Host>, owner: &Owner, session: &str, body: Value) -> Updates {
    host.own(session, owner).await.unwrap();
    let updates = host.subscribe(session, 0).await.unwrap();
    send(host, session, "turn", body).await;
    updates
}

/// `body`, a request, naming preset `agent`.
pub fn with_agent(agent: &str, body: Value) -> Value {
    let mut body = request(body);
    body["agent"] = json!(agent);
    body
}

/// Why `body`, sent to `main` in `session` as a client does, is refused.
pub async fn refused(host: &Arc<Host>, session: &str, body: Value) -> String {
    let send = Action::Send(NewCall {
        id: "refused".into(),
        kind: BRANCH.into(),
        branch: "main".into(),
        body,
        ..Default::default()
    });
    let refused = host.act(session, send).await;
    refused.unwrap_err().to_string()
}

/// Sends `body`, as [`request`] has it, to `main` as a client does.
pub async fn send(host: &Arc<Host>, session: &str, id: &str, body: Value) {
    let send = Action::Send(NewCall {
        id: id.into(),
        kind: BRANCH.into(),
        branch: "main".into(),
        body: request(body),
        ..Default::default()
    });
    host.act(session, send).await.unwrap();
}

/// The messages on `main` in `session`, without its config nodes, and
/// with no answer's `tokens`.
pub async fn path(host: &Host, session: &str) -> Vec<Message> {
    let tip = host
        .branch(session, &"main".into())
        .await
        .unwrap()
        .unwrap()
        .tip;
    let path = host.path(session, &tip.unwrap()).await.unwrap().into_iter();
    let messages = path.filter(|node| node.body.get("config").is_none());
    let messages = messages.map(|node| serde_json::from_value(node.body).unwrap());
    messages
        .map(|message| Message {
            tokens: None,
            ..message
        })
        .collect()
}

/// The config nodes on `main` in `session`.
pub async fn configs(host: &Host, session: &str) -> Vec<Value> {
    let branch = host.branch(session, &"main".into()).await.unwrap();
    let Some(tip) = branch.unwrap().tip else {
        return Vec::new();
    };
    let path = host.path(session, &tip).await.unwrap().into_iter();
    let configs = path.filter(|node| node.body.get("config").is_some());
    configs.map(|node| node.body).collect()
}

pub async fn next(updates: &mut Updates) -> Update {
    let next = tokio::time::timeout(Duration::from_secs(10), updates.next());
    next.await
        .expect("an update in time")
        .expect("the stream goes on")
}

/// Waits for the next event `matches` picks something from.
pub async fn until<T>(updates: &mut Updates, mut matches: impl FnMut(Event) -> Option<T>) -> T {
    loop {
        if let Update::Event { event, .. } = next(updates).await
            && let Some(found) = matches(*event)
        {
            return found;
        }
    }
}

/// Waits for the next call of `kind` to close, passing over MCP requests,
/// such as a server's list, which the default worker makes.
pub async fn closed(updates: &mut Updates, kind: &str) -> (Outcome, Option<Value>) {
    let mut requests = Vec::new();
    until(updates, |event| match event {
        Event::CallOpened { call, body, .. } if body.get("method").is_some() => {
            requests.push(call.id);
            None
        }
        Event::CallClosed {
            call,
            outcome,
            body,
            ..
        } if call.kind == kind && !requests.contains(&call.id) => Some((outcome, body)),
        _ => None,
    })
    .await
}

/// Waits for call `id` to close.
pub async fn ended(updates: &mut Updates, id: &str) -> (Outcome, Option<Value>) {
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

/// The attributes of the next model call to close.
pub async fn model_closed(updates: &mut Updates) -> Value {
    until(updates, |event| match event {
        Event::CallClosed {
            call, attributes, ..
        } if call.kind == MODEL => attributes,
        _ => None,
    })
    .await
}

/// Sends `text` to `main` as request `id`, and waits for it to close `ok`.
pub async fn ask(host: &Arc<Host>, updates: &mut Updates, id: &str, text: &str) {
    send(host, SESSION, id, json!(text)).await;
    assert_eq!(closed(updates, BRANCH).await.0, Outcome::Ok);
}

/// The close body of a request [`answer`]ed with `text`: the answer, with
/// the 15 tokens it used.
pub fn finished(text: &str) -> Value {
    json!(Message {
        tokens: Some(15),
        ..Message::assistant(text)
    })
}

/// The model's stream: it read `usage`, gave `blocks`, and stopped for
/// `stop`.
pub fn reply(usage: Value, blocks: &[Vec<Value>], stop: &str) -> Answer {
    let start = json!({"type": "message_start", "message": {"usage": usage}});
    let stop = json!({"type": "message_delta", "delta": {"stop_reason": stop}, "usage": {"output_tokens": 5}});
    let mut events = vec![start];
    events.extend(blocks.iter().flatten().cloned());
    events.push(stop);
    Answer::Stream(sse(&events))
}

/// The model saying `words`.
pub fn answer(words: &str) -> Answer {
    reply(json!({"input_tokens": 10}), &[text(0, words)], "end_turn")
}

/// The model calling the tools of `uses`.
pub fn asks(uses: &[Vec<Value>]) -> Answer {
    reply(json!({"input_tokens": 10}), uses, "tool_use")
}

/// The model giving `agent` `task` as `t1`.
pub fn delegates(agent: &str, task: &str) -> Answer {
    let task = json!({"agent": agent, "task": task});
    asks(&[tool_use(0, "t1", "subagent", task)])
}

/// The model handing `task` to a copy of itself.
pub fn copies(task: &str) -> Answer {
    asks(&[tool_use(0, "t1", "subagent", json!({"task": task}))])
}

/// The model saying `text`, as the `index`th block.
pub fn text(index: usize, text: &str) -> Vec<Value> {
    vec![
        json!({"type": "content_block_start", "index": index, "content_block": {"type": "text", "text": ""}}),
        json!({"type": "content_block_delta", "index": index, "delta": {"type": "text_delta", "text": text}}),
    ]
}

/// The model thinking `thought`, as the `index`th block.
pub fn thinking(index: usize, thought: &str) -> Vec<Value> {
    vec![
        json!({"type": "content_block_start", "index": index, "content_block": {"type": "thinking", "thinking": ""}}),
        json!({"type": "content_block_delta", "index": index, "delta": {"type": "thinking_delta", "thinking": thought}}),
        json!({"type": "content_block_delta", "index": index, "delta": {"type": "signature_delta", "signature": "c2ln"}}),
    ]
}

/// The model calling tool `name` as `id`, with `arguments`, as the
/// `index`th block.
pub fn tool_use(index: usize, id: &str, name: &str, arguments: Value) -> Vec<Value> {
    let input = arguments.to_string();
    vec![
        json!({"type": "content_block_start", "index": index, "content_block": {"type": "tool_use", "id": id, "name": name, "input": {}}}),
        json!({"type": "content_block_delta", "index": index, "delta": {"type": "input_json_delta", "partial_json": input}}),
    ]
}

/// OpenAI's model saying `text`.
pub fn gpt_answer(text: &str) -> Answer {
    gpt(json!({"content": text}), "stop")
}

/// OpenAI's model calling tool `name` as `id`, with `arguments`.
pub fn gpt_asks(id: &str, name: &str, arguments: Value) -> Answer {
    let function = json!({"name": name, "arguments": arguments.to_string()});
    let call = json!({"index": 0, "id": id, "function": function});
    gpt(json!({"tool_calls": [call]}), "tool_calls")
}

fn gpt(delta: Value, finish: &str) -> Answer {
    Answer::Stream(sse(&[
        json!({"choices": [{"delta": delta}]}),
        json!({"choices": [{"delta": {}, "finish_reason": finish}]}),
        json!({"choices": [], "usage": {"prompt_tokens": 10, "completion_tokens": 5}}),
    ]))
}
