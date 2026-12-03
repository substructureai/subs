mod support;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use actor_host::{Host, Update, Updates};
use serde_json::{Value, json};
use substructure::{Action, BRANCH, CallId, Close, Command, Event, Outcome};
use substructure_agent::{
    Agent, CLIENT, Catalog, Manifest, McpServer, Provider, Role, State, Worker,
};
use support::host::{
    SESSION, answer, asks, closed, host_with, next, path, send, tool_use, toolbox, turn_in,
};
use support::provider::serve;
use support::{Changing, assert_extends, llm, mcp, tools};
use tempfile::tempdir;

fn host_on(dir: &std::path::Path, catalog: Arc<dyn Catalog>) -> Arc<Host> {
    host_with(dir, catalog, |toolbox| Arc::new(Worker(toolbox)), vec![])
}

/// Agent `default` on `model` of Anthropic block `claude` at `url`, with
/// MCP servers `servers`, whose settings may change.
fn catalog(url: &str, agent: Agent, servers: Vec<(&str, McpServer)>) -> Arc<Changing> {
    let servers = servers
        .into_iter()
        .map(|(name, server)| (name.into(), server));
    let manifest = Manifest {
        agents: HashMap::from([("default".into(), agent)]),
        llms: HashMap::from([("claude".into(), llm(Provider::Anthropic, url))]),
        mcp: servers.collect(),
        ..Manifest::default()
    };
    Arc::new(Changing(Mutex::new(manifest)))
}

fn agent(model: &str, mcp: &[&str]) -> Agent {
    Agent {
        system: "You help.".into(),
        mcp: mcp.iter().map(|name| name.to_string()).collect(),
        ..Agent::new("claude", model)
    }
}

async fn server(names: &[&str], instructions: Option<&str>) -> McpServer {
    let names = names.iter().map(|name| name.to_string()).collect();
    McpServer::new(&mcp::serve_saying(names, instructions).await)
}

async fn ask(host: &Arc<Host>, updates: &mut Updates, id: &str, text: &str) {
    send(host, SESSION, id, json!(text)).await;
    assert_eq!(closed(updates, BRANCH).await.0, Outcome::Ok);
}

