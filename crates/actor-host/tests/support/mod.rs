#![allow(dead_code)]

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use actor_host::{Database, Executor, Executors, Host, Run, Update, Updates};
use async_trait::async_trait;
use futures_util::StreamExt;
use serde_json::{Value, json};
use substructure::{Action, Close, Command, Event, Fork, NewCall, Outcome, Time};
use tokio::sync::Notify;

pub const SESSION: &str = "session";

/// Answers each call with its function.
pub struct Answer(pub fn(&Run) -> Command);

#[async_trait]
impl Executor for Answer {
    async fn run(&self, run: Run) -> Command {
        (self.0)(&run)
    }
}

/// Sends progress, then never answers. Notifies when it is stopped.
#[derive(Default)]
pub struct Hang(pub Arc<Notify>);

struct NotifyOnDrop(Arc<Notify>);

impl Drop for NotifyOnDrop {
    fn drop(&mut self) {
        self.0.notify_one();
    }
}

#[async_trait]
impl Executor for Hang {
    async fn run(&self, run: Run) -> Command {
        let _stopped = NotifyOnDrop(self.0.clone());
        let body = json!("running");
        run.host.progress(&run.session, &run.call.id, body);
        std::future::pending().await
    }
}

pub fn only(name: &str, executor: impl Executor + 'static) -> Executors {
    HashMap::from([(name.to_owned(), Arc::new(executor) as Arc<dyn Executor>)])
}

/// A host on the database in `dir`.
pub fn start(dir: &Path, executors: Executors, workers: Executors) -> Arc<Host> {
    let db = Database::open(dir.join("sessions.db")).unwrap();
    Host::start(db, executors, workers).unwrap()
}

pub fn act(host: &Arc<Host>, branch: &str, action: Action) -> Vec<Event> {
    let command = Command::Act(action);
    host.apply(SESSION, &branch.into(), command).unwrap()
}

pub fn fork(branch: &str) -> Action {
    Action::Fork(Fork {
        branch: branch.into(),
        tip: None,
        worker: "worker".into(),
    })
}

/// A call on main, with its kind as its id.
pub fn call(kind: &str) -> NewCall {
    NewCall {
        id: kind.into(),
        kind: kind.into(),
        branch: "main".into(),
        from: None,
        trace: None,
        body: Value::Null,
        deadline: None,
    }
}

pub fn overdue(kind: &str) -> NewCall {
    NewCall {
        deadline: Some(Time(1)),
        ..call(kind)
    }
}

pub fn close(call: &str, body: Value) -> Action {
    Action::Close(Close {
        body: Some(body),
        ..Close::new(call.into(), Outcome::Ok)
    })
}

pub async fn next(updates: &mut Updates) -> Update {
    let next = tokio::time::timeout(Duration::from_secs(10), updates.next());
    let update = next.await.expect("an update in time");
    update.expect("the stream goes on")
}

pub async fn progress(updates: &mut Updates) -> Value {
    loop {
        if let Update::Progress { body, .. } = next(updates).await {
            return body;
        }
    }
}

/// Waits for the next call of `kind` to close.
pub async fn closed(updates: &mut Updates, kind: &str) -> (Outcome, Option<Value>) {
    loop {
        if let Update::Event { event, .. } = next(updates).await
            && let Event::CallClosed {
                call,
                outcome,
                body,
                ..
            } = *event
            && call.kind == kind
        {
            return (outcome, body);
        }
    }
}
