use std::any::Any;
use std::collections::HashMap;
use std::panic::AssertUnwindSafe;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime};

use futures_util::FutureExt;
use serde_json::Value;
use substructure::{
    Action, Actor, BRANCH, Branch, BranchName, Call, CallId, Close, Command, DECIDE, Event, Node,
    NodeId, Outcome, Position, Store, Time,
};
use tokio::runtime::Handle;
use tokio::task::AbortHandle;

use crate::stream::Subscribers;
use crate::{Database, Executors, Run, StoreError, Update, Updates};

/// The kind of call that closes `ok` at its deadline.
pub const TIMER: &str = "timer";

pub type Error = substructure::Error<StoreError>;

/// Runs every session in one database, until its tokio runtime shuts down.
pub struct Host {
    path: PathBuf,
    executors: Executors,
    workers: Executors,
    runtime: Handle,
    state: Mutex<State>,
}

struct State {
    db: Database,
    subscribers: Subscribers,
    tasks: HashMap<(String, CallId), AbortHandle>,
}

impl Host {
    /// Runs the open calls in the database at `path`, and every call that
    /// opens from now on. `executors` are by kind of call, and `workers` by
    /// name. Must be called in a tokio runtime, which every call then runs
    /// on.
    pub fn start(
        path: impl AsRef<Path>,
        executors: Executors,
        workers: Executors,
    ) -> Result<Arc<Self>, StoreError> {
        let db = Database::open(&path)?;
        let open = db.open_calls()?;
        let host = Arc::new(Self {
            path: path.as_ref().to_owned(),
            executors,
            workers,
            runtime: Handle::current(),
            state: Mutex::new(State {
                db,
                subscribers: Subscribers::default(),
                tasks: HashMap::new(),
            }),
        });
        let mut state = host.lock();
        for (session, opened) in &open {
            host.start_or_stop_task(&mut state, session, opened);
        }
        drop(state);
        tokio::spawn(host.clone().watch_deadlines());
        Ok(host)
    }

    /// The only way to change a session. A call's task closes the call
    /// through here, which aborts that same task. An abort only takes
    /// effect at an await, so this must not await.
    pub fn apply(
        self: &Arc<Self>,
        session: &str,
        branch: &BranchName,
        command: Command,
    ) -> Result<Vec<Event>, Error> {
        let mut state = self.lock();
        let mut actor = Actor::open(state.db.session(session)).map_err(Error::Store)?;
        let at = actor.head();
        let events = actor.apply(now(), branch, command)?;
        for (position, event) in (at..).zip(events.iter().cloned()) {
            let event = event.into();
            let update = Update::Event { position, event };
            state.subscribers.publish(session, update);
        }
        for event in &events {
            self.start_or_stop_task(&mut state, session, event);
        }
        Ok(events)
    }

    pub fn branch(&self, session: &str, name: &BranchName) -> Result<Option<Branch>, StoreError> {
        self.reader()?.session(session).branch(name)
    }

    /// The nodes from the root to `tip`, root first, or none if there is no
    /// such node.
    pub fn path(&self, session: &str, tip: &NodeId) -> Result<Vec<Node>, StoreError> {
        self.reader()?.session(session).path(tip)
    }

    /// The events from `since` up to `until`, or only those that concern
    /// `branch`.
    pub fn events(
        &self,
        session: &str,
        since: Position,
        until: Position,
        branch: Option<&BranchName>,
    ) -> Result<Vec<Event>, StoreError> {
        self.reader()?.session(session).events(since, until, branch)
    }

    /// The stored events from `since`, then events and progress as they
    /// happen. The stream ends if its reader falls too far behind.
    pub fn subscribe(&self, session: &str, since: Position) -> Result<Updates, StoreError> {
        let mut state = self.lock();
        let store = state.db.session(session);
        let stored = store.events(since, Position::MAX, None)?;
        let updates = stored.into_iter().zip(since..).map(|(event, position)| {
            let event = event.into();
            Update::Event { position, event }
        });
        Ok(state.subscribers.add(session, updates.collect()))
    }

    /// Shows `body` to the session's subscribers. It is not stored.
    pub fn progress(&self, session: &str, call: &CallId, body: Value) {
        let call = call.clone();
        let update = Update::Progress { call, body };
        self.lock().subscribers.publish(session, update);
    }

    /// A connection that reads while the host writes.
    fn reader(&self) -> Result<Database, StoreError> {
        Database::open_read_only(&self.path)
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap()
    }

