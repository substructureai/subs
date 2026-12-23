mod support;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::http::{HeaderMap, StatusCode, header};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{Value, json};
use substructure::{Action, BRANCH, CallId, Close, Command, Event, Outcome};
use substructure_agent::{Agent, CALL_TOOL, CLIENT, Config, FILES, McpServer, Message, Role};
use substructure_host::{Host, Updates};
use substructure_volumes_mcp::ABOUT;
use support::host::{
    SESSION, answer, ask, asks, closed, host, path, send, started, tool_use, turn_in, until,
};
use support::provider::serve;
use support::{Changing, assert_extends, listen, manifest, mcp, system_of, tools};
use tempfile::tempdir;

/// Agent `default` on Anthropic block `claude` at `url`, with MCP servers
/// `servers`, whose settings may change.
fn catalog(url: &str, agent: Agent, servers: Vec<(&str, McpServer)>) -> Arc<Changing> {
    Changing::new(manifest(url, vec![("default", agent)], servers))
}

fn agent(model: &str, mcp: &[&str]) -> Agent {
    Agent {
        system: Some("You help.".into()),
        mcp: Some(mcp.iter().map(|name| name.to_string()).collect()),
        ..Agent::new("claude", model)
    }
}

async fn server(names: &[&str], instructions: Option<&str>) -> McpServer {
    let names = names.iter().map(|name| name.to_string()).collect();
    McpServer::new(&mcp::serve_saying(names, instructions).await)
}

