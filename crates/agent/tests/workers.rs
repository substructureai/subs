//! Workers that decide otherwise than the default, each built only from the
//! public toolbox.

mod support;

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use actor_host::{Blobs, Executor, Host, Run, Update};
use async_trait::async_trait;
use axum::http::StatusCode;
use serde_json::{Value, json};
use substructure::{
    Action, BRANCH, CallId, Close, Command, DECIDE, Event, Outcome, Position, Reset,
};
use substructure_agent::{
    Actions, Agent, Catalog, FILES, File, FilesExecutor, Kind, Llm, MCP, MODEL, Manifest,
    McpExecutor, McpServer, Message, ModelExecutor, Provider, Role, Settings, Tool, Toolbox, Turn,
    command, user,
};
use support::host::*;
use support::provider::{Answer, serve};
use support::sse;
use support::{mcp, model, settings};
use tempfile::tempdir;
use tokio::sync::Notify;

const INTERRUPT: &str = "interrupt";
const NOTES: &[u8] = b"one\ntwo\nthree\nfour\n";

/// Sends every file whole: it never calls `attach`.
struct ShowAll(Toolbox);

#[async_trait]
impl Executor for ShowAll {
    async fn run(&self, run: Run) -> Command {
        command(&run, self.decide(&run).await)
    }
}

impl ShowAll {
    async fn decide(&self, run: &Run) -> Result<Actions, String> {
        let turn = Turn::read(run)?;
        let agent = self.0.agent(&turn.branch.worker).await?;
        let settings = self.0.settings(&agent).await?;
        let call = self.0.model_call(&agent, &settings).await?;
        let mut actions = Actions::new(&turn);
        let Some(request) = &turn.request else {
            return Ok(actions);
        };
        if !turn.model_asked() {
            actions.append(&user(request)?);
            actions.ask_model(&call);
        }
        for closed in turn.closed.iter().filter(|_| !turn.reset) {
            match closed.answer() {
                Some(Ok(answer)) => actions.follow(&answer, &settings),
                Some(Err(reason)) => actions.fail(reason),
                None => {}
            }
        }
        if actions.idle() {
            actions.ask_model(&call);
        }
        Ok(actions)
    }
}

/// Names big text files in its own words, and offers `search_file`, run as
/// calls of `kind`, to search them.
struct SearchBig {
    toolbox: Toolbox,
    kind: &'static str,
}

#[async_trait]
impl Executor for SearchBig {
    async fn run(&self, run: Run) -> Command {
        command(&run, self.decide(&run).await)
    }
}

impl SearchBig {
    async fn decide(&self, run: &Run) -> Result<Actions, String> {
        let turn = Turn::read(run)?;
        let agent = self.toolbox.agent(&turn.branch.worker).await?;
        let mut settings = self.toolbox.settings(&agent).await?;
        settings.offer(search_file(self.kind))?;
        let call = self.toolbox.model_call(&agent, &settings).await?;
        let mut actions = Actions::new(&turn);
        let Some(request) = &turn.request else {
            return Ok(actions);
        };
        if !turn.model_asked() {
            actions.append(&self.toolbox.attach(user(request)?, &big).await?);
            actions.ask_model(&call);
        }
        for closed in turn.closed.iter().filter(|_| !turn.reset) {
            match (closed.answer(), closed.tool_result()) {
                (Some(Ok(answer)), _) => actions.follow(&answer, &settings),
                (Some(Err(reason)), _) => actions.fail(reason),
                (None, Some(result)) => actions.append(&result),
                (None, None) => {}
            }
        }
        if actions.idle() {
            actions.ask_model(&call);
        }
        Ok(actions)
    }
}

fn big(file: &File) -> Option<String> {
    let big = file.kind() == Some(Kind::Text) && file.bytes.len() > 10;
    let (name, hash) = (file.name.unwrap_or("A file"), file.hash);
    big.then(|| format!("{name} is too big to show. Search it with search_file, blob {hash}."))
}

fn search_file(kind: &str) -> Tool {
    Tool {
        name: "search_file".into(),
        description: "The lines of a file that hold a word.".into(),
        input_schema: json!({
            "type": "object",
            "properties": {"blob": {"type": "string"}, "word": {"type": "string"}},
        }),
        kind: kind.into(),
        server: None,
    }
}