    /// Starts a task for a call that opened, and stops a closed call's.
    fn start_or_stop_task(self: &Arc<Self>, state: &mut State, session: &str, event: &Event) {
        match event {
            Event::CallOpened { call, body, .. } if call.kind != BRANCH => {
                let key = (session.to_owned(), call.id.clone());
                let host = self.clone();
                let session = session.to_owned();
                let call = call.clone();
                let body = body.clone();
                let task = self.runtime.spawn(async move {
                    if let Err(error) = host.run_call(&session, &call, body).await {
                        tracing::error!(%error, session, call = %call.id, "a call's task failed");
                    }
                });
                state.tasks.insert(key, task.abort_handle());
            }
            Event::CallClosed { call, .. } => {
                let key = (session.to_owned(), call.id.clone());
                if let Some(task) = state.tasks.remove(&key) {
                    task.abort();
                }
            }
            _ => {}
        }
    }

    /// Runs `call`, if it has an executor, and applies the answer.
    async fn run_call(
        self: &Arc<Self>,
        session: &str,
        call: &Call,
        body: Value,
    ) -> Result<(), Error> {
        let (executors, name) = if call.kind == DECIDE {
            let branch = self.branch(session, &call.branch).map_err(Error::Store)?;
            let Some(branch) = branch else {
                return Ok(());
            };
            (&self.workers, branch.worker)
        } else {
            (&self.executors, call.kind.clone())
        };
        let Some(executor) = executors.get(&name) else {
            return Ok(());
        };

        let reader = self.reader().map_err(Error::Store)?;
        let attempts = reader.session(session).attempts(&call.id);
        let attempt = attempts.map_err(Error::Store)? + 1;
        let dispatched = Command::Dispatched {
            call: call.id.clone(),
            attempt,
            executor: name,
        };
        let closed = self.apply(session, &call.branch, dispatched)?.is_empty();
        if closed {
            return Ok(());
        }

        let answer = executor.run(Run {
            host: self.clone(),
            session: session.to_owned(),
            call: call.clone(),
            body,
            attempt,
        });
        let reason = match AssertUnwindSafe(answer).catch_unwind().await {
            Ok(answer) => match self.apply(session, &call.branch, answer) {
                Ok(_) => "the answer did not close the call".to_owned(),
                Err(Error::Refused(refused)) => refused.to_string(),
                Err(Error::Store(error)) => {
                    tracing::error!(%error, session, call = %call.id, "could not store an answer");
                    "the answer could not be stored".to_owned()
                }
            },
            Err(panic) => panic_message(panic),
        };
        // Does nothing if the answer closed the call.
        self.close(session, call, Outcome::Error, Some(reason.into()))
    }

    fn close(
        self: &Arc<Self>,
        session: &str,
        call: &Call,
        outcome: Outcome,
        body: Option<Value>,
    ) -> Result<(), Error> {
        let close = Action::Close(Close {
            body,
            ..Close::new(call.id.clone(), outcome)
        });
        self.apply(session, &call.branch, Command::Act(close))?;
        Ok(())
    }

    async fn watch_deadlines(self: Arc<Self>) {
        let mut every_second = tokio::time::interval(Duration::from_secs(1));
        loop {
            every_second.tick().await;
            if let Err(error) = self.close_overdue_calls() {
                tracing::error!(%error, "could not close the overdue calls");
            }
        }
    }

    fn close_overdue_calls(self: &Arc<Self>) -> Result<(), Error> {
        let overdue = self.reader().and_then(|reader| reader.overdue_calls(now()));
        for (session, opened) in overdue.map_err(Error::Store)? {
            let Event::CallOpened { call, .. } = opened else {
                continue;
            };
            let outcome = if call.kind == TIMER {
                Outcome::Ok
            } else {
                Outcome::TimedOut
            };
            if let Err(error) = self.close(&session, &call, outcome, None) {
                tracing::error!(%error, session, call = %call.id, "could not close an overdue call");
            }
        }
        Ok(())
    }
}

fn now() -> Time {
    let since_epoch = SystemTime::UNIX_EPOCH.elapsed();
    Time(since_epoch.expect("the clock is past 1970").as_millis() as u64)
}

fn panic_message(panic: Box<dyn Any + Send>) -> String {
    let text = panic.downcast_ref::<&str>().map(|text| text.to_string());
    let text = text.or_else(|| panic.downcast_ref::<String>().cloned());
    text.unwrap_or_else(|| "the executor panicked".to_owned())
}
