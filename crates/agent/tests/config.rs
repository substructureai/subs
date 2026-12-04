//! A path's config: folded from its config nodes, read from an agent with
//! an `agent` call, and changed only when asked.

mod support;

use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use actor_host::{Executor, Host, Run};
use async_trait::async_trait;
use serde_json::{Value, json};
use substructure::{Action, BRANCH, Call, Command, Fork, NodeId, Outcome};
use substructure_agent::{
    AGENT, Actions, Agent, AgentExecutor, Catalog, Config, Context, Manifest, McpExecutor,
    McpServer, ModelCall, Profile, Provider, Subagent, Turn, Worker, command, fold, user,
};
use support::host::*;
use support::mcp::Changes;
use support::provider::serve;
use support::{Changing, llm, mcp, tools};
use tempfile::tempdir;

/// Agent `default`, on Anthropic block `claude` at `url`, with MCP server
/// `one` at `server` if given.
fn manifest(url: &str, server: Option<String>) -> Manifest {
    let agent = Agent {
        system: "You help.".into(),
        mcp: server.iter().map(|_| "one".to_owned()).collect(),
        ..Agent::new("claude", "claude-opus-5-5")
    };
    let server = server.map(|url| ("one".to_owned(), McpServer::new(&url)));
    Manifest {
        agents: HashMap::from([("default".into(), agent)]),
        llms: HashMap::from([("claude".into(), llm(Provider::Anthropic, url))]),
        mcp: server.into_iter().collect(),
        ..Manifest::default()
    }
}

fn default_worker(dir: &Path, catalog: Arc<dyn Catalog>) -> Arc<Host> {
    host_with(dir, catalog, |t| Arc::new(Worker(t)), vec![])
}

async fn ask(host: &Arc<Host>, session: &str, id: &str, body: Value) -> Outcome {
    let mut updates = host.subscribe(session, 0).await.unwrap();
    send(host, session, id, body).await;
    loop {
        if let actor_host::Update::Event { event, .. } = next(&mut updates).await
            && let substructure::Event::CallClosed { call, outcome, .. } = *event
            && call.id.0 == id
        {
            return outcome;
        }
    }
}

/// A run on `host` in `session`, to read paths with.
fn run(host: &Arc<Host>, session: &str) -> Run {
    Run {
        host: host.clone(),
        session: session.into(),
        call: Call {
            id: "read".into(),
            kind: "read".into(),
            branch: "main".into(),
            maker: None,
            parent: None,
            root: "read".into(),
            cause: None,
            from: None,
            trace: None,
            deadline: None,
        },
        body: Value::Null,
        attempt: 1,
    }
}

async fn tip(host: &Host, session: &str, branch: &str) -> Option<NodeId> {
    let branch = host.branch(session, &branch.into()).await.unwrap();
    branch.unwrap().tip
}

