//! A path's config: folded from its config nodes, read from an agent with
//! an `agent` call, and changed only when asked.

mod support;

use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use actor_host::{Blobs, Executor, Host, Run};
use async_trait::async_trait;
use serde_json::{Value, json};
use substructure::{Action, BRANCH, Call, Command, Fork, NodeId, Outcome};
use substructure_agent::{
    AGENT, Actions, Agent, AgentExecutor, Catalog, Config, Context, Manifest, McpExecutor,
    McpServer, Message, Mode, ModelCall, Provider, Subagent, Turn, Worker, command, fold, user,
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

    let blobs = blobs(dir.path());
    let read = run(&host, SESSION);
    let config = fold(&read, &*blobs, main.as_ref()).await.unwrap().unwrap();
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
    let inherited = fold(&read, &*blobs, child.as_ref()).await.unwrap();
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
    let state = branch.state.unwrap();
    for field in ["config", "settings", "rules"] {
        assert!(state.get(field).is_none(), "{state}");
    }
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
                let toolbox = &self.0.0;
                let hash = body["config"].as_str().unwrap();
                let mut config: Config = toolbox.load(hash).await.unwrap();
                config.model = "claude-sonnet-5".into();
                body["config"] = json!(toolbox.store(&config).await.unwrap());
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
        mode: Mode::Blocking,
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
        if body == Some(json!(Message::assistant("Done."))) {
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

/// A worker with no base: it reads its agent with an `agent` call, and
/// makes its path's config from the call's close alone, as plain JSON.
struct Plain(Arc<dyn Blobs>);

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
            actions.call(AGENT, json!({ "agent": turn.branch.worker }));
        }
        for closed in &turn.closed {
            if closed.call.kind == AGENT {
                let hash = closed.result["blob"].as_str().unwrap();
                let bytes = self.0.get(hash).await.unwrap().unwrap();
                let read: Value = serde_json::from_slice(&bytes).unwrap();
                let servers = read["servers"].as_array().unwrap();
                let tools: Vec<&Value> = servers
                    .iter()
                    .flat_map(|server| server["tools"].as_array().unwrap())
                    .collect();
                let agent = &read["agent"];
                let config = json!({
                    "llm": agent["llm"],
                    "model": agent["model"],
                    "system": agent["system"],
                    "tools": tools,
                    "max_tokens": read["limits"]["max_output"],
                });
                let stored = self.0.put(serde_json::to_vec(&config).unwrap()).await;
                actions.config(&stored.unwrap().hash, true);
                actions.append(&user(request)?);
                actions.ask_model(&ModelCall::default());
            }
            if let Some(answer) = closed.answer() {
                let answer = answer?;
                actions.append(&answer);
                actions.finish(&answer);
            }
        }
        Ok(actions)
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_worker_with_no_base_makes_the_default_workers_first_request_from_the_agent_call() {
    let provider = serve(vec![answer("One."), answer("One.")]).await;
    let manifest = Arc::new(manifest(&provider.url, Some(mcp::serve().await)));
    let (plain, default) = (tempdir().unwrap(), tempdir().unwrap());
    let blobs = blobs(plain.path());
    let worker = move |_| Arc::new(Plain(blobs)) as Arc<dyn Executor>;
    let plain = host_with(plain.path(), manifest.clone(), worker, vec![]);
    let default = default_worker(default.path(), manifest);

    for host in [default, plain] {
        let mut updates = turn_in(&host, SESSION, "default", json!("Hi.")).await;
        assert_eq!(closed(&mut updates, BRANCH).await.0, Outcome::Ok);
    }

    assert_eq!(tools(&provider.sent()[0]), ["ls", "read"]);
    let requests = provider.requests.lock().unwrap();
    assert_eq!(requests[0], requests[1]);
}

/// Reads agent `default` of `catalog`, through `mcp`.
async fn read_agent(catalog: Arc<dyn Catalog>, mcp: Arc<McpExecutor>, dir: &Path) -> Vec<String> {
    let blobs = blobs(dir);
    let reader = AgentExecutor {
        catalog,
        blobs,
        mcp,
    };
    let read = reader.read("default").await.unwrap();
    let tools = read.servers.iter().flat_map(|server| &server.tools);
    tools.map(|tool| tool.name.clone()).collect()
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

        read_agent(catalog.clone(), mcp.clone(), dir.path()).await;
        read_agent(catalog.clone(), mcp.clone(), dir.path()).await;
        assert_eq!(server.lists.load(Ordering::SeqCst), within, "{ttl_ms:?}");
        tokio::time::sleep(Duration::from_millis(400)).await;
        read_agent(catalog, mcp, dir.path()).await;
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
