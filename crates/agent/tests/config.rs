//! A path's config: folded from its config nodes, each a patch, started
//! from a preset a request names, and changed only when asked.

mod support;

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Value, json};
use substructure::{Action, BRANCH, Command, Fork, Node, NodeId, Outcome};
use substructure_agent::{
    Actions, Agent, Catalog, Config, Manifest, McpServer, ModelCall, Profile, Provider, Subagent,
    Turn, Worker, command, fold, user,
};
use substructure_host::{Executor, Host, Run};
use support::host::*;
use support::mcp::Changes;
use support::provider::serve;
use support::{Changing, mcp, tools, whole};
use tempfile::tempdir;

/// Agent `default`, on Anthropic block `claude` at `url`, with MCP server
/// `one` at `server` if given.
fn manifest(url: &str, server: Option<String>) -> Manifest {
    let agent = Agent {
        system: Some("You help.".into()),
        mcp: Some(server.iter().map(|_| "one".to_owned()).collect()),
        ..Agent::new("claude", "claude-opus-5-5")
    };
    let server = server.map(|url| ("one", McpServer::new(&url)));
    support::manifest(url, vec![("default", agent)], server.into_iter().collect())
}

async fn ask(host: &Arc<Host>, session: &str, id: &str, body: Value) -> Outcome {
    let mut updates = host.subscribe(session, 0).await.unwrap();
    send(host, session, id, body).await;
    ended(&mut updates, id).await.0
}

/// The config of the path to node `tip` in `session`.
async fn config_at(host: &Host, session: &str, tip: Option<&NodeId>) -> Option<Config> {
    let path = match tip {
        Some(tip) => host.path(session, tip).await.unwrap(),
        None => Vec::new(),
    };
    fold(&path).unwrap()
}

async fn tip(host: &Host, session: &str, branch: &str) -> Option<NodeId> {
    let branch = host.branch(session, &branch.into()).await.unwrap();
    branch.unwrap().tip
}

