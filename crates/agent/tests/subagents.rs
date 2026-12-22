mod support;

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use axum::http::StatusCode;
use serde_json::{Value, json};
use substructure::{Action, Close, Command, Event, Outcome};
use substructure_agent::{Agent, MODEL, Message, Subagent};
use substructure_host::{Host, Update};
use support::host::*;
use support::provider::{Answer, serve};
use support::{LEAD, RESEARCHER, assert_extends, manifest, sse, tools};
use tempfile::tempdir;
use tokio::sync::Notify;

/// Subagent `name`, which starts as preset `agent`.
fn subagent(name: &str, agent: Option<&str>) -> Subagent {
    let description = match name {
        "researcher" => "Finds and summarises sources.",
        _ => "Works on a part.",
    };
    Subagent {
        name: name.into(),
        description: description.into(),
        agent: agent.map(str::to_owned),
        config: None,
    }
}

/// A preset on block `claude`, with `subagents`.
fn agent(model: &str, system: &str, subagents: Vec<Subagent>) -> Agent {
    Agent {
        system: Some(system.into()),
        subagents: Some(subagents),
        ..support::agent(model)
    }
}

/// `lead`, which calls `researcher` from an empty root.
fn lead_and_researcher() -> Vec<(&'static str, Agent)> {
    let researcher = subagent("researcher", Some("researcher"));
    let lead = agent(LEAD, "You lead.", vec![researcher]);
    let researcher = agent(RESEARCHER, "You research.", vec![]);
    vec![("lead", lead), ("researcher", researcher)]
}

