use std::collections::{BTreeMap, HashSet};
use std::mem;

use crate::call::{BRANCH, DECIDE};
use crate::history::History;
use crate::{Branch, BranchName, Call, CallId, Command, Event, Fact, Position, Refused, Time};

#[derive(Clone, Debug, Default, PartialEq)]
pub struct State {
    pub log: Vec<Fact>,
    pending: Vec<Event>,
    pub history: History,
    pub branches: BTreeMap<BranchName, Branch>,
    /// Every call id ever opened.
    pub calls: HashSet<CallId>,
}

impl State {
    pub fn replay(log: impl IntoIterator<Item = Fact>) -> Self {
        let mut state = Self::default();
        for fact in log {
            state.fold(&fact.event);
            state.log.push(fact);
        }
        state
    }

    pub fn apply(
        &mut self,
        at: Time,
        branch: &BranchName,
        command: Command,
    ) -> Result<&[Fact], Refused> {
        let start = self.log.len();
        if let Err(refused) = self.run(branch, command) {
            *self = Self::replay(mem::take(&mut self.log));
            return Err(refused);
        }
        self.settle();
        let facts = self.pending.drain(..).map(|event| Fact { at, event });
        self.log.extend(facts);
        Ok(&self.log[start..])
    }

    pub fn emit(&mut self, event: Event) {
        self.fold(&event);
        self.pending.push(event);
    }

    pub fn position(&self) -> Position {
        self.log.len() + self.pending.len()
    }

    pub fn branch(&self, name: &BranchName) -> Option<&Branch> {
        self.branches.get(name)
    }

    fn fold(&mut self, event: &Event) {
        let position = self.position();
        match event {
            Event::CallOpened { call, .. } => {
                self.calls.insert(call.id.clone());
                let target = self.folding(&call.branch);
                match call.kind.as_str() {
                    BRANCH => {
                        target.due |= target.serving.is_some();
                        target.mailbox.push(call.clone());
                    }
                    DECIDE => serve(target, call, position),
                    _ => target.open.push(call.clone()),
                }
                if let (BRANCH, Some(maker)) = (call.kind.as_str(), &call.maker) {
                    self.folding(maker).open.push(call.clone());
                }
            }
            Event::CallDispatched { .. } => {}
            Event::CallClosed { call, .. } => {
                end(self.folding(&call.branch), &call.id);
                if let Some(maker) = &call.maker {
                    let maker = self.folding(maker);
                    maker.open.retain(|open| open.id != call.id);
                    maker.due |= call
                        .parent
                        .as_ref()
                        .is_some_and(|parent| maker.serves(parent));
                }
            }
            Event::NodeAppended { node, branch, .. } => {
                self.history.insert(node.clone());
                self.folding(branch).tip = Some(node.id.clone());
            }
            Event::BranchMoved {
                branch,
                tip,
                worker,
                ..
            } => match self.branches.get_mut(branch) {
                Some(moved) => {
                    moved.tip = tip.clone();
                    if let Some(worker) = worker {
                        moved.worker = worker.clone();
                    }
                }
                None => {
                    let created = Branch {
                        name: branch.clone(),
                        tip: tip.clone(),
                        worker: worker.clone().expect("a new branch has a worker"),
                        serving: None,
                        mailbox: Vec::new(),
                        deciding: None,
                        open: Vec::new(),
                        due: false,
                        since: position,
                    };
                    self.branches.insert(branch.clone(), created);
                }
            },
        }
    }

    fn folding(&mut self, name: &BranchName) -> &mut Branch {
        self.branches
            .get_mut(name)
            .expect("events name branches that exist")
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

fn end(branch: &mut Branch, id: &CallId) {
    if branch.serves(id) {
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