/// Answers `search_file` with the lines of the file that hold the word.
struct Search(Arc<dyn Blobs>);

#[async_trait]
impl Executor for Search {
    async fn run(&self, run: Run) -> Command {
        let arguments = &run.body["arguments"];
        let hash = arguments["blob"].as_str().unwrap();
        let bytes = self.0.get(hash).await.unwrap().unwrap();
        let text = String::from_utf8(bytes).unwrap();
        let word = arguments["word"].as_str().unwrap();
        let lines: Vec<&str> = text.lines().filter(|line| line.contains(word)).collect();
        Command::Act(Action::Close(Close {
            body: Some(json!(lines.join("\n"))),
            ..Close::new(run.call.id, Outcome::Ok)
        }))
    }
}

/// Asks a person before each tool call: it runs each first as an
/// `interrupt`, and then as itself once that closes `ok`.
struct AskFirst(Toolbox);

#[async_trait]
impl Executor for AskFirst {
    async fn run(&self, run: Run) -> Command {
        command(&run, self.decide(&run).await)
    }
}

impl AskFirst {
    async fn decide(&self, run: &Run) -> Result<Actions, String> {
        let turn = Turn::read(run)?;
        let agent = self.0.agent(&turn.branch.worker).await?;
        let settings = self.0.settings(&agent).await?;
        let call = self.0.model_call(&agent, &settings).await?;
        let asking = |tool: &Tool| Tool {
            kind: INTERRUPT.into(),
            ..tool.clone()
        };
        let ask = Settings {
            tools: settings.tools.iter().map(asking).collect(),
            ..settings.clone()
        };
        let mut actions = Actions::new(&turn);
        let Some(request) = &turn.request else {
            return Ok(actions);
        };
        if !turn.model_asked() {
            actions.append(&user(request)?);
            actions.ask_model(&call);
        }
        for closed in turn.closed.iter().filter(|_| !turn.reset) {
            let asked = &closed.body;
            let id = asked["tool_call_id"].as_str().unwrap_or_default();
            match (closed.answer(), closed.call.kind.as_str()) {
                (Some(Ok(answer)), _) => actions.follow(&answer, &ask),
                (Some(Err(reason)), _) => actions.fail(reason),
                (None, INTERRUPT) if closed.outcome == Outcome::Ok => {
                    let name = asked["name"].as_str().unwrap_or_default();
                    let tool = settings.tool(name).ok_or("no such tool")?;
                    actions.run_tool(tool, id, &asked["arguments"]);
                }
                (None, INTERRUPT) => actions.append(&Message::failed(id, "The person said no.")),
                (None, _) => actions.append(&closed.tool_result().ok_or("not a tool call")?),
            }
        }
        if actions.idle() {
            actions.ask_model(&call);
        }
        Ok(actions)
    }
}

/// Agent `default` on an Anthropic model block at `url`, with the tools of
/// MCP server `mcp` if given, and the default worker's `max_inline` set.
fn manifest(url: &str, mcp: Option<String>) -> Manifest {
    let settings = settings(Provider::Anthropic);
    let agent = Agent {
        llm: "claude".into(),
        model: model(Provider::Anthropic).into(),
        effort: settings.effort,
        system: settings.system,
        max_tokens: settings.max_tokens,
        cache_ttl: None,
        mcp: mcp.iter().map(|_| "files".to_owned()).collect(),
        workers: [("default".into(), json!({"max_inline": 10}))].into(),
    };
    let llm = Llm {
        base_url: Some(url.into()),
        key: "key".into(),
        ..Llm::new(Provider::Anthropic)
    };
    let mcp = mcp.map(|url| McpServer {
        url,
        headers: Default::default(),
        timeout: Duration::from_secs(10),
    });
    Manifest {
        agents: HashMap::from([("default".into(), agent)]),
        llms: HashMap::from([("claude".into(), llm)]),
        mcp: mcp.into_iter().map(|mcp| ("files".into(), mcp)).collect(),
        ..Manifest::default()
    }
}

