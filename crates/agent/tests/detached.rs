//! Detached subagents, `wait`, and the single `subagent` tool. Each model
//! has its own script, as the lead and its subagents run at once.

mod support;

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use actor_host::{Host, Update, Updates};
use serde_json::{Value, json};
use substructure::{Action, BRANCH, Call, Close, Command, Event, Outcome};
use substructure_agent::{
    Agent, Context, Llm, Manifest, Message, Mode, Part, Provider, Subagent, WAIT, Worker,
};
use support::host::*;
use support::provider::{Answer, Live, serve_live};
use tempfile::tempdir;

const LEAD: &str = "claude-opus-5-5";
const RESEARCHER: &str = "claude-sonnet-5-5";
const WRITER: &str = "claude-haiku-4-5";

fn agent(model: &str, description: &str) -> Agent {
    Agent {
        llm: "claude".into(),
        model: model.into(),
        description: Some(description.into()),
        effort: None,
        system: String::new(),
        max_tokens: Some(64_000),
        cache_ttl: None,
        mcp: Vec::new(),
        subagents: Vec::new(),
        worker: "default".into(),
        workers: Default::default(),
    }
}

fn subagent(agent: &str, mode: Mode) -> Subagent {
    Subagent {
        agent: agent.into(),
        description: None,
        context: Context::Fresh,
        mode,
    }
}

