mod support;

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use actor_host::{Host, Update, Updates};
use axum::http::StatusCode;
use serde_json::{Value, json};
use substructure::{Action, Close, Command, Event, Outcome};
use substructure_agent::{
    Agent, Context, Llm, MODEL, Manifest, Message, Provider, Subagent, Worker,
};
use support::host::*;
use support::provider::{Answer, serve};
use support::{assert_extends, sse};
use tempfile::tempdir;
use tokio::sync::Notify;

/// An agent on block `claude`, with `subagents`.
fn agent(model: &str, system: &str, subagents: &[(&str, Context)]) -> Agent {
    let subagents = subagents.iter().map(|(agent, context)| Subagent {
        agent: agent.to_string(),
        description: None,
        context: *context,
    });
    Agent {
        llm: "claude".into(),
        model: model.into(),
        description: None,
        effort: None,
        system: system.into(),
        max_tokens: Some(64_000),
        cache_ttl: None,
        mcp: Vec::new(),
        subagents: subagents.collect(),
        worker: "default".into(),
        workers: Default::default(),
    }
}

/// `lead`, which calls `researcher` from an empty root.
fn lead_and_researcher() -> HashMap<String, Agent> {
    let lead = agent(
        "claude-opus-5-5",
        "You lead.",
        &[("researcher", Context::Fresh)],
    );
    let researcher = Agent {
        description: Some("Finds and summarises sources.".into()),
        ..agent("claude-sonnet-5-5", "You research.", &[])
    };
    HashMap::from([("lead".into(), lead), ("researcher".into(), researcher)])
}

fn host(dir: &Path, url: &str, agents: HashMap<String, Agent>) -> Arc<Host> {
    let llm = Llm {
        base_url: Some(url.into()),
        key: "key".into(),
        ..Llm::new(Provider::Anthropic)
    };
    let manifest = Manifest {
        agents,
        llms: HashMap::from([("claude".into(), llm)]),
        ..Manifest::default()
    };
    host_with(dir, Arc::new(manifest), |t| Arc::new(Worker(t)), vec![])
}

/// The model calling subagent `agent` as `t1`.
fn delegates(agent: &str, task: &str) -> Answer {
    asks(&[tool_use(0, "t1", agent, json!({ "task": task }))])
}

/// Waits for call `id` to close.
async fn ended(updates: &mut Updates, id: &str) -> (Outcome, Option<Value>) {
    loop {
        if let Update::Event { event, .. } = next(updates).await
            && let Event::CallClosed {
                call,
                outcome,
                body,
                ..
            } = *event
            && call.id.0 == id
        {
            return (outcome, body);
        }
    }
}

fn sent(provider: &support::provider::Provider) -> Vec<Value> {
    let requests = provider.requests.lock().unwrap();
    let requests = requests.iter().map(|r| serde_json::from_slice(r).unwrap());
    requests.collect()
}

