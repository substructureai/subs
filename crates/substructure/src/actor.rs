use crate::work::Work;
use crate::{BranchName, Command, Commit, Error, Event, Position, Store, Time};

/// A handle on one actor's store. It holds nothing else but the head, so a
/// command costs what it touches.
#[derive(Debug)]
pub struct Actor<S> {
    store: S,
    head: Position,
}

impl<S: Store> Actor<S> {
    pub fn open(store: S) -> Result<Self, S::Error> {
        let head = store.head()?;
        Ok(Self { store, head })
    }

    /// Checks `command`, addressed to `branch`, commits what it wrote and
    /// returns its events. A refused command writes nothing.
    pub fn apply(
        &mut self,
        at: Time,
        branch: &BranchName,
        command: Command,
    ) -> Result<Vec<Event>, Error<S::Error>> {
        let mut work = Work::new(&self.store, self.head, at);
        work.run(branch, command)?;
        work.settle()?;
        let commit = work.into_commit();
        self.commit(commit)
    }

    /// Folds `events` into the store as if they had been applied here.
    pub fn replay(&mut self, events: Vec<Event>) -> Result<(), Error<S::Error>> {
        let mut work = Work::new(&self.store, self.head, Time::default());
        for event in events {
            work.emit(event)?;
        }
        let commit = work.into_commit();
        self.commit(commit).map(drop)
    }

    fn commit(&mut self, commit: Commit) -> Result<Vec<Event>, Error<S::Error>> {
        let events = commit.events.clone();
        if !events.is_empty() {
            self.store.commit(commit).map_err(Error::Store)?;
            self.head += events.len();
        }
        Ok(events)
    }

    pub fn head(&self) -> Position {
        self.head
    }

    /// Reads go to the store.
    pub fn store(&self) -> &S {
        &self.store
    }

    pub fn into_store(self) -> S {
        self.store
    }
}