fn host(dir: &Path, url: &str, agents: Vec<(&str, Agent)>) -> Arc<Host> {
    support::host::host(dir, Arc::new(manifest(url, agents, vec![])))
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

    let ok = (Outcome::Ok, Some(finished("Caching has two papers.")));
    assert_eq!(ended(&mut updates, "turn").await, ok);
    let path = path(&host, SESSION).await;
    assert_eq!(path.len(), 4);
    assert_eq!(path[2], Message::tool("t1", "Two papers."));
    let sent = provider.sent();
    assert_eq!(tools(&sent[0]), ["subagent"]);
    let offered = sent[0]["tools"].as_array().unwrap().iter();
    let subagent = offered.into_iter().find(|tool| tool["name"] == "subagent");
    let description = &subagent.unwrap()["description"];
    let listed = "Give a task to another agent, which sees only the task. The agents:\n\
        - researcher: Finds and summarises sources.\n\
        Or leave agent out, and a copy of you that knows this conversation does it.";
    assert_eq!(description, listed);
    assert_eq!(sent[1]["model"], RESEARCHER);
    assert_eq!(sent[1]["system"][0]["text"], "You research.");
    let task = &sent[1]["messages"];
    assert_eq!(task.as_array().unwrap().len(), 1);
    assert_eq!(task[0]["content"][0]["text"], "Find sources on caching.");
    let requests = provider.requests.lock().unwrap();
    assert_extends(&requests[2], &requests[0]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_copy_of_the_caller_extends_its_request() {
    let provider = serve(vec![
        copies("Check part A."),
        answer("A is fine."),
        answer("All is fine."),
    ])
    .await;
    let dir = tempdir().unwrap();
    let lead = agent(LEAD, "You lead.", vec![subagent("lead", Some("lead"))]);
    let host = host(dir.path(), &provider.url, vec![("lead", lead)]);

    let mut updates = turn_in(&host, SESSION, "lead", json!("Review the plan.")).await;

    assert_eq!(ended(&mut updates, "turn").await.0, Outcome::Ok);
    let sent = provider.sent();
    let said = &sent[1]["messages"][0]["content"];
    assert_eq!(
        [&said[0]["text"], &said[1]["text"]],
        ["Review the plan.", "Check part A."]
    );
    let requests = provider.requests.lock().unwrap();
    assert_extends(&requests[1], &requests[0]);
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
    let lead = agent(LEAD, "You lead.", vec![subagent("lead", Some("lead"))]);
    let host = host(dir.path(), &provider.url, vec![("lead", lead)]);

    let mut updates = turn_in(&host, SESSION, "lead", json!("Dig.")).await;

    assert_eq!(ended(&mut updates, "turn").await.0, Outcome::Ok);
    let sent = provider.sent();
    let offered: Vec<Vec<&str>> = sent.iter().map(tools).collect();
    let none: Vec<&str> = Vec::new();
    assert_eq!(
        offered,
        [
            vec!["subagent"],
            vec!["subagent"],
            none,
            vec!["subagent"],
            vec!["subagent"]
        ]
    );
    assert_eq!(
        path(&host, SESSION).await[2],
        Message::tool("t1", "Middle.")
    );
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
    assert_eq!(path(&host, SESSION).await[2], failed);
    let sent = provider.sent();
    let result = &sent[2]["messages"][2]["content"][0];
    assert_eq!(result["is_error"], true);
}

/// A copy of the caller keeps its tools at `max_depth`, so it shares its
/// caller's prefix, but can't start a subagent.
#[tokio::test(flavor = "multi_thread")]
async fn a_copy_at_max_depth_keeps_its_callers_tools() {
    let provider = serve(vec![
        copies("Check part A."),
        copies("Check it again."),
        answer("A is fine."),
        answer("All is fine."),
    ])
    .await;
    let dir = tempdir().unwrap();
    let lead = Agent {
        max_depth: Some(1),
        ..agent(LEAD, "You lead.", vec![subagent("lead", Some("lead"))])
    };
    let host = host(dir.path(), &provider.url, vec![("lead", lead)]);

    let mut updates = turn_in(&host, SESSION, "lead", json!("Review the plan.")).await;

    assert_eq!(ended(&mut updates, "turn").await.0, Outcome::Ok);
    let requests = provider.requests.lock().unwrap().clone();
    assert_extends(&requests[1], &requests[0]);
    let sent = provider.sent();
    let result = &sent[2]["messages"][2]["content"][0];
    assert_eq!(result["is_error"], true);
    let refused = "A copy of you can't start: the depth limit, 1, is reached";
    assert_eq!(result["content"][0]["text"], refused);
    let updates: Vec<Value> = host
        .events(SESSION, 0, substructure::Position::MAX, None)
        .await
        .unwrap()
        .into_iter()
        .filter_map(|event| match event {
            Event::NodeAppended { node, branch, .. }
                if node.body["config"].is_object() && branch != "main".into() =>
            {
                Some(node.body)
            }
            _ => None,
        })
        .collect();
    let [update] = &updates[..] else {
        panic!("one update: {updates:?}")
    };
    assert_eq!(update["config"]["depth"], 1);
    let shared = &update["config"]["workspace"];
    assert_eq!(*shared, json!(config_of(&host, SESSION).await.workspace));
}

#[tokio::test(flavor = "multi_thread")]
async fn three_blocking_subagents_run_at_once_and_their_results_extend_the_prefix() {
    let task = |index, id: &str| {
        let asked = json!({"agent": "researcher", "task": format!("Find {id}.")});
        tool_use(index, id, "subagent", asked)
    };
    let provider = serve(vec![
        asks(&[task(0, "t1"), task(1, "t2"), task(2, "t3")]),
        answer("Found."),
        answer("Found."),
        answer("Found."),
        answer("All found."),
    ])
    .await;
    let dir = tempdir().unwrap();
    let host = host(dir.path(), &provider.url, lead_and_researcher());

    let mut updates = turn_in(&host, SESSION, "lead", json!("Research.")).await;

    let ok = (Outcome::Ok, Some(finished("All found.")));
    assert_eq!(ended(&mut updates, "turn").await, ok);
    let path = path(&host, SESSION).await;
    let mut answered: Vec<&str> = path[2..5]
        .iter()
        .map(|result| {
            assert_eq!(result.content, Message::tool("", "Found.").content);
            result.tool_call_id.as_deref().unwrap()
        })
        .collect();
    answered.sort();
    assert_eq!(answered, ["t1", "t2", "t3"]);
    let requests = provider.requests.lock().unwrap();
    assert_extends(&requests[4], &requests[0]);
}

/// A request's close carries its answer's `tokens`, and a blocking child's
/// result on its caller's path has none.
#[tokio::test(flavor = "multi_thread")]
async fn tokens_reach_the_close_but_not_a_callers_result() {
    let provider = serve(vec![
        delegates("researcher", "Go."),
        answer("Found."),
        answer("Done."),
    ])
    .await;
    let dir = tempdir().unwrap();
    let host = host(dir.path(), &provider.url, lead_and_researcher());

    let mut updates = turn_in(&host, SESSION, "lead", json!("Hi.")).await;

    let (outcome, body) = ended(&mut updates, "turn").await;
    assert_eq!(outcome, Outcome::Ok);
    assert_eq!(body.unwrap()["tokens"], 15);
    let main = host.branch(SESSION, &"main".into()).await.unwrap().unwrap();
    let nodes = host.path(SESSION, &main.tip.unwrap()).await.unwrap();
    let result = nodes.iter().find(|n| n.body["role"] == "tool").unwrap();
    assert!(result.body.get("tokens").is_none(), "{:?}", result.body);
}
