use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;

use crate::{BranchName, CallId, NodeId, Outcome, Position, Time};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Command {
    /// An action from outside, such as a person's send, an executor's
    /// close or the host's move. Only a decision can call or append.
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
    Append { node: NodeId, body: Value },
    Move(Move),
    Call(NewCall),
    Send(NewCall),
    Close(Close),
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

/// Closes an open call. `attributes` are opaque, such as token counts.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Close {
    pub call: CallId,
    pub outcome: Outcome,
    pub body: Option<Value>,
    pub attributes: Option<Value>,
}

impl Close {
    pub fn new(call: CallId, outcome: Outcome) -> Self {
        Self {
            call,
            outcome,
            body: None,
            attributes: None,
        }
    }
}

/// The body of a decide call: the events from `since` up to `until` that
/// concern `branch` are what is new.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Decision {
    pub branch: BranchName,
    pub serving: CallId,
    pub since: Position,
    pub until: Position,
}

#[derive(Clone, Debug, PartialEq, Error)]
pub enum Refused {
    #[error("no branch {0}")]
    UnknownBranch(BranchName),
    #[error("no node {0}")]
    UnknownNode(NodeId),
    #[error("the new branch {0} needs a worker")]
    NoWorker(BranchName),
    #[error("only a decision can call or append")]
    Outside,
    #[error("the command addresses {0}, but its action is for another branch")]
    Misaddressed(BranchName),
    #[error("{0} is not a branch call, so it works on the branch that makes it")]
    WorksElsewhere(CallId),
    #[error("only the actor opens decide calls")]
    OpensDecision,
    #[error("{0} would wait on a branch serving a call it nests under")]
    Cycle(CallId),
    #[error("{0} would wait, but its maker serves nothing it could nest under")]
    NotServing(CallId),
    #[error("{0} is not on the path of the branch that makes the call")]
    OffPath(NodeId),
}

/// Why a command wrote nothing: it was refused, or the store failed.
#[derive(Debug, Error)]
pub enum Error<E> {
    #[error(transparent)]
    Refused(#[from] Refused),
    #[error("the store failed: {0}")]
    Store(E),
}
