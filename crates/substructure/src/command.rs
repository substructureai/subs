use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;

use crate::call::DECIDE;
use crate::{Actor, BranchName, Call, CallId, Event, NodeId, Outcome, Position, Time};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Command {
    /// An action from outside. Only a decision can call or append.
    Act(Action),
    Decide {
        call: CallId,
        actions: Vec<Action>,
    },
    Dispatched {
        call: CallId,
        attempt: u32,
        executor: String,
    },
}

/// What a decision does. Appends go to the branch being decided.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Action {
    Append {
        node: NodeId,
        body: Value,
        answers: Option<CallId>,
    },
    Move(Move),
    Call(NewCall),
    Send(NewCall),
    Reply(Reply),
    Cancel {
        call: CallId,
    },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct NewCall {
    pub id: CallId,
    pub kind: String,
    pub branch: BranchName,
    pub from: Option<NodeId>,
    pub trace: Option<String>,
    pub body: Value,
    pub deadline: Option<Time>,
}

/// Points a branch at `tip`, creating it when it does not exist yet.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Move {
    pub branch: BranchName,
    pub tip: Option<NodeId>,
    pub worker: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Reply {
    pub call: CallId,
    pub outcome: Outcome,
    pub body: Option<Value>,
    pub usage: Option<Value>,
}

impl Reply {
    pub fn new(call: CallId, outcome: Outcome) -> Self {
        Self {
            call,
            outcome,
            body: None,
            usage: None,
        }
    }
}

/// The body of a decide call: the facts for `branch` from `since` up to
/// `until` are what is new.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Decision {
    pub branch: BranchName,
    pub serving: CallId,
    pub since: Position,
    pub until: Position,
}

#[derive(Clone, Debug, PartialEq, Error)]
pub enum Refused {
    #[error("{0} contains /, which only derived ids use")]
    Reserved(String),
    #[error("{0} names a call or a node already")]
    Taken(String),
    #[error("no call {0}")]
    UnknownCall(CallId),
    #[error("no branch {0}")]
    UnknownBranch(BranchName),
    #[error("no node {0}")]
    UnknownNode(NodeId),
    #[error("the new branch {0} needs a worker")]
    NoWorker(BranchName),
    #[error("only a decision can call or append")]
    Outside,
    #[error("{0} is not a decision")]
    NotADecision(CallId),
    #[error("only the actor opens decide calls")]
    OpensDecision,
    #[error("{0} has closed")]
    Closed(CallId),
    #[error("{0} is sent, so nothing answers it on a path")]
    SentFromNode(CallId),
    #[error("{node} is not on the path of {branch}")]
    OffPath { node: NodeId, branch: BranchName },
    #[error("{0} has no answer on the path")]
    Unanswered(CallId),
}

impl Actor {
    pub(crate) fn run(&mut self, command: Command) -> Result<(), Refused> {
        match command {
            Command::Act(action) => self.act(action, None),
            Command::Decide { call, actions } => self.decide(call, actions),
            Command::Dispatched {
                call,
                attempt,
                executor,
            } => self.dispatched(call, attempt, executor),
        }
    }

    fn decide(&mut self, id: CallId, actions: Vec<Action>) -> Result<(), Refused> {
        let decision = self.known(&id)?;
        if decision.kind != DECIDE {
            return Err(Refused::NotADecision(id));
        }
        if !self.calls.is_open(&id) {
            return Ok(());
        }
        let decision = decision.clone();
        let body = serde_json::to_value(&actions).expect("actions are plain data");
        self.close(Reply {
            body: Some(body),
            ..Reply::new(id, Outcome::Ok)
        });
        for action in actions {
            self.act(action, Some(&decision))?;
        }
        Ok(())
    }

    /// Applies `action` from `decision`, or from outside when it is `None`.
    fn act(&mut self, action: Action, decision: Option<&Call>) -> Result<(), Refused> {
        let serving = decision.and_then(|decision| decision.parent.as_ref());
        match action {
            Action::Append {
                node,
                body,
                answers,
            } => {
                let decision = decision.ok_or(Refused::Outside)?;
                if self.history.get(&node).is_none() {
                    self.claim(&node.0)?;
                    let (branch, by) = (decision.branch.clone(), decision.id.clone());
                    self.append(branch, node, body, answers, by);
                }
                Ok(())
            }
            Action::Move(to) => self.move_branch(to, decision.map(|decision| decision.id.clone())),
            Action::Call(call) => {
                self.open_call(call, Some(serving.ok_or(Refused::Outside)?), None)
            }
            Action::Send(call) => self.open_call(call, None, serving),
            Action::Reply(reply) => self.reply(reply),
            Action::Cancel { call } => self.reply(Reply::new(call, Outcome::Cancelled)),
        }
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

    fn reply(&mut self, reply: Reply) -> Result<(), Refused> {
        self.known(&reply.call)?;
        self.close(reply);
        Ok(())
    }
}
