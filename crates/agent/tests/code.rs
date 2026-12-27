mod support;

use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{Value, json};
use substructure::{Action, BRANCH, BranchName, CallId, Close, Command, Event, Outcome};
use substructure_agent::{
    Actions, Agent, CLIENT, CodeMode, Config, INTERRUPT, MCP, Manifest, McpServer, Message,
    RUN_CODE, Subagent, Turn, Worker, command,
};
use substructure_host::{Executor, Host, Run};
use support::host::*;
use support::provider::{Answer, Provider, serve};
use support::{LEAD, last_said, manifest, mcp, tools};
use tempfile::{TempDir, tempdir};
use tokio::sync::{Barrier, Notify};

/// Agent `default` in code mode, with `codemode`'s limits, on Anthropic
/// block `claude` at `url`, with MCP servers `servers`.
fn coding(
    url: &str,
    codemode: CodeMode,
    defer: bool,
    servers: Vec<(&str, McpServer)>,
) -> Arc<Manifest> {
    let agent = Agent {
        mcp: Some(servers.iter().map(|(name, _)| name.to_string()).collect()),
        codemode: Some(codemode),
        defer: Some(defer),
        ..support::agent(LEAD)
    };
    Arc::new(manifest(url, vec![("default", agent)], servers))
}

/// The model running `code`, then saying it is done.
fn runs(code: &str) -> Vec<Answer> {
    let run = tool_use(0, "t1", RUN_CODE, json!({ "code": code }));
    vec![asks(&[run]), answer("Done.")]
}

/// What the model was last told: the result of its last script.
fn told(provider: &Provider) -> String {
    last_said(provider.sent().last().unwrap()).to_owned()
}

/// Runs `code` as the model's one script, with `codemode`'s limits and the
/// `disk` server, and what it was told of it.
async fn ran(code: &str, codemode: CodeMode) -> String {
    let provider = serve(runs(code)).await;
    let dir = tempdir().unwrap();
    let files = vec![("disk", McpServer::new(&mcp::serve().await))];
    let host = host(dir.path(), coding(&provider.url, codemode, false, files));
    let mut updates = turn_in(&host, SESSION, "default", json!("Go.")).await;
    assert_eq!(closed(&mut updates, BRANCH).await.0, Outcome::Ok);
    told(&provider)
}

/// A host in code mode whose MCP tool calls `tools` runs.
async fn with_tools(
    code: &str,
    tools: Arc<dyn Executor>,
) -> (Provider, TempDir, Arc<Host>, substructure_host::Updates) {
    let provider = serve(runs(code)).await;
    let dir = tempdir().unwrap();
    let files = vec![("disk", McpServer::new(&mcp::serve().await))];
    let catalog = coding(&provider.url, CodeMode::default(), false, files);
    let host = host_with(
        dir.path(),
        catalog,
        |t| Arc::new(Worker(t)),
        vec![(MCP, tools)],
    );
    let updates = turn_in(&host, SESSION, "default", json!("Go.")).await;
    (provider, dir, host, updates)
}

fn closes(run: &Run, outcome: Outcome, body: Value) -> Command {
    Command::Act(Action::Close(Close {
        body: Some(body),
        ..Close::new(run.call.id.clone(), outcome)
    }))
}

#[tokio::test(flavor = "multi_thread")]
async fn the_model_is_sent_only_run_code_and_reads_what_its_script_prints_and_returns() {
    let code = "const a = await tools.disk.ls({ path: 'src' });
console.log('listed', a);
const [b] = await tools.disk.read({ path: a });
return { a, b };";
    let provider = serve(runs(code)).await;
    let dir = tempdir().unwrap();
    let files = vec![("disk", McpServer::new(&mcp::serve().await))];
    let host = host(
        dir.path(),
        coding(&provider.url, CodeMode::default(), false, files),
    );
    let mut updates = turn_in(&host, SESSION, "default", json!("Read src.")).await;

    assert_eq!(closed(&mut updates, BRANCH).await.0, Outcome::Ok);
    let sent = provider.sent();
    assert_eq!(tools(&sent[0]), [RUN_CODE]);
    let description = sent[0]["tools"][0]["description"].as_str().unwrap();
    let declared =
        "  disk: {\n    // List a directory\n    ls(input: { path: string; }): Promise<unknown>;";
    assert!(description.contains(declared), "{description}");
    let said = r#"Script finished.
Printed:
listed src/a
Returned:
{"a":"src/a","b":"contents of src/a"}"#;
    assert_eq!(told(&provider), said);
    let path = path(&host, SESSION).await;
    assert_eq!(path[2], Message::tool("t1", said));
}