/// The last block of a request's last turn.
fn last_block(request: &Value) -> &Value {
    let turn = request["messages"].as_array().unwrap().last().unwrap();
    turn["content"].as_array().unwrap().last().unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_server_offers_all_its_tools_and_a_clash_fails() {
    let servers = vec![
        ("one", server(&["a", "b", "c"], None).await),
        ("two", server(&["a"], None).await),
        ("three", server(&["a"], None).await),
    ];
    let catalog = catalog("http://127.0.0.1:1/v1", agent("m", &[]), servers);
    let config = async |mcp: &[&str]| config_of(&catalog, agent("m", mcp)).await;

    let one = config(&["one"]).await.unwrap();
    let names = support::named(&one.tools);
    assert_eq!(names, ["a", "b", "c"]);
    let clash = config(&["two", "three"]).await;
    assert_eq!(clash, Err("three and two both offer tool a".into()));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_tool_keeps_the_hints_its_server_gave_and_the_model_is_not_sent_them() {
    let servers = vec![("disk", McpServer::new(&mcp::serve().await))];
    let catalog = catalog("http://127.0.0.1:1/v1", agent("m", &["disk"]), servers);
    let config = read(catalog).await.unwrap();

    let hints: Vec<_> = config
        .tools
        .iter()
        .filter(|tool| tool.server.as_deref() != Some(FILES))
        .map(|tool| (tool.name.as_str(), tool.annotations.clone()))
        .collect();
    assert_eq!(
        hints,
        [("ls", Some(json!({"readOnlyHint": true}))), ("read", None)]
    );
    let ls = config.tools.iter().find(|tool| tool.name == "ls").unwrap();
    let seen =
        json!({"name": "ls", "description": "List a directory", "input_schema": ls.input_schema});
    assert_eq!(ls.seen(), seen);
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
    let settings = async |agent: Agent| config_of(&catalog, agent).await.unwrap();

    let listed = settings(agent("m", &["two", "three", "one"])).await;
    assert_eq!(listed.system, "You help.");
    let files = format!("- files: {ABOUT}");
    let servers = format!("MCP servers:\n- one: Files.\n- two: Talks to GitHub.\n{files}");
    assert_eq!(listed.servers, servers);
    assert_eq!(listed.system_text(), format!("You help.\n\n{servers}"));
    let bare = Agent {
        system: None,
        ..agent("m", &["three"])
    };
    assert_eq!(
        settings(bare).await.system_text(),
        format!("MCP servers:\n{files}")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_branch_keeps_what_its_servers_said_when_it_started() {
    let provider = serve(vec![answer("One."), answer("Two."), answer("New.")]).await;
    let before = server(&["a"], Some("First.")).await;
    let catalog = catalog(&provider.url, agent("m", &["one"]), vec![("one", before)]);
    let dir = tempdir().unwrap();
    let host = host(dir.path(), catalog.clone());
    let mut updates = turn_in(&host, SESSION, "default", json!("One?")).await;
    assert_eq!(closed(&mut updates, BRANCH).await.0, Outcome::Ok);
    let after = server(&["a"], Some("Second.")).await;
    catalog
        .manifest
        .lock()
        .unwrap()
        .mcp
        .insert("one".into(), after);

    ask(&host, &mut updates, "two", "Two?").await;
    let mut fresh = turn_in(&host, "fresh", "default", json!("New?")).await;
    assert_eq!(closed(&mut fresh, BRANCH).await.0, Outcome::Ok);

    let sent = provider.sent();
    let system = |at: usize| system_of(&sent[at]);
    assert!(system(0).contains("- one: First.\n"), "{}", system(0));
    assert_eq!(system(1), system(0));
    assert!(system(2).contains("- one: Second.\n"), "{}", system(2));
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
        defer: Some(true),
        ..agent("claude-opus-5-5", &["one", "two"])
    };
    let servers = vec![
        ("one", server(&["alpha", "zeta"], None).await),
        ("two", server(&["gamma"], None).await),
    ];
    let catalog = catalog(&provider.url, deferring, servers);
    let dir = tempdir().unwrap();
    let host = host(dir.path(), catalog);

    let mut updates = turn_in(&host, SESSION, "default", json!("Go.")).await;
    assert_eq!(closed(&mut updates, BRANCH).await.0, Outcome::Ok);

    let sent = provider.sent();
    assert_eq!(tools(&sent[0]), ["call_tool", "tool_search"]);
    assert!(!sent[0].to_string().contains("gamma"), "{}", sent[0]);
    let result = last_block(&sent[1]);
    assert_eq!(result["type"], "tool_result");
    let alpha = r#"{"description":"Does alpha.","input_schema":{"type":"object"},"name":"alpha"}"#;
    let found = format!("Found tools:\n{alpha}");
    assert_eq!(result["content"][0]["text"], found);
    let requests = provider.requests.lock().unwrap().clone();
    assert_extends(&requests[1], &requests[0]);
    let events = host
        .events(SESSION, 0, substructure::Position::MAX, None)
        .await
        .unwrap();
    let search = events.iter().find_map(|event| match event {
        Event::CallOpened { call, body, .. } if call.kind == "tool_search" => {
            Some((call.id.clone(), body.clone()))
        }
        _ => None,
    });
    let (search, body) = search.unwrap();
    assert_eq!(body["tool_call_id"], "t1");
    assert_eq!(body["arguments"], json!({"query": "alpha"}));
    let closed = events.iter().find_map(|event| match event {
        Event::CallClosed {
            call,
            outcome,
            body,
            ..
        } if call.id == search => Some((*outcome, body.clone())),
        _ => None,
    });
    let (outcome, body) = closed.unwrap();
    assert_eq!(outcome, Outcome::Ok);
    assert_eq!(body.unwrap()[0]["text"], found);
    let results = sent[1].to_string().matches("tool_result").count();
    assert_eq!(results, 1, "{}", sent[1]);
    assert_extends(&requests[2], &requests[1]);
    let path = path(&host, SESSION).await;
    let ran = path.iter().filter(|m| m.role == Role::Tool).nth(1).unwrap();
    assert!(!ran.error, "{ran:?}");
}

/// Waits for a call of `kind` to open, and gives its id and body.
async fn opened(updates: &mut Updates, kind: &str) -> (CallId, Value) {
    until(updates, |event| match event {
        Event::CallOpened { call, body, .. } if call.kind == kind => Some((call.id, body)),
        _ => None,
    })
    .await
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
    let host = host(dir.path(), catalog);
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
async fn arguments_that_miss_the_schema_run_nothing_and_a_broken_schema_checks_nothing() {
    let calls = asks(&[
        tool_use(0, "t1", "screen", json!({"zoom": "big"})),
        tool_use(1, "t2", "odd", json!({})),
    ]);
    let provider = serve(vec![calls, answer("Done.")]).await;
    let catalog = catalog(&provider.url, agent("m", &[]), vec![]);
    let dir = tempdir().unwrap();
    let host = host(dir.path(), catalog);
    let zoom = json!({"type": "object", "properties": {"zoom": {"type": "integer"}}});
    let offered = json!({"config": {"tools": [
        {"name": "screen", "input_schema": zoom},
        {"name": "odd", "input_schema": {"type": 5}},
    ]}});
    let mut updates = turn_in(&host, SESSION, "default", offered).await;
    assert_eq!(closed(&mut updates, BRANCH).await.0, Outcome::Ok);

    send(&host, SESSION, "look", json!("Look.")).await;
    let (id, body) = opened(&mut updates, CLIENT).await;
    assert_eq!(body["name"], "odd");
    let odd = Close {
        body: Some(json!("Odd.")),
        ..Close::new(id, Outcome::Ok)
    };
    act(&host, odd).await;
    assert_eq!(closed(&mut updates, BRANCH).await.0, Outcome::Ok);
    let path = path(&host, SESSION).await;
    let results: Vec<&Message> = path.iter().filter(|m| m.role == Role::Tool).collect();
    let wrong = r#"screen's arguments are wrong: /zoom: "big" is not of type "integer""#;
    assert_eq!(*results[0], Message::failed("t1", wrong));
    assert_eq!(*results[1], Message::tool("t2", "Odd."));
}

#[tokio::test(flavor = "multi_thread")]
async fn call_tool_checks_the_arguments_of_the_tool_it_names() {
    let calling = |id, arguments| {
        asks(&[tool_use(
            0,
            id,
            CALL_TOOL,
            json!({"name": "ls", "arguments": arguments}),
        )])
    };
    let provider = serve(vec![
        calling("t1", json!({})),
        calling("t2", json!({"path": "docs"})),
        answer("Done."),
    ])
    .await;
    let deferring = Agent {
        defer: Some(true),
        ..agent("m", &["disk"])
    };
    let files = McpServer::new(&mcp::serve().await);
    let catalog = catalog(&provider.url, deferring, vec![("disk", files)]);
    let dir = tempdir().unwrap();
    let host = host(dir.path(), catalog);
    let mut updates = turn_in(&host, SESSION, "default", json!("Look.")).await;
    assert_eq!(closed(&mut updates, BRANCH).await.0, Outcome::Ok);

    let path = path(&host, SESSION).await;
    let results: Vec<&Message> = path.iter().filter(|m| m.role == Role::Tool).collect();
    let wrong = r#"ls's arguments are wrong: "path" is a required property"#;
    assert_eq!(*results[0], Message::failed("t1", wrong));
    assert_eq!(*results[1], Message::tool("t2", "docs/a"));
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
    let host = host(dir.path(), catalog);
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

/// The default worker's config of `agent`, as `default` in `catalog`.
async fn config_of(catalog: &Arc<Changing>, agent: Agent) -> Result<Config, String> {
    catalog
        .manifest
        .lock()
        .unwrap()
        .agents
        .insert("default".into(), agent);
    read(catalog.clone()).await
}

/// The config a path of preset `default` in `catalog` starts with.
async fn read(catalog: Arc<Changing>) -> Result<Config, String> {
    started(catalog, "default").await
}

#[tokio::test(flavor = "multi_thread")]
async fn a_system_change_keeps_the_servers_section() {
    let servers = vec![("one", server(&["a"], Some("One.")).await)];
    let start = agent("claude-opus-5-5", &["one"]);
    let catalog = catalog("http://127.0.0.1:1", start, servers);
    let config = read(catalog).await.unwrap();

    let update = json!({"system": "New."});
    let changed = config.patch(&update).unwrap();

    assert_eq!(changed.tools, config.tools);
    let servers = format!("MCP servers:\n- one: One.\n- files: {ABOUT}");
    assert_eq!(changed.system_text(), format!("New.\n\n{servers}"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_server_that_needs_a_sign_in_is_left_out_and_never_listed() {
    let posted = Arc::new(AtomicUsize::new(0));
    let posts = posted.clone();
    let metadata = |headers: HeaderMap| async move {
        let host = headers[header::HOST].to_str().unwrap().to_owned();
        let resource = format!("http://{host}/mcp");
        Json(json!({"resource": resource, "authorization_servers": ["https://auth.example"]}))
    };
    let locked = Router::new()
        .route("/.well-known/oauth-protected-resource/mcp", get(metadata))
        .route(
            "/mcp",
            post(move || async move {
                posts.fetch_add(1, Ordering::SeqCst);
                StatusCode::UNAUTHORIZED
            }),
        );
    let locked = McpServer::new(&format!("{}/mcp", listen(locked).await));
    let servers = vec![
        ("one", server(&["a"], Some("One.")).await),
        ("locked", locked),
    ];
    let catalog = catalog("http://127.0.0.1:1", agent("m", &[]), servers);

    let config = config_of(&catalog, agent("m", &["locked", "one"]))
        .await
        .unwrap();

    let names = support::named(&config.tools);
    assert_eq!(names, ["a"]);
    let servers = format!("MCP servers:\n- one: One.\n- files: {ABOUT}");
    assert_eq!(config.servers, servers);
    assert_eq!(posted.load(Ordering::SeqCst), 0);
}
