use std::collections::BTreeMap;
use std::mem;

use crate::call::Calls;
use crate::history::History;
use crate::{Branch, BranchName, Command, Event, Fact, Refused, Time};

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Actor {
    pub(crate) log: Vec<Fact>,
    pending: Vec<Event>,
    pub(crate) history: History,
    pub(crate) branches: BTreeMap<BranchName, Branch>,
    pub(crate) calls: Calls,
}

impl Actor {
    pub fn replay(log: impl IntoIterator<Item = Fact>) -> Self {
        let mut actor = Self::default();
        for fact in log {
            actor.fold(&fact.event);
            actor.log.push(fact);
        }
        actor
    }

    /// Checks `command` against the state and returns the facts it wrote.
    /// A refused command writes nothing.
    pub fn apply(&mut self, at: Time, command: Command) -> Result<&[Fact], Refused> {
        let start = self.log.len();
        if let Err(refused) = self.run(command) {
            *self = Self::replay(mem::take(&mut self.log));
            return Err(refused);
        }
        let facts = self.pending.drain(..).map(|event| Fact { at, event });
        self.log.extend(facts);
        Ok(&self.log[start..])
    }

    pub(crate) fn emit(&mut self, event: Event) {
        self.fold(&event);
        self.pending.push(event);
    }

    fn fold(&mut self, event: &Event) {
        match event {
            Event::CallOpened { call } => self.calls.open(call.clone()),
            Event::CallDispatched { .. } => {}
            Event::CallClosed { call, outcome, .. } => self.calls.close(call, *outcome),
            Event::NodeAppended { node, branch, .. } => {
                self.history.insert(node.clone());
                self.branch_mut(branch).tip = Some(node.id.clone());
            }
            Event::BranchMoved {
                branch,
                tip,
                worker,
                ..
            } => {
                let moved = self.branches.entry(branch.clone()).or_default();
                moved.tip = tip.clone();
                if let Some(worker) = worker {
                    moved.worker = worker.clone();
                }
            }
        }
    }

    fn branch_mut(&mut self, name: &BranchName) -> &mut Branch {
        self.branches
            .get_mut(name)
            .expect("facts name branches that exist")
    }
}
