mod support;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use actor_host::{Host, Update, Updates};
use serde_json::{Value, json};
use substructure::{BRANCH, Event, Outcome};
use substructure_agent::{
    Agent, Catalog, Context, Error, Llm, MODEL, Manifest, McpServer, Message, Mode, Provider, Role,
    Subagent, Worker, render,
};
use support::host::{
    SESSION, answer, asking, attach, closed, host_with, next, path, send, turn_in,
};
use support::provider::{Answer, serve};
use support::{Changing, assert_extends, llm, mcp, model_call, parse, settings, sse, tools};
use tempfile::tempdir;

const OPUS: &str = "claude-opus-5-5";

fn host_on(dir: &std::path::Path, catalog: Arc<dyn Catalog>) -> Arc<Host> {
    host_with(dir, catalog, |toolbox| Arc::new(Worker(toolbox)), vec![])
}

/// `agents` on an Anthropic block `claude` at `url`, whose settings may
/// change.
fn changing(url: &str, agents: Vec<(&str, Agent)>) -> Arc<Changing> {
    let agents = agents.into_iter().map(|(name, agent)| (name.into(), agent));
    let manifest = Manifest {
        agents: agents.collect(),
        llms: HashMap::from([("claude".into(), llm(Provider::Anthropic, url))]),
        ..Manifest::default()
    };
    Arc::new(Changing(Mutex::new(manifest)))
}

fn agent(system: &str) -> Agent {
    Agent {
        system: system.into(),
        effort: Some("high".into()),
        ..Agent::new("claude", OPUS)
    }
}

/// Starts `main` in `session` with `agent`, sends it `text`, and waits for
/// the turn to close `ok`.
async fn ask_new(host: &Arc<Host>, session: &str, agent: &str, text: &str) -> Updates {
    let mut updates = turn_in(host, session, agent, json!(text)).await;
    assert_eq!(closed(&mut updates, BRANCH).await.0, Outcome::Ok);
    updates
}

async fn ask(host: &Arc<Host>, updates: &mut Updates, id: &str, text: &str) {
    send(host, SESSION, id, json!(text)).await;
    assert_eq!(closed(updates, BRANCH).await.0, Outcome::Ok);
}

/// The model thinking `thought`, then the blocks of `then` after it.
fn thinks(thought: &str, then: &[Value], stop: &str) -> Answer {
    let mut events = vec![
        json!({"type": "message_start", "message": {"usage": {"input_tokens": 10}}}),
        json!({"type": "content_block_start", "index": 0, "content_block": {"type": "thinking", "thinking": ""}}),
        json!({"type": "content_block_delta", "index": 0, "delta": {"type": "thinking_delta", "thinking": thought}}),
        json!({"type": "content_block_delta", "index": 0, "delta": {"type": "signature_delta", "signature": "c2ln"}}),
    ];
    events.extend(then.iter().cloned());
    events.push(json!({"type": "message_delta", "delta": {"stop_reason": stop}, "usage": {"output_tokens": 5}}));
    Answer::Stream(sse(&events))
}

fn says(thought: &str, text: &str) -> Answer {
    let then = [
        json!({"type": "content_block_start", "index": 1, "content_block": {"type": "text", "text": ""}}),
        json!({"type": "content_block_delta", "index": 1, "delta": {"type": "text_delta", "text": text}}),
    ];
    thinks(thought, &then, "end_turn")
}

fn calls(thought: &str, name: &str, input: &str) -> Answer {
    let then = [
        json!({"type": "content_block_start", "index": 1, "content_block": {"type": "tool_use", "id": "t1", "name": name, "input": {}}}),
        json!({"type": "content_block_delta", "index": 1, "delta": {"type": "input_json_delta", "partial_json": input}}),
    ];
    thinks(thought, &then, "tool_use")
}

