use std::any::Any;
use std::collections::HashMap;
use std::panic::AssertUnwindSafe;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime};

use futures_util::FutureExt;
use futures_util::stream::{self, StreamExt};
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
    /// Taken after `state` when both are held.
    subscribers: Mutex<Subscribers>,
}

struct State {
    db: Database,
    tasks: HashMap<(String, CallId), AbortHandle>,
}

/// How many stored events a stream reads at a time.
const PAGE: usize = 500;

impl Host {
    /// Runs the open calls in the database at `path`, and every call that
    /// opens from now on. `executors` are by kind of call, and `workers` by
    /// name. Must be called in a tokio runtime, which every call then runs
    /// on.
    pub async fn start(
        path: impl Into<PathBuf>,
        executors: Executors,
        workers: Executors,
    ) -> Result<Arc<Self>, StoreError> {
        let path = path.into();
        let runtime = Handle::current();
        let starting = runtime.clone();
        let host = blocking(&runtime, move || {
            let db = Database::open(&path)?;
            let open = db.open_calls()?;
            let host = Arc::new(Self {
                path,
                executors,
                workers,
                runtime: starting,
                state: Mutex::new(State {
                    db,
                    tasks: HashMap::new(),
                }),
                subscribers: Mutex::default(),
            });
            let mut state = host.lock();
            for (session, opened) in &open {
                host.start_or_stop_task(&mut state, session, opened);
            }
            drop(state);
            Ok::<_, StoreError>(host)
        });
        let host = host.await?;
        tokio::spawn(host.clone().watch_deadlines());
        Ok(host)
    }

    /// The only way to change a session.
    pub async fn apply(
        self: &Arc<Self>,
        session: &str,
        branch: &BranchName,
        command: Command,
    ) -> Result<Vec<Event>, Error> {
        let host = self.clone();
        let session = session.to_owned();
        let branch = branch.clone();
        let apply = move || host.apply_now(&session, &branch, command);
        blocking(&self.runtime, apply).await
    }

    /// A call's task closes the call through here, which aborts that same
    /// task. This runs to the end on a blocking thread all the same.
    fn apply_now(
        self: &Arc<Self>,
        session: &str,
        branch: &BranchName,
        command: Command,
    ) -> Result<Vec<Event>, Error> {
        let mut state = self.lock();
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
    }

    pub async fn branch(
        &self,
        session: &str,
        name: &BranchName,
    ) -> Result<Option<Branch>, StoreError> {
        let session = session.to_owned();
        let name = name.clone();
        self.read(move |db| db.session(&session).branch(&name))
            .await
    }

    /// The nodes from the root to `tip`, root first, or none if there is no
    /// such node.
    pub async fn path(&self, session: &str, tip: &NodeId) -> Result<Vec<Node>, StoreError> {
        let session = session.to_owned();
        let tip = tip.clone();
        self.read(move |db| db.session(&session).path(&tip)).await
    }

    /// The events from `since` up to `until`, or only those that concern
    /// `branch`.
    pub async fn events(
        &self,
        session: &str,
        since: Position,
        until: Position,
        branch: Option<&BranchName>,
    ) -> Result<Vec<Event>, StoreError> {
        let session = session.to_owned();
        let branch = branch.cloned();
        let read = move |db: &Database| {
            let store = db.session(&session);
            store.events(since, until, branch.as_ref())
        };
        self.read(read).await
    }

    /// The stored events from `since`, then events and progress as they
    /// happen. The stream ends if its reader falls too far behind, or if
    /// the store fails while it catches up.
    pub async fn subscribe(
        self: &Arc<Self>,
        session: &str,
        since: Position,
    ) -> Result<Updates, StoreError> {
        let (first, next) = self.page(session, since).await?;
        let host = self.clone();
        let session = session.to_owned();
        let rest = stream::unfold(next, move |next| {
            let host = host.clone();
            let session = session.clone();
            async move {
                match host.page(&session, next?).await {
                    Ok(page) => Some(page),
                    Err(error) => {
                        tracing::error!(%error, session, "a stream could not read the store");
                        None
                    }
                }
            }
        });
        Ok(first.chain(rest.flatten()).boxed())
    }

    /// The stored events from `since`, a page at a time, and where the next
    /// page starts. A short page is the last: what was stored after it is
    /// read, and the live feed joined, under the lock commits publish under.
    async fn page(
        self: &Arc<Self>,
        session: &str,
        since: Position,
    ) -> Result<(Updates, Option<Position>), StoreError> {
        let host = self.clone();
        let session = session.to_owned();
        blocking(&self.runtime, move || host.read_page(&session, since)).await
    }

    fn read_page(
        &self,
        session: &str,
        since: Position,
    ) -> Result<(Updates, Option<Position>), StoreError> {
        let until = since.saturating_add(PAGE);
        let reader = Database::open_read_only(&self.path)?;
        let page = reader.session(session).events(since, until, None)?;
        if page.len() == PAGE {
            let page = stream::iter(numbered(since, page));
            return Ok((page.boxed(), Some(until)));
        }
        let state = self.lock();
        let store = state.db.session(session);
        let rest = store.events(since + page.len(), Position::MAX, None)?;
        let stored = numbered(since, page.into_iter().chain(rest)).collect();
        let live = self.subscribers().add(session, since, stored);
        Ok((live, None))
    }

    /// Shows `body` to the session's subscribers. It is not stored.
    pub fn progress(&self, session: &str, call: &CallId, body: Value) {
        let call = call.clone();
        let update = Update::Progress { call, body };
        self.subscribers().publish(session, update);
    }

    /// Runs `read` on a connection of its own, on a blocking thread.
    async fn read<T: Send + 'static>(
        &self,
        read: impl FnOnce(&Database) -> Result<T, StoreError> + Send + 'static,
    ) -> Result<T, StoreError> {
        let path = self.path.clone();
        let read = move || read(&Database::open_read_only(path)?);
        blocking(&self.runtime, read).await
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap()
    }

    fn subscribers(&self) -> MutexGuard<'_, Subscribers> {
        self.subscribers.lock().unwrap()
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
            let branch = self.branch(session, &call.branch).await;
            let branch = branch.map_err(Error::Store)?;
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

        let reading = session.to_owned();
        let id = call.id.clone();
        let attempts = self.read(move |db| db.session(&reading).attempts(&id));
        let attempt = attempts.await.map_err(Error::Store)? + 1;
        let dispatched = Command::Dispatched {
            call: call.id.clone(),
            attempt,
            executor: name,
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
        let overdue = self.read(|db| db.overdue_calls(now())).await?;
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

/// Runs `work` on the runtime's blocking threads, which an abort can't stop.
async fn blocking<T: Send + 'static>(
    runtime: &Handle,
    work: impl FnOnce() -> T + Send + 'static,
) -> T {
    match runtime.spawn_blocking(work).await {
        Ok(done) => done,
        Err(failed) => std::panic::resume_unwind(failed.into_panic()),
    }
}

/// Numbers `events` with their positions, from `since`.
fn numbered(
    since: Position,
    events: impl IntoIterator<Item = Event>,
) -> impl Iterator<Item = Update> {
    let numbered = (since..).zip(events);
    numbered.map(|(position, event)| Update::Event {
        position,
        event: event.into(),
    })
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