fn tools(request: &Value) -> Vec<&str> {
    let tools = request["tools"].as_array().map(Vec::as_slice);
    let tools = tools.unwrap_or_default().iter();
    tools.map(|tool| tool["name"].as_str().unwrap()).collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lead_gets_a_fresh_researchers_answer_as_the_tool_result() {
    let provider = serve(vec![
        delegates("researcher", "Find sources on caching."),
        answer("Two papers."),
        answer("Caching has two papers."),
    ])
    .await;
    let dir = tempdir().unwrap();
    let host = host(dir.path(), &provider.url, lead_and_researcher());

    let mut updates = turn_in(&host, SESSION, "lead", json!("Research caching.")).await;

    let answered = Message::assistant("Caching has two papers.");
    let ok = (Outcome::Ok, Some(serde_json::to_value(answered).unwrap()));
    assert_eq!(ended(&mut updates, "turn").await, ok);
    let path = path(&host, SESSION);
    assert_eq!(path.len(), 4);
    assert_eq!(path[2], Message::tool("t1", "Two papers."));
    let sent = sent(&provider);
    assert_eq!(tools(&sent[0]), ["researcher"]);
    let description = &sent[0]["tools"][0]["description"];
    assert_eq!(description, "Finds and summarises sources.");
    assert_eq!(sent[1]["model"], "claude-sonnet-5-5");
    assert_eq!(sent[1]["system"][0]["text"], "You research.");
    let task = &sent[1]["messages"];
    assert_eq!(task.as_array().unwrap().len(), 1);
    assert_eq!(task[0]["content"][0]["text"], "Find sources on caching.");
    let requests = provider.requests.lock().unwrap();
    assert_extends(&requests[2], &requests[0]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_forked_subagent_extends_its_callers_request() {
    let provider = serve(vec![
        delegates("lead", "Check part A."),
        answer("A is fine."),
        answer("All is fine."),
    ])
    .await;
    let dir = tempdir().unwrap();
    let lead = agent("claude-opus-5-5", "You lead.", &[("lead", Context::Fork)]);
    let host = host(
        dir.path(),
        &provider.url,
        HashMap::from([("lead".into(), lead)]),
    );

    let mut updates = turn_in(&host, SESSION, "lead", json!("Review the plan.")).await;

    assert_eq!(ended(&mut updates, "turn").await.0, Outcome::Ok);
    let requests = provider.requests.lock().unwrap();
    assert_extends(&requests[1], &requests[0]);
    let child: Value = serde_json::from_slice(&requests[1]).unwrap();
    let said = &child["messages"][0]["content"];
    assert_eq!(
        [&said[0]["text"], &said[1]["text"]],
        ["Review the plan.", "Check part A."]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_branch_at_max_depth_is_offered_no_subagents() {
    let provider = serve(vec![
        delegates("lead", "Go deeper."),
        delegates("lead", "Go deeper."),
        answer("Bottom."),
        answer("Middle."),
        answer("Top."),
    ])
    .await;
    let dir = tempdir().unwrap();
    let lead = agent("claude-opus-5-5", "You lead.", &[("lead", Context::Fresh)]);
    let host = host(
        dir.path(),
        &provider.url,
        HashMap::from([("lead".into(), lead)]),
    );

    let mut updates = turn_in(&host, SESSION, "lead", json!("Dig.")).await;

    assert_eq!(ended(&mut updates, "turn").await.0, Outcome::Ok);
    let sent = sent(&provider);
    let offered: Vec<Vec<&str>> = sent.iter().map(tools).collect();
    let none: Vec<&str> = Vec::new();
    assert_eq!(
        offered,
        [vec!["lead"], vec!["lead"], none, vec!["lead"], vec!["lead"]]
    );
    assert_eq!(path(&host, SESSION)[2], Message::tool("t1", "Middle."));
}

#[tokio::test(flavor = "multi_thread")]
async fn cancelling_the_leads_turn_cancels_the_researchers_model_call() {
    let dropped = Arc::new(Notify::new());
    let start_of = sse(&[
        json!({"type": "message_start", "message": {"usage": {"input_tokens": 10}}}),
        json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
        json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "Searching"}}),
    ]);
    let provider = serve(vec![
        delegates("researcher", "Find sources."),
        Answer::Hang(start_of, dropped.clone()),
    ])
    .await;
    let dir = tempdir().unwrap();
    let host = host(dir.path(), &provider.url, lead_and_researcher());
    let mut updates = turn_in(&host, SESSION, "lead", json!("Research.")).await;
    loop {
        if let Update::Progress { body, .. } = next(&mut updates).await {
            assert_eq!(body, json!({"text": "Searching"}));
            break;
        }
    }

    let cancel = Close::new("turn".into(), Outcome::Cancelled);
    let cancel = Command::Act(Action::Close(cancel));
    host.apply(SESSION, &"main".into(), cancel).await.unwrap();

    assert_eq!(closed(&mut updates, MODEL).await.0, Outcome::Cancelled);
    assert_eq!(ended(&mut updates, "turn").await.0, Outcome::Cancelled);
    let stopped = tokio::time::timeout(Duration::from_secs(10), dropped.notified());
    stopped.await.expect("the researcher's stream is dropped");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_subagent_gives_an_error_result_and_the_turn_goes_on() {
    let error = json!({"type": "error", "error": {"type": "invalid_request_error", "message": "no such model"}});
    let provider = serve(vec![
        delegates("researcher", "Find sources."),
        Answer::Status(StatusCode::BAD_REQUEST, error.to_string()),
        answer("I could not research it."),
    ])
    .await;
    let dir = tempdir().unwrap();
    let host = host(dir.path(), &provider.url, lead_and_researcher());

    let mut updates = turn_in(&host, SESSION, "lead", json!("Research.")).await;

    assert_eq!(ended(&mut updates, "turn").await.0, Outcome::Ok);
    let failed = Message::failed("t1", "400 Bad Request: no such model");
    assert_eq!(path(&host, SESSION)[2], failed);
    let sent = sent(&provider);
    let result = &sent[2]["messages"][2]["content"][0];
    assert_eq!(result["is_error"], true);
}
