mod support;

use std::future::Future;
use std::sync::{Arc, mpsc};
use std::task::{Context, Wake, Waker};
use std::time::Duration;

use rusqlite::Connection;
use serde_json::{Value, json};
use substructure::{
    Action, BRANCH, Close, Command, DECIDE, Event, Fork, NewCall, NodeId, Outcome, Position,
    Refused, Time,
};
use substructure_host::{ActError, Error, Executor, Executors, Host, Registry, Run};
use support::*;
use tempfile::tempdir;
use tokio::runtime::{Handle, Runtime};
use tokio::sync::Notify;

/// The executors in a map that can change after the host starts.
struct Later(Arc<std::sync::Mutex<Executors>>);

#[async_trait::async_trait]
impl Registry for Later {
    async fn executor(&self, _: &str, kind: &str) -> Option<Arc<dyn Executor>> {
        self.0.lock().unwrap().get(kind).cloned()
    }
}

/// Forks a send's branch first in an empty session, and refuses a send
/// with no body.
struct Starts(Executors);

#[async_trait::async_trait]
impl Registry for Starts {
    async fn executor(&self, _: &str, kind: &str) -> Option<Arc<dyn Executor>> {
        self.0.get(kind).cloned()
    }

    async fn enter(&self, _: &str, empty: bool, action: Action) -> Result<Vec<Action>, String> {
        match action {
            Action::Send(send) if send.body.is_null() => Err("a send has a body".into()),
            Action::Send(send) if empty => Ok(vec![fork(&send.branch.0), Action::Send(send)]),
            action => Ok(vec![action]),
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_action_enters_as_the_registry_makes_it_all_at_once_or_not_at_all() {
    let dir = tempdir().unwrap();
    let tool = Answer(|_| Command::Act(close("tool", json!(42))));
    let starts = Starts(tool_and_worker(tool, CallsATool));
    let host = Host::start(dir.path().join("sessions.db"), starts).unwrap();
    host.own(SESSION, &owner("alex")).await.unwrap();
    let mut updates = host.subscribe(SESSION, 0).await.unwrap();
    let send = |kind: &str, body: Value| Action::Send(NewCall { body, ..call(kind) });

    let refused = host.act(SESSION, send(BRANCH, Value::Null)).await;
    assert!(matches!(refused, Err(ActError::Entry(why)) if why == "a send has a body"));
    let refused = host.act(SESSION, send(DECIDE, json!("Hi."))).await;
    let opens = Refused::OpensDecision;
    assert!(matches!(refused, Err(ActError::Apply(Error::Refused(why))) if why == opens));
    assert_eq!(host.head(SESSION).await.unwrap(), 0);
    let events = host.act(SESSION, send(BRANCH, json!("Hi."))).await;

    let events = events.unwrap();
    assert!(matches!(&events[0], Event::BranchForked { branch, .. } if branch.0 == "main"));
    assert!(matches!(&events[1], Event::CallOpened { call, .. } if call.kind == BRANCH));
    let answer = closed(&mut updates, BRANCH).await;
    assert_eq!(answer, (Outcome::Ok, Some(json!(42))));
}

/// Each call runs on the executor found when it runs, not when the host
/// started.
#[tokio::test(flavor = "multi_thread")]
async fn a_worker_calls_a_tool_and_closes_the_request_with_its_answer() {
    let dir = tempdir().unwrap();
    let executors = Arc::new(std::sync::Mutex::new(Executors::new()));
    let later = Later(executors.clone());
    let host = Host::start(dir.path().join("sessions.db"), later).unwrap();
    let tool = Answer(|_| Command::Act(close("tool", json!(42))));
    *executors.lock().unwrap() = tool_and_worker(tool, CallsATool);
    act(&host, "main", fork("main")).await;
    let mut updates = host.subscribe(SESSION, 0).await.unwrap();

    act(&host, "main", Action::Send(call(BRANCH))).await;

    let answer = closed(&mut updates, BRANCH).await;
    assert_eq!(answer, (Outcome::Ok, Some(json!(42))));
    let path = host.path(SESSION, &"answer".into()).await.unwrap();
    let path: Vec<NodeId> = path.into_iter().map(|node| node.id).collect();
    assert_eq!(path, ["question", "answer"].map(NodeId::from));
    let events = host.events(SESSION, 0, Position::MAX, None).await;
    let events = events.unwrap();
    let dispatched = events.iter().filter_map(|event| match event {
        Event::CallDispatched { call, attempt, .. } => Some((call.kind.as_str(), *attempt)),
        _ => None,
    });
    let dispatched: Vec<(&str, u32)> = dispatched.collect();
    assert_eq!(dispatched, [("decide", 1), ("tool", 1), ("decide", 1)]);
}

#[tokio::test(flavor = "multi_thread")]
async fn cancelling_a_request_stops_its_running_calls() {
    let dir = tempdir().unwrap();
    let stopped = Arc::new(Notify::new());
    let tool = Hang(stopped.clone());
    let worker = CallsATool;
    let host = start(dir.path(), tool_and_worker(tool, worker));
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
            Answer(|_| {
                Command::Act(Action::Fork(Fork {
                    branch: "main".into(),
                    tip: None,
                    worker: "another worker".into(),
                }))
            }),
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
    let host = start(dir.path(), executors.into());
    act(&host, "main", fork("main")).await;

    for (kind, ..) in tools {
        act(&host, "main", Action::Send(call(kind))).await;
    }

    for (kind, _, reason) in tools {
        let mut updates = host.subscribe(SESSION, 0).await.unwrap();
        let closed = closed(&mut updates, kind).await;
        let failed = json!({ "message": reason });
        assert_eq!(closed, (Outcome::Error, Some(failed)), "{kind}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_command_applied_outside_the_runtime_runs_its_calls() {
    let dir = tempdir().unwrap();
    let tool = Answer(|_| Command::Act(close("tool", Value::Null)));
    let host = start(dir.path(), only("tool", tool));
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
        let host = start(dir.path(), tool);
        act(&host, "main", fork("main")).await;
        let mut updates = host.subscribe(SESSION, 0).await.unwrap();
        act(&host, "main", Action::Send(call("tool"))).await;
        progress(&mut updates).await;
    });
    drop(first);

    Runtime::new().unwrap().block_on(async {
        let tool = Answer(|run| Command::Act(close("tool", json!(run.attempt))));
        let host = start(dir.path(), only("tool", tool));
        let mut updates = host.subscribe(SESSION, 0).await.unwrap();

        let tool = closed(&mut updates, "tool").await;
        assert_eq!(tool, (Outcome::Ok, Some(json!(2))));
    });
}

/// Answers with its attempt. The first sends progress and, when told to
/// go, forks a branch, then waits a moment, as a client's retry would.
struct ForksThenWaits(Arc<Notify>, mpsc::Sender<()>);

#[async_trait::async_trait]
impl Executor for ForksThenWaits {
    async fn run(&self, run: Run) -> Command {
        if run.attempt == 1 {
            run.host
                .progress(&run.session, &run.call.id, json!("running"));
            self.0.notified().await;
            self.1.send(()).unwrap();
            let other = Command::Act(fork("other"));
            run.host
                .apply(&run.session, &"other".into(), other)
                .await
                .unwrap();
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        Command::Act(close("tool", json!(run.attempt)))
    }
}

struct Woken(mpsc::Sender<()>);

impl Wake for Woken {
    fn wake(self: Arc<Self>) {
        let _ = self.0.send(());
    }
}

/// A wait that ends when `runtime` stops its timers, as it does when it
/// shuts down.
fn timers_stopped(runtime: Handle) -> impl FnOnce() + Send {
    let (woken, wait) = mpsc::channel();
    let waker = Waker::from(Arc::new(Woken(woken)));
    let _runtime = runtime.enter();
    let mut an_hour = Box::pin(tokio::time::sleep(Duration::from_secs(3600)));
    let polled = an_hour.as_mut().poll(&mut Context::from_waker(&waker));
    assert!(polled.is_pending());
    move || {
        wait.recv().unwrap();
        drop(an_hour);
    }
}

#[test]
fn a_call_mid_write_as_its_runtime_stops_runs_again_on_restart() {
    let dir = tempdir().unwrap();
    let (go, (writing, written)) = (Arc::new(Notify::new()), mpsc::channel());
    let first = Runtime::new().unwrap();
    first.block_on(async {
        let tool = ForksThenWaits(go.clone(), writing);
        let host = start(dir.path(), only("tool", tool));
        act(&host, "main", fork("main")).await;
        let mut updates = host.subscribe(SESSION, 0).await.unwrap();
        act(&host, "main", Action::Send(call("tool"))).await;
        progress(&mut updates).await;
    });
    let db = Connection::open(dir.path().join("sessions.db")).unwrap();
    db.execute_batch("BEGIN IMMEDIATE").unwrap();
    go.notify_one();
    written.recv().unwrap();
    // Gives the write time to start waiting for the lock.
    std::thread::sleep(Duration::from_millis(50));
    let timers_stopped = timers_stopped(first.handle().clone());
    let release = std::thread::spawn(move || {
        timers_stopped();
        db.execute_batch("ROLLBACK").unwrap();
    });
    drop(first);
    release.join().unwrap();

    Runtime::new().unwrap().block_on(async {
        let (go, (writing, _)) = (Arc::new(Notify::new()), mpsc::channel());
        let host = start(dir.path(), only("tool", ForksThenWaits(go, writing)));
        let mut updates = host.subscribe(SESSION, 0).await.unwrap();

        let tool = closed(&mut updates, "tool").await;
        assert_eq!(tool, (Outcome::Ok, Some(json!(2))));
    });
}

#[tokio::test(flavor = "multi_thread")]
async fn a_call_past_its_deadline_times_out() {
    let dir = tempdir().unwrap();
    let host = start(dir.path(), Executors::new());
    act(&host, "main", fork("main")).await;
    let mut updates = host.subscribe(SESSION, 0).await.unwrap();

    let overdue = NewCall {
        deadline: Some(Time(1)),
        ..call("approval")
    };
    act(&host, "main", Action::Send(overdue)).await;

    let approval = closed(&mut updates, "approval").await;
    assert_eq!(approval, (Outcome::TimedOut, None));
}

#[tokio::test(flavor = "multi_thread")]
async fn an_overdue_call_that_fails_to_close_does_not_block_the_next() {
    let dir = tempdir().unwrap();
    let host = start(dir.path(), Executors::new());
    for (session, deadline) in [("broken", 1), (SESSION, 2)] {
        let approval = NewCall {
            deadline: Some(Time(deadline)),
            ..call("approval")
        };
        host.own(session, &owner("alex")).await.unwrap();
        for action in [fork("main"), Action::Send(approval)] {
            let command = Command::Act(action);
            host.apply(session, &"main".into(), command).await.unwrap();
        }
    }
    let db = Connection::open(dir.path().join("sessions.db")).unwrap();
    let broken = "UPDATE branches SET branch = '' WHERE session = 'broken'";
    db.execute(broken, []).unwrap();

    let mut updates = host.subscribe(SESSION, 0).await.unwrap();

    let approval = closed(&mut updates, "approval").await;
    assert_eq!(approval.0, Outcome::TimedOut);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_call_reads_back_as_the_event_that_opened_it_and_where() {
    let dir = tempdir().unwrap();
    let host = start(dir.path(), Executors::new());
    act(&host, "main", fork("main")).await;
    act(&host, "main", Action::Send(call("tool"))).await;

    let (position, opened) = host.opened(SESSION, &"tool".into()).await.unwrap().unwrap();
    let events = host.events(SESSION, 0, Position::MAX, None).await.unwrap();
    assert_eq!(events[position], opened);
    assert!(matches!(opened, Event::CallOpened { call, .. } if call.id == "tool".into()));
    assert_eq!(host.opened(SESSION, &"other".into()).await.unwrap(), None);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_session_is_its_first_owners_and_its_calls_run_for_them() {
    let dir = tempdir().unwrap();
    let tool = Answer(|run| Command::Act(close(&run.call.id.0, json!(run.owner.id))));
    let host = start(dir.path(), only("tool", tool));
    let main = "main".into();
    let unowned = host.apply(SESSION, &main, Command::Act(fork("main"))).await;
    assert!(unowned.is_err());

    let mut updates = host.subscribe(SESSION, 0).await.unwrap();
    act(&host, "main", fork("main")).await;
    act(&host, "main", Action::Send(call("tool"))).await;

    host.own(SESSION, &owner("sam")).await.unwrap();
    assert_eq!(host.owner(SESSION).await.unwrap(), Some(owner("alex")));
    let tool = closed(&mut updates, "tool").await;
    assert_eq!(tool, (Outcome::Ok, Some(json!("alex"))));
}