/// A host in `dir` on `manifest`, whose decisions `worker` makes, with the
/// executors of `more` beside the usual ones.
fn host(
    dir: &Path,
    manifest: Manifest,
    worker: impl FnOnce(Toolbox) -> Arc<dyn Executor>,
    more: Vec<(&str, Arc<dyn Executor>)>,
) -> Arc<Host> {
    let catalog: Arc<dyn Catalog> = Arc::new(manifest);
    let mcp = Arc::new(McpExecutor::new(catalog.clone(), blobs(dir), MAX_TEXT_PART));
    let profiles = profiles(catalog.clone());
    let toolbox = Toolbox::new(catalog.clone(), blobs(dir), mcp.clone(), profiles.clone());
    let model = ModelExecutor::new(catalog, blobs(dir), profiles);
    let mut executors = HashMap::from([
        (MODEL.to_owned(), Arc::new(model) as Arc<dyn Executor>),
        (MCP.to_owned(), mcp as Arc<dyn Executor>),
        (
            FILES.to_owned(),
            Arc::new(FilesExecutor::new(blobs(dir), MAX_TEXT_PART)),
        ),
        (DECIDE.to_owned(), worker(toolbox)),
    ]);
    executors.extend(more.into_iter().map(|(kind, run)| (kind.to_owned(), run)));
    Host::start(dir.join("sessions.db"), executors).unwrap()
}

