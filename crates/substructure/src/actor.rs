use crate::work::Work;
use crate::{
    Branch, BranchName, Command, Commit, Error, Event, Node, NodeId, Position, Store, Time,
};

/// A handle on one actor's store. It holds nothing else but the head, so a
/// command costs what it touches.
#[derive(Clone, Debug, PartialEq)]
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

    pub fn branch(&self, name: &BranchName) -> Result<Option<Branch>, S::Error> {
        self.store.branch(name)
    }

    pub fn path(&self, tip: &NodeId) -> Result<Vec<Node>, S::Error> {
        self.store.path(tip)
    }

    /// The events from `since` up to `until`, or only those that concern
    /// `branch`, as a worker reads a decision's range.
    pub fn events(
        &self,
        since: Position,
        until: Position,
        branch: Option<&BranchName>,
    ) -> Result<Vec<Event>, S::Error> {
        self.store.events(since, until, branch)
    }

    pub fn store(&self) -> &S {
        &self.store
    }

    pub fn into_store(self) -> S {
        self.store
    }
}
