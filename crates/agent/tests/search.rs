mod support;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use actor_host::{Executor, Run};
use async_trait::async_trait;
use serde_json::{Value, json};
use substructure::{BRANCH, Command, Outcome};
use substructure_agent::{
    Actions, Agent, CALL_TOOL, Manifest, McpServer, Message, Provider, Role, Tool, Toolbox, Turn,
    Worker, call_tool, command, user,
};
use support::host::{SESSION, answer, asks, closed, host_with, path, tool_use, turn_in};
use support::provider::{Answer, serve};
use support::{Changing, assert_extends, llm, mcp, sse, tools};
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

/// OpenAI's model calling tool `name` as `id` with `arguments`.
fn uses(id: &str, name: &str, arguments: Value) -> Answer {
    let function = json!({"name": name, "arguments": arguments.to_string()});
    let call = json!({"index": 0, "id": id, "function": function});
    Answer::Stream(sse(&[
        json!({"choices": [{"delta": {"tool_calls": [call]}}]}),
        json!({"choices": [{"delta": {}, "finish_reason": "tool_calls"}]}),
        json!({"choices": [], "usage": {"prompt_tokens": 10, "completion_tokens": 5}}),
    ]))
}

/// OpenAI's model saying `text`.
fn says(text: &str) -> Answer {
    Answer::Stream(sse(&[
        json!({"choices": [{"delta": {"content": text}}]}),
        json!({"choices": [{"delta": {}, "finish_reason": "stop"}]}),
        json!({"choices": [], "usage": {"prompt_tokens": 10, "completion_tokens": 5}}),
    ]))
}

/// `call_tool` calling `name` with no arguments.
fn calling(name: &str) -> Value {
    json!({"name": name, "arguments": {}})
}

#[tokio::test(flavor = "multi_thread")]
async fn a_deferred_tool_is_found_and_called_the_same_way_on_openai() {
    let provider = serve(vec![
        uses("t1", "tool_search", json!({"query": "alpha"})),
        uses("t2", CALL_TOOL, calling("alpha")),
        uses("t3", CALL_TOOL, calling("omega")),
        says("Done."),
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
    let tools = sent[0]["tools"].as_array().unwrap().iter();
    let names: Vec<&str> = tools
        .map(|tool| tool["function"]["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["call_tool", "tool_search"]);
    let messages = sent[1]["messages"].as_array().unwrap();
    let alpha = r#"{"description":"Does alpha.","input_schema":{"type":"object"},"name":"alpha"}"#;
    let found = format!("Found tools, to call with call_tool:\n{alpha}");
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
        settings.defer();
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
