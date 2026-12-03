mod support;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use actor_host::{Executor, Run};
use async_trait::async_trait;
use serde_json::{Value, json};
use substructure::{BRANCH, Command, Outcome};
use substructure_agent::{
    Actions, Agent, CALL_TOOL, Manifest, McpServer, Message, Part, Provider, Role, TOOL_SEARCH,
    Tool, Toolbox, Turn, Worker, call_tool, command, user,
};
use support::host::{
    SESSION, answer, asks, closed, gpt_answer, gpt_asks, host_with, path, send, tool_use, turn_in,
};
use support::provider::serve;
use support::{Changing, assert_extends, llm, mcp, tools};
use tempfile::tempdir;

/// Agent `default` on `model` of `provider`'s block at `url`, which defers
/// the tools of MCP server `tools`, whose tools are `names`.
async fn catalog(url: &str, provider: Provider, model: &str, names: &[&str]) -> Arc<Changing> {
    let block = match provider {
        Provider::Anthropic => "claude",
        Provider::Openai => "gpt",
    };
    let agent = Agent {
        mcp: vec!["tools".into()],
        defer: true,
        ..Agent::new(block, model)
    };
    let names = names.iter().map(|name| name.to_string()).collect();
    let server = McpServer::new(&mcp::serve_tools(names).await);
    let manifest = Manifest {
        agents: HashMap::from([("default".into(), agent)]),
        llms: HashMap::from([
            ("claude".into(), llm(Provider::Anthropic, url)),
            ("gpt".into(), llm(Provider::Openai, url)),
        ]),
        mcp: HashMap::from([("tools".into(), server)]),
        ..Manifest::default()
    };
    Arc::new(Changing(Mutex::new(manifest)))
}

/// `call_tool` calling `name` with no arguments.
fn calling(name: &str) -> Value {
    json!({"name": name, "arguments": {}})
}

#[tokio::test(flavor = "multi_thread")]
async fn a_deferred_tool_is_found_and_called_the_same_way_on_openai() {
    let provider = serve(vec![
        gpt_asks("t1", TOOL_SEARCH, json!({"query": "alpha"})),
        gpt_asks("t2", CALL_TOOL, calling("alpha")),
        gpt_asks("t3", CALL_TOOL, calling("omega")),
        gpt_answer("Done."),
    ])
    .await;
    let catalog = catalog(
        &provider.url,
        Provider::Openai,
        "gpt-5.1",
        &["alpha", "beta"],
    )
    .await;
    let dir = tempdir().unwrap();
    let host = host_with(dir.path(), catalog, |t| Arc::new(Worker(t)), vec![]);

    let mut updates = turn_in(&host, SESSION, "default", json!("Go.")).await;
    assert_eq!(closed(&mut updates, BRANCH).await.0, Outcome::Ok);

    let sent = provider.sent();
    assert_eq!(tools(&sent[0]), ["call_tool", "tool_search"]);
    let messages = sent[1]["messages"].as_array().unwrap();
    let alpha = r#"{"description":"Does alpha.","input_schema":{"type":"object"},"name":"alpha"}"#;
    let found = format!("Found tools:\n{alpha}");
    assert_eq!(messages.last().unwrap()["content"][0]["text"], found);
    let requests = provider.requests.lock().unwrap().clone();
    for at in 1..requests.len() {
        assert_extends(&requests[at], &requests[at - 1]);
    }
    let path = path(&host, SESSION).await;
    let results: Vec<&Message> = path.iter().filter(|m| m.role == Role::Tool).collect();
    assert_eq!(*results[1], Message::tool("t2", ""));
    assert_eq!(*results[2], Message::failed("t3", "no tool is named omega"));
}

/// Offers its own search, `find_tools`, of the tools its agent defers,
/// which it answers itself, and runs what it finds with `call_tool`.
struct OwnSearch(Toolbox);

#[async_trait]
impl Executor for OwnSearch {
    async fn run(&self, run: Run) -> Command {
        command(&run, self.decide(&run).await)
    }
}

