use std::any::Any;
use std::collections::HashMap;
use std::panic::AssertUnwindSafe;
use std::path::PathBuf;
use std::sync::{Arc, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime};

use futures_util::FutureExt;
use futures_util::stream::{self, StreamExt};
use serde_json::Value;
use substructure::{
    Action, Actor, BRANCH, Branch, BranchName, Call, CallId, Close, Command, Event, Node, NodeId,
    Outcome, Position, Store, Time,
};
use tokio::runtime::Handle;
use tokio::sync::Mutex;
use tokio::task::{AbortHandle, block_in_place};

use crate::stream::{PAGE, Page, Subscribers, numbered};
use crate::{Database, Registry, Run, StoreError, Update, Updates};

/// The kind of call that closes `ok` at its deadline.
pub const TIMER: &str = "timer";

pub type Error = substructure::Error<StoreError>;

/// Runs every session in one database, until its tokio runtime shuts down.
/// It needs tokio's multi-thread runtime.
pub struct Host {
    path: PathBuf,
    executors: Box<dyn Registry>,
    runtime: Handle,
    state: Mutex<State>,
    subscribers: std::sync::Mutex<Subscribers>,
}

struct State {
    db: Database,
    tasks: HashMap<(String, CallId), AbortHandle>,
}

impl Host {
    /// Runs the open calls in the database at `path`, and every call that
    /// opens from now on, by the executor `executors` gives for its kind
    /// when it runs. Must be called in a tokio runtime, which every call
    /// then runs on.
    pub fn start(
        path: impl Into<PathBuf>,
        executors: impl Registry + 'static,
    ) -> Result<Arc<Self>, StoreError> {
        let path = path.into();
        let db = block_in_place(|| Database::open(&path))?;
        let open = block_in_place(|| db.open_calls())?;
        let host = Arc::new(Self {
            path,
            executors: Box::new(executors),
            runtime: Handle::current(),
            state: Mutex::new(State {
                db,
                tasks: HashMap::new(),
            }),
            subscribers: Default::default(),
        });
        let mut state = host.state.try_lock().expect("no one else has the host yet");
        for (session, opened) in &open {
            host.start_or_stop_task(&mut state, session, opened);
        }
        drop(state);
        host.runtime.spawn(host.clone().watch_deadlines());
        Ok(host)
    }

    /// The only way to change a session. An abort can only land while it
    /// waits for the lock; after that it runs to the end.
    pub async fn apply(
        self: &Arc<Self>,
        session: &str,
        branch: &BranchName,
        command: Command,
    ) -> Result<Vec<Event>, Error> {
        let mut state = self.state.lock().await;
        block_in_place(|| {
            let mut actor = Actor::open(state.db.session(session)).map_err(Error::Store)?;
            let at = actor.head();
            let events = actor.apply(now(), branch, command)?;
            let mut subscribers = self.subscribers();
            for (position, event) in (at..).zip(events.iter().cloned()) {
                let event = event.into();
                subscribers.publish(session, Update::Event { position, event });
            }
            drop(subscribers);
            for event in &events {
                self.start_or_stop_task(&mut state, session, event);
            }
            Ok(events)
        })
    }

    /// Where the session's next event will go.
    pub fn head(&self, session: &str) -> Result<Position, StoreError> {
        self.read(|db| db.session(session).head())
    }

    pub fn branch(&self, session: &str, name: &BranchName) -> Result<Option<Branch>, StoreError> {
        self.read(|db| db.session(session).branch(name))
    }

    pub fn node(&self, session: &str, id: &NodeId) -> Result<Option<Node>, StoreError> {
        self.read(|db| db.session(session).node(id))
    }

    pub fn path(&self, session: &str, tip: &NodeId) -> Result<Vec<Node>, StoreError> {
        self.read(|db| db.session(session).path(tip))
    }

    pub fn events(
        &self,
        session: &str,
        since: Position,
        until: Position,
        branch: Option<&BranchName>,
    ) -> Result<Vec<Event>, StoreError> {
        self.read(|db| db.session(session).events(since, until, branch))
    }

    /// The event that opened `call`, and its position.
    pub fn opened(
        &self,
        session: &str,
        call: &CallId,
    ) -> Result<Option<(Position, Event)>, StoreError> {
        self.read(|db| db.session(session).opened(call))
    }