/// The thoughts a request echoes, in order.
fn thoughts(request: &Value) -> Vec<&str> {
    let turns = request["messages"].as_array().unwrap();
    let blocks = turns.iter().flat_map(|t| t["content"].as_array().unwrap());
    let thinking = blocks.filter(|block| block["type"] == "thinking");
    thinking
        .map(|block| block["thinking"].as_str().unwrap())
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn an_agents_new_prompt_reaches_new_branches_only() {
    let provider = serve(vec![answer("One."), answer("Two."), answer("New.")]).await;
    let catalog = changing(&provider.url, vec![("default", agent("First."))]);
    let dir = tempdir().unwrap();
    let host = host_on(dir.path(), catalog.clone());
    let mut updates = ask_new(&host, SESSION, "default", "One?").await;
    let edited = agent("Second.");
    catalog
        .0
        .lock()
        .unwrap()
        .agents
        .insert("default".into(), edited);

    ask(&host, &mut updates, "two", "Two?").await;
    let _fresh = ask_new(&host, "fresh", "default", "New?").await;

    let sent = provider.sent();
    assert_eq!(sent[1]["system"], sent[0]["system"]);
    assert_eq!(sent[1]["tools"], sent[0]["tools"]);
    let requests = provider.requests.lock().unwrap();
    assert_extends(&requests[1], &requests[0]);
    assert_eq!(sent[0]["system"][0]["text"], "First.");
    assert_eq!(sent[2]["system"][0]["text"], "Second.");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_config_change_replaces_only_the_settings_it_names() {
    let provider = serve(vec![answer("One."), answer("Two."), answer("Three.")]).await;
    let lead = Agent {
        subagents: vec![forked("helper")],
        ..agent("First.")
    };
    let agents = vec![("default", lead), ("helper", agent("You help."))];
    let catalog = changing(&provider.url, agents);
    let dir = tempdir().unwrap();
    let host = host_on(dir.path(), catalog.clone());
    let mut updates = ask_new(&host, SESSION, "default", "One?").await;
    let edited = agent("Second.");
    catalog
        .0
        .lock()
        .unwrap()
        .agents
        .insert("default".into(), edited);

    configure(&host, &mut updates, "low", json!({"effort": "low"})).await;
    ask(&host, &mut updates, "two", "Two?").await;
    configure(&host, &mut updates, "mine", json!({"system": "Mine."})).await;
    ask(&host, &mut updates, "three", "Three?").await;

    let sent = provider.sent();
    assert_eq!(tools(&sent[0]), ["helper"]);
    assert_eq!(sent[1]["output_config"]["effort"], "low");
    assert_eq!(sent[1]["system"], sent[0]["system"]);
    assert_eq!(tools(&sent[1]), tools(&sent[0]));
    assert_eq!(sent[2]["system"][0]["text"], "Mine.");
    assert_eq!(sent[2]["output_config"]["effort"], "low");
    assert_eq!(tools(&sent[2]), tools(&sent[0]));
}

async fn configure(host: &Arc<Host>, updates: &mut Updates, id: &str, change: Value) {
    send(host, SESSION, id, json!({ "config": change })).await;
    assert_eq!(closed(updates, BRANCH).await.0, Outcome::Ok);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_branch_keeps_its_rules_and_is_never_told_to_call_a_tool_it_is_not_offered() {
    let provider = serve(vec![answer("One."), answer("Two.")]).await;
    let agent = Agent {
        system: "Hi.".into(),
        max_tokens: Some(1000),
        ..Agent::new("claude", "house-model")
    };
    let catalog = changing(&provider.url, vec![("default", agent.clone())]);
    let dir = tempdir().unwrap();
    let host = host_on(dir.path(), catalog.clone());
    let mut updates = ask_new(&host, SESSION, "default", "One?").await;
    let edited = Agent {
        workers: [("default".to_owned(), json!({"max_inline": 10}))].into(),
        ..agent
    };
    catalog
        .0
        .lock()
        .unwrap()
        .agents
        .insert("default".into(), edited);

    let file = attach(dir.path(), &[b'x'; 100], "text/plain", "notes.txt").await;
    send(&host, SESSION, "two", asking("Two?", vec![file])).await;
    assert_eq!(closed(&mut updates, BRANCH).await.0, Outcome::Ok);

    let sent = provider.sent();
    assert_eq!(tools(&sent[1]), Vec::<&str>::new());
    let messages = sent[1]["messages"].to_string();
    assert!(!messages.contains("read_attachment"), "{messages}");
    assert!(messages.contains(&"x".repeat(100)), "{messages}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_branch_keeps_the_tools_an_mcp_server_had_and_a_gone_one_fails() {
    let provider = serve(vec![
        answer("One."),
        calls("Use it.", "drop", "{}"),
        answer("It's gone."),
        answer("New."),
    ])
    .await;
    let before = mcp::serve_tools(vec!["keep".into(), "drop".into()]).await;
    let server = |url: String| McpServer {
        url,
        headers: Default::default(),
        timeout: std::time::Duration::from_secs(10),
    };
    let with_tools = Agent {
        mcp: vec!["tools".into()],
        ..agent("You use tools.")
    };
    let catalog = changing(&provider.url, vec![("default", with_tools)]);
    catalog.0.lock().unwrap().mcp = HashMap::from([("tools".into(), server(before))]);
    let dir = tempdir().unwrap();
    let host = host_on(dir.path(), catalog.clone());
    let mut updates = ask_new(&host, SESSION, "default", "One?").await;
    let after = mcp::serve_tools(vec!["keep".into(), "new".into()]).await;
    catalog.0.lock().unwrap().mcp = HashMap::from([("tools".into(), server(after))]);

    ask(&host, &mut updates, "two", "Two?").await;
    let _fresh = ask_new(&host, "fresh", "default", "New?").await;

    let sent = provider.sent();
    assert_eq!(tools(&sent[0]), ["drop", "keep"]);
    assert_eq!(tools(&sent[1]), tools(&sent[0]));
    assert_eq!(tools(&sent[2]), tools(&sent[0]));
    assert_eq!(tools(&sent[3]), ["keep", "new"]);
    let path = path(&host, SESSION).await;
    let result = path.iter().find(|m| m.role == Role::Tool).unwrap();
    assert!(result.error, "{result:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_forked_subagent_echoes_only_reasoning_made_under_its_own_settings() {
    let provider = serve(vec![
        says("T1", "One."),
        calls("T2", "helper", r#"{"task": "Look."}"#),
        calls("H1", "nothing", "{}"),
        says("H2", "Looked."),
        says("T3", "Done."),
    ])
    .await;
    let lead = Agent {
        subagents: vec![forked("helper")],
        ..agent("You lead.")
    };
    let agents = vec![("lead", lead), ("helper", agent("You help."))];
    let dir = tempdir().unwrap();
    let host = host_on(dir.path(), changing(&provider.url, agents));
    let mut updates = ask_new(&host, SESSION, "lead", "One?").await;

    delegate(&host, &mut updates).await;

    let sent = provider.sent();
    assert_eq!(sent[2]["system"][0]["text"], "You help.");
    assert_eq!(thoughts(&sent[2]), Vec::<&str>::new());
    assert_eq!(thoughts(&sent[3]), ["H1"]);
    assert_eq!(thoughts(&sent[4]), ["T1", "T2"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_forked_subagent_of_the_same_agent_keeps_its_callers_reasoning() {
    let provider = serve(vec![
        says("T1", "One."),
        calls("T2", "default", r#"{"task": "Look."}"#),
        says("C1", "Looked."),
        says("T3", "Done."),
    ])
    .await;
    let itself = Agent {
        subagents: vec![forked("default")],
        ..agent("You work.")
    };
    let catalog = changing(&provider.url, vec![("default", itself)]);
    let dir = tempdir().unwrap();
    let host = host_on(dir.path(), catalog.clone());
    let mut updates = ask_new(&host, SESSION, "default", "One?").await;
    let edited = Agent {
        subagents: vec![forked("default")],
        ..agent("You work hard.")
    };
    catalog
        .0
        .lock()
        .unwrap()
        .agents
        .insert("default".into(), edited);

    delegate(&host, &mut updates).await;

    let sent = provider.sent();
    assert_eq!(sent[2]["system"][0]["text"], "You work.");
    assert_eq!(thoughts(&sent[2]), ["T1"]);
    let requests = provider.requests.lock().unwrap();
    assert_extends(&requests[2], &requests[1]);
}

/// Asks `Two?`, and waits for the subagent's turn and then the caller's.
async fn delegate(host: &Arc<Host>, updates: &mut Updates) {
    send(host, SESSION, "two", json!("Two?")).await;
    for _ in 0..2 {
        assert_eq!(closed(updates, BRANCH).await.0, Outcome::Ok);
    }
}

fn forked(agent: &str) -> Subagent {
    Subagent {
        agent: agent.into(),
        description: None,
        context: Context::Fork,
        mode: Mode::Blocking,
    }
}

#[test]
fn tool_arguments_render_as_the_model_streamed_them() {
    let streamed = r#"{"zeta": 1.50, "alpha": {"b": 2, "a": 30}}"#;
    let anthropic = sse(&[
        json!({"type": "message_start", "message": {"usage": {"input_tokens": 10}}}),
        json!({"type": "content_block_start", "index": 0, "content_block": {"type": "tool_use", "id": "t1", "name": "go", "input": {}}}),
        json!({"type": "content_block_delta", "index": 0, "delta": {"type": "input_json_delta", "partial_json": streamed}}),
        json!({"type": "message_delta", "delta": {"stop_reason": "tool_use"}}),
    ]);
    let compact = r#"{"zeta":1.50,"alpha":{"b":2,"a":30}}"#;
    let openai = sse(&[
        json!({"choices": [{"delta": {"tool_calls": [{"index": 0, "id": "t1", "function": {"name": "go", "arguments": compact}}]}}]}),
        json!({"choices": [{"delta": {}, "finish_reason": "tool_calls"}]}),
        json!({"choices": [], "usage": {"prompt_tokens": 10, "completion_tokens": 5}}),
    ]);
    let rendered = [
        (
            Provider::Anthropic,
            anthropic,
            format!(r#""input":{compact}"#),
        ),
        (
            Provider::Openai,
            openai,
            format!(r#""arguments":{}"#, json!(compact)),
        ),
    ];
    for (provider, stream, expected) in rendered {
        let (_, reply) = parse(provider, &stream).unwrap();
        let stored = serde_json::to_string(&reply.message).unwrap();
        let answer: Message = serde_json::from_str(&stored).unwrap();
        let path = [Message::user("Go."), answer, Message::tool("t1", "Gone.")];
        let call = model_call(provider);
        let bytes = render(
            &path,
            &call,
            &settings(provider),
            &Llm::new(provider),
            &Default::default(),
        );
        let request = String::from_utf8(bytes.unwrap()).unwrap();
        assert!(request.contains(&expected), "{provider:?}: {request}");
    }
}

#[test]
fn only_adaptive_thinking_on_anthropics_api_drops_reasoning_bound_elsewhere() {
    let path = [Message::user("Hi.")];
    let call = model_call(Provider::Anthropic);
    let thinking = |llm: &Llm, effort: Option<&str>| {
        let given = substructure_agent::Settings {
            effort: effort.map(Into::into),
            ..settings(Provider::Anthropic)
        };
        let bytes = render(&path, &call, &given, llm, &Default::default()).unwrap();
        serde_json::from_slice::<Value>(&bytes).unwrap()["thinking"].clone()
    };
    let anthropics = Llm::new(Provider::Anthropic);
    let gateway = llm(Provider::Anthropic, "https://gateway.example/v1");

    let drops =
        json!({"type": "adaptive", "block_binding": {"prefix_mismatch_behavior": "drop_block"}});
    assert_eq!(thinking(&anthropics, Some("high")), drops);
    assert_eq!(thinking(&anthropics, None), Value::Null);
    assert_eq!(
        thinking(&gateway, Some("high")),
        json!({"type": "adaptive"})
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn what_the_provider_changed_of_a_request_is_in_the_calls_close() {
    let dropped = json!([{"type": "thinking_dropped", "path": "messages.1.content.0", "reason": "prefix_binding_mismatch"}]);
    let provider = serve(vec![Answer::Stream(sse(&[
        json!({"type": "message_start", "message": {"usage": {"input_tokens": 10}, "input_transformations": []}}),
        json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
        json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "Hi."}}),
        json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"}, "usage": {"output_tokens": 5}, "input_transformations": dropped}),
    ]))])
    .await;
    let catalog = changing(&provider.url, vec![("default", agent("Hi."))]);
    let dir = tempdir().unwrap();
    let host = host_on(dir.path(), catalog);

    let mut updates = turn_in(&host, SESSION, "default", json!("Hi?")).await;

    let attributes = loop {
        if let Update::Event { event, .. } = next(&mut updates).await
            && let Event::CallClosed {
                call, attributes, ..
            } = *event
            && call.kind == MODEL
        {
            break attributes.unwrap();
        }
    };
    assert_eq!(attributes["input_transformations"], dropped);
}

#[test]
fn a_system_message_renders_in_place_where_a_model_takes_one() {
    let path = [Message::user("Hi."), Message::system("Answer in one word.")];
    let render = |provider, model: &str| {
        let call = substructure_agent::ModelCall {
            model: model.into(),
            ..model_call(provider)
        };
        let llm = Llm::new(provider);
        let bytes = render(&path, &call, &settings(provider), &llm, &Default::default())?;
        Ok::<Value, Error>(serde_json::from_slice(&bytes).unwrap())
    };

    let anthropic = render(Provider::Anthropic, "claude-fable-5-2-20261101").unwrap();
    let system = &anthropic["messages"][1];
    assert_eq!(system["role"], "system");
    assert_eq!(system["content"][0]["text"], "Answer in one word.");
    let refused = render(Provider::Anthropic, "claude-sonnet-5");
    let reason = "claude-sonnet-5 takes no system messages".to_owned();
    assert_eq!(refused, Err(Error::Failed(reason)));
    let openai = render(Provider::Openai, "gpt-5.1").unwrap();
    let system =
        json!({"role": "system", "content": [{"type": "text", "text": "Answer in one word."}]});
    assert_eq!(openai["messages"][2], system);
}