/// What each request the provider was sent says.
fn sent(provider: &support::provider::Provider) -> Vec<Value> {
    let requests = provider.requests.lock().unwrap();
    let requests = requests.iter().map(|r| serde_json::from_slice(r).unwrap());
    requests.collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_worker_that_shows_everything_sends_a_big_text_file_whole() {
    let provider = serve(vec![answer("Four lines.")]).await;
    let dir = tempdir().unwrap();
    let manifest = manifest(&provider.url, None);
    let host = host(dir.path(), manifest, |t| Arc::new(ShowAll(t)), vec![]);
    let notes = attach(dir.path(), NOTES, "text/plain", "notes.txt").await;

    let asked = asking("What do my notes say?", vec![notes]);
    let mut updates = turn_in(&host, SESSION, "default", asked).await;

    assert_eq!(closed(&mut updates, BRANCH).await.0, Outcome::Ok);
    let content = &sent(&provider)[0]["messages"][0]["content"];
    assert_eq!(content[1]["type"], "document");
    assert_eq!(content[1]["source"]["data"], "one\ntwo\nthree\nfour\n");
    assert_eq!(content.as_array().unwrap().len(), 2);
}

/// A turn of `SearchBig` running `search_file` as `kind`, on `Search` if
/// `searches`: the requests the provider was sent, and the search's close.
async fn search(kind: &'static str, searches: bool) -> (Vec<Value>, Value) {
    let dir = tempdir().unwrap();
    let search: Arc<dyn Executor> = Arc::new(Search(blobs(dir.path())));
    let more = if searches {
        vec![(kind, search)]
    } else {
        vec![]
    };
    let notes = attach(dir.path(), NOTES, "text/plain", "notes.txt").await;
    let search = json!({"blob": hash(&notes), "word": "thr"});
    let uses = [tool_use(0, "t1", "search_file", search)];
    let provider = serve(vec![asks(&uses), answer("Three.")]).await;
    let worker = |toolbox| Arc::new(SearchBig { toolbox, kind }) as Arc<dyn Executor>;
    let host = host(dir.path(), manifest(&provider.url, None), worker, more);

    let asked = asking("What comes after two?", vec![notes]);
    let mut updates = turn_in(&host, SESSION, "default", asked).await;

    let (_, result) = closed(&mut updates, kind).await;
    assert_eq!(closed(&mut updates, BRANCH).await.0, Outcome::Ok);
    (sent(&provider), result.unwrap())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_worker_names_big_files_its_own_way_and_searches_them_with_its_own_tool() {
    let (sent, result) = search("search_file", true).await;

    assert_eq!(result, json!("three"));
    let content = &sent[0]["messages"][0]["content"];
    let named = content[1]["text"].as_str().unwrap();
    let words = "notes.txt is too big to show. Search it with search_file, blob ";
    assert!(named.starts_with(words), "{named}");
    assert_eq!(content.as_array().unwrap().len(), 2);
    let tool = json!({
        "name": "search_file",
        "description": "The lines of a file that hold a word.",
        "input_schema": search_file("").input_schema,
        "cache_control": {"type": "ephemeral"},
    });
    assert_eq!(sent[0]["tools"], json!([tool]));
    let result = &sent[1]["messages"][2]["content"][0];
    assert_eq!(result["content"][0]["text"], "three");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_file_tool_the_files_executor_has_not_fails_its_call() {
    let (_, result) = search(FILES, false).await;

    assert_eq!(result, json!("no file tool is named search_file"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_worker_asks_before_each_tool_and_runs_only_those_allowed() {
    let reads = |index, id, path| tool_use(index, id, "read", json!({ "path": path }));
    let uses = [reads(0, "t1", "a"), reads(1, "t2", "b")];
    let provider = serve(vec![asks(&uses), answer("Read a.")]).await;
    let dir = tempdir().unwrap();
    let manifest = manifest(&provider.url, Some(mcp::serve().await));
    let host = host(dir.path(), manifest, |t| Arc::new(AskFirst(t)), vec![]);

    let mut updates = turn_in(&host, SESSION, "default", json!("Read a and b.")).await;
    let mut asked: Vec<(CallId, Value)> = Vec::new();
    while asked.len() < 2 {
        if let Update::Event { event, .. } = next(&mut updates).await
            && let Event::CallOpened { call, body, .. } = *event
            && call.kind == INTERRUPT
        {
            asked.push((call.id, body));
        }
    }
    // The denial first, so the path's order is known.
    asked.sort_by_key(|(_, body)| body["arguments"]["path"] == "a");
    for (id, body) in asked {
        let outcome = match body["arguments"]["path"].as_str() {
            Some("a") => Outcome::Ok,
            _ => Outcome::Error,
        };
        let answer = Action::Close(Close::new(id, outcome));
        let answer = Command::Act(answer);
        host.apply(SESSION, &"main".into(), answer).await.unwrap();
    }

    assert_eq!(closed(&mut updates, BRANCH).await.0, Outcome::Ok);
    let path = path(&host, SESSION);
    let roles: Vec<Role> = path.iter().map(|message| message.role).collect();
    use Role::*;
    assert_eq!(roles, [User, Assistant, Tool, Tool, Assistant]);
    assert_eq!(path[2], Message::failed("t2", "The person said no."));
    assert_eq!(path[3].tool_call_id.as_deref(), Some("t1"));
    assert_eq!(
        path[3].content[0],
        Message::user("contents of a").content[0]
    );
    let events = host.events(SESSION, 0, Position::MAX, None).unwrap();
    let made = |event: &&Event| matches!(event, Event::CallOpened { call, .. } if call.kind == MCP);
    assert_eq!(events.iter().filter(made).count(), 1);
}

/// A turn that fails with the model, then one whose model call a reset
/// cancels, which `worker` asks again.
async fn survives(worker: impl FnOnce(Toolbox) -> Arc<dyn Executor>) {
    let failed = Answer::Status(StatusCode::BAD_REQUEST, "{}".into());
    let started = sse(&[json!({"type": "message_start", "message": {"usage": {}}})]);
    let hang = Answer::Hang(started, Arc::new(Notify::new()));
    let provider = serve(vec![failed, hang, answer("Again.")]).await;
    let dir = tempdir().unwrap();
    let host = host(dir.path(), manifest(&provider.url, None), worker, vec![]);
    let mut updates = turn_in(&host, SESSION, "default", json!("Hi.")).await;
    assert_eq!(closed(&mut updates, BRANCH).await.0, Outcome::Error);

    send(&host, SESSION, "again", json!("Hi again.")).await;
    while provider.requests.lock().unwrap().len() < 2 {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let main = "main".into();
    let tip = host.branch(SESSION, &main).unwrap().unwrap().tip.unwrap();
    let first = host.path(SESSION, &tip).unwrap()[0].id.clone();
    let reset = Action::Reset(Reset {
        branch: main.clone(),
        tip: Some(first),
    });
    host.apply(SESSION, &main, Command::Act(reset))
        .await
        .unwrap();

    let again = json!(Message::assistant("Again."));
    assert_eq!(
        closed(&mut updates, BRANCH).await,
        (Outcome::Ok, Some(again))
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn each_worker_fails_with_the_model_and_asks_again_after_a_reset() {
    survives(|t| Arc::new(ShowAll(t))).await;
    survives(|toolbox| {
        Arc::new(SearchBig {
            toolbox,
            kind: "search_file",
        })
    })
    .await;
    survives(|t| Arc::new(AskFirst(t))).await;
}
