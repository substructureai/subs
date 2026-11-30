mod support;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use actor_host::{Executors, Run, TIMER, Update};
use serde_json::{Value, json};
use substructure::{
    Action, BRANCH, Close, Command, DECIDE, Decision, Event, NodeId, Outcome, Position,
};
use support::*;
use tempfile::tempdir;
use tokio::runtime::Runtime;
use tokio::sync::Notify;

/// Calls a tool, then closes the request with what the tool answered.
fn calls_a_tool(run: &Run) -> Command {
    let decision: Decision = serde_json::from_value(run.body.clone()).unwrap();
    let Decision { since, until, .. } = decision;
    let new = run.host.events(&run.session, since, until, None).unwrap();
    let answer = new.into_iter().find_map(|event| match event {
        Event::CallClosed { call, body, .. } if call.kind == "tool" => body,
        _ => None,
    });
    let append = |node: &str| Action::Append {
        node: node.into(),
        body: Value::Null,
    };
    let actions = match answer {
        None => vec![append("question"), Action::Call(call("tool"))],
        Some(answer) => vec![append("answer"), close(&decision.current.0, answer)],
    };
    Command::Decide {
        call: run.call.id.clone(),
        actions,
    }
}

#[tokio::test]
async fn a_worker_calls_a_tool_and_closes_the_request_with_its_answer() {
    let dir = tempdir().unwrap();
    let tool = Answer(|_| Command::Act(close("tool", json!(42))));
    let worker = Answer(calls_a_tool);
    let host = start(dir.path(), only("tool", tool), only("worker", worker));
    act(&host, "main", fork("main"));
    let mut updates = host.subscribe(SESSION, 0).unwrap();

    act(&host, "main", Action::Send(call(BRANCH)));

    let answer = closed(&mut updates, BRANCH).await;
    assert_eq!(answer, (Outcome::Ok, Some(json!(42))));
    let path = host.path(SESSION, &"answer".into()).unwrap();
    let path: Vec<NodeId> = path.into_iter().map(|node| node.id).collect();
    assert_eq!(path, ["question", "answer"].map(NodeId::from));
    let events = host.events(SESSION, 0, Position::MAX, None).unwrap();
    let dispatched = events.iter().filter_map(|event| match event {
        Event::CallDispatched {
            attempt, executor, ..
        } => Some((executor.as_str(), *attempt)),
        _ => None,
    });
    let dispatched: Vec<(&str, u32)> = dispatched.collect();
    assert_eq!(dispatched, [("worker", 1), ("tool", 1), ("worker", 1)]);
}

#[tokio::test]
async fn cancelling_a_request_stops_its_running_calls() {
    let dir = tempdir().unwrap();
    let stopped = Arc::new(Notify::new());
    let tool = Hang(stopped.clone());
    let worker = Answer(calls_a_tool);
    let host = start(dir.path(), only("tool", tool), only("worker", worker));
    act(&host, "main", fork("main"));
    let mut updates = host.subscribe(SESSION, 0).unwrap();
    act(&host, "main", Action::Send(call(BRANCH)));
    assert_eq!(progress(&mut updates).await, json!("running"));

    let cancel = Close::new(BRANCH.into(), Outcome::Cancelled);
    act(&host, "main", Action::Close(cancel));

    let stopped = tokio::time::timeout(Duration::from_secs(10), stopped.notified());
    stopped.await.expect("the tool stops");
    let tool = closed(&mut updates, "tool").await;
    assert_eq!(tool, (Outcome::Cancelled, None));
}

#[tokio::test]
async fn a_call_whose_executor_panics_closes_with_error() {
    let dir = tempdir().unwrap();
    let tool = Answer(|_| panic!("out of paper"));
    let host = start(dir.path(), only("tool", tool), Executors::new());
    act(&host, "main", fork("main"));
    let mut updates = host.subscribe(SESSION, 0).unwrap();

    act(&host, "main", Action::Send(call("tool")));

    let tool = closed(&mut updates, "tool").await;
    assert_eq!(tool, (Outcome::Error, Some(json!("out of paper"))));
}

