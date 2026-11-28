use std::collections::{BTreeMap, BTreeSet};
use std::mem;

use crate::call::{BRANCH, Calls, DECIDE};
use crate::history::History;
use crate::{Branch, BranchName, Call, CallId, Command, Event, Fact, Position, Refused, Time};

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Config {
    /// Kinds refused while a call made from their path has no answer on it.
    pub guarded: BTreeSet<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Actor {
    pub(crate) config: Config,
    pub(crate) log: Vec<Fact>,
    pending: Vec<Event>,
    pub(crate) history: History,
    pub(crate) branches: BTreeMap<BranchName, Branch>,
    pub(crate) calls: Calls,
}

impl Actor {
    pub fn new(config: Config) -> Self {
        Self {
            config,
            log: Vec::new(),
            pending: Vec::new(),
            history: History::default(),
            branches: BTreeMap::new(),
            calls: Calls::default(),
        }
    }

    pub fn replay(config: Config, log: impl IntoIterator<Item = Fact>) -> Self {
        let mut actor = Self::new(config);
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
            *self = Self::replay(self.config.clone(), mem::take(&mut self.log));
            return Err(refused);
        }
        self.settle();
        let facts = self.pending.drain(..).map(|event| Fact { at, event });
        self.log.extend(facts);
        Ok(&self.log[start..])
    }

    pub(crate) fn emit(&mut self, event: Event) {
        self.fold(&event);
        self.pending.push(event);
    }

    pub(crate) fn position(&self) -> Position {
        self.log.len() + self.pending.len()
    }

    pub(crate) fn known(&self, id: &CallId) -> Result<&Call, Refused> {
        self.calls
            .get(id)
            .ok_or_else(|| Refused::UnknownCall(id.clone()))
    }

    fn fold(&mut self, event: &Event) {
        let position = self.position();
        match event {
            Event::CallOpened { call } => {
                match (call.kind.as_str(), &call.parent) {
                    (BRANCH, _) => self.branch_mut(&call.branch).receive(&call.id),
                    (DECIDE, Some(serving)) => self
                        .branch_mut(&call.branch)
                        .decide(serving, &call.id, position),
                    _ => {}
                }
                self.calls.open(call.clone());
            }
            Event::CallDispatched { .. } => {}
            Event::CallClosed {
                call: id, outcome, ..
            } => {
                self.calls.close(id, *outcome);
                let call = self.calls.get(id).expect("closed calls were opened");
                let branch = call.branch.clone();
                let heard = call.parent.clone().filter(|_| call.kind != DECIDE);
                self.branch_mut(&branch).end(id);
                if let Some(served) = heard {
                    let maker = self.calls.maker(id).expect("parents exist").clone();
                    self.branch_mut(&maker).hear(&served);
                }
            }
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
