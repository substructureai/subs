//! Workers that decide otherwise than the default, each built only from the
//! public toolbox.

mod support;

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use axum::http::StatusCode;
use serde_json::{Value, json};
use substructure::{Action, BRANCH, CallId, Close, Command, Event, Outcome, Position, Reset};
use substructure_agent::{
    Actions, Agent, Config, FILES, Kind, MCP, Manifest, McpServer, Message, ModelCall, Part,
    Provider, Role, Tool, Toolbox, Turn, Worker, command, user,
};
use substructure_host::{Blobs, Executor, Run, Update};
use support::host::*;
use support::provider::{Answer, serve};
use support::sse;
use support::{config, mcp, model};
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
        let turn = Turn::read(run).await?;
        let mut actions = Actions::new(&turn);
        let started = start(&self.0, run, &turn, &mut actions, |_| Ok(())).await?;
        let (Some(request), Some(config)) = (&turn.request, started) else {
            return Ok(actions);
        };
        let call = ModelCall::default();
        if !turn.model_asked() {
            actions.append(&user(request)?.ok_or("a request has a message")?)?;
            actions.ask_model(&call)?;
        }
        for closed in &turn.closed {
            match closed.answer() {
                Some(Ok(answer)) => {
                    let tenant = &run.owner.tenant;
                    let files = &mut self.0.files(run, &mut actions, &config).await?;
                    self.0
                        .follow(tenant, &mut actions, &answer, &config, files)
                        .await?;
                }
                Some(Err(reason)) => actions.fail(reason),
                None => {}
            }
        }
        if actions.idle() {
            actions.ask_model(&call)?;
        }
        Ok(actions)
    }
}

/// The config the default worker gives the turn's request, with the tools
/// `edit` makes of a config it starts, appended. None while its servers
/// are listed.
async fn start(
    toolbox: &Toolbox,
    run: &Run,
    turn: &Turn,
    actions: &mut Actions,
    edit: impl FnOnce(&mut Config) -> Result<(), String>,
) -> Result<Option<Config>, String> {
    let appended = actions.list.len();
    let Some(mut config) = Worker(toolbox.clone()).config(run, turn, actions).await? else {
        return Ok(None);
    };
    if actions.list.len() > appended {
        edit(&mut config)?;
        actions.config(json!({"tools": config.tools, "deferred": config.deferred}))?;
    }
    Ok(Some(config))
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
        let turn = Turn::read(run).await?;
        let mut actions = Actions::new(&turn);
        let own = |config: &mut Config| {
            config.tools.retain(|tool| tool.kind != FILES);
            config.offer(search_file(self.kind), false)
        };
        let started = start(&self.toolbox, run, &turn, &mut actions, own).await?;
        let (Some(request), Some(config)) = (&turn.request, started) else {
            return Ok(actions);
        };
        let call = ModelCall::default();
        if !turn.model_asked() {
            let asked = user(request)?.ok_or("a request has a message")?;
            actions.append(&named(asked))?;
            actions.ask_model(&call)?;
        }
        for closed in &turn.closed {
            match (closed.answer(), closed.tool_result()) {
                (Some(Ok(answer)), _) => {
                    let tenant = &run.owner.tenant;
                    let files = &mut self.toolbox.files(run, &mut actions, &config).await?;
                    self.toolbox
                        .follow(tenant, &mut actions, &answer, &config, files)
                        .await?;
                }
                (Some(Err(reason)), _) => actions.fail(reason),
                (None, Some(result)) => actions.append(&result)?,
                (None, None) => {}
            }
        }
        if actions.idle() {
            actions.ask_model(&call)?;
        }
        Ok(actions)
    }
}

/// `message` with each text file over 10 bytes not shown, and named.
fn named(message: Message) -> Message {
    let mut content = Vec::new();
    for part in message.content {
        match part {
            Part::Blob {
                hash,
                size,
                mime,
                name,
                ..
            } if Kind::of(&mime) == Some(Kind::Text) && size > 10 => {
                let called = name.as_deref().unwrap_or("A file");
                let said = format!(
                    "{called} is too big to show. Search it with search_file, blob {hash}."
                );
                content.push(Part::Blob {
                    hash,
                    size,
                    mime,
                    name,
                    shown: false,
                });
                content.push(Part::text(said));
            }
            part => content.push(part),
        }
    }
    Message { content, ..message }
}