/// The last block of a request's last turn.
fn last_block(request: &Value) -> &Value {
    let turn = request["messages"].as_array().unwrap().last().unwrap();
    turn["content"].as_array().unwrap().last().unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_servers_tools_are_filtered_and_a_clash_fails() {
    let one = McpServer {
        include: vec!["a".into(), "b".into()],
        exclude: vec!["b".into()],
        ..server(&["a", "b", "c"], None).await
    };
    let servers = vec![
        ("one", one),
        ("two", server(&["a"], None).await),
        ("three", server(&["a"], None).await),
    ];
    let catalog = catalog("http://127.0.0.1:1/v1", agent("m", &[]), servers);
    let dir = tempdir().unwrap();
    let toolbox = toolbox(catalog, support::host::blobs(dir.path()));
    let settings = async |mcp: &[&str]| {
        let agent = agent("m", mcp);
        let limits = toolbox.limits(&agent).await?;
        toolbox.settings(&agent, &limits).await
    };

    let (tools, _) = toolbox.server("one").await.unwrap();
    let names: Vec<&str> = tools.iter().map(|tool| tool.name.as_str()).collect();
    assert_eq!(names, ["a"]);
    assert!(settings(&["one"]).await.is_ok());
    let clash = settings(&["two", "three"]).await;
    assert_eq!(clash, Err("three and two both offer tool a".into()));
}

#[tokio::test(flavor = "multi_thread")]
async fn the_system_text_says_what_each_server_is_for() {
    let described = McpServer {
        description: Some("Files.".into()),
        ..server(&["a"], Some("Not this.")).await
    };
    let servers = vec![
        ("one", described),
        ("two", server(&["b"], Some("Talks to GitHub.")).await),
        ("three", server(&["c"], None).await),
    ];
    let catalog = catalog("http://127.0.0.1:1/v1", agent("m", &[]), servers);
    let dir = tempdir().unwrap();
    let toolbox = toolbox(catalog, support::host::blobs(dir.path()));
    let settings = async |agent: Agent| {
        let limits = toolbox.limits(&agent).await.unwrap();
        toolbox.settings(&agent, &limits).await.unwrap()
    };

    let listed = settings(agent("m", &["two", "three", "one"])).await;
    assert_eq!(listed.system, "You help.");
    let servers = "MCP servers:\n- one: Files.\n- two: Talks to GitHub.";
    assert_eq!(listed.servers, servers);
    assert_eq!(listed.system_text(), format!("You help.\n\n{servers}"));
    let bare = Agent {
        system: String::new(),
        ..agent("m", &["three"])
    };
    assert_eq!(settings(bare).await.system_text(), "");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_branch_keeps_what_its_servers_said_when_it_started() {
    let provider = serve(vec![answer("One."), answer("Two."), answer("New.")]).await;
    let before = server(&["a"], Some("First.")).await;
    let catalog = catalog(&provider.url, agent("m", &["one"]), vec![("one", before)]);
    let dir = tempdir().unwrap();
    let host = host_on(dir.path(), catalog.clone());
    let mut updates = turn_in(&host, SESSION, "default", json!("One?")).await;
    assert_eq!(closed(&mut updates, BRANCH).await.0, Outcome::Ok);
    let after = server(&["a"], Some("Second.")).await;
    catalog.0.lock().unwrap().mcp.insert("one".into(), after);

    ask(&host, &mut updates, "two", "Two?").await;
    let mut fresh = turn_in(&host, "fresh", "default", json!("New?")).await;
    assert_eq!(closed(&mut fresh, BRANCH).await.0, Outcome::Ok);

    let sent = provider.sent();
    let system = |at: usize| sent[at]["system"][0]["text"].as_str().unwrap().to_owned();
    assert!(system(0).ends_with("- one: First."), "{}", system(0));
    assert_eq!(system(1), system(0));
    assert!(system(2).ends_with("- one: Second."), "{}", system(2));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_deferred_tool_is_found_by_a_search_and_the_prefix_only_grows() {
    let provider = serve(vec![
        asks(&[tool_use(0, "t1", "tool_search", json!({"query": "alpha"}))]),
        asks(&[tool_use(
            0,
            "t2",
            "call_tool",
            json!({"name": "alpha", "arguments": {}}),
        )]),
        answer("Done."),
    ])
    .await;
    let deferring = Agent {
        defer: true,
        ..agent("claude-opus-5-5", &["one", "two"])
    };
    let servers = vec![
        ("one", server(&["alpha", "zeta"], None).await),
        ("two", server(&["gamma"], None).await),
    ];
    let catalog = catalog(&provider.url, deferring, servers);
    let dir = tempdir().unwrap();
    let host = host_on(dir.path(), catalog);

    let mut updates = turn_in(&host, SESSION, "default", json!("Go.")).await;
    assert_eq!(closed(&mut updates, BRANCH).await.0, Outcome::Ok);

    let sent = provider.sent();
    assert_eq!(tools(&sent[0]), ["call_tool", "tool_search"]);
    assert!(!sent[0].to_string().contains("gamma"), "{}", sent[0]);
    let result = last_block(&sent[1]);
    assert_eq!(result["type"], "tool_result");
    let alpha = r#"{"description":"Does alpha.","input_schema":{"type":"object"},"name":"alpha"}"#;
    let found = format!("Found tools, to call with call_tool:\n{alpha}");
    assert_eq!(result["content"][0]["text"], found);
    let requests = provider.requests.lock().unwrap().clone();
    assert_extends(&requests[1], &requests[0]);
    assert_extends(&requests[2], &requests[1]);
    let path = path(&host, SESSION).await;
    let ran = path.iter().filter(|m| m.role == Role::Tool).nth(1).unwrap();
    assert!(!ran.error, "{ran:?}");
}

/// Waits for a call of `kind` to open, and gives its id and body.
async fn opened(updates: &mut Updates, kind: &str) -> (CallId, Value) {
    loop {
        if let Update::Event { event, .. } = next(updates).await
            && let Event::CallOpened { call, body, .. } = *event
            && call.kind == kind
        {
            return (call.id, body);
        }
    }
}

async fn act(host: &Arc<Host>, close: Close) {
    let close = Command::Act(Action::Close(close));
    host.apply(SESSION, &"main".into(), close).await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_clients_tool_waits_for_the_client_to_close_it() {
    let look = || asks(&[tool_use(0, "t1", "screen", json!({"zoom": 2}))]);
    let provider = serve(vec![look(), answer("A cat."), look()]).await;
    let catalog = catalog(&provider.url, agent("m", &[]), vec![]);
    let dir = tempdir().unwrap();
    let host = host_on(dir.path(), catalog);
    let offered = json!({"config": {"tools": [{
        "name": "screen",
        "description": "What is on the user's screen.",
        "input_schema": {"type": "object", "properties": {"zoom": {"type": "integer"}}},
    }]}});
    let mut updates = turn_in(&host, SESSION, "default", offered).await;
    assert_eq!(closed(&mut updates, BRANCH).await.0, Outcome::Ok);

    send(&host, SESSION, "look", json!("What's there?")).await;
    let (id, body) = opened(&mut updates, CLIENT).await;
    assert_eq!(body["name"], "screen");
    assert_eq!(body["arguments"], json!({"zoom": 2}));
    tokio::time::sleep(Duration::from_millis(200)).await;
    let main = host.branch(SESSION, &"main".into()).await.unwrap().unwrap();
    assert!(main.open.iter().any(|call| call.id == id));
    assert_eq!(provider.sent().len(), 1);
    let seen = Close {
        body: Some(json!("A cat on a mat.")),
        ..Close::new(id, Outcome::Ok)
    };
    act(&host, seen).await;
    assert_eq!(closed(&mut updates, BRANCH).await.0, Outcome::Ok);
    let sent = provider.sent();
    assert_eq!(tools(&sent[0]), ["screen"]);
    let result = last_block(&sent[1]);
    assert_eq!(result["content"][0]["text"], "A cat on a mat.");

    send(&host, SESSION, "again", json!("And now?")).await;
    opened(&mut updates, CLIENT).await;
    act(&host, Close::new("again".into(), Outcome::Cancelled)).await;
    assert_eq!(closed(&mut updates, CLIENT).await.0, Outcome::Cancelled);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_tool_result_from_outside_holds_only_text_and_files() {
    let provider = serve(vec![
        asks(&[tool_use(0, "t1", "screen", json!({}))]),
        answer("Done."),
    ])
    .await;
    let catalog = catalog(&provider.url, agent("m", &[]), vec![]);
    let dir = tempdir().unwrap();
    let host = host_on(dir.path(), catalog);
    let offered =
        json!({"config": {"tools": [{"name": "screen", "input_schema": {"type": "object"}}]}});
    let mut updates = turn_in(&host, SESSION, "default", offered).await;
    assert_eq!(closed(&mut updates, BRANCH).await.0, Outcome::Ok);

    send(&host, SESSION, "look", json!("Look.")).await;
    let (id, _) = opened(&mut updates, CLIENT).await;
    let changes = json!([{"type": "tool_call", "id": "t9", "name": "screen", "arguments": "{}"}]);
    let close = Close {
        body: Some(changes),
        ..Close::new(id, Outcome::Ok)
    };
    act(&host, close).await;

    assert_eq!(closed(&mut updates, BRANCH).await.0, Outcome::Ok);
    let result = last_block(&provider.sent()[1]).clone();
    assert_eq!(result["is_error"], true);
    let refused = "a tool result holds only text and files, not tool_call";
    assert_eq!(result["content"][0]["text"], refused);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_system_change_keeps_the_servers_the_branch_started_with() {
    let servers = vec![
        ("one", server(&["a"], Some("One.")).await),
        ("two", server(&["b"], Some("Two.")).await),
    ];
    let start = agent("claude-opus-5-5", &["one"]);
    let catalog = catalog("http://127.0.0.1:1", start.clone(), servers);
    let dir = tempdir().unwrap();
    let worker = Worker(toolbox(catalog.clone(), support::host::blobs(dir.path())));
    let mut state = State::default();
    worker.model_call(&start, &mut state, "s").await.unwrap();

    let edited = agent("claude-opus-5-5", &["one", "two"]);
    catalog
        .0
        .lock()
        .unwrap()
        .agents
        .insert("default".into(), edited);
    let change = json!({"system": "New."});
    worker
        .configure("default", &mut state, &change)
        .await
        .unwrap();

    let settings = worker
        .0
        .load(state.settings.as_ref().unwrap())
        .await
        .unwrap();
    assert!(settings.tool("b").is_none());
    assert_eq!(settings.system_text(), "New.\n\nMCP servers:\n- one: One.");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_name_that_matches_nothing_fails() {
    let refused = async |server: McpServer| {
        let agent = agent("claude-opus-5-5", &["one"]);
        let catalog = catalog("http://127.0.0.1:1", agent.clone(), vec![("one", server)]);
        let dir = tempdir().unwrap();
        let worker = Worker(toolbox(catalog, support::host::blobs(dir.path())));
        let made = worker.model_call(&agent, &mut State::default(), "s").await;
        made.err().unwrap()
    };

    let include = McpServer {
        include: vec!["serach".into()],
        ..server(&["search"], None).await
    };
    let reason = refused(include).await;
    assert_eq!(reason, "[mcp.one] include: no tool is named serach");
    let exclude = McpServer {
        exclude: vec!["delte".into()],
        ..server(&["delete"], None).await
    };
    let reason = refused(exclude).await;
    assert_eq!(reason, "[mcp.one] exclude: no tool is named delte");
}

/// Client tools `names`, as a config offers them.
fn offering(names: &[&str]) -> Value {
    let tools: Vec<Value> = names
        .iter()
        .map(|name| json!({"name": name, "input_schema": {"type": "object"}}))
        .collect();
    json!({ "tools": tools })
}

#[tokio::test(flavor = "multi_thread")]
async fn a_tools_change_defers_as_at_the_first_call() {
    let deferring = Agent {
        defer: true,
        ..agent("claude-opus-5-5", &[])
    };
    let catalog = catalog("http://127.0.0.1:1", deferring.clone(), vec![]);
    let dir = tempdir().unwrap();
    let worker = Worker(toolbox(catalog, support::host::blobs(dir.path())));
    let mut state = State::default();
    let first = offering(&["shot"]);
    worker
        .configure("default", &mut state, &first)
        .await
        .unwrap();
    worker
        .model_call(&deferring, &mut state, "s")
        .await
        .unwrap();

    let more = offering(&["shot", "screen"]);
    worker
        .configure("default", &mut state, &more)
        .await
        .unwrap();

    let settings = worker
        .0
        .load(state.settings.as_ref().unwrap())
        .await
        .unwrap();
    let mut deferred: Vec<(&str, bool)> = (settings.tools.iter())
        .map(|tool| (tool.name.as_str(), tool.defer))
        .collect();
    deferred.sort();
    let expected = [
        ("call_tool", false),
        ("screen", true),
        ("shot", true),
        ("tool_search", false),
    ];
    assert_eq!(deferred, expected);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_clients_tools_outlast_a_compaction_and_a_fork_of_its_agent() {
    let catalog = catalog("http://127.0.0.1:1", agent("m", &[]), vec![]);
    let dir = tempdir().unwrap();
    let worker = Worker(toolbox(catalog, support::host::blobs(dir.path())));
    let mut parent = State::default();
    worker
        .configure("default", &mut parent, &offering(&["screen"]))
        .await
        .unwrap();
    worker
        .model_call(&agent("m", &[]), &mut parent, "s")
        .await
        .unwrap();

    let mut compacted = State {
        settings: parent.settings.clone(),
        config: parent.config.clone(),
        ..State::default()
    };
    let (call, _) = worker
        .model_call(&agent("m", &[]), &mut compacted, "s")
        .await
        .unwrap();

    let settings = worker.0.load(&call.settings).await.unwrap();
    assert_eq!(settings.tool("screen").unwrap().kind, CLIENT);
}
