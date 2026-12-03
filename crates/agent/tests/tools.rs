mod support;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use actor_host::{Host, Update, Updates};
use serde_json::{Value, json};
use substructure::{Action, BRANCH, CallId, Close, Command, Event, Outcome};
use substructure_agent::{
    Agent, CLIENT, Catalog, Llm, MCP, Manifest, McpServer, ModelCall, Provider, Role, Settings,
    State, Target, Worker, render,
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
async fn a_servers_tools_are_filtered_and_prefixed_and_a_clash_fails() {
    let one = McpServer {
        include: vec!["a".into(), "b".into()],
        exclude: vec!["b".into()],
        prefix: Some("one_".into()),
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

    let tools = toolbox.tools("one").await.unwrap();
    assert_eq!(tools.len(), 1);
    assert_eq!(
        (tools[0].name.as_str(), tools[0].original.as_deref()),
        ("one_a", Some("a"))
    );
    assert!(settings(&["one", "two"]).await.is_ok());
    let clash = settings(&["two", "three"]).await;
    assert_eq!(clash, Err("three and two both offer tool a".into()));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_prefixed_tool_reaches_its_server_under_its_own_name() {
    let provider = serve(vec![
        asks(&[tool_use(0, "t1", "one_a", json!({}))]),
        answer("Done."),
    ])
    .await;
    let one = McpServer {
        prefix: Some("one_".into()),
        ..server(&["a"], None).await
    };
    let catalog = catalog(&provider.url, agent("m", &["one"]), vec![("one", one)]);
    let dir = tempdir().unwrap();
    let host = host_on(dir.path(), catalog);

    let mut updates = turn_in(&host, SESSION, "default", json!("Go.")).await;
    let (outcome, _) = closed(&mut updates, MCP).await;

    assert_eq!(outcome, Outcome::Ok);
    assert_eq!(closed(&mut updates, BRANCH).await.0, Outcome::Ok);
    assert_eq!(tools(&provider.sent()[0]), ["one_a"]);
    let path = path(&host, SESSION).await;
    let result = path.iter().find(|m| m.role == Role::Tool).unwrap();
    assert!(!result.error, "{result:?}");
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

    let system = toolbox.system(&agent("m", &["two", "three", "one"])).await;
    let listed = "You help.\n\nMCP servers:\n- one: Files.\n- two: Talks to GitHub.";
    assert_eq!(system.unwrap(), listed);
    let bare = Agent {
        system: String::new(),
        ..agent("m", &["three"])
    };
    assert_eq!(toolbox.system(&bare).await.unwrap(), "");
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
        asks(&[tool_use(0, "t2", "alpha", json!({}))]),
        answer("Done."),
    ])
    .await;
    let deferring = Agent {
        defer: vec!["one".into()],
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
    let offered = sent[0]["tools"].as_array().unwrap();
    let names = tools(&sent[0]);
    assert_eq!(names, ["alpha", "gamma", "tool_search", "zeta"]);
    let deferred = offered.iter().map(|tool| tool["defer_loading"] == true);
    assert_eq!(deferred.collect::<Vec<_>>(), [true, false, false, true]);
    let cached = offered
        .iter()
        .map(|tool| tool.get("cache_control").is_some());
    assert_eq!(cached.collect::<Vec<_>>(), [false, false, true, false]);
    let result = last_block(&sent[1]);
    assert_eq!(result["type"], "tool_result");
    let found = json!([
        {"type": "text", "text": "Found: alpha."},
        {"type": "tool_reference", "tool_name": "alpha"},
    ]);
    assert_eq!(strip(&result["content"]), found);
    let requests = provider.requests.lock().unwrap().clone();
    assert_extends(&requests[1], &requests[0]);
    assert_extends(&requests[2], &requests[1]);
    let path = path(&host, SESSION).await;
    let ran = path.iter().filter(|m| m.role == Role::Tool).nth(1).unwrap();
    assert!(!ran.error, "{ran:?}");
}

fn strip(content: &Value) -> Value {
    let mut content = content.clone();
    for block in content.as_array_mut().unwrap() {
        block.as_object_mut().unwrap().remove("cache_control");
    }
    content
}

#[tokio::test(flavor = "multi_thread")]
async fn where_deferral_is_not_taken_every_tool_is_sent_and_there_is_no_search() {
    let servers = vec![("one", server(&["alpha"], None).await)];
    let gpt = Agent {
        llm: "gpt".into(),
        model: "gpt-5.1".into(),
        ..agent("", &[])
    };
    let catalog = catalog("http://127.0.0.1:1/v1", agent("m", &[]), servers);
    let openai = llm(Provider::Openai, "http://127.0.0.1:1/v1");
    catalog.0.lock().unwrap().llms.insert("gpt".into(), openai);
    let dir = tempdir().unwrap();
    let blobs = support::host::blobs(dir.path());
    let worker = Worker(toolbox(catalog.clone(), blobs.clone()));
    let rendered = async |agent: Agent| {
        let deferring = Agent {
            mcp: vec!["one".into()],
            defer: vec!["one".into()],
            ..agent
        };
        let mut state = State::default();
        let (call, _) = worker
            .model_call(&deferring, &mut state, "s")
            .await
            .unwrap();
        request(&catalog, &blobs, &call).await
    };

    for agent in [agent("claude-opus-4-1", &[]), gpt] {
        let request = rendered(agent).await;
        assert_eq!(request["tools"].as_array().unwrap().len(), 1, "{request}");
        assert!(!request.to_string().contains("defer_loading"), "{request}");
        assert!(!request.to_string().contains("tool_search"), "{request}");
    }
    let opus = rendered(agent("claude-opus-5-5", &[])).await;
    assert_eq!(tools(&opus), ["alpha", "tool_search"]);
}

/// The request `call` makes from a path of one message.
async fn request(
    catalog: &Arc<Changing>,
    blobs: &Arc<dyn actor_host::Blobs>,
    call: &ModelCall,
) -> Value {
    let llm: Llm = catalog.llm(&call.llm).await.unwrap().unwrap();
    let stored = blobs.get(&call.settings).await.unwrap().unwrap();
    let settings: Settings = serde_json::from_slice(&stored).unwrap();
    let profile = llm.profile(&call.model);
    let target = Target::new(&llm, &profile, &settings, String::new());
    let path = [substructure_agent::Message::user("Hi.")];
    let bytes = render(&path, call, &settings, &target, &Default::default()).unwrap();
    serde_json::from_slice(&bytes).unwrap()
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