fn search_file(kind: &str) -> Tool {
    let schema = json!({
        "type": "object",
        "properties": {"blob": {"type": "string"}, "word": {"type": "string"}},
    });
    Tool::new(
        "search_file",
        "The lines of a file that hold a word.",
        schema,
        kind,
    )
}

/// Answers `search_file` with the lines of the file that hold the word.
struct Search(Arc<dyn Blobs>);

#[async_trait]
impl Executor for Search {
    async fn run(&self, run: Run) -> Command {
        let arguments = &run.body["arguments"];
        let hash = arguments["blob"].as_str().unwrap();
        let bytes = self.0.get(&run.owner.tenant, hash).await.unwrap().unwrap();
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
        let turn = Turn::read(run).await?;
        let mut actions = Actions::new(&turn);
        let started = start(&self.0, run, &turn, &mut actions, |_| Ok(())).await?;
        let (Some(request), Some(config)) = (&turn.request, started) else {
            return Ok(actions);
        };
        let call = ModelCall::default();
        let asking = |tool: &Tool| Tool {
            kind: INTERRUPT.into(),
            ..tool.clone()
        };
        let ask = Config {
            tools: config.tools.iter().map(asking).collect(),
            ..config.clone()
        };
        if !turn.model_asked() {
            actions.append(&user(request)?.ok_or("a request has a message")?)?;
            actions.ask_model(&call)?;
        }
        for closed in &turn.closed {
            let asked = &closed.body;
            let id = asked["tool_call_id"].as_str().unwrap_or_default();
            match (closed.answer(), closed.call.kind.as_str()) {
                (Some(Ok(answer)), _) => {
                    let tenant = &run.owner.tenant;
                    let files = &mut self.0.files(run, &mut actions, &ask).await?;
                    self.0
                        .follow(tenant, &mut actions, &answer, &ask, files)
                        .await?;
                }
                (Some(Err(reason)), _) => actions.fail(reason),
                (None, INTERRUPT) if closed.outcome == Outcome::Ok => {
                    let name = asked["name"].as_str().unwrap_or_default();
                    let tool = config.tool(name).ok_or("no such tool")?;
                    actions.run_tool(tool, id, &asked["arguments"]);
                }
                (None, INTERRUPT) => actions.append(&Message::failed(id, "The person said no."))?,
                (None, _) => {
                    if let Some(result) = closed.tool_result() {
                        actions.append(&result)?;
                    }
                }
            }
        }
        if actions.idle() {
            actions.ask_model(&call)?;
        }
        Ok(actions)
    }
}