/// `lead` with `subagents`, `researcher` and `writer`, on `live`.
fn host(dir: &Path, live: &Live, subagents: Vec<Subagent>, single: bool) -> Arc<Host> {
    let mut lead = Agent {
        subagents,
        ..agent(LEAD, "Leads.")
    };
    if single {
        let settings = json!({"subagent_tools": "single"});
        lead.workers.insert("default".into(), settings);
    }
    let agents = HashMap::from([
        ("lead".into(), lead),
        ("researcher".into(), agent(RESEARCHER, "Finds sources.")),
        ("writer".into(), agent(WRITER, "Writes notes.")),
    ]);
    let llm = Llm {
        base_url: Some(live.url.clone()),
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

fn waits(handle: &str) -> Answer {
    asks(&[tool_use(0, "w1", WAIT, json!({ "handle": handle }))])
}

/// Waits for the next event `matches` picks something from.
async fn until<T>(updates: &mut Updates, matches: impl Fn(Event) -> Option<T>) -> T {
    loop {
        if let Update::Event { event, .. } = next(updates).await
            && let Some(found) = matches(*event)
        {
            return found;
        }
    }
}

/// The name of the next branch forked: a subagent's handle.
async fn forked(updates: &mut Updates) -> String {
    until(updates, |event| match event {
        Event::BranchForked { branch, .. } if branch.0 != "main" => Some(branch.0),
        _ => None,
    })
    .await
}

async fn opened(updates: &mut Updates, kind: &str) -> Call {
    until(updates, |event| match event {
        Event::CallOpened { call, .. } if call.kind == kind => Some(call),
        _ => None,
    })
    .await
}

/// A request to `main` other than the turn, which a subagent's answer is.
fn answer_to_main(call: &Call) -> bool {
    call.kind == BRANCH && call.branch.0 == "main" && call.id.0 != "turn"
}

async fn answered(updates: &mut Updates) -> Outcome {
    until(updates, |event| match event {
        Event::CallClosed { call, outcome, .. } if answer_to_main(&call) => Some(outcome),
        _ => None,
    })
    .await
}

async fn ended(updates: &mut Updates) -> Outcome {
    until(updates, |event| match event {
        Event::CallClosed { call, outcome, .. } if call.id.0 == "turn" => Some(outcome),
        _ => None,
    })
    .await
}

/// Every event in the session.
fn events(host: &Host) -> Vec<Event> {
    let head = host.head(SESSION).unwrap();
    host.events(SESSION, 0, head, None).unwrap()
}

fn text(message: &Message) -> &str {
    match &message.content[0] {
        Part::Text { text, .. } => text,
        part => panic!("text: {part:?}"),
    }
}

/// The text of the last block of `request`.
fn last_said(request: &Value) -> &str {
    let messages = request["messages"].as_array().unwrap();
    let content = messages.last().unwrap()["content"].as_array().unwrap();
    content.last().unwrap()["text"].as_str().unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_detached_answer_after_the_turn_starts_a_turn_that_shows_it() {
    let live = serve_live().await;
    live.push(LEAD, delegates("researcher", "Find sources."));
    live.push(LEAD, answer("Started."));
    let dir = tempdir().unwrap();
    let subagents = vec![subagent("researcher", Mode::Detached)];
    let host = host(dir.path(), &live, subagents, false);

    let mut updates = turn_in(&host, SESSION, "lead", json!("Research.")).await;
    let handle = forked(&mut updates).await;
    assert_eq!(ended(&mut updates).await, Outcome::Ok);
    live.push(RESEARCHER, answer("Two papers."));
    live.push(LEAD, answer("Noted."));

    assert_eq!(answered(&mut updates).await, Outcome::Ok);
    let path = path(&host, SESSION);
    assert!(text(&path[2]).contains(&format!("as {handle}")), "{path:?}");
    let sent = live.sent(LEAD);
    assert_eq!(sent.len(), 3);
    let said = format!("Subagent {handle} finished:\n\nTwo papers.");
    assert_eq!(last_said(&sent[2]), said);
    assert_eq!(path.last(), Some(&Message::assistant("Noted.")));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_wait_is_answered_by_the_answer_and_merges_it() {
    let live = serve_live().await;
    live.push(LEAD, delegates("researcher", "Find sources."));
    let dir = tempdir().unwrap();
    let subagents = vec![subagent("researcher", Mode::Detached)];
    let host = host(dir.path(), &live, subagents, false);

    let mut updates = turn_in(&host, SESSION, "lead", json!("Research.")).await;
    let handle = forked(&mut updates).await;
    live.push(LEAD, waits(&handle));
    opened(&mut updates, WAIT).await;
    live.push(RESEARCHER, answer("Two papers."));
    live.push(LEAD, answer("Done."));

    assert_eq!(answered(&mut updates).await, Outcome::Ok);
    assert_eq!(ended(&mut updates).await, Outcome::Ok);
    assert_eq!(path(&host, SESSION)[4], Message::tool("w1", "Two papers."));
    assert_eq!(live.sent(LEAD).len(), 3);
    let merged = events(&host).into_iter().any(|event| {
        matches!(event, Event::CallClosed { call, by: Some(_), .. } if answer_to_main(&call))
    });
    assert!(merged, "a decision closes the answer's request");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_wait_for_an_answer_already_queued_is_answered_at_once() {
    let live = serve_live().await;
    live.push(LEAD, delegates("researcher", "Find sources."));
    let dir = tempdir().unwrap();
    let subagents = vec![subagent("researcher", Mode::Detached)];
    let host = host(dir.path(), &live, subagents, false);

    let mut updates = turn_in(&host, SESSION, "lead", json!("Research.")).await;
    let handle = forked(&mut updates).await;
    live.push(RESEARCHER, answer("Two papers."));
    until(&mut updates, |event| match event {
        Event::CallOpened { call, .. } if answer_to_main(&call) => Some(()),
        _ => None,
    })
    .await;
    live.push(LEAD, waits(&handle));
    live.push(LEAD, answer("Done."));

    let wait = opened(&mut updates, WAIT).await;
    assert_eq!(ended(&mut updates).await, Outcome::Ok);
    assert_eq!(path(&host, SESSION)[4], Message::tool("w1", "Two papers."));
    let closed_at_once = events(&host).into_iter().any(|event| {
        matches!(&event, Event::CallClosed { call, outcome: Outcome::Ok, by: Some(_), .. } if call.id == wait.id)
    });
    assert!(closed_at_once);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_subagent_that_may_run_either_way_is_detached_as_the_model_asks() {
    let live = serve_live().await;
    live.push(
        LEAD,
        asks(&[
            tool_use(0, "t1", "researcher", json!({"task": "A", "detach": false})),
            tool_use(1, "t2", "researcher", json!({"task": "B", "detach": true})),
        ]),
    );
    live.push(RESEARCHER, answer("Found it."));
    live.push(RESEARCHER, answer("Found it."));
    live.push(LEAD, answer("Done."));
    live.push(LEAD, answer("Noted."));
    let dir = tempdir().unwrap();
    let subagents = vec![subagent("researcher", Mode::Any)];
    let host = host(dir.path(), &live, subagents, false);

    let mut updates = turn_in(&host, SESSION, "lead", json!("Research.")).await;

    assert_eq!(answered(&mut updates).await, Outcome::Ok);
    let first = &live.sent(LEAD)[0];
    let tools = &first["tools"];
    assert_eq!([&tools[0]["name"], &tools[1]["name"]], ["researcher", WAIT]);
    let detach = &tools[0]["input_schema"]["properties"]["detach"]["type"];
    assert_eq!(detach, "boolean");
    let path = path(&host, SESSION);
    assert!(text(&path[2]).contains("is working on it as"), "{path:?}");
    assert_eq!(path[3], Message::tool("t1", "Found it."));
    let made: Vec<bool> = events(&host)
        .into_iter()
        .filter_map(|event| match event {
            Event::CallOpened { call, .. }
                if call.kind == BRANCH && call.maker.as_ref().is_some_and(|m| m.0 == "main") =>
            {
                Some(call.parent.is_some())
            }
            _ => None,
        })
        .collect();
    assert_eq!(made, [true, false], "a call, then a send");
}

#[tokio::test(flavor = "multi_thread")]
async fn one_subagent_tool_starts_blocking_and_detached_subagents() {
    let live = serve_live().await;
    live.push(
        LEAD,
        asks(&[
            tool_use(
                0,
                "t1",
                "subagent",
                json!({"agent": "researcher", "task": "A"}),
            ),
            tool_use(1, "t2", "subagent", json!({"agent": "writer", "task": "B"})),
        ]),
    );
    live.push(RESEARCHER, answer("Found it."));
    live.push(WRITER, answer("Wrote it."));
    live.push(LEAD, answer("Done."));
    live.push(LEAD, answer("Noted."));
    let dir = tempdir().unwrap();
    let subagents = vec![
        subagent("researcher", Mode::Blocking),
        subagent("writer", Mode::Detached),
    ];
    let host = host(dir.path(), &live, subagents, true);

    let mut updates = turn_in(&host, SESSION, "lead", json!("Research.")).await;

    assert_eq!(answered(&mut updates).await, Outcome::Ok);
    let sent = live.sent(LEAD);
    let tools = &sent[0]["tools"];
    assert_eq!([&tools[0]["name"], &tools[1]["name"]], ["subagent", WAIT]);
    let description = tools[0]["description"].as_str().unwrap();
    assert!(description.contains("- researcher: Finds sources."));
    assert!(description.contains("- writer: Writes notes. It runs detached."));
    let path = path(&host, SESSION);
    assert!(text(&path[2]).starts_with("writer is working on it as"));
    assert_eq!(path[3], Message::tool("t1", "Found it."));
    assert!(last_said(&sent[2]).ends_with("finished:\n\nWrote it."));
}

#[tokio::test(flavor = "multi_thread")]
async fn cancelling_a_waiting_turn_cancels_the_wait_but_not_the_subagent() {
    let live = serve_live().await;
    live.push(LEAD, delegates("researcher", "Find sources."));
    let dir = tempdir().unwrap();
    let subagents = vec![subagent("researcher", Mode::Detached)];
    let host = host(dir.path(), &live, subagents, false);
    let mut updates = turn_in(&host, SESSION, "lead", json!("Research.")).await;
    let handle = forked(&mut updates).await;
    live.push(LEAD, waits(&handle));
    opened(&mut updates, WAIT).await;

    let cancel = Close::new("turn".into(), Outcome::Cancelled);
    let cancel = Command::Act(Action::Close(cancel));
    host.apply(SESSION, &"main".into(), cancel).await.unwrap();

    assert_eq!(closed(&mut updates, WAIT).await.0, Outcome::Cancelled);
    assert_eq!(ended(&mut updates).await, Outcome::Cancelled);
    live.push(RESEARCHER, answer("Late."));
    live.push(LEAD, answer("Got it."));
    assert_eq!(answered(&mut updates).await, Outcome::Ok);
    let sent = live.sent(LEAD);
    assert!(last_said(&sent[2]).ends_with("finished:\n\nLate."));
    let ended = Message::failed("w1", "The request ended before this call did.");
    assert_eq!(path(&host, SESSION)[4], ended);
}

/// The model calling subagent `agent` as `t1`.
fn delegates(agent: &str, task: &str) -> Answer {
    asks(&[tool_use(0, "t1", agent, json!({ "task": task }))])
}
