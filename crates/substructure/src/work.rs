use std::collections::{BTreeMap, BTreeSet, HashSet};

use crate::call::{BRANCH, DECIDE};
use crate::{
    Branch, BranchName, Call, CallId, Commit, Error, Event, Id, Node, NodeId, Outcome, Position,
    Refused, Store, Time,
};

/// The branches and nodes one command touches, loaded from the store on
/// first touch, and the events it writes. Each event updates them as it is
/// written.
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

    /// Finds out, in one store read, which of the ids this command would
    /// make exist already.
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
            let node = self.node(&id)?.ok_or(Refused::UnknownNode(id))?;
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
        }
    }

    fn fold(&mut self, event: &Event) -> Result<(), Error<E>> {
        let position = self.position();
        match event {
            Event::CallOpened { call, .. } => {
                self.known.insert(Id::from(&call.id));
                let target = self.branch_mut(&call.branch)?;
                match call.kind.as_str() {
                    BRANCH => {
                        // A busy branch hears of a new request.
                        target.due |= target.current.is_some();
                        target.queue.push(call.clone());
                        if let Some(maker) = &call.maker {
                            self.branch_mut(maker)?.open.push(call.clone());
                        }
                    }
                    DECIDE => start_decision(target, call, position),
                    _ => target.open.push(call.clone()),
                }
            }
            Event::CallDispatched { .. } => {}
            Event::CallClosed {
                call,
                outcome,
                body,
                by,
                ..
            } => {
                let branch = self.branch_mut(&call.branch)?;
                remove(branch, &call.id);
                let own = by.as_ref() == Some(&call.id);
                if call.kind == DECIDE && own && *outcome == Outcome::Ok && body.is_some() {
                    branch.state = body.clone();
                }
                if let Some(maker) = &call.maker {
                    let maker = self.branch_mut(maker)?;
                    maker.open.retain(|open| open.id != call.id);
                    maker.due |= hears_of_close(maker, call, by.as_ref());
                }
            }
            Event::NodeAppended { node, branch, .. } => {
                self.branch_mut(branch)?.tip = Some(node.id.clone());
                self.known.insert(Id::from(&node.id));
                self.nodes.push(node.clone());
            }
            Event::BranchForked {
                branch,
                tip,
                worker,
                ..
            } => {
                let forked = Branch {
                    name: branch.clone(),
                    tip: tip.clone(),
                    worker: worker.clone(),
                    since: position,
                    ..Branch::default()
                };
                self.branches.insert(branch.clone(), Some(forked));
                self.changed.insert(branch.clone());
            }
            Event::BranchReset { branch, tip, .. } => {
                self.branch_mut(branch)?.tip = tip.clone();
            }
        }
        Ok(())
    }

    fn branch_mut(&mut self, name: &BranchName) -> Result<&mut Branch, Error<E>> {
        self.branch(name)?;
        self.changed.insert(name.clone());
        let branch = self.branches.get_mut(name).and_then(Option::as_mut);
        branch.ok_or_else(|| Refused::UnknownBranch(name.clone()).into())
    }
}

/// A decision opens under the request it decides about. If that request is
/// waiting in the queue, it becomes the current one.
fn start_decision(branch: &mut Branch, decision: &Call, at: Position) {
    let request = decision.parent.as_ref();
    if let Some(waiting) = branch
        .queue
        .iter()
        .position(|call| Some(&call.id) == request)
    {
        branch.current = Some(branch.queue.remove(waiting));
    }
    branch.decision = Some(decision.clone());
    branch.last_decision = Some(decision.id.clone());
    branch.due = false;
    branch.since = at;
}

/// A maker hears of a close under its current request, unless its own
/// last decision made it.
fn hears_of_close(maker: &Branch, closed: &Call, by: Option<&CallId>) -> bool {
    let under_current = closed.parent.as_ref();
    let under_current = under_current.is_some_and(|parent| is_current(maker, parent));
    let own = by.is_some() && by == maker.last_decision.as_ref();
    under_current && !own
}

fn remove(branch: &mut Branch, id: &CallId) {
    if is_current(branch, id) {
        branch.current = None;
        branch.due = false;
    }
    branch.decision.take_if(|decision| &decision.id == id);
    branch.queue.retain(|call| &call.id != id);
    branch.open.retain(|call| &call.id != id);
}

/// The open calls on `branch` whose parent is `id`, oldest first.
pub fn children<'a>(branch: &'a Branch, id: &'a CallId) -> impl Iterator<Item = &'a Call> {
    let made = branch.open.iter().chain(&branch.decision);
    made.filter(move |call| call.parent.as_ref() == Some(id))
}

fn is_current(branch: &Branch, id: &CallId) -> bool {
    branch
        .current
        .as_ref()
        .is_some_and(|current| &current.id == id)
}
