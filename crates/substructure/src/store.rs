use std::collections::{HashMap, HashSet};

use thiserror::Error;

use crate::{Branch, BranchName, Event, Id, Node, NodeId, Position};

/// Where an actor keeps its log, its branches and its nodes. The host
/// implements it; `kit::check_store` says what it must do.
pub trait Store {
    type Error;

    /// The position the next event will take.
    fn head(&self) -> Result<Position, Self::Error>;

    fn branch(&self, name: &BranchName) -> Result<Option<Branch>, Self::Error>;

    fn node(&self, id: &NodeId) -> Result<Option<Node>, Self::Error>;

    /// Which of `ids` name a call or a node already.
    fn existing(&self, ids: &[Id]) -> Result<Vec<Id>, Self::Error>;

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

    /// The events from `since` up to `until`, or only those that concern
    /// `branch`.
    fn events(
        &self,
        since: Position,
        until: Position,
        branch: Option<&BranchName>,
    ) -> Result<Vec<Event>, Self::Error>;

    /// Writes `commit` atomically, or refuses it, changing nothing, when
    /// `commit.at` is not the head.
    fn commit(&mut self, commit: &Commit) -> Result<(), Self::Error>;
}

/// What one command wrote: its events, from position `at`, and the
/// branches they changed. Its nodes are in its `node.appended` events.
#[derive(Debug)]
pub struct Commit {
    pub at: Position,
    pub events: Vec<Event>,
    pub branches: Vec<Branch>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct MemoryStore {
    events: Vec<Event>,
    branches: HashMap<BranchName, Branch>,
    nodes: HashMap<NodeId, Node>,
    ids: HashSet<Id>,
}

#[derive(Debug, Error)]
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

    fn existing(&self, ids: &[Id]) -> Result<Vec<Id>, Fenced> {
        Ok(ids
            .iter()
            .filter(|id| self.ids.contains(*id))
            .cloned()
            .collect())
    }

    fn events(
        &self,
        since: Position,
        until: Position,
        branch: Option<&BranchName>,
    ) -> Result<Vec<Event>, Fenced> {
        let until = until.min(self.events.len());
        let range = self.events[since.min(until)..until].iter();
        let concern = |event: &&Event| branch.is_none_or(|branch| event.concerns(branch));
        Ok(range.filter(concern).cloned().collect())
    }

    fn commit(&mut self, commit: &Commit) -> Result<(), Fenced> {
        let head = self.events.len();
        if commit.at != head {
            return Err(Fenced {
                at: commit.at,
                head,
            });
        }
        for event in &commit.events {
            match event {
                Event::CallOpened { call, .. } => {
                    assert!(self.ids.insert(Id::from(&call.id)), "{} is taken", call.id);
                }
                Event::NodeAppended { node, .. } => {
                    self.ids.insert(Id::from(&node.id));
                    self.nodes.insert(node.id.clone(), node.clone());
                }
                _ => {}
            }
        }
        self.events.extend(commit.events.iter().cloned());
        let branches = commit.branches.iter();
        self.branches
            .extend(branches.map(|branch| (branch.name.clone(), branch.clone())));
        Ok(())
    }
}