/// Closes each call once two are open, with its path and `/x`.
struct Pair(Barrier);

#[async_trait]
impl Executor for Pair {
    async fn run(&self, run: Run) -> Command {
        self.0.wait().await;
        let path = run.body["arguments"]["path"].as_str().unwrap();
        closes(&run, Outcome::Ok, json!(format!("{path}/x")))
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn calls_a_script_awaits_together_run_at_once() {
    let code =
        "return await Promise.all([tools.disk.ls({ path: 'a' }), tools.disk.ls({ path: 'b' })]);";
    let pair = Arc::new(Pair(Barrier::new(2)));
    let (provider, _dir, _host, mut updates) = with_tools(code, pair).await;

    assert_eq!(closed(&mut updates, BRANCH).await.0, Outcome::Ok);
    assert_eq!(
        told(&provider),
        "Script finished.\nReturned:\n[\"a/x\",\"b/x\"]"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_tool_that_fails_throws_and_a_script_may_catch_it() {
    let caught = ran(
        "try { await tools.disk.read({ path: 'missing' }); } catch (e) { return 'caught: ' + e.message; }",
        CodeMode::default(),
    );
    let said = "Script finished.\nReturned:\ncaught: no such file";
    assert_eq!(caught.await, said);
    let thrown = ran(
        "console.log('first');\nawait tools.disk.read({ path: 'missing' });",
        CodeMode::default(),
    );
    let said = "Script failed.\nError: no such file\n    at <program>:2:7\nPrinted:\nfirst";
    assert_eq!(thrown.await, said);
}

#[tokio::test(flavor = "multi_thread")]
async fn time_and_randomness_stay_the_same_across_runs() {
    let code = "const at = Date.now(), r = Math.random();
await tools.disk.ls({ path: String(r) });
await tools.disk.ls({ path: String(at) });
return [at === Date.now(), r === Math.random() ? 'same' : 'next'];";
    assert_eq!(
        ran(code, CodeMode::default()).await,
        "Script finished.\nReturned:\n[true,\"next\"]"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn each_limit_fails_the_script_with_why() {
    let calls = CodeMode {
        max_tool_calls: 1,
        ..CodeMode::default()
    };
    let twice = "await tools.disk.ls({ path: 'a' });\nawait tools.disk.ls({ path: 'b' });";
    let said = ran(twice, calls).await;
    assert!(
        said.contains("A script makes at most 1 tool calls."),
        "{said}"
    );
    let slow = CodeMode {
        timeout: 50,
        ..CodeMode::default()
    };
    let said = ran("while (true) {}", slow).await;
    assert!(said.starts_with("Script failed.\n"), "{said}");
    let small = CodeMode {
        max_heap: 1 << 20,
        ..CodeMode::default()
    };
    let said = ran(
        "const a = [];\nfor (let i = 0; i < 1e6; i++) a.push('x' + i);",
        small,
    )
    .await;
    assert!(said.starts_with("Script failed.\n"), "{said}");
    let short = CodeMode {
        max_output: 64,
        ..CodeMode::default()
    };
    let said = ran(
        "for (let i = 0; i < 100; i++) console.log('line', i);",
        short,
    )
    .await;
    assert!(
        said.ends_with("[Cut at 64 bytes. Print and return less.]"),
        "{said}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_script_finds_deferred_tools_and_calls_them_by_path() {
    let code = "console.log(await tools.tool_search({ query: 'read' }));
console.log(await tools.tool_search({ query: 'disk.ls' }));
try { await tools.nope({}); } catch (e) { console.log(e.message); }
return (await tools['disk']['read']({ path: 'a' }))[0];";
    let provider = serve(runs(code)).await;
    let dir = tempdir().unwrap();
    let files = vec![("disk", McpServer::new(&mcp::serve().await))];
    let host = host(
        dir.path(),
        coding(&provider.url, CodeMode::default(), true, files),
    );
    let mut updates = turn_in(&host, SESSION, "default", json!("Go.")).await;

    assert_eq!(closed(&mut updates, BRANCH).await.0, Outcome::Ok);
    let sent = provider.sent();
    let description = sent[0]["tools"][0]["description"].as_str().unwrap();
    assert!(!description.contains(" read(input"), "{description}");
    let said = told(&provider);
    let read = "    read(input: { path: string; }): Promise<unknown>;";
    let (found, named) = said.split_once("```\n```").unwrap();
    assert!(
        found.contains(read) && !found.contains("ls(input"),
        "{said}"
    );
    assert!(
        named.contains("ls(input") && !named.contains("read(input"),
        "{said}"
    );
    assert!(said.contains("There is no tool tools.nope."), "{said}");
    assert!(said.ends_with("Returned:\ncontents of a"), "{said}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_scripts_search_is_a_call_on_the_log_made_once_across_its_runs() {
    let code = "const found = await tools.tool_search({ query: 'read' });
const [read] = await tools.disk.read({ path: 'a' });
return [found.includes('read(input'), read];";
    let provider = serve(runs(code)).await;
    let dir = tempdir().unwrap();
    let files = vec![("disk", McpServer::new(&mcp::serve().await))];
    let host = host(
        dir.path(),
        coding(&provider.url, CodeMode::default(), true, files),
    );
    let mut updates = turn_in(&host, SESSION, "default", json!("Go.")).await;

    assert_eq!(closed(&mut updates, BRANCH).await.0, Outcome::Ok);
    assert_eq!(
        told(&provider),
        "Script finished.\nReturned:\n[true,\"contents of a\"]"
    );
    let events = host
        .events(SESSION, 0, substructure::Position::MAX, None)
        .await
        .unwrap();
    let searches: Vec<&Value> = events
        .iter()
        .filter_map(|event| match event {
            Event::CallOpened { call, body, .. } if call.kind == "tool_search" => Some(body),
            _ => None,
        })
        .collect();
    assert_eq!(searches.len(), 1);
    assert_eq!(searches[0]["tool_call_id"], "t1/1");
    assert_eq!(searches[0]["arguments"], json!({ "query": "read" }));
    let found = events.iter().find_map(|event| match event {
        Event::CallClosed { call, body, .. } if call.kind == "tool_search" => body.clone(),
        _ => None,
    });
    let found = found.unwrap()[0]["text"].as_str().unwrap().to_owned();
    assert!(found.contains("read(input"), "{found}");
    let read = events.iter().find_map(|event| match event {
        Event::CallOpened { call, body, .. } if call.kind == MCP && body["name"] == "read" => {
            Some(body["tool_call_id"].clone())
        }
        _ => None,
    });
    assert_eq!(read, Some(json!("t1/2")));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_name_that_is_not_an_identifier_is_declared_and_called_in_brackets() {
    let code = "return await tools['my-server']['create-issue']({});";
    let provider = serve(runs(code)).await;
    let dir = tempdir().unwrap();
    let server = McpServer::new(&mcp::serve_tools(vec!["create-issue".into()]).await);
    let host = host(
        dir.path(),
        coding(
            &provider.url,
            CodeMode::default(),
            false,
            vec![("my-server", server)],
        ),
    );
    let mut updates = turn_in(&host, SESSION, "default", json!("Go.")).await;

    assert_eq!(closed(&mut updates, BRANCH).await.0, Outcome::Ok);
    let description = provider.sent()[0]["tools"][0]["description"]
        .as_str()
        .unwrap()
        .to_owned();
    let declared = "  \"my-server\": {\n    // Does create-issue.\n    \"create-issue\"(input: { [key: string]: unknown; }): Promise<unknown>;";
    assert!(description.contains(declared), "{description}");
    assert!(
        told(&provider).starts_with("Script finished."),
        "{}",
        told(&provider)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_tool_called_directly_in_code_mode_is_refused_with_how_to_call_it() {
    let read = tool_use(0, "t1", "read", json!({ "path": "a" }));
    let provider = serve(vec![asks(&[read]), answer("Done.")]).await;
    let dir = tempdir().unwrap();
    let files = vec![("disk", McpServer::new(&mcp::serve().await))];
    let host = host(
        dir.path(),
        coding(&provider.url, CodeMode::default(), false, files),
    );
    let mut updates = turn_in(&host, SESSION, "default", json!("Go.")).await;

    assert_eq!(closed(&mut updates, BRANCH).await.0, Outcome::Ok);
    let path = path(&host, SESSION).await;
    let refused = "Call read from run_code: `await tools.disk.read(input)`.";
    assert_eq!(path[2], Message::failed("t1", refused));
}

/// Answers once let through, and tells when asked.
struct Gate(Arc<Notify>, Arc<Notify>);

#[async_trait]
impl Executor for Gate {
    async fn run(&self, run: Run) -> Command {
        self.1.notify_one();
        self.0.notified().await;
        closes(&run, Outcome::Ok, json!("done"))
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn stopping_the_turn_cancels_the_calls_its_script_waits_for() {
    let code = "return await tools.disk.ls({ path: 'a' });";
    let (asked, never) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let gate = Arc::new(Gate(never, asked.clone()));
    let (_provider, _dir, host, mut updates) = with_tools(code, gate).await;
    asked.notified().await;

    let cancel = Close::new("turn".into(), Outcome::Cancelled);
    host.act(SESSION, Action::Close(cancel)).await.unwrap();
    assert_eq!(closed(&mut updates, MCP).await.0, Outcome::Cancelled);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_script_waiting_on_a_client_finishes_after_a_restart() {
    let code = "const said = await tools.ask({ question: 'Go on?' });\nreturn 'asked: ' + said;";
    let provider = serve(runs(code)).await;
    let dir = tempdir().unwrap();
    let catalog = coding(&provider.url, CodeMode::default(), false, vec![]);
    let first = host(dir.path(), catalog.clone());
    let ask = json!({"name": "ask", "input_schema": {"type": "object"}});
    let request = json!({"content": "Go.", "config": {"tools": [ask]}});
    let mut updates = turn_in(&first, SESSION, "default", request).await;
    let asked: CallId = until(&mut updates, |event| match event {
        Event::CallOpened { call, body, .. } if call.kind == CLIENT => {
            assert_eq!(body["arguments"], json!({"question": "Go on?"}));
            Some(call.id)
        }
        _ => None,
    })
    .await;

    let host = host(dir.path(), catalog);
    let mut updates = host.subscribe(SESSION, 0).await.unwrap();
    let yes = Close {
        body: Some(json!("Yes.")),
        ..Close::new(asked, Outcome::Ok)
    };
    host.apply(SESSION, &"main".into(), Command::Act(Action::Close(yes)))
        .await
        .unwrap();

    assert_eq!(ended(&mut updates, "turn").await.0, Outcome::Ok);
    assert_eq!(told(&provider), "Script finished.\nReturned:\nasked: Yes.");
}

/// The default worker, but each MCP tool call and subagent is first an
/// interrupt that asks about it, and is made once that closes `ok`.
struct Asks(Worker);

#[async_trait]
impl Executor for Asks {
    async fn run(&self, run: Run) -> Command {
        command(&run, self.decide(&run).await)
    }
}

impl Asks {
    async fn decide(&self, run: &Run) -> Result<Actions, String> {
        let turn = Turn::read(run).await?;
        let mut actions = self.0.decide(run).await?;
        let approved = |id: &str| {
            let asked = format!("ask-{id}");
            let mut finished = turn.finished.iter();
            finished.any(|closed| closed.call.id.0 == asked && closed.outcome == Outcome::Ok)
        };
        for action in &mut actions.list {
            if let Action::Call(call) = action
                && (call.kind == MCP || call.kind == BRANCH)
                && call.body.get("tool_call_id").is_some()
                && !approved(&call.id.0)
            {
                call.id = CallId(format!("ask-{}", call.id.0));
                call.kind = INTERRUPT.into();
                call.branch = run.call.branch.clone();
            }
        }
        Ok(actions)
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_worker_asks_before_each_call_a_script_makes_and_makes_only_those_allowed() {
    let code = "const [a] = await tools.disk.read({ path: 'a' });
let b;
try { b = await tools.disk.read({ path: 'b' }); } catch (e) { b = e.message; }
return [a, b];";
    let provider = serve(runs(code)).await;
    let dir = tempdir().unwrap();
    let files = vec![("disk", McpServer::new(&mcp::serve().await))];
    let catalog = coding(&provider.url, CodeMode::default(), false, files);
    let host = host_with(dir.path(), catalog, |t| Arc::new(Asks(Worker(t))), vec![]);
    let mut updates = turn_in(&host, SESSION, "default", json!("Go.")).await;

    for (path, outcome) in [("a", Outcome::Ok), ("b", Outcome::Error)] {
        let asked: CallId = until(&mut updates, |event| match event {
            Event::CallOpened { call, body, .. } if call.kind == INTERRUPT => {
                assert_eq!(body["arguments"]["path"], path);
                Some(call.id)
            }
            _ => None,
        })
        .await;
        let answer = Close {
            body: Some(json!({"message": "No."})),
            ..Close::new(asked, outcome)
        };
        host.apply(SESSION, &"main".into(), Command::Act(Action::Close(answer)))
            .await
            .unwrap();
    }

    assert_eq!(closed(&mut updates, BRANCH).await.0, Outcome::Ok);
    assert_eq!(
        told(&provider),
        "Script finished.\nReturned:\n[\"contents of a\",\"No.\"]"
    );
    let events = host
        .events(SESSION, 0, substructure::Position::MAX, None)
        .await
        .unwrap();
    let made = |event: &&Event| {
        matches!(event, Event::CallOpened { call, body, .. }
            if call.kind == MCP && body.get("method").is_none())
    };
    assert_eq!(events.iter().filter(made).count(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_subagent_a_worker_holds_back_is_forked_once() {
    let code = "return await Promise.all([tools.disk.ls({ path: 'a' }), \
                tools.subagent({ agent: 'researcher', task: 'Find.' })]);";
    let provider = serve(vec![
        asks(&[tool_use(0, "t1", RUN_CODE, json!({ "code": code }))]),
        answer("Two papers."),
        answer("Done."),
    ])
    .await;
    let dir = tempdir().unwrap();
    let researcher = Subagent {
        name: "researcher".into(),
        description: "Finds sources.".into(),
        agent: Some("researcher".into()),
        config: None,
    };
    let lead = Agent {
        mcp: Some(vec!["disk".into()]),
        codemode: Some(CodeMode::default()),
        subagents: Some(vec![researcher]),
        ..support::agent(LEAD)
    };
    let agents = vec![("default", lead), ("researcher", support::agent(LEAD))];
    let files = vec![("disk", McpServer::new(&mcp::serve().await))];
    let catalog = Arc::new(manifest(&provider.url, agents, files));
    let host = host_with(dir.path(), catalog, |t| Arc::new(Asks(Worker(t))), vec![]);
    let mut updates = turn_in(&host, SESSION, "default", json!("Go.")).await;

    let mut asked = Vec::new();
    while asked.len() < 2 {
        let id: CallId = until(&mut updates, |event| match event {
            Event::CallOpened { call, .. } if call.kind == INTERRUPT => Some(call.id),
            _ => None,
        })
        .await;
        asked.push(id);
    }
    // The listing first, so a decision proposes the subagent again.
    asked.sort_by_key(|id| id.0.ends_with("/2"));
    for id in asked {
        let yes = Command::Act(Action::Close(Close::new(id.clone(), Outcome::Ok)));
        host.apply(SESSION, &"main".into(), yes).await.unwrap();
        until(&mut updates, |event| match event {
            Event::CallClosed { call, .. } if call.id.0 == id.0["ask-".len()..] => Some(()),
            _ => None,
        })
        .await;
    }

    assert_eq!(closed(&mut updates, BRANCH).await.0, Outcome::Ok);
    assert_eq!(
        told(&provider),
        "Script finished.\nReturned:\n[\"a/a\",\"Two papers.\"]"
    );
    let events = host
        .events(SESSION, 0, substructure::Position::MAX, None)
        .await
        .unwrap();
    let forks: Vec<&BranchName> = events
        .iter()
        .filter_map(|event| match event {
            Event::BranchForked {
                branch,
                by: Some(_),
                ..
            } => Some(branch),
            _ => None,
        })
        .collect();
    assert_eq!(forks.len(), 1, "{forks:?}");
    assert!(forks[0].0.ends_with("/t1/2"), "{forks:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_script_shows_only_the_files_its_calls_gave_it() {
    let made_up = "f".repeat(64);
    let code = format!(
        "const [said, image] = await tools.disk.read({{ path: 'a' }});
        return [said, image, {{ type: 'blob', hash: '{made_up}', mime: 'image/png', size: 1 }}];"
    );
    let provider = serve(runs(&code)).await;
    let dir = tempdir().unwrap();
    let files = vec![("disk", McpServer::new(&mcp::serve().await))];
    let catalog = coding(&provider.url, CodeMode::default(), false, files);
    let host = host(dir.path(), catalog);
    let mut updates = turn_in(&host, SESSION, "default", json!("Go.")).await;
    assert_eq!(closed(&mut updates, BRANCH).await.0, Outcome::Ok);
    let sent = provider.sent()[1]["messages"][2]["content"][0].clone();
    let content = sent["content"].as_array().unwrap();
    let types: Vec<&Value> = content.iter().map(|block| &block["type"]).collect();
    assert_eq!(types, ["text", "image", "text"]);
    assert!(
        content[0]["text"]
            .as_str()
            .unwrap()
            .contains("contents of a")
    );
    assert_eq!(content[1]["source"]["data"], "iVBORw0KGgo=");
    let named = content[2]["text"].as_str().unwrap();
    assert!(
        named.starts_with("The file above is results/run_code.png"),
        "{named}"
    );
}

#[test]
fn tools_are_declared_in_a_tenth_of_the_models_context_and_named_past_it() {
    let tools: Vec<Value> = (100..200)
        .map(|n| {
            json!({
                "name": format!("t{n}"), "description": "x".repeat(400), "kind": CLIENT,
                "input_schema": {"type": "object"},
            })
        })
        .collect();
    let named = |limits: Value| {
        let patch = json!({
            "llm": "claude", "model": LEAD, "codemode": {}, "tools": tools, "limits": limits,
        });
        let config = Config::from_patch(&patch).unwrap();
        config.offered()[0].description.matches("tools.t1").count()
    };
    assert_eq!(named(json!({"context": 1_000_000})), 0);
    let (small, unknown) = (named(json!({"context": 50_000})), named(json!({})));
    assert!(
        0 < small && small < unknown && unknown < 100,
        "{small} {unknown}"
    );
}

#[test]
fn a_tool_with_no_room_is_named_and_the_smaller_ones_after_it_are_declared() {
    let tool = |name: &str, size: usize| {
        json!({
            "name": name, "description": "x".repeat(size), "kind": CLIENT,
            "input_schema": {"type": "object"},
        })
    };
    let patch = json!({
        "llm": "claude", "model": LEAD, "codemode": {}, "limits": {"context": 10_000},
        "tools": [tool("a", 10), tool("b", 5_000), tool("c", 10)],
    });
    let config = Config::from_patch(&patch).unwrap();
    let description = config.offered()[0].description.clone();
    assert!(description.contains("  c(input: "), "{description}");
    assert!(!description.contains("  b(input: "), "{description}");
    assert!(
        description.ends_with("never guess their input: tools.b."),
        "{description}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_search_finds_tools_by_name_without_their_server() {
    let code = "return await tools.tool_search({ query: 'read, disk.ls' });";
    let said = ran(code, CodeMode::default()).await;
    assert!(
        said.contains(" read(input") && said.contains(" ls(input"),
        "{said}"
    );
    let said = ran(&code.replace(", disk.ls", ""), CodeMode::default()).await;
    assert!(
        said.contains(" read(input") && !said.contains(" ls(input"),
        "{said}"
    );
}