impl OwnSearch {
    async fn decide(&self, run: &Run) -> Result<Actions, String> {
        let turn = Turn::read(run).await?;
        let agent = self.0.agent(&turn.branch.worker).await?;
        let limits = self.0.limits(&agent).await?;
        let mut settings = self.0.settings(&agent, &limits).await?;
        settings.defer(true);
        let schema = json!({"type": "object"});
        settings.offer(Tool::new(
            "find_tools",
            "Finds tools.",
            schema,
            "find_tools",
        ))?;
        settings.offer(call_tool())?;
        let call = self.0.model_call(&agent, &settings, &run.session).await?;
        let mut actions = Actions::new(&turn);
        let Some(request) = &turn.request else {
            return Ok(actions);
        };
        if !turn.model_asked() {
            actions.append(&user(request)?);
        }
        for closed in &turn.closed {
            if let Some(result) = closed.tool_result() {
                actions.append(&result);
            }
            let Some(answer) = closed.answer() else {
                continue;
            };
            let answer = answer?;
            actions.append(&answer);
            if answer.tool_calls().is_empty() {
                actions.finish(&answer);
            }
            for (id, name, arguments) in answer.tool_calls() {
                match name {
                    "find_tools" => {
                        let found = settings.deferred().map(|tool| tool.name.as_str());
                        let found: Vec<&str> = found.collect();
                        actions.append(&Message::tool(id, found.join(", ")));
                    }
                    _ => actions.call_tool(id, &arguments, &settings),
                }
            }
        }
        actions.ask_if_idle(&call);
        Ok(actions)
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_custom_worker_searches_its_own_way_and_runs_what_it_finds_with_call_tool() {
    let provider = serve(vec![
        asks(&[tool_use(0, "t1", "find_tools", json!({}))]),
        asks(&[tool_use(0, "t2", CALL_TOOL, calling("alpha"))]),
        answer("Done."),
    ])
    .await;
    let opus = "claude-opus-5-5";
    let catalog = catalog(&provider.url, Provider::Anthropic, opus, &["alpha"]).await;
    let dir = tempdir().unwrap();
    let host = host_with(dir.path(), catalog, |t| Arc::new(OwnSearch(t)), vec![]);

    let mut updates = turn_in(&host, SESSION, "default", json!("Go.")).await;
    assert_eq!(closed(&mut updates, BRANCH).await.0, Outcome::Ok);

    let sent = provider.sent();
    assert_eq!(tools(&sent[0]), ["call_tool", "find_tools"]);
    let path = path(&host, SESSION).await;
    let results: Vec<&Message> = path.iter().filter(|m| m.role == Role::Tool).collect();
    assert_eq!(*results[0], Message::tool("t1", "alpha"));
    assert_eq!(*results[1], Message::tool("t2", ""));
}

#[tokio::test(flavor = "multi_thread")]
async fn call_tool_runs_only_a_deferred_tool_with_an_object() {
    let provider = serve(vec![
        gpt_asks("t1", CALL_TOOL, json!({"name": "alpha", "arguments": "{}"})),
        gpt_asks("t2", CALL_TOOL, json!({"name": "alpha"})),
        gpt_asks("t3", CALL_TOOL, calling(TOOL_SEARCH)),
        gpt_answer("Done."),
    ])
    .await;
    let catalog = catalog(&provider.url, Provider::Openai, "gpt-5.1", &["alpha"]).await;
    let dir = tempdir().unwrap();
    let host = host_with(dir.path(), catalog, |t| Arc::new(Worker(t)), vec![]);

    let mut updates = turn_in(&host, SESSION, "default", json!("Go.")).await;
    assert_eq!(closed(&mut updates, BRANCH).await.0, Outcome::Ok);

    let path = path(&host, SESSION).await;
    let results: Vec<&Message> = path.iter().filter(|m| m.role == Role::Tool).collect();
    let object = "call_tool takes alpha's arguments as an object";
    assert_eq!(*results[0], Message::failed("t1", object));
    assert_eq!(*results[1], Message::failed("t2", object));
    let direct = "call tool_search directly, not with call_tool";
    assert_eq!(*results[2], Message::failed("t3", direct));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_search_result_is_named_not_shown_when_it_is_too_big() {
    let provider = serve(vec![
        gpt_asks("t1", TOOL_SEARCH, json!({"query": "alpha"})),
        gpt_answer("Done."),
    ])
    .await;
    let catalog = catalog(&provider.url, Provider::Openai, "gpt-5.1", &["alpha"]).await;
    let small = [("default".into(), json!({"max_inline": 20}))].into();
    catalog
        .0
        .lock()
        .unwrap()
        .agents
        .get_mut("default")
        .unwrap()
        .workers = small;
    let dir = tempdir().unwrap();
    let host = host_with(dir.path(), catalog, |t| Arc::new(Worker(t)), vec![]);

    let mut updates = turn_in(&host, SESSION, "default", json!("Go.")).await;
    assert_eq!(closed(&mut updates, BRANCH).await.0, Outcome::Ok);

    let path = path(&host, SESSION).await;
    let found = path.iter().find(|m| m.role == Role::Tool).unwrap();
    assert!(matches!(found.content[0], Part::Text { shown: false, .. }));
    let named = "is not shown. Read it with read_attachment";
    let says = |part: &Part| matches!(part, Part::Text { text, .. } if text.contains(named));
    assert!(says(&found.content[1]), "{found:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn settings_made_again_defer_nothing_once_the_agent_stops_deferring() {
    let provider = serve(vec![answer("One."), answer("Two.")]).await;
    let deferring = Agent {
        defer: true,
        ..Agent::new("claude", "claude-opus-5-5")
    };
    let manifest = Manifest {
        agents: HashMap::from([("default".into(), deferring)]),
        llms: HashMap::from([("claude".into(), llm(Provider::Anthropic, &provider.url))]),
        ..Manifest::default()
    };
    let catalog = Arc::new(Changing(Mutex::new(manifest)));
    let dir = tempdir().unwrap();
    let host = host_with(dir.path(), catalog.clone(), |t| Arc::new(Worker(t)), vec![]);
    let offered =
        json!({"config": {"tools": [{"name": "screen", "input_schema": {"type": "object"}}]}});
    let mut updates = turn_in(&host, SESSION, "default", offered).await;
    assert_eq!(closed(&mut updates, BRANCH).await.0, Outcome::Ok);
    send(&host, SESSION, "one", json!("One?")).await;
    assert_eq!(closed(&mut updates, BRANCH).await.0, Outcome::Ok);

    let plain = Agent::new("claude", "claude-sonnet-5");
    catalog
        .0
        .lock()
        .unwrap()
        .agents
        .insert("default".into(), plain);
    send(&host, SESSION, "two", json!("Two?")).await;
    assert_eq!(closed(&mut updates, BRANCH).await.0, Outcome::Ok);

    let sent = provider.sent();
    assert_eq!(tools(&sent[0]), ["call_tool", "tool_search"]);
    assert_eq!(sent[1]["model"], "claude-sonnet-5");
    assert_eq!(tools(&sent[1]), ["screen"]);
}
