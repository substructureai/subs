use std::collections::BTreeMap;
use std::collections::HashSet;
use std::{mem, slice};

use crate::branch::Lane;
use crate::call::{BRANCH, Calls, DECIDE};
use crate::history::History;
use crate::{
    Action, BranchName, Call, CallId, Close, Command, Event, Fact, NewCall, NodeId, Outcome,
    Position, Refused, Time,
};

#[derive(Clone, Debug, Default, PartialEq)]
pub struct State {
    pub log: Vec<Fact>,
    pending: Vec<Event>,
    pub history: History,
    pub branches: BTreeMap<BranchName, Lane>,
    pub calls: Calls,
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

    pub fn apply(&mut self, at: Time, command: Command) -> Result<&[Fact], Refused> {
        let start = self.log.len();
        if let Err(refused) = self.run(command) {
            *self = Self::replay(mem::take(&mut self.log));
            return Err(refused);
        }
        self.settle();
        let facts = self.pending.drain(..).map(|event| Fact { at, event });
        self.log.extend(facts);
        Ok(&self.log[start..])
    }

    fn run(&mut self, command: Command) -> Result<(), Refused> {
        let scope = format!("@{}", self.log.len());
        match command {
            Command::Act(action) => {
                check_labels(slice::from_ref(&action))?;
                self.act(action, None, &scope)
            }
            Command::Decide { call, actions } => self.decide(call, actions),
            Command::Dispatched {
                call,
                attempt,
                executor,
            } => self.dispatched(call, attempt, executor),
        }
    }

    fn decide(&mut self, id: CallId, actions: Vec<Action>) -> Result<(), Refused> {
        check_labels(&actions)?;
        let decision = self.known(&id)?;
        if decision.kind != DECIDE {
            return Err(Refused::NotADecision(id));
        }
        if !self.calls.is_open(&id) {
            return Ok(());
        }
        let decision = decision.clone();
        let body = serde_json::to_value(&actions).expect("actions are plain data");
        self.close(Close {
            body: Some(body),
            ..Close::new(id.clone(), Outcome::Ok)
        });
        for action in actions {
            self.act(action, Some(&decision), &id.0)?;
        }
        Ok(())
    }

    /// Applies `action` from `decision`, or from outside when it is `None`.
    /// What it makes is named `{scope}/{label}`.
    fn act(&mut self, action: Action, decision: Option<&Call>, scope: &str) -> Result<(), Refused> {
        let serving = decision.and_then(|decision| decision.parent.as_ref());
        let by = decision.map(|decision| decision.id.clone());
        match action {
            Action::Append { label, body } => {
                let decision = decision.ok_or(Refused::Outside)?;
                let node = NodeId(format!("{scope}/{label}"));
                self.append(decision.branch.clone(), node, body, decision.id.clone());
                Ok(())
            }
            Action::Move(to) => self.move_branch(to, by),
            Action::Call(call) => {
                let serving = serving.ok_or(Refused::Outside)?;
                self.open_call(call, scope, Some(serving), None)
            }
            Action::Send(call) => self.open_call(call, scope, None, serving),
            Action::Close(close) => self.close_known(close),
        }
    }

    fn close_known(&mut self, close: Close) -> Result<(), Refused> {
        self.known(&close.call)?;
        self.close(close);
        Ok(())
    }

    fn dispatched(&mut self, call: CallId, attempt: u32, executor: String) -> Result<(), Refused> {
        self.known(&call)?;
        if self.calls.is_open(&call) {
            self.emit(Event::CallDispatched {
                call,
                attempt,
                executor,
            });
        }
        Ok(())
    }

    pub fn emit(&mut self, event: Event) {
        self.fold(&event);
        self.pending.push(event);
    }

    pub fn position(&self) -> Position {
        self.log.len() + self.pending.len()
    }

    pub fn known(&self, id: &CallId) -> Result<&Call, Refused> {
        self.calls
            .get(id)
            .ok_or_else(|| Refused::UnknownCall(id.clone()))
    }

    /// Whether `event` belongs to `branch`'s log.
    pub fn concerns(&self, event: &Event, branch: &BranchName) -> bool {
        let call = match event {
            Event::CallOpened { call } => &call.id,
            Event::CallDispatched { call, .. } | Event::CallClosed { call, .. } => call,
            Event::NodeAppended { branch: on, .. } | Event::BranchMoved { branch: on, .. } => {
                return on == branch;
            }
        };
        self.calls
            .get(call)
            .is_some_and(|call| &call.branch == branch)
            || self.calls.maker(call) == Some(branch)
    }

    fn fold(&mut self, event: &Event) {
        let position = self.position();
        match event {
            Event::CallOpened { call } => {
                match (call.kind.as_str(), &call.parent) {
                    (BRANCH, _) => self.lane(&call.branch).receive(&call.id),
                    (DECIDE, Some(serving)) => {
                        self.lane(&call.branch).serve(serving, &call.id, position);
                    }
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
                let made_while_serving = call.parent.clone().filter(|_| call.kind != DECIDE);
                self.lane(&branch).end(id);
                if let Some(served) = made_while_serving {
                    let maker = self.calls.maker(id).expect("parents exist").clone();
                    self.lane(&maker).child_closed(&served);
                }
            }
            Event::NodeAppended { node, branch, .. } => {
                self.history.insert(node.clone());
                self.lane(branch).branch.tip = Some(node.id.clone());
            }
            Event::BranchMoved {
                branch,
                tip,
                worker,
                ..
            } => {
                let moved = &mut self.branches.entry(branch.clone()).or_default().branch;
                moved.tip = tip.clone();
                if let Some(worker) = worker {
                    moved.worker = worker.clone();
                }
            }
        }
    }

    fn lane(&mut self, name: &BranchName) -> &mut Lane {
        self.branches
            .get_mut(name)
            .expect("facts name branches that exist")
    }
}

/// Ids: a label names one thing in its command, and `/` separates scopes.
fn check_labels(actions: &[Action]) -> Result<(), Refused> {
    let mut seen = HashSet::new();
    for action in actions {
        let (Action::Append { label, .. }
        | Action::Call(NewCall { label, .. })
        | Action::Send(NewCall { label, .. })) = action
        else {
            continue;
        };
        if label.is_empty() || label.contains('/') || !seen.insert(label) {
            return Err(Refused::Label(label.clone()));
        }
    }
    Ok(())
}
