mod support;

use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{Value, json};
use substructure::{BRANCH, Command, Outcome};
use substructure_agent::{
    Actions, Agent, CALL_TOOL, McpServer, Message, ModelCall, Part, Provider, Role, TOOL_SEARCH,
    Tool, Toolbox, Turn, Worker, command, user,
};
use substructure_host::{Executor, Run};
use support::host::{
    SESSION, answer, asks, closed, gpt_answer, gpt_asks, host, host_with, path, send, tool_use,
    turn_in,
};
use support::provider::serve;
use support::{Changing, assert_extends, llm, manifest, mcp, tools};
use tempfile::tempdir;

/// Agent `default` on `model` of `provider`'s block at `url`, which defers
/// the tools of MCP server `tools`, whose tools are `names`.
async fn catalog(url: &str, provider: Provider, model: &str, names: &[&str]) -> Arc<Changing> {
    let block = match provider {
        Provider::Anthropic => "claude",
        Provider::Openai => "gpt",
    };
    let agent = Agent {
        mcp: Some(vec!["tools".into()]),
        defer: Some(true),
        ..Agent::new(block, model)
    };
    let names = names.iter().map(|name| name.to_string()).collect();
    let server = McpServer::new(&mcp::serve_tools(names).await);
    let mut manifest = manifest(url, vec![("default", agent)], vec![("tools", server)]);
    manifest
        .llms
        .insert("gpt".into(), llm(Provider::Openai, url));
    Changing::new(manifest)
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
    let host = host(dir.path(), catalog);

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

#[tokio::test(flavor = "multi_thread")]
async fn a_search_for_a_servers_name_finds_its_tools() {
    let search = tool_use(0, "t1", TOOL_SEARCH, json!({"query": "tools"}));
    let provider = serve(vec![asks(&[search]), answer("Done.")]).await;
    let opus = "claude-opus-5-5";
    let names = ["alpha", "beta"];
    let catalog = catalog(&provider.url, Provider::Anthropic, opus, &names).await;
    let dir = tempdir().unwrap();
    let host = host(dir.path(), catalog);

    let mut updates = turn_in(&host, SESSION, "default", json!("Go.")).await;
    assert_eq!(closed(&mut updates, BRANCH).await.0, Outcome::Ok);

    let path = path(&host, SESSION).await;
    let found = path.iter().find(|m| m.role == Role::Tool).unwrap();
    let Part::Text { text, .. } = &found.content[0] else {
        panic!("{found:?}");
    };
    assert!(
        text.contains(r#""name":"alpha""#) && text.contains(r#""name":"beta""#),
        "{text}"
    );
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
        let mut actions = Actions::new(&turn);
        let Some(request) = &turn.request else {
            return Ok(actions);
        };
        let appended = actions.list.len();
        let Some(mut config) = Worker(self.0.clone())
            .config(run, &turn, &mut actions)
            .await?
        else {
            return Ok(actions);
        };
        if actions.list.len() > appended {
            config.tools.retain(|tool| tool.kind != TOOL_SEARCH);
            let find = Tool::new("find_tools", "Finds tools.", json!({}), "find_tools");
            config.offer(find, false)?;
            actions.config(json!({ "tools": config.tools }))?;
        }
        let call = ModelCall::default();
        if !turn.model_asked() {
            actions.append(&user(request)?.ok_or("a request has a message")?)?;
        }
        for closed in &turn.closed {
            if let Some(result) = closed.tool_result() {
                actions.append(&result)?;
            }
            let Some(answer) = closed.answer() else {
                continue;
            };
            let answer = answer?;
            actions.append(&answer)?;
            if answer.tool_calls().is_empty() {
                actions.finish(&answer)?;
            }
            for (id, name, arguments) in answer.tool_calls() {
                match name {
                    "find_tools" => {
                        let found = config.deferred.iter().map(|tool| tool.name.as_str());
                        let found: Vec<&str> = found.collect();
                        actions.append(&Message::tool(id, found.join(", ")))?;
                    }
                    _ => actions.call_tool(id, &arguments, &config)?,
                }
            }
        }
        if actions.idle() {
            actions.ask_model(&call)?;
        }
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
    let host = host(dir.path(), catalog);

    let mut updates = turn_in(&host, SESSION, "default", json!("Go.")).await;
    assert_eq!(closed(&mut updates, BRANCH).await.0, Outcome::Ok);

    let path = path(&host, SESSION).await;
    let results: Vec<&Message> = path.iter().filter(|m| m.role == Role::Tool).collect();
    let object = r#"call_tool's arguments are wrong: /arguments: "{}" is not of type "object""#;
    assert_eq!(*results[0], Message::failed("t1", object));
    let none = r#"call_tool's arguments are wrong: "arguments" is a required property"#;
    assert_eq!(*results[1], Message::failed("t2", none));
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
    catalog
        .manifest
        .lock()
        .unwrap()
        .agents
        .get_mut("default")
        .unwrap()
        .max_result_in_context = Some(20);
    let dir = tempdir().unwrap();
    let host = host(dir.path(), catalog);

    let mut updates = turn_in(&host, SESSION, "default", json!("Go.")).await;
    assert_eq!(closed(&mut updates, BRANCH).await.0, Outcome::Ok);

    let path = path(&host, SESSION).await;
    let found = path.iter().find(|m| m.role == Role::Tool).unwrap();
    assert!(matches!(found.content[0], Part::Text { shown: false, .. }));
    let named = "is not shown. Read it with file_read.";
    let says = |part: &Part| matches!(part, Part::Text { text, .. } if text.contains(named));
    assert!(says(&found.content[1]), "{found:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_preset_named_again_defers_nothing_once_it_stops_deferring() {
    let provider = serve(vec![answer("One."), answer("Two.")]).await;
    let opus = "claude-opus-5-5";
    let catalog = catalog(&provider.url, Provider::Anthropic, opus, &["alpha"]).await;
    let dir = tempdir().unwrap();
    let host = host(dir.path(), catalog.clone());
    let mut updates = turn_in(&host, SESSION, "default", json!("One?")).await;
    assert_eq!(closed(&mut updates, BRANCH).await.0, Outcome::Ok);

    let plain = Agent {
        mcp: Some(vec!["tools".into()]),
        ..Agent::new("claude", "claude-sonnet-5")
    };
    catalog
        .manifest
        .lock()
        .unwrap()
        .agents
        .insert("default".into(), plain);
    let read = json!({"agent": "default"});
    send(&host, SESSION, "read", read).await;
    assert_eq!(closed(&mut updates, BRANCH).await.0, Outcome::Ok);
    send(&host, SESSION, "two", json!("Two?")).await;
    assert_eq!(closed(&mut updates, BRANCH).await.0, Outcome::Ok);

    let sent = provider.sent();
    assert_eq!(tools(&sent[0]), ["call_tool", "tool_search"]);
    assert_eq!(sent[1]["model"], "claude-sonnet-5");
    assert_eq!(tools(&sent[1]), ["alpha"]);
}
