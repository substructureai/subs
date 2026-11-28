use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;

use crate::call::DECIDE;
use crate::{Actor, BranchName, CallId, Event, NodeId, Outcome, Position, Time};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Command {
    Send(NewCall),
    Move(Move),
    Reply(Reply),
    Cancel {
        call: CallId,
    },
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

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Action {
    Append {
        branch: BranchName,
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
            Command::Send(call) => self.open_call(call, None, None),
            Command::Move(to) => self.move_branch(to, None),
            Command::Reply(reply) => self.reply(reply),
            Command::Cancel { call } => self.cancel(call),
            Command::Decide { call, actions } => self.decide(call, actions),
            Command::Dispatched {
                call,
                attempt,
                executor,
            } => self.dispatched(call, attempt, executor),
        }
    }

    fn decide(&mut self, id: CallId, actions: Vec<Action>) -> Result<(), Refused> {
        let call = self.known(&id)?;
        if call.kind != DECIDE {
            return Err(Refused::NotADecision(id));
        }
        if !self.calls.is_open(&id) {
            return Ok(());
        }
        let serving = call
            .parent
            .clone()
            .expect("decisions nest under the call they serve");
        let body = serde_json::to_value(&actions).expect("actions are plain data");
        self.close(&id, Outcome::Ok, Some(body), None);
        for action in actions {
            self.act(action, &id, &serving)?;
        }
        Ok(())
    }

    fn act(&mut self, action: Action, by: &CallId, serving: &CallId) -> Result<(), Refused> {
        match action {
            Action::Append {
                branch,
                node,
                body,
                answers,
            } => {
                if !self.branches.contains_key(&branch) {
                    return Err(Refused::UnknownBranch(branch));
                }
                if self.history.get(&node).is_none() {
                    self.claim(&node.0)?;
                    self.append(branch, node, body, answers, by.clone());
                }
                Ok(())
            }
            Action::Move(to) => self.move_branch(to, Some(by.clone())),
            Action::Call(call) => self.open_call(call, Some(serving), None),
            Action::Send(call) => self.open_call(call, None, Some(serving)),
            Action::Reply(reply) => self.reply(reply),
            Action::Cancel { call } => self.cancel(call),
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
        self.close(&reply.call, reply.outcome, reply.body, reply.usage);
        Ok(())
    }

    fn cancel(&mut self, call: CallId) -> Result<(), Refused> {
        self.reply(Reply {
            call,
            outcome: Outcome::Cancelled,
            body: None,
            usage: None,
        })
    }
}
