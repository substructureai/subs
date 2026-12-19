use crate::work::Work;
use crate::{BranchName, Command, Commit, Error, Event, Position, Store, Time};

/// A handle on one actor's store. It keeps only the head in memory, so a
/// command loads only what it touches.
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

    /// Checks `command`, sent to `branch`, writes its events to the store
    /// and returns them. A refused command writes nothing.
    pub fn apply(
        &mut self,
        at: Time,
        branch: &BranchName,
        command: Command,
    ) -> Result<Vec<Event>, Error<S::Error>> {
        self.apply_all(at, branch, [command])
    }

    /// [`Actor::apply`] for `commands` in order, as one: if one is
    /// refused, none is written.
    pub fn apply_all(
        &mut self,
        at: Time,
        branch: &BranchName,
        commands: impl IntoIterator<Item = Command>,
    ) -> Result<Vec<Event>, Error<S::Error>> {
        let mut work = Work::new(&self.store, self.head, at);
        for command in commands {
            work.run(branch, command)?;
        }
        work.open_decisions()?;
        self.commit(work.into_commit())
    }

    /// Writes `events` into the store, in one commit, as if they had been
    /// applied here.
    pub fn replay(
        &mut self,
        events: impl IntoIterator<Item = Event>,
    ) -> Result<(), Error<S::Error>> {
        let mut work = Work::new(&self.store, self.head, Time::default());
        for event in events {
            work.emit(event)?;
        }
        self.commit(work.into_commit())?;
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

    pub fn store(&self) -> &S {
        &self.store
    }

    pub fn into_store(self) -> S {
        self.store
    }
}
