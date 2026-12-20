#![allow(dead_code)]

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use futures_util::StreamExt;
use serde_json::{Value, json};
use substructure::{Action, Close, Command, DECIDE, Decision, Event, Fork, NewCall, Outcome};
use substructure_host::{Executor, Executors, Host, Owner, Run, Update, Updates};
use tokio::sync::Notify;

pub const SESSION: &str = "session";

pub fn owner(id: &str) -> Owner {
    Owner {
        tenant: "tenant".into(),
        id: id.into(),
    }
}

/// Answers each call with its function.
#[derive(Clone, Copy)]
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

/// Calls a tool, then closes the request with what the tool answered.
pub struct CallsATool;

#[async_trait]
impl Executor for CallsATool {
    async fn run(&self, run: Run) -> Command {
        let decision: Decision = serde_json::from_value(run.body.clone()).unwrap();
        let Decision { since, until, .. } = decision;
        let new = run
            .host
            .events(&run.session, since, until, None)
            .await
            .unwrap();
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
}

pub fn only(name: &str, executor: impl Executor + 'static) -> Executors {
    HashMap::from([(name.to_owned(), Arc::new(executor) as Arc<dyn Executor>)])
}

/// `tool` for kind `tool`, and `worker` for decisions.
pub fn tool_and_worker(
    tool: impl Executor + 'static,
    worker: impl Executor + 'static,
) -> Executors {
    let mut executors = only("tool", tool);
    executors.insert(DECIDE.to_owned(), Arc::new(worker));
    executors
}

/// A host on the database in `dir`.
pub fn start(dir: &Path, executors: Executors) -> Arc<Host> {
    Host::start(dir.join("sessions.db"), executors).unwrap()
}

/// Acts on `SESSION`, which is `owner("alex")`'s.
pub async fn act(host: &Arc<Host>, branch: &str, action: Action) -> Vec<Event> {
    host.own(SESSION, &owner("alex")).await.unwrap();
    let command = Command::Act(action);
    host.apply(SESSION, &branch.into(), command).await.unwrap()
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
        ..Default::default()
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