#[tokio::test(flavor = "multi_thread")]
async fn a_paths_patches_fold_and_a_fork_inherits_them() {
    let provider = serve(vec![answer("One.")]).await;
    let dir = tempdir().unwrap();
    let host = host(dir.path(), Arc::new(manifest(&provider.url, None)));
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

    let config = config_at(&host, SESSION, main.as_ref()).await.unwrap();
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
    let inherited = config_at(&host, SESSION, child.as_ref()).await;
    assert_eq!(inherited, Some(config));
    let whole: Vec<bool> = configs(&host, SESSION).await.iter().map(whole).collect();
    assert_eq!(whole, [true, false, false]);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_agent_named_again_is_as_it_is_now_and_changes_nothing_if_it_is_the_same() {
    let provider = serve(["One.", "Two.", "Three.", "Four."].map(answer).into()).await;
    let server = listing(None);
    let mut first = manifest(&provider.url, Some(server.serve().await));
    let compaction = json!({"effort": "low", "max_tokens": 100});
    first.agents.get_mut("default").unwrap().compaction = compaction.as_object().cloned();
    let catalog = Changing::new(first);
    let dir = tempdir().unwrap();
    let host = host(dir.path(), catalog.clone());
    let mut updates = turn_in(&host, SESSION, "default", json!("One?")).await;
    assert_eq!(closed(&mut updates, BRANCH).await.0, Outcome::Ok);
    let started = configs(&host, SESSION).await;

    let two = with_agent("default", json!("Two?"));
    assert_eq!(ask(&host, SESSION, "two", two).await, Outcome::Ok);
    assert_eq!(configs(&host, SESSION).await, started);

    let own = json!({"config": {"effort": "low"}});
    assert_eq!(ask(&host, SESSION, "own", own).await, Outcome::Ok);
    {
        let mut manifest = catalog.manifest.lock().unwrap();
        let agent = manifest.agents.get_mut("default").unwrap();
        agent.system = Some("Edited.".into());
        agent.compaction = json!({"effort": "high"}).as_object().cloned();
    }
    server.change(&["b"]).await;
    assert_eq!(
        ask(&host, SESSION, "three", json!("Three?")).await,
        Outcome::Ok
    );
    let four = with_agent("default", json!("Four?"));
    assert_eq!(ask(&host, SESSION, "four", four).await, Outcome::Ok);

    let sent = provider.sent();
    for key in ["system", "tools"] {
        assert_eq!(sent[1][key].to_string(), sent[0][key].to_string());
        assert_eq!(sent[2][key].to_string(), sent[0][key].to_string());
    }
    assert!(sent[3]["system"].to_string().contains("Edited."));
    assert_eq!(tools(&sent[3]), ["b"]);
    let config = config_of(&host, SESSION).await;
    assert_eq!(config.effort, None);
    assert_eq!(json!(config.compaction), json!({"effort": "high"}));
    let changed = configs(&host, SESSION).await;
    let changed = changed.last().unwrap()["config"].as_object().unwrap();
    let changed: Vec<&str> = changed.keys().map(String::as_str).collect();
    assert_eq!(changed, ["compaction", "effort", "system", "tools"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_paths_config_survives_a_restart_with_no_branch_state() {
    let provider = serve(vec![answer("One."), answer("Two.")]).await;
    let dir = tempdir().unwrap();
    let first = host(dir.path(), Arc::new(manifest(&provider.url, None)));
    let mut updates = turn_in(&first, SESSION, "default", json!("One?")).await;
    assert_eq!(closed(&mut updates, BRANCH).await.0, Outcome::Ok);

    let configs = configs(&first, SESSION).await;

    let mut edited = manifest(&provider.url, None);
    edited.agents.get_mut("default").unwrap().system = Some("Edited.".into());
    let host = host(dir.path(), Arc::new(edited));
    assert_eq!(ask(&host, SESSION, "two", json!("Two?")).await, Outcome::Ok);

    let sent = provider.sent();
    assert_eq!(sent[1]["system"], sent[0]["system"]);
    let branch = host.branch(SESSION, &"main".into()).await.unwrap().unwrap();
    assert_eq!(branch.state, None);
    assert_eq!(support::host::configs(&host, SESSION).await, configs);
}

/// The default worker, whose proposals give subagent `helper`'s config
/// another model.
struct Retargets(Worker);

#[async_trait]
impl Executor for Retargets {
    async fn run(&self, run: Run) -> Command {
        let helper = Turn::read(&run).await.unwrap().branch.name != "main".into();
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
                && whole(body)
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
        name: "helper".into(),
        description: "Helps.".into(),
        agent: Some("helper".into()),
        config: None,
    };
    let lead = manifest.agents.get_mut("default").unwrap();
    lead.subagents = Some(vec![helper]);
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

/// A worker of its own: it starts its path with its request's config, as
/// its function edits it, and lists nothing.
struct Plain(fn(&mut Value));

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
        if !turn.model_asked() {
            let mut config = request["config"].clone();
            (self.0)(&mut config);
            actions.config(&config)?;
            actions.append(&user(request)?.unwrap())?;
            let call = ModelCall {
                cache_key: Some(run.session.clone()),
                ..ModelCall::default()
            };
            actions.ask_model(&call)?;
        }
        for closed in &turn.closed {
            if let Some(answer) = closed.answer() {
                let answer = answer?;
                actions.append(&answer)?;
                actions.finish(&answer)?;
            }
        }
        Ok(actions)
    }
}

/// A worker of its own, built on the default worker's config: it asks the
/// model once with it, and finishes with the answer.
struct Reuses(Worker);

#[async_trait]
impl Executor for Reuses {
    async fn run(&self, run: Run) -> Command {
        command(&run, self.decide(&run).await)
    }
}

impl Reuses {
    async fn decide(&self, run: &Run) -> Result<Actions, String> {
        let turn = Turn::read(run).await?;
        let mut actions = Actions::new(&turn);
        let (Some(request), false) = (&turn.request, turn.model_asked()) else {
            for closed in &turn.closed {
                if let Some(answer) = closed.answer() {
                    let answer = answer?;
                    actions.append(&answer)?;
                    actions.finish(&answer)?;
                }
            }
            return Ok(actions);
        };
        if self.0.config(run, &turn, &mut actions).await?.is_some() {
            actions.append(&user(request)?.unwrap())?;
            let call = ModelCall {
                cache_key: Some(run.session.clone()),
                ..ModelCall::default()
            };
            actions.ask_model(&call)?;
        }
        Ok(actions)
    }
}

#[test]
fn each_config_node_is_a_json_merge_patch_over_those_before() {
    let start = Config {
        limits: Profile {
            context: Some(200_000),
            max_output: Some(64_000),
            ..Profile::default()
        },
        ..support::config(Provider::Anthropic)
    };
    let patches = [
        json!(start),
        json!({"effort": null, "limits": {"max_output": 32_000}, "tools": []}),
        json!({"system": "Later."}),
    ];
    let nodes = patches.into_iter().enumerate().map(|(depth, patch)| Node {
        id: NodeId(depth.to_string()),
        parent: depth
            .checked_sub(1)
            .map(|parent| NodeId(parent.to_string())),
        body: json!({ "config": patch }),
        depth,
    });

    let folded = fold(&nodes.collect::<Vec<_>>()).unwrap().unwrap();
    let limits = Profile {
        context: Some(200_000),
        max_output: Some(32_000),
        ..Profile::default()
    };
    let expected = Config {
        system: "Later.".into(),
        tools: Vec::new(),
        effort: None,
        limits,
        ..start
    };
    assert_eq!(folded, expected);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_null_takes_a_field_out_and_a_field_no_config_has_is_passed_over() {
    let provider = serve(vec![answer("Hi.")]).await;
    let dir = tempdir().unwrap();
    let catalog = Arc::new(manifest(&provider.url, None));
    let edit = |config: &mut Value| {
        config["compact_at"] = Value::Null;
        config["retired"] = json!(true);
        config["limits"]["retired"] = json!(true);
    };
    let host = host_with(dir.path(), catalog, move |_| Arc::new(Plain(edit)), vec![]);
    let mut updates = turn_in(&host, SESSION, "default", json!("Hi.")).await;
    assert_eq!(closed(&mut updates, BRANCH).await.0, Outcome::Ok);

    assert_eq!(provider.sent().len(), 1);
    let main = tip(&host, SESSION, "main").await;
    let config = config_at(&host, SESSION, main.as_ref()).await;
    assert_eq!(config.unwrap().compact_at, 0.8);
    let stored = &configs(&host, SESSION).await[0]["config"];
    assert_eq!(
        (&stored["compact_at"], &stored["retired"]),
        (&Value::Null, &json!(true))
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_worker_built_on_the_default_workers_config_makes_the_same_first_request() {
    let provider = serve(vec![answer("One."), answer("One.")]).await;
    let server = mcp::serve_saying(vec!["ls".into()], Some("Lists files.")).await;
    let mut manifest = manifest(&provider.url, Some(server));
    let helper = Subagent {
        name: "helper".into(),
        description: "Helps.".into(),
        agent: Some("default".into()),
        config: None,
    };
    let lead = manifest.agents.get_mut("default").unwrap();
    (lead.defer, lead.subagents) = (Some(true), Some(vec![helper]));
    let manifest = Arc::new(manifest);
    let (reuses, default) = (tempdir().unwrap(), tempdir().unwrap());
    let worker = move |toolbox| Arc::new(Reuses(Worker(toolbox))) as Arc<dyn Executor>;
    let reuses = host_with(reuses.path(), manifest.clone(), worker, vec![]);
    let default = host(default.path(), manifest);

    for host in [default, reuses] {
        let mut updates = turn_in(&host, SESSION, "default", json!("Hi.")).await;
        assert_eq!(closed(&mut updates, BRANCH).await.0, Outcome::Ok);
    }

    let sent = &provider.sent()[0];
    assert_eq!(tools(sent), ["call_tool", "subagent", "tool_search"]);
    assert!(sent["system"].to_string().contains("- one: Lists files."));
    let requests = provider.requests.lock().unwrap();
    assert_eq!(requests[0], requests[1]);
}

/// The tools a new session `session` of preset `default` starts with on
/// `host`.
async fn tools_of(host: &Arc<Host>, session: &str) -> Vec<String> {
    let mut updates = turn_in(host, session, "default", json!({})).await;
    assert_eq!(closed(&mut updates, BRANCH).await.0, Outcome::Ok);
    let config = support::host::config_of(host, session).await;
    let names = support::named(&config.tools).into_iter();
    names.map(str::to_owned).collect()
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
async fn a_server_is_listed_again_only_once_its_ttl_is_past() {
    for (ttl_ms, within) in [(Some(300), 1), (None, 2)] {
        let server = listing(ttl_ms);
        let catalog: Arc<dyn Catalog> = Arc::new(manifest("", Some(server.serve().await)));
        let dir = tempdir().unwrap();
        let host = host(dir.path(), catalog);

        tools_of(&host, "a").await;
        tools_of(&host, "b").await;
        assert_eq!(server.lists.load(Ordering::SeqCst), within, "{ttl_ms:?}");
        tokio::time::sleep(Duration::from_millis(400)).await;
        tools_of(&host, "c").await;
        assert_eq!(
            server.lists.load(Ordering::SeqCst),
            within + 1,
            "{ttl_ms:?}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_list_change_reaches_the_next_config_request_that_makes_the_tools_and_no_running_path() {
    let provider = serve(["One.", "Fresh.", "Two.", "Three."].map(answer).into()).await;
    let server = listing(Some(60_000));
    let catalog = manifest(&provider.url, Some(server.serve().await));
    let catalog = Changing::new(catalog);
    let dir = tempdir().unwrap();
    let host = host(dir.path(), catalog);
    let mut updates = turn_in(&host, SESSION, "default", json!("One?")).await;
    assert_eq!(closed(&mut updates, BRANCH).await.0, Outcome::Ok);
    let mut fresh = turn_in(&host, "fresh", "default", json!("Fresh?")).await;
    assert_eq!(closed(&mut fresh, BRANCH).await.0, Outcome::Ok);
    assert_eq!(server.lists.load(Ordering::SeqCst), 1);

    server.listened().await;
    server.change(&["b"]).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(ask(&host, SESSION, "two", json!("Two?")).await, Outcome::Ok);
    let low = json!({"config": {"effort": "low"}});
    assert_eq!(ask(&host, SESSION, "low", low).await, Outcome::Ok);
    assert_eq!(server.lists.load(Ordering::SeqCst), 1);
    let read = json!({"agent": "default"});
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
    config_at(host, session, main.as_ref()).await.unwrap()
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
    let host = host(dir.path(), Arc::new(catalog));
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
    let usual = ["ls", "read"];
    assert_eq!(tools[0], [&usual[..], &["shot"]].concat());
    assert_eq!(tools[1], [&["clip"], &usual[..]].concat());
    assert_eq!(tools[2], tools[1]);
    assert_eq!(configs(&host, SESSION).await.len(), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_model_switch_takes_the_new_models_limits() {
    let provider = serve(["One.", "Two.", "Three."].map(answer).into()).await;
    let catalog = houses(&provider.url, Agent::new("claude", "big"), None);
    let dir = tempdir().unwrap();
    let host = host(dir.path(), Arc::new(catalog));
    assert_eq!(start(&host, json!("One?")).await, Outcome::Ok);
    let config = config_of(&host, SESSION).await;
    assert_eq!(config.attachment_limit(), Some(400_000));

    let small = json!({"config": {"llm": "claude", "model": "small", "max_depth": 3}});
    assert_eq!(ask(&host, SESSION, "small", small).await, Outcome::Ok);
    assert_eq!(ask(&host, SESSION, "two", json!("Two?")).await, Outcome::Ok);
    let config = config_of(&host, SESSION).await;
    assert_eq!(config.limits.context, Some(100_000));
    assert_eq!(
        (config.max_depth, config.attachment_limit()),
        (3, Some(40_000))
    );
    let more = json!({"config": {"llm": "claude", "model": "big", "max_tokens": 200_000}});
    assert_eq!(ask(&host, SESSION, "more", more).await, Outcome::Error);
    let less = json!({"config": {"llm": "claude", "model": "big", "max_tokens": 50_000}});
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
async fn a_failed_config_request_appends_nothing_and_a_refused_one_never_enters() {
    let provider = serve(vec![answer("One.")]).await;
    let catalog = houses(&provider.url, Agent::new("claude", "big"), None);
    let dir = tempdir().unwrap();
    let host = host(dir.path(), Arc::new(catalog));
    let failed = json!({"config": {"max_tokens": 200_000}});
    assert_eq!(start(&host, failed.clone()).await, Outcome::Error);
    assert!(configs(&host, SESSION).await.is_empty());
    let one = with_agent("default", json!("One?"));
    assert_eq!(ask(&host, SESSION, "one", one).await, Outcome::Ok);
    let configs_now = configs(&host, SESSION).await;

    let fail = [
        with_agent("default", failed),
        json!({"config": {"llm": "claude", "model": "small", "max_tokens": 9_000}}),
        json!({"config": {"subagents": [{"agent": "default", "mode": "any"}]}}),
        json!({"config": {"subagents": [{"name": "helper", "description": "Helps."}]}}),
    ];
    for (n, request) in fail.into_iter().enumerate() {
        let id = format!("bad{n}");
        assert_eq!(
            ask(&host, SESSION, &id, request).await,
            Outcome::Error,
            "{n}"
        );
    }
    let refuse = [
        (json!({"agent": "nobody"}), "no agent is named nobody"),
        (
            json!({"config": {"model": null}}),
            "a config that names llm or model names both",
        ),
        (
            json!({"config": {"limits": {}}}),
            "limits are the model's, read with it",
        ),
        (
            json!({"config": {"efort": "high"}}),
            "a config has no field efort",
        ),
        (
            json!({"config": {"agent": "default"}}),
            "a config has no field agent",
        ),
        (
            json!({"agent": "default", "config": {"llm": "claude", "model": 5}}),
            "llm and model are names",
        ),
    ];
    for (request, reason) in refuse {
        assert_eq!(refused(&host, SESSION, request).await, reason);
    }
    assert_eq!(configs(&host, SESSION).await, configs_now);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_restarted_server_is_listed_and_a_gone_servers_list_is_kept() {
    for (ttl_ms, restarts) in [(None, true), (None, false), (Some(100), false)] {
        let server = listing(ttl_ms);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let serving = server.serve_on(listener);
        let url = format!("http://{address}/mcp");
        let catalog: Arc<dyn Catalog> = Arc::new(manifest("", Some(url)));
        let dir = tempdir().unwrap();
        let host = host(dir.path(), catalog);
        tools_of(&host, "a").await;

        serving.abort();
        let _ = serving.await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        if restarts {
            let listener = tokio::net::TcpListener::bind(address).await.unwrap();
            server.serve_on(listener);
        }
        let tools = tools_of(&host, "b").await;
        assert_eq!(tools, ["a"], "{ttl_ms:?} {restarts}");
    }
}