#[tokio::test(flavor = "multi_thread")]
async fn a_full_config_and_its_updates_fold_and_a_fork_inherits_them() {
    let provider = serve(vec![answer("One.")]).await;
    let dir = tempdir().unwrap();
    let host = default_worker(dir.path(), Arc::new(manifest(&provider.url, None)));
    let mut updates = turn_in(&host, SESSION, "default", json!("One?")).await;
    assert_eq!(closed(&mut updates, BRANCH).await.0, Outcome::Ok);
    let change = json!({"config": {"effort": "low", "system": "Be brief."}});
    assert_eq!(ask(&host, SESSION, "brief", change).await, Outcome::Ok);
    let change = json!({"config": {"effort": null, "max_tokens": 100}});
    assert_eq!(ask(&host, SESSION, "less", change).await, Outcome::Ok);

    let main = tip(&host, SESSION, "main").await;
    let fork = Action::Fork(Fork {
        branch: "child".into(),
        tip: main.clone(),
        worker: "default".into(),
    });
    let fork = Command::Act(fork);
    host.apply(SESSION, &"child".into(), fork).await.unwrap();

    let read = run(&host, SESSION);
    let config = fold(&read, main.as_ref()).await.unwrap().unwrap();
    assert_eq!(
        (
            config.system.as_str(),
            config.effort.clone(),
            config.max_tokens
        ),
        ("Be brief.", None, Some(100))
    );
    assert_eq!(config.model, "claude-opus-5-5");
    let child = tip(&host, SESSION, "child").await;
    let inherited = fold(&read, child.as_ref()).await.unwrap();
    assert_eq!(inherited, Some(config));
    let full = configs(&host, SESSION).await;
    let full: Vec<bool> = full.iter().map(|node| node["full"] == true).collect();
    assert_eq!(full, [true, false, false]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_paths_config_survives_a_restart_with_no_branch_state() {
    let provider = serve(vec![answer("One."), answer("Two.")]).await;
    let dir = tempdir().unwrap();
    let first = default_worker(dir.path(), Arc::new(manifest(&provider.url, None)));
    let mut updates = turn_in(&first, SESSION, "default", json!("One?")).await;
    assert_eq!(closed(&mut updates, BRANCH).await.0, Outcome::Ok);

    let mut edited = manifest(&provider.url, None);
    edited.agents.get_mut("default").unwrap().system = "Edited.".into();
    let host = default_worker(dir.path(), Arc::new(edited));
    assert_eq!(ask(&host, SESSION, "two", json!("Two?")).await, Outcome::Ok);

    let sent = provider.sent();
    assert_eq!(sent[1]["system"], sent[0]["system"]);
    let branch = host.branch(SESSION, &"main".into()).await.unwrap().unwrap();
    assert_eq!(branch.state, None);
    let events = host
        .events(SESSION, 0, substructure::Position::MAX, None)
        .await
        .unwrap();
    let agent_calls = events.iter().filter(
        |event| matches!(event, substructure::Event::CallOpened { call, .. } if call.kind == AGENT),
    );
    assert_eq!(agent_calls.count(), 1);
}

/// The default worker, whose proposals give subagent `helper`'s config
/// another model.
struct Retargets(Worker);

#[async_trait]
impl Executor for Retargets {
    async fn run(&self, run: Run) -> Command {
        let helper = Turn::read(&run).await.unwrap().branch.worker == "helper";
        let Command::Decide {
            call,
            mut actions,
            state,
        } = self.0.run(run).await
        else {
            panic!("a decision");
        };
        for action in actions.iter_mut() {
            if let Action::Append { body, .. } = action
                && body["full"] == true
                && helper
            {
                let mut config: Config = serde_json::from_value(body["config"].clone()).unwrap();
                config.model = "claude-sonnet-5".into();
                body["config"] = json!(config);
            }
        }
        Command::Decide {
            call,
            actions,
            state,
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_worker_edits_a_subagents_proposed_config_and_its_request_uses_it() {
    let provider = serve(vec![
        delegates("helper", "Look."),
        answer("Looked."),
        answer("Done."),
    ])
    .await;
    let mut manifest = manifest(&provider.url, None);
    let helper = Subagent {
        agent: "helper".into(),
        description: Some("Helps.".into()),
        context: Context::Fresh,
    };
    let lead = manifest.agents.get_mut("default").unwrap();
    lead.subagents = vec![helper];
    let helps = Agent::new("claude", "claude-opus-5-5");
    manifest.agents.insert("helper".into(), helps);
    let dir = tempdir().unwrap();
    let worker = |t| Arc::new(Retargets(Worker(t))) as Arc<dyn Executor>;
    let host = host_with(dir.path(), Arc::new(manifest), worker, vec![]);

    let mut updates = turn_in(&host, SESSION, "default", json!("Look.")).await;
    loop {
        let (outcome, body) = closed(&mut updates, BRANCH).await;
        if body.is_some_and(|body| body["content"][0]["text"] == "Done.") {
            assert_eq!(outcome, Outcome::Ok);
            break;
        }
    }

    let models: Vec<Value> = provider.sent().iter().map(|s| s["model"].clone()).collect();
    assert_eq!(
        models,
        ["claude-opus-5-5", "claude-sonnet-5", "claude-opus-5-5"]
    );
}

/// A worker with no base: it starts its path with the config an `agent`
/// call closes with.
struct Plain;

#[async_trait]
impl Executor for Plain {
    async fn run(&self, run: Run) -> Command {
        command(&run, self.decide(&run).await)
    }
}

impl Plain {
    async fn decide(&self, run: &Run) -> Result<Actions, String> {
        let turn = Turn::read(run).await?;
        let mut actions = Actions::new(&turn);
        let Some(request) = &turn.request else {
            return Ok(actions);
        };
        if !turn.made(AGENT) {
            actions.call(AGENT, json!({"agent": turn.branch.worker, "depth": 0}));
        }
        for closed in &turn.closed {
            if closed.call.kind == AGENT {
                actions.config(&closed.result, true)?;
                actions.append(&user(request)?)?;
                let call = ModelCall {
                    cache_key: Some(run.session.clone()),
                };
                actions.ask_model(&call)?;
            }
            if let Some(answer) = closed.answer() {
                let answer = answer?;
                actions.append(&answer)?;
                actions.finish(&answer)?;
            }
        }
        Ok(actions)
    }
}

/// Starts its path with its agent's config, whole, but `compact_at` null.
struct NullCompactAt;

#[async_trait]
impl Executor for NullCompactAt {
    async fn run(&self, run: Run) -> Command {
        command(&run, self.decide(&run).await)
    }
}

impl NullCompactAt {
    async fn decide(&self, run: &Run) -> Result<Actions, String> {
        let turn = Turn::read(run).await?;
        let mut actions = Actions::new(&turn);
        if turn.request.is_some() && !turn.made(AGENT) {
            actions.call(AGENT, json!({"agent": turn.branch.worker, "depth": 0}));
        }
        for closed in turn.closed.iter().filter(|c| c.call.kind == AGENT) {
            let mut config = closed.result.clone();
            config["compact_at"] = Value::Null;
            actions.config(&config, true)?;
            actions.finish("Started.")?;
        }
        Ok(actions)
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_null_in_a_whole_config_takes_the_field_out() {
    let dir = tempdir().unwrap();
    let catalog = Arc::new(manifest("", None));
    let host = host_with(dir.path(), catalog, |_| Arc::new(NullCompactAt), vec![]);
    let mut updates = turn_in(&host, SESSION, "default", json!("Hi.")).await;
    assert_eq!(closed(&mut updates, BRANCH).await.0, Outcome::Ok);

    let main = tip(&host, SESSION, "main").await;
    let config = fold(&run(&host, SESSION), main.as_ref()).await.unwrap();
    assert_eq!(config.unwrap().compact_at, 0.8);
    assert_eq!(
        configs(&host, SESSION).await[0]["config"]["compact_at"],
        Value::Null
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_worker_with_no_base_makes_the_default_workers_first_request_from_the_agent_call() {
    let provider = serve(vec![answer("One."), answer("One.")]).await;
    let server = mcp::serve_saying(vec!["ls".into()], Some("Lists files.")).await;
    let mut manifest = manifest(&provider.url, Some(server));
    let helper = Subagent {
        agent: "helper".into(),
        description: None,
        context: Context::Fresh,
    };
    let lead = manifest.agents.get_mut("default").unwrap();
    (lead.defer, lead.subagents) = (true, vec![helper]);
    let helps = Agent {
        description: Some("Helps.".into()),
        ..Agent::new("claude", "claude-opus-5-5")
    };
    manifest.agents.insert("helper".into(), helps);
    let manifest = Arc::new(manifest);
    let (plain, default) = (tempdir().unwrap(), tempdir().unwrap());
    let worker = move |_| Arc::new(Plain) as Arc<dyn Executor>;
    let plain = host_with(plain.path(), manifest.clone(), worker, vec![]);
    let default = default_worker(default.path(), manifest);

    for host in [default, plain] {
        let mut updates = turn_in(&host, SESSION, "default", json!("Hi.")).await;
        assert_eq!(closed(&mut updates, BRANCH).await.0, Outcome::Ok);
    }

    let sent = &provider.sent()[0];
    assert_eq!(tools(sent), ["call_tool", "subagent", "tool_search"]);
    assert!(sent["system"].to_string().contains("- one: Lists files."));
    let requests = provider.requests.lock().unwrap();
    assert_eq!(requests[0], requests[1]);
}

/// Reads agent `default` of `catalog`, through `mcp`.
async fn read_agent(catalog: Arc<dyn Catalog>, mcp: Arc<McpExecutor>) -> Vec<String> {
    let reader = AgentExecutor { catalog, mcp };
    let read = reader.read(&json!({"agent": "default"})).await.unwrap();
    read.tools.into_iter().map(|tool| tool.name).collect()
}

fn listing(ttl_ms: Option<u64>) -> Changes {
    let changes = Changes {
        ttl_ms,
        ..Changes::default()
    };
    *changes.names.lock().unwrap() = vec!["a".into()];
    changes
}

#[tokio::test(flavor = "multi_thread")]
async fn an_agent_call_lists_a_server_again_only_once_its_ttl_is_past() {
    for (ttl_ms, within) in [(Some(300), 1), (None, 2)] {
        let server = listing(ttl_ms);
        let catalog: Arc<dyn Catalog> = Arc::new(manifest("", Some(server.serve().await)));
        let dir = tempdir().unwrap();
        let mcp = McpExecutor::new(catalog.clone(), blobs(dir.path()), MAX_TEXT_PART);
        let mcp = Arc::new(mcp);

        read_agent(catalog.clone(), mcp.clone()).await;
        read_agent(catalog.clone(), mcp.clone()).await;
        assert_eq!(server.lists.load(Ordering::SeqCst), within, "{ttl_ms:?}");
        tokio::time::sleep(Duration::from_millis(400)).await;
        read_agent(catalog, mcp).await;
        assert_eq!(
            server.lists.load(Ordering::SeqCst),
            within + 1,
            "{ttl_ms:?}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_list_change_reaches_the_next_agent_call_and_no_running_path() {
    let provider = serve(["One.", "Fresh.", "Two.", "Three."].map(answer).into()).await;
    let server = listing(Some(60_000));
    let catalog = manifest(&provider.url, Some(server.serve().await));
    let catalog = Arc::new(Changing(Mutex::new(catalog)));
    let dir = tempdir().unwrap();
    let host = default_worker(dir.path(), catalog);
    let mut updates = turn_in(&host, SESSION, "default", json!("One?")).await;
    assert_eq!(closed(&mut updates, BRANCH).await.0, Outcome::Ok);
    let mut fresh = turn_in(&host, "fresh", "default", json!("Fresh?")).await;
    assert_eq!(closed(&mut fresh, BRANCH).await.0, Outcome::Ok);
    assert_eq!(server.lists.load(Ordering::SeqCst), 1);

    server.listened().await;
    server.change(&["b"]).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(ask(&host, SESSION, "two", json!("Two?")).await, Outcome::Ok);
    assert_eq!(server.lists.load(Ordering::SeqCst), 1);
    let read = json!({"config": {"agent": "default"}});
    assert_eq!(ask(&host, SESSION, "read", read).await, Outcome::Ok);
    assert_eq!(
        ask(&host, SESSION, "three", json!("Three?")).await,
        Outcome::Ok
    );

    assert_eq!(server.lists.load(Ordering::SeqCst), 2);
    let sent = provider.sent();
    let tools: Vec<Vec<&str>> = sent.iter().map(tools).collect();
    assert_eq!(tools, [vec!["a"], vec!["a"], vec!["a"], vec!["b"]]);
}

/// Agent `default` on Anthropic block `claude` at `url`, whose models are
/// `big`, which writes 100,000 tokens, and `small`, which writes 8,000.
fn houses(url: &str, agent: Agent, server: Option<String>) -> Manifest {
    let mut manifest = manifest(url, server);
    let claude = manifest.llms.get_mut("claude").unwrap();
    for (model, context, max_output) in [("big", 1_000_000, 100_000), ("small", 100_000, 8_000)] {
        let profile = Profile {
            context: Some(context),
            max_output: Some(max_output),
            ..Profile::default()
        };
        claude.models.insert(model.into(), profile);
    }
    let agent = Agent {
        mcp: manifest.agents["default"].mcp.clone(),
        ..agent
    };
    manifest.agents.insert("default".into(), agent);
    manifest
}

/// Sends the first request in `SESSION`, to agent `default`.
async fn start(host: &Arc<Host>, body: Value) -> Outcome {
    let mut updates = turn_in(host, SESSION, "default", body).await;
    closed(&mut updates, BRANCH).await.0
}

/// The config of `session`'s main branch.
async fn config_of(host: &Arc<Host>, session: &str) -> Config {
    let main = tip(host, session, "main").await;
    let config = fold(&run(host, session), main.as_ref()).await;
    config.unwrap().unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_clients_tools_replace_only_the_clients_tools() {
    let provider = serve(["One.", "Two.", "Three."].map(answer).into()).await;
    let catalog = houses(
        &provider.url,
        Agent::new("claude", "big"),
        Some(mcp::serve().await),
    );
    let dir = tempdir().unwrap();
    let host = default_worker(dir.path(), Arc::new(catalog));
    let tool = |name: &str| json!({"name": name, "input_schema": {"type": "object"}});
    let offer = |names: &[&str]| {
        let tools: Vec<Value> = names.iter().map(|name| tool(name)).collect();
        json!({"config": {"tools": tools}})
    };

    assert_eq!(start(&host, offer(&["shot"])).await, Outcome::Ok);
    assert_eq!(ask(&host, SESSION, "one", json!("One?")).await, Outcome::Ok);
    assert_eq!(
        ask(&host, SESSION, "b", offer(&["clip"])).await,
        Outcome::Ok
    );
    assert_eq!(ask(&host, SESSION, "two", json!("Two?")).await, Outcome::Ok);
    let theirs = json!({"name": "ls", "kind": "mcp", "server": "private", "input_schema": {}});
    let theirs = json!({"config": {"tools": [theirs]}});
    assert_eq!(ask(&host, SESSION, "c", theirs).await, Outcome::Error);
    let clash = offer(&["read"]);
    assert_eq!(ask(&host, SESSION, "d", clash).await, Outcome::Error);
    assert_eq!(
        ask(&host, SESSION, "three", json!("Three?")).await,
        Outcome::Ok
    );

    let sent = provider.sent();
    let tools: Vec<Vec<&str>> = sent.iter().map(tools).collect();
    let usual = ["ls", "read", "read_attachment"];
    assert_eq!(tools[0], [&usual[..], &["shot"]].concat());
    assert_eq!(tools[1], [&["clip"], &usual[..]].concat());
    assert_eq!(tools[2], tools[1]);
    assert_eq!(configs(&host, SESSION).await.len(), 3);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_model_switch_takes_the_new_models_limits() {
    let provider = serve(["One.", "Two.", "Three."].map(answer).into()).await;
    let catalog = houses(&provider.url, Agent::new("claude", "big"), None);
    let dir = tempdir().unwrap();
    let host = default_worker(dir.path(), Arc::new(catalog));
    assert_eq!(start(&host, json!("One?")).await, Outcome::Ok);
    let config = config_of(&host, SESSION).await;
    assert_eq!(config.max_inline, Some(400_000));

    let small = json!({"config": {"model": "small", "max_depth": 3}});
    assert_eq!(ask(&host, SESSION, "small", small).await, Outcome::Ok);
    assert_eq!(ask(&host, SESSION, "two", json!("Two?")).await, Outcome::Ok);
    let config = config_of(&host, SESSION).await;
    assert_eq!(config.limits.context, Some(100_000));
    assert_eq!((config.max_depth, config.max_inline), (3, Some(400_000)));
    let more = json!({"config": {"model": "big", "max_tokens": 200_000}});
    assert_eq!(ask(&host, SESSION, "more", more).await, Outcome::Error);
    let less = json!({"config": {"model": "big", "max_tokens": 50_000}});
    assert_eq!(ask(&host, SESSION, "less", less).await, Outcome::Ok);
    assert_eq!(
        ask(&host, SESSION, "three", json!("Three?")).await,
        Outcome::Ok
    );

    let sent = provider.sent();
    let models: Vec<(&Value, &Value)> = sent
        .iter()
        .map(|s| (&s["model"], &s["max_tokens"]))
        .collect();
    assert_eq!(
        models,
        [
            (&json!("big"), &json!(100_000)),
            (&json!("small"), &json!(8_000)),
            (&json!("big"), &json!(50_000))
        ]
    );
    let config = config_of(&host, SESSION).await;
    assert_eq!(config.limits.context, Some(1_000_000));
    assert_eq!(config.limits.price, None);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_config_request_appends_nothing() {
    let provider = serve(vec![answer("One.")]).await;
    let catalog = houses(&provider.url, Agent::new("claude", "big"), None);
    let dir = tempdir().unwrap();
    let host = default_worker(dir.path(), Arc::new(catalog));
    let refused = json!({"config": {"agent": "default", "max_tokens": 200_000}});
    assert_eq!(start(&host, refused.clone()).await, Outcome::Error);
    assert!(configs(&host, SESSION).await.is_empty());
    assert_eq!(ask(&host, SESSION, "one", json!("One?")).await, Outcome::Ok);

    let reads = [
        refused,
        json!({"config": {"agent": "default", "model": null}}),
        json!({"config": {"model": "small", "max_tokens": 9_000}}),
        json!({"config": {"limits": {}}}),
    ];
    for (n, read) in reads.into_iter().enumerate() {
        let id = format!("bad{n}");
        assert_eq!(ask(&host, SESSION, &id, read).await, Outcome::Error, "{n}");
    }
    assert_eq!(configs(&host, SESSION).await.len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unreachable_server_fails_the_request() {
    let provider = serve(vec![answer("One.")]).await;
    let gone = Some("http://127.0.0.1:9/mcp".to_owned());
    let catalog = houses(&provider.url, Agent::new("claude", "big"), gone);
    let dir = tempdir().unwrap();
    let host = default_worker(dir.path(), Arc::new(catalog));
    let mut updates = turn_in(&host, SESSION, "default", json!("One?")).await;
    assert_eq!(closed(&mut updates, BRANCH).await.0, Outcome::Error);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_agent_call_lists_a_restarted_server_and_keeps_a_list_whose_server_is_gone() {
    for ttl_ms in [None, Some(100)] {
        let server = listing(ttl_ms);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let serving = server.serve_on(listener);
        let url = format!("http://{address}/mcp");
        let catalog: Arc<dyn Catalog> = Arc::new(manifest("", Some(url)));
        let dir = tempdir().unwrap();
        let mcp = McpExecutor::new(catalog.clone(), blobs(dir.path()), MAX_TEXT_PART);
        let mcp = Arc::new(mcp);
        read_agent(catalog.clone(), mcp.clone()).await;

        serving.abort();
        let _ = serving.await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        if ttl_ms.is_none() {
            let listener = tokio::net::TcpListener::bind(address).await.unwrap();
            server.serve_on(listener);
        }
        let tools = read_agent(catalog, mcp).await;
        assert_eq!(tools, ["a"], "{ttl_ms:?}");
    }
}
