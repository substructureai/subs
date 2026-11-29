use std::collections::{HashMap, HashSet};

use thiserror::Error;

use crate::{Branch, BranchName, CallId, Event, Node, NodeId, Position};

/// Where an actor keeps its log, its branches and its nodes. The host
/// implements it; `kit::check_store` says what it must do.
pub trait Store {
    type Error;

    /// The position the next event will take.
    fn head(&self) -> Result<Position, Self::Error>;

    fn branch(&self, name: &BranchName) -> Result<Option<Branch>, Self::Error>;

    fn node(&self, id: &NodeId) -> Result<Option<Node>, Self::Error>;

    /// Whether a call with this id has ever opened.
    fn opened(&self, id: &CallId) -> Result<bool, Self::Error>;

    /// The nodes from the root to `tip`, root first.
    fn path(&self, tip: &NodeId) -> Result<Vec<Node>, Self::Error> {
        let mut path = Vec::new();
        let mut next = Some(tip.clone());
        while let Some(id) = next {
            let Some(node) = self.node(&id)? else {
                break;
            };
            next = node.parent.clone();
            path.push(node);
        }
        path.reverse();
        Ok(path)
    }

    /// The events from `since` up to `until`.
    fn events(&self, since: Position, until: Position) -> Result<Vec<Event>, Self::Error>;

    /// Writes `commit` atomically, or refuses it, changing nothing, when
    /// `commit.at` is not the head.
    fn commit(&mut self, commit: Commit) -> Result<(), Self::Error>;
}

/// What one command wrote: its events, from position `at`, and the
/// branches and nodes they changed.
#[derive(Clone, Debug, PartialEq)]
pub struct Commit {
    pub at: Position,
    pub events: Vec<Event>,
    pub branches: Vec<Branch>,
    pub nodes: Vec<Node>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct MemoryStore {
    events: Vec<Event>,
    branches: HashMap<BranchName, Branch>,
    nodes: HashMap<NodeId, Node>,
    calls: HashSet<CallId>,
}

#[derive(Clone, Debug, PartialEq, Error)]
#[error("a commit at {at} is refused while the head is {head}")]
pub struct Fenced {
    pub at: Position,
    pub head: Position,
}

impl Store for MemoryStore {
    type Error = Fenced;

    fn head(&self) -> Result<Position, Fenced> {
        Ok(self.events.len())
    }

    fn branch(&self, name: &BranchName) -> Result<Option<Branch>, Fenced> {
        Ok(self.branches.get(name).cloned())
    }

    fn node(&self, id: &NodeId) -> Result<Option<Node>, Fenced> {
        Ok(self.nodes.get(id).cloned())
    }

    fn opened(&self, id: &CallId) -> Result<bool, Fenced> {
        Ok(self.calls.contains(id))
    }

    fn events(&self, since: Position, until: Position) -> Result<Vec<Event>, Fenced> {
        let until = until.min(self.events.len());
        Ok(self.events[since.min(until)..until].to_vec())
    }

    fn commit(&mut self, commit: Commit) -> Result<(), Fenced> {
        let head = self.events.len();
        if commit.at != head {
            return Err(Fenced {
                at: commit.at,
                head,
            });
        }
        for event in &commit.events {
            if let Event::CallOpened { call, .. } = event {
                self.calls.insert(call.id.clone());
            }
        }
        self.events.extend(commit.events);
        let branches = commit.branches.into_iter();
        self.branches
            .extend(branches.map(|branch| (branch.name.clone(), branch)));
        let nodes = commit.nodes.into_iter();
        self.nodes.extend(nodes.map(|node| (node.id.clone(), node)));
        Ok(())
    }
}