    /// The stored events from `since`, then events and progress as they
    /// happen. The stream ends if its reader falls too far behind, or if
    /// the store fails while it catches up.
    pub async fn subscribe(
        self: &Arc<Self>,
        session: &str,
        since: Position,
    ) -> Result<Updates, StoreError> {
        let first = self.page(session, since).await?;
        let host = self.clone();
        let session = session.to_owned();
        let rest = stream::unfold(first.next, move |next| {
            let host = host.clone();
            let session = session.clone();
            async move {
                let page = host.page(&session, next?).await;
                let page = page.inspect_err(|error| {
                    tracing::error!(%error, session, "a stream could not read the store");
                });
                let page = page.ok()?;
                Some((page.updates, page.next))
            }
        });
        Ok(first.updates.chain(rest.flatten()).boxed())
    }

    /// The stored events from `since`. A short page is the last: what was
    /// stored after it is read, and the live feed joined, under the lock
    /// commits publish under.
    async fn page(&self, session: &str, since: Position) -> Result<Page, StoreError> {
        let until = since.saturating_add(PAGE);
        let page = self.events(session, since, until, None)?;
        if page.len() == PAGE {
            let updates = stream::iter(numbered(since, page)).boxed();
            let next = Some(until);
            return Ok(Page { updates, next });
        }
        let state = self.state.lock().await;
        let rest = since + page.len();
        let rest = block_in_place(|| state.db.session(session).events(rest, Position::MAX, None))?;
        let stored = numbered(since, page.into_iter().chain(rest));
        let updates = self.subscribers().add(session, since, stored);
        Ok(Page {
            updates,
            next: None,
        })
    }

    /// Shows `body` to the session's subscribers. It is not stored.
    pub fn progress(&self, session: &str, call: &CallId, body: Value) {
        let call = call.clone();
        let update = Update::Progress { call, body };
        self.subscribers().publish(session, update);
    }

    /// Shows `body` as `progress` does, if `call` is open. Under the lock,
    /// so it never follows the call's close.
    pub async fn progress_if_open(
        &self,
        session: &str,
        call: &CallId,
        body: Value,
    ) -> Result<bool, StoreError> {
        let state = self.state.lock().await;
        let open = block_in_place(|| state.db.session(session).is_open(call))?;
        if open {
            self.progress(session, call, body);
        }
        Ok(open)
    }

    /// Runs `read` on a connection of its own.
    fn read<T>(
        &self,
        read: impl FnOnce(&Database) -> Result<T, StoreError>,
    ) -> Result<T, StoreError> {
        block_in_place(|| read(&Database::open_read_only(&self.path)?))
    }

    fn subscribers(&self) -> MutexGuard<'_, Subscribers> {
        let subscribers = self.subscribers.lock();
        subscribers.unwrap_or_else(PoisonError::into_inner)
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
        let Some(executor) = self.executors.executor(&call.kind).await else {
            return Ok(());
        };

        let attempts = self.read(|db| db.session(session).attempts(&call.id));
        let attempt = attempts.map_err(Error::Store)? + 1;
        let dispatched = Command::Dispatched {
            call: call.id.clone(),
            attempt,
        };
        let closed = self
            .apply(session, &call.branch, dispatched)
            .await?
            .is_empty();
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
            Ok(answer) => match self.apply(session, &call.branch, answer).await {
                Ok(events) if closes(&events, &call.id) => return Ok(()),
                Ok(_) => "the answer did not close the call".to_owned(),
                Err(Error::Refused(refused)) => refused.to_string(),
                Err(Error::Store(error)) => {
                    tracing::error!(%error, session, call = %call.id, "could not store an answer");
                    "the answer could not be stored".to_owned()
                }
            },
            Err(panic) => panic_message(panic),
        };
        let reason = Some(reason.into());
        self.close(session, call, Outcome::Error, reason).await
    }

    async fn close(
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
        self.apply(session, &call.branch, Command::Act(close))
            .await?;
        Ok(())
    }

    async fn watch_deadlines(self: Arc<Self>) {
        let mut every_second = tokio::time::interval(Duration::from_secs(1));
        loop {
            every_second.tick().await;
            if let Err(error) = self.close_overdue_calls().await {
                tracing::error!(%error, "could not close the overdue calls");
            }
        }
    }

    async fn close_overdue_calls(self: &Arc<Self>) -> Result<(), StoreError> {
        let overdue = self.read(|db| db.overdue_calls(now()))?;
        for (session, opened) in overdue {
            let Event::CallOpened { call, .. } = opened else {
                continue;
            };
            let outcome = if call.kind == TIMER {
                Outcome::Ok
            } else {
                Outcome::TimedOut
            };
            if let Err(error) = self.close(&session, &call, outcome, None).await {
                tracing::error!(%error, session, call = %call.id, "could not close an overdue call");
            }
        }
        Ok(())
    }
}

fn closes(events: &[Event], id: &CallId) -> bool {
    let closes = |event: &Event| matches!(event, Event::CallClosed { call, .. } if &call.id == id);
    events.iter().any(closes)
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
