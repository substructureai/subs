use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{BranchName, Call, CallId, Node, NodeId, Outcome, Time};

/// What the log holds. An event's position is its place in the log.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum Event {
    #[serde(rename = "call.opened")]
    CallOpened { at: Time, call: Call, body: Value },
    #[serde(rename = "call.dispatched")]
    CallDispatched {
        at: Time,
        call: Call,
        attempt: u32,
        executor: String,
    },
    /// `by` is the decision that caused the close, directly or as a side
    /// effect, or `None` for a close from outside.
    #[serde(rename = "call.closed")]
    CallClosed {
        at: Time,
        call: Call,
        outcome: Outcome,
        body: Option<Value>,
        attributes: Option<Value>,
        by: Option<CallId>,
    },
    #[serde(rename = "node.appended")]
    NodeAppended {
        at: Time,
        node: Node,
        branch: BranchName,
        by: CallId,
    },
    #[serde(rename = "branch.forked")]
    BranchForked {
        at: Time,
        branch: BranchName,
        tip: Option<NodeId>,
        worker: String,
        by: Option<CallId>,
    },
    #[serde(rename = "branch.reset")]
    BranchReset {
        at: Time,
        branch: BranchName,
        tip: Option<NodeId>,
        by: Option<CallId>,
    },
}

impl Event {
    /// The branches whose log this event is in: a node's, fork's or reset's
    /// branch, and the branch a call works on and the one that made it.
    pub fn branches(&self) -> Vec<&BranchName> {
        match self {
            Event::CallOpened { call, .. }
            | Event::CallDispatched { call, .. }
            | Event::CallClosed { call, .. } => match &call.maker {
                Some(maker) if maker != &call.branch => vec![&call.branch, maker],
                _ => vec![&call.branch],
            },
            Event::NodeAppended { branch, .. }
            | Event::BranchForked { branch, .. }
            | Event::BranchReset { branch, .. } => vec![branch],
        }
    }

    pub fn concerns(&self, branch: &BranchName) -> bool {
        self.branches().contains(&branch)
    }
}
