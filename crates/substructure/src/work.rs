use std::collections::{BTreeMap, BTreeSet, HashSet};

use crate::call::{BRANCH, DECIDE};
use crate::ids::decision_id;
use crate::{
    Branch, BranchName, Call, CallId, Commit, Error, Event, Id, Node, NodeId, Position, Store, Time,
};

/// The branches and nodes one command touches, loaded from the store on
/// first touch, and the events it writes. Each event folds in at once.
pub struct Work<'a, E> {
    store: &'a dyn Store<Error = E>,
    at: Time,
    start: Position,
    branches: BTreeMap<BranchName, Option<Branch>>,
    changed: BTreeSet<BranchName>,
    nodes: Vec<Node>,
    events: Vec<Event>,
    known: HashSet<Id>,
}

impl<'a, E> Work<'a, E> {
    pub fn new(store: &'a dyn Store<Error = E>, start: Position, at: Time) -> Self {
        Self {
            store,
            at,
            start,
            branches: BTreeMap::new(),
            changed: BTreeSet::new(),
            nodes: Vec::new(),
            events: Vec::new(),
            known: HashSet::new(),
        }
    }

    pub fn at(&self) -> Time {
        self.at
    }

    pub fn position(&self) -> Position {
        self.start + self.events.len()
    }

    pub fn branch(&mut self, name: &BranchName) -> Result<Option<&Branch>, Error<E>> {
        if !self.branches.contains_key(name) {
            let loaded = self.store.branch(name).map_err(Error::Store)?;
            self.branches.insert(name.clone(), loaded);
        }
        Ok(self.branches[name].as_ref())
    }

    pub fn loaded(&self) -> impl Iterator<Item = &Branch> {
        self.branches.values().flatten()
    }

    pub fn node(&self, id: &NodeId) -> Result<Option<Node>, Error<E>> {
        match self.nodes.iter().find(|node| &node.id == id) {
            Some(node) => Ok(Some(node.clone())),
            None => self.store.node(id).map_err(Error::Store),
        }
    }

    /// Learns, in the command's one read, which of the ids it would make
    /// the store holds already.
    pub fn look_up(&mut self, ids: Vec<Id>) -> Result<(), Error<E>> {
        if !ids.is_empty() {
            let known = self.store.existing(&ids).map_err(Error::Store)?;
            self.known.extend(known);
        }
        Ok(())
    }

    /// Whether `id` names a call or node, in the store or made here.
    pub fn exists(&self, id: impl Into<Id>) -> bool {
        self.known.contains(&id.into())
    }

    /// The nodes on the path to `tip` at `depth` or deeper, read by
    /// walking back from the tip, so the walk costs only that distance.
    pub fn back_to(&self, tip: Option<&NodeId>, depth: usize) -> Result<HashSet<NodeId>, Error<E>> {
        let mut back = HashSet::new();
        let mut next = tip.cloned();
        while let Some(id) = next {
            let node = self.node(&id)?.expect("paths run through nodes that exist");
            if node.depth < depth {
                break;
            }
            next = node.parent;
            back.insert(node.id);
        }
        Ok(back)
    }

    pub fn emit(&mut self, event: Event) -> Result<(), Error<E>> {
        self.fold(&event)?;
        self.events.push(event);
        Ok(())
    }

    pub fn into_commit(self) -> Commit {
        let mut branches = self.branches;
        let changed = self.changed.into_iter();
        Commit {
            at: self.start,
            events: self.events,
            branches: changed.filter_map(|name| branches.remove(&name)?).collect(),
            nodes: self.nodes,
        }
    }

    fn fold(&mut self, event: &Event) -> Result<(), Error<E>> {
        let position = self.position();
        match event {
            Event::CallOpened { call, .. } => {
                self.known.insert(Id::from(&call.id));
                let target = self.folding(&call.branch)?;
                match call.kind.as_str() {
                    BRANCH => {
                        target.due |= target.serving.is_some();
                        target.mailbox.push(call.clone());
                    }
                    DECIDE => serve(target, call, position),
                    _ => target.open.push(call.clone()),
                }
                if let (BRANCH, Some(maker)) = (call.kind.as_str(), &call.maker) {
                    self.folding(maker)?.open.push(call.clone());
                }
            }
            Event::CallDispatched { .. } => {}
            Event::CallClosed { call, by, .. } => {
                remove(self.folding(&call.branch)?, &call.id);
                if let Some(maker) = &call.maker {
                    let maker = self.folding(maker)?;
                    maker.open.retain(|open| open.id != call.id);
                    let news = call
                        .parent
                        .as_ref()
                        .is_some_and(|parent| serves(maker, parent));
                    maker.due |= news && !decided(maker, by.as_ref());
                }
            }
            Event::NodeAppended { node, branch, .. } => {
                self.folding(branch)?.tip = Some(node.id.clone());
                self.known.insert(Id::from(&node.id));
                self.nodes.push(node.clone());
            }
            Event::BranchMoved {
                branch,
                tip,
                worker,
                ..
            } => {
                if self.branch(branch)?.is_none() {
                    let created = Branch {
                        name: branch.clone(),
                        since: position,
                        ..Branch::default()
                    };
                    self.branches.insert(branch.clone(), Some(created));
                }
                let moved = self.folding(branch)?;
                moved.tip = tip.clone();
                if let Some(worker) = worker {
                    moved.worker = worker.clone();
                }
            }
        }
        Ok(())
    }

    fn folding(&mut self, name: &BranchName) -> Result<&mut Branch, Error<E>> {
        self.branch(name)?;
        self.changed.insert(name.clone());
        let branch = self.branches.get_mut(name).and_then(Option::as_mut);
        Ok(branch.expect("events name branches that exist"))
    }
}

/// A decision serves its parent, taking it from the mailbox if it waits there.
fn serve(branch: &mut Branch, decision: &Call, at: Position) {
    let served = decision.parent.as_ref();
    if let Some(waiting) = branch
        .mailbox
        .iter()
        .position(|call| Some(&call.id) == served)
    {
        branch.serving = Some(branch.mailbox.remove(waiting));
    }
    branch.deciding = Some(decision.clone());
    branch.due = false;
    branch.since = at;
}

fn remove(branch: &mut Branch, id: &CallId) {
    if serves(branch, id) {
        branch.serving = None;
        branch.due = false;
    }
    if branch
        .deciding
        .as_ref()
        .is_some_and(|decision| &decision.id == id)
    {
        branch.deciding = None;
    }
    branch.mailbox.retain(|call| &call.id != id);
    branch.open.retain(|call| &call.id != id);
}

/// The open call `id`, if `branch` holds it.
pub fn find<'a>(branch: &'a Branch, id: &CallId) -> Option<&'a Call> {
    let held = branch.serving.iter().chain(&branch.mailbox);
    let mut held = held.chain(&branch.deciding).chain(&branch.open);
    held.find(|call| &call.id == id)
}

/// The open calls `branch` made while serving `id`, oldest first.
pub fn under<'a>(branch: &'a Branch, id: &'a CallId) -> impl Iterator<Item = &'a Call> {
    let made = branch.open.iter().chain(&branch.deciding);
    made.filter(move |call| call.parent.as_ref() == Some(id))
}

/// Whether `by` is the branch's own latest decision, whose id is its
/// position.
fn decided(branch: &Branch, by: Option<&CallId>) -> bool {
    by == Some(&decision_id(branch.since))
}

fn serves(branch: &Branch, id: &CallId) -> bool {
    branch
        .serving
        .as_ref()
        .is_some_and(|served| &served.id == id)
}