/// Agent `default` on an Anthropic model block at `url`, with the tools of
/// MCP server `mcp` if given, and the default worker's
/// `max_attachment_in_context` set.
fn manifest(url: &str, mcp: Option<String>) -> Manifest {
    let settings = config(Provider::Anthropic);
    let agent = Agent {
        effort: settings.effort,
        system: Some(settings.system),
        max_tokens: settings.max_tokens,
        mcp: Some(mcp.iter().map(|_| "files".to_owned()).collect()),
        max_attachment_in_context: Some(10),
        ..Agent::new("claude", model(Provider::Anthropic))
    };
    let mcp = mcp.map(|url| ("files", McpServer::new(&url)));
    support::manifest(url, vec![("default", agent)], mcp.into_iter().collect())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_worker_that_shows_everything_sends_a_big_text_file_whole() {
    let provider = serve(vec![answer("Four lines.")]).await;
    let dir = tempdir().unwrap();
    let manifest = Arc::new(manifest(&provider.url, None));
    let host = host_with(dir.path(), manifest, |t| Arc::new(ShowAll(t)), vec![]);
    let notes = attach(dir.path(), NOTES, "text/plain", "notes.txt").await;

    let asked = asking("What do my notes say?", vec![notes]);
    let mut updates = turn_in(&host, SESSION, "default", asked).await;

    assert_eq!(closed(&mut updates, BRANCH).await.0, Outcome::Ok);
    let content = &provider.sent()[0]["messages"][0]["content"];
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
    let host = host_with(
        dir.path(),
        Arc::new(manifest(&provider.url, None)),
        worker,
        more,
    );

    let asked = asking("What comes after two?", vec![notes]);
    let mut updates = turn_in(&host, SESSION, "default", asked).await;

    let (_, result) = closed(&mut updates, kind).await;
    assert_eq!(closed(&mut updates, BRANCH).await.0, Outcome::Ok);
    (provider.sent(), result.unwrap())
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
async fn a_worker_asks_before_each_tool_and_runs_only_those_allowed() {
    let reads = |index, id, path| tool_use(index, id, "read", json!({ "path": path }));
    let uses = [reads(0, "t1", "a"), reads(1, "t2", "b")];
    let provider = serve(vec![asks(&uses), answer("Read a.")]).await;
    let dir = tempdir().unwrap();
    let manifest = Arc::new(manifest(&provider.url, Some(mcp::serve().await)));
    let host = host_with(dir.path(), manifest, |t| Arc::new(AskFirst(t)), vec![]);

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
    let path = path(&host, SESSION).await;
    let roles: Vec<Role> = path.iter().map(|message| message.role).collect();
    use Role::*;
    assert_eq!(roles, [User, Assistant, Tool, Tool, Assistant]);
    assert_eq!(path[2], Message::failed("t2", "The person said no."));
    assert_eq!(path[3].tool_call_id.as_deref(), Some("t1"));
    assert_eq!(
        path[3].content[0],
        Message::user("contents of a").content[0]
    );
    let events = host.events(SESSION, 0, Position::MAX, None).await.unwrap();
    let made = |event: &&Event| {
        matches!(event, Event::CallOpened { call, body, .. }
            if call.kind == MCP && body.get("method").is_none())
    };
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
    let host = host_with(
        dir.path(),
        Arc::new(manifest(&provider.url, None)),
        worker,
        vec![],
    );
    let mut updates = turn_in(&host, SESSION, "default", json!("Hi.")).await;
    assert_eq!(closed(&mut updates, BRANCH).await.0, Outcome::Error);

    send(&host, SESSION, "again", json!("Hi again.")).await;
    while provider.requests.lock().unwrap().len() < 2 {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let main = "main".into();
    let tip = host
        .branch(SESSION, &main)
        .await
        .unwrap()
        .unwrap()
        .tip
        .unwrap();
    let first = host.path(SESSION, &tip).await.unwrap()[1].id.clone();
    let reset = Action::Reset(Reset {
        branch: main.clone(),
        tip: Some(first),
    });
    host.apply(SESSION, &main, Command::Act(reset))
        .await
        .unwrap();

    let again = finished("Again.");
    assert_eq!(
        closed(&mut updates, BRANCH).await,
        (Outcome::Ok, Some(again))
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn each_worker_fails_with_the_model_and_asks_again_after_a_reset() {
    survives(|t| Arc::new(Worker(t))).await;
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

/// Finishes each request with how many decisions it made before, which it
/// keeps as the branch's state.
struct Counts;

#[async_trait]
impl Executor for Counts {
    async fn run(&self, run: Run) -> Command {
        let turn = Turn::read(&run).await.unwrap();
        let count = turn.branch.state.as_ref().and_then(Value::as_u64);
        let count = count.unwrap_or(0);
        let mut actions = Actions::new(&turn);
        if turn.request.is_some() {
            actions.finish(json!(count)).unwrap();
        }
        Command::Decide {
            call: run.call.id.clone(),
            actions: actions.list,
            state: Some(json!(count + 1)),
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_custom_worker_keeps_its_own_state_through_the_core() {
    let dir = tempdir().unwrap();
    let manifest = Arc::new(manifest("", None));
    let host = host_with(dir.path(), manifest, |_| Arc::new(Counts), vec![]);
    let mut updates = turn_in(&host, SESSION, "default", json!("One.")).await;
    assert_eq!(
        closed(&mut updates, BRANCH).await,
        (Outcome::Ok, Some(json!(0)))
    );
    send(&host, SESSION, "two", json!("Two.")).await;
    assert_eq!(
        closed(&mut updates, BRANCH).await,
        (Outcome::Ok, Some(json!(1)))
    );
}
