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

    /// Folds `events` into the store as if they had been applied here, a
    /// thousand to a commit.
    pub fn replay(
        &mut self,
        events: impl IntoIterator<Item = Event>,
    ) -> Result<(), Error<S::Error>> {
        let mut events = events.into_iter().peekable();
        while events.peek().is_some() {
            let mut work = Work::new(&self.store, self.head, Time::default());
            for event in events.by_ref().take(1000) {
                work.emit(event)?;
            }
            let commit = work.into_commit();
            self.commit(commit)?;
        }
        Ok(())
    }

    fn commit(&mut self, commit: Commit) -> Result<Vec<Event>, Error<S::Error>> {
        if !commit.events.is_empty() {
            self.store.commit(&commit).map_err(Error::Store)?;
            self.head += commit.events.len();
        }
        Ok(commit.events)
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