#[tokio::test]
async fn a_decision_whose_answer_is_refused_closes_with_error() {
    let dir = tempdir().unwrap();
    let worker = Answer(|run| Command::Decide {
        call: run.call.id.clone(),
        actions: vec![fork("main")],
    });
    let host = start(dir.path(), Executors::new(), only("worker", worker));
    act(&host, "main", fork("main"));
    let mut updates = host.subscribe(SESSION, 0).unwrap();

    act(&host, "main", Action::Send(call(BRANCH)));

    let reason = json!("the branch main exists already");
    let decision = closed(&mut updates, DECIDE).await;
    assert_eq!(decision, (Outcome::Error, Some(reason)));
    let request = closed(&mut updates, BRANCH).await;
    assert_eq!(request, (Outcome::Error, None));
}

#[test]
fn a_restart_runs_an_open_call_again() {
    let dir = tempdir().unwrap();
    let first = Runtime::new().unwrap();
    first.block_on(async {
        let tool = only("tool", Hang::default());
        let host = start(dir.path(), tool, Executors::new());
        act(&host, "main", fork("main"));
        let mut updates = host.subscribe(SESSION, 0).unwrap();
        act(&host, "main", Action::Send(call("tool")));
        progress(&mut updates).await;
    });
    drop(first);

    Runtime::new().unwrap().block_on(async {
        let tool = Answer(|run| Command::Act(close("tool", json!(run.attempt))));
        let host = start(dir.path(), only("tool", tool), Executors::new());
        let mut updates = host.subscribe(SESSION, 0).unwrap();

        let tool = closed(&mut updates, "tool").await;
        assert_eq!(tool, (Outcome::Ok, Some(json!(2))));
    });
}

#[tokio::test]
async fn at_its_deadline_a_timer_closes_ok_and_another_call_times_out() {
    let dir = tempdir().unwrap();
    let host = start(dir.path(), Executors::new(), Executors::new());
    act(&host, "main", fork("main"));
    let mut timers = host.subscribe(SESSION, 0).unwrap();
    let mut approvals = host.subscribe(SESSION, 0).unwrap();

    act(&host, "main", Action::Send(overdue(TIMER)));
    act(&host, "main", Action::Send(overdue("approval")));

    let timer = closed(&mut timers, TIMER).await;
    assert_eq!(timer, (Outcome::Ok, None));
    let approval = closed(&mut approvals, "approval").await;
    assert_eq!(approval, (Outcome::TimedOut, None));
}

#[tokio::test]
async fn a_subscriber_that_joins_in_the_middle_sees_every_event_once_and_in_order() {
    let dir = tempdir().unwrap();
    let host = start(dir.path(), Executors::new(), Executors::new());
    let mut first = host.subscribe(SESSION, 0).unwrap();
    let joined = Arc::new(AtomicBool::new(false));
    let (writer, stop) = (host.clone(), joined.clone());
    let writer = tokio::task::spawn_blocking(move || {
        let write = |n: usize| {
            let branch = n.to_string();
            act(&writer, &branch, fork(&branch));
        };
        let mut written = 0;
        while !stop.load(Ordering::Relaxed) {
            write(written);
            written += 1;
        }
        (written..written + 100).for_each(write);
    });
    next(&mut first).await;

    let mut updates = host.subscribe(SESSION, 0).unwrap();

    joined.store(true, Ordering::Relaxed);
    writer.await.unwrap();
    let events = host.events(SESSION, 0, Position::MAX, None).unwrap();
    for (position, event) in events.into_iter().enumerate() {
        let event = event.into();
        let expected = Update::Event { position, event };
        assert_eq!(next(&mut updates).await, expected);
    }
}
