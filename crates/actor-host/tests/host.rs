mod support;

use std::sync::Arc;
use std::time::Duration;

use actor_host::{Executor, Executors, Run, TIMER};
use rusqlite::Connection;
use serde_json::{Value, json};
use substructure::{
    Action, BRANCH, Close, Command, Decision, Event, NewCall, NodeId, Outcome, Position, Time,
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
        state: None,
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_worker_calls_a_tool_and_closes_the_request_with_its_answer() {
    let dir = tempdir().unwrap();
    let tool = Answer(|_| Command::Act(close("tool", json!(42))));
    let worker = Answer(calls_a_tool);
    let host = start(dir.path(), only("tool", tool), only("worker", worker));
    act(&host, "main", fork("main")).await;
    let mut updates = host.subscribe(SESSION, 0).await.unwrap();

    act(&host, "main", Action::Send(call(BRANCH))).await;

    let answer = closed(&mut updates, BRANCH).await;
    assert_eq!(answer, (Outcome::Ok, Some(json!(42))));
    let path = host.path(SESSION, &"answer".into()).unwrap();
    let path: Vec<NodeId> = path.into_iter().map(|node| node.id).collect();
    assert_eq!(path, ["question", "answer"].map(NodeId::from));
    let events = host.events(SESSION, 0, Position::MAX, None);
    let events = events.unwrap();
    let dispatched = events.iter().filter_map(|event| match event {
        Event::CallDispatched {
            attempt, executor, ..
        } => Some((executor.as_str(), *attempt)),
        _ => None,
    });
    let dispatched: Vec<(&str, u32)> = dispatched.collect();
    assert_eq!(dispatched, [("worker", 1), ("tool", 1), ("worker", 1)]);
}

#[tokio::test(flavor = "multi_thread")]
async fn cancelling_a_request_stops_its_running_calls() {
    let dir = tempdir().unwrap();
    let stopped = Arc::new(Notify::new());
    let tool = Hang(stopped.clone());
    let worker = Answer(calls_a_tool);
    let host = start(dir.path(), only("tool", tool), only("worker", worker));
    act(&host, "main", fork("main")).await;
    let mut updates = host.subscribe(SESSION, 0).await.unwrap();
    act(&host, "main", Action::Send(call(BRANCH))).await;
    assert_eq!(progress(&mut updates).await, json!("running"));

    let cancel = Close::new(BRANCH.into(), Outcome::Cancelled);
    act(&host, "main", Action::Close(cancel)).await;

    let stopped = tokio::time::timeout(Duration::from_secs(10), stopped.notified());
    stopped.await.expect("the tool stops");
    let tool = closed(&mut updates, "tool").await;
    assert_eq!(tool, (Outcome::Cancelled, None));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_call_whose_answer_fails_closes_with_error_and_the_reason() {
    let dir = tempdir().unwrap();
    let tools: [(&str, Answer, &str); 4] = [
        ("panics", Answer(|_| panic!("out of paper")), "out of paper"),
        (
            "is refused",
            Answer(|_| Command::Act(fork("main"))),
            "the branch main exists already",
        ),
        (
            "is too deep to read back",
            Answer(|run| {
                let deep = (0..200).fold(Value::Null, |inner, _| json!([inner]));
                Command::Act(close(&run.call.id.0, deep))
            }),
            "the answer could not be stored",
        ),
        (
            "leaves it open",
            Answer(|_| Command::Act(close("another call", Value::Null))),
            "the answer did not close the call",
        ),
    ];
    let executors = tools.map(|(kind, answer, _)| {
        let answer: Arc<dyn Executor> = Arc::new(answer);
        (kind.to_owned(), answer)
    });
    let host = start(dir.path(), executors.into(), Executors::new());
    act(&host, "main", fork("main")).await;

    for (kind, ..) in tools {
        act(&host, "main", Action::Send(call(kind))).await;
    }

    for (kind, _, reason) in tools {
        let mut updates = host.subscribe(SESSION, 0).await.unwrap();
        let closed = closed(&mut updates, kind).await;
        assert_eq!(closed, (Outcome::Error, Some(json!(reason))), "{kind}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_command_applied_outside_the_runtime_runs_its_calls() {
    let dir = tempdir().unwrap();
    let tool = Answer(|_| Command::Act(close("tool", Value::Null)));
    let host = start(dir.path(), only("tool", tool), Executors::new());
    act(&host, "main", fork("main")).await;
    let mut updates = host.subscribe(SESSION, 0).await.unwrap();

    let thread = std::thread::spawn(move || {
        let other = Runtime::new().unwrap();
        other.block_on(act(&host, "main", Action::Send(call("tool"))));
    });

    thread.join().unwrap();
    assert_eq!(closed(&mut updates, "tool").await.0, Outcome::Ok);
}

#[test]
fn a_restart_runs_an_open_call_again() {
    let dir = tempdir().unwrap();
    let first = Runtime::new().unwrap();
    first.block_on(async {
        let tool = only("tool", Hang::default());
        let host = start(dir.path(), tool, Executors::new());
        act(&host, "main", fork("main")).await;
        let mut updates = host.subscribe(SESSION, 0).await.unwrap();
        act(&host, "main", Action::Send(call("tool"))).await;
        progress(&mut updates).await;
    });
    drop(first);

    Runtime::new().unwrap().block_on(async {
        let tool = Answer(|run| Command::Act(close("tool", json!(run.attempt))));
        let host = start(dir.path(), only("tool", tool), Executors::new());
        let mut updates = host.subscribe(SESSION, 0).await.unwrap();

        let tool = closed(&mut updates, "tool").await;
        assert_eq!(tool, (Outcome::Ok, Some(json!(2))));
    });
}

#[tokio::test(flavor = "multi_thread")]
async fn at_its_deadline_a_timer_closes_ok_and_another_call_times_out() {
    let dir = tempdir().unwrap();
    let host = start(dir.path(), Executors::new(), Executors::new());
    act(&host, "main", fork("main")).await;
    let mut timers = host.subscribe(SESSION, 0).await.unwrap();
    let mut approvals = host.subscribe(SESSION, 0).await.unwrap();

    act(&host, "main", Action::Send(overdue(TIMER))).await;
    act(&host, "main", Action::Send(overdue("approval"))).await;

    let timer = closed(&mut timers, TIMER).await;
    assert_eq!(timer, (Outcome::Ok, None));
    let approval = closed(&mut approvals, "approval").await;
    assert_eq!(approval, (Outcome::TimedOut, None));
}

#[tokio::test(flavor = "multi_thread")]
async fn an_overdue_call_that_fails_to_close_does_not_block_the_next() {
    let dir = tempdir().unwrap();
    let host = start(dir.path(), Executors::new(), Executors::new());
    for (session, deadline) in [("broken", 1), (SESSION, 2)] {
        let timer = NewCall {
            deadline: Some(Time(deadline)),
            ..call(TIMER)
        };
        for action in [fork("main"), Action::Send(timer)] {
            let command = Command::Act(action);
            host.apply(session, &"main".into(), command).await.unwrap();
        }
    }
    let db = Connection::open(dir.path().join("sessions.db")).unwrap();
    let broken = "UPDATE branches SET branch = '' WHERE session = 'broken'";
    db.execute(broken, []).unwrap();

    let mut updates = host.subscribe(SESSION, 0).await.unwrap();

    assert_eq!(closed(&mut updates, TIMER).await.0, Outcome::Ok);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_call_reads_back_as_the_event_that_opened_it_and_where() {
    let dir = tempdir().unwrap();
    let host = start(dir.path(), Executors::new(), Executors::new());
    act(&host, "main", fork("main")).await;
    act(&host, "main", Action::Send(call("tool"))).await;

    let (position, opened) = host.opened(SESSION, &"tool".into()).unwrap().unwrap();
    let events = host.events(SESSION, 0, Position::MAX, None).unwrap();
    assert_eq!(events[position], opened);
    assert!(matches!(opened, Event::CallOpened { call, .. } if call.id == "tool".into()));
    assert_eq!(host.opened(SESSION, &"other".into()).unwrap(), None);
}
