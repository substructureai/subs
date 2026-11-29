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
    #[serde(rename = "call.closed")]
    CallClosed {
        at: Time,
        call: Call,
        outcome: Outcome,
        body: Option<Value>,
        attributes: Option<Value>,
    },
    #[serde(rename = "node.appended")]
    NodeAppended {
        at: Time,
        node: Node,
        branch: BranchName,
        by: CallId,
    },
    #[serde(rename = "branch.moved")]
    BranchMoved {
        at: Time,
        branch: BranchName,
        tip: Option<NodeId>,
        worker: Option<String>,
        by: Option<CallId>,
    },
}

impl Event {
    /// Whether this event is in `branch`'s log: its nodes and moves, and
    /// the calls that work on it or that it made.
    pub fn concerns(&self, branch: &BranchName) -> bool {
        match self {
            Event::CallOpened { call, .. }
            | Event::CallDispatched { call, .. }
            | Event::CallClosed { call, .. } => {
                &call.branch == branch || call.maker.as_ref() == Some(branch)
            }
            Event::NodeAppended { branch: on, .. } | Event::BranchMoved { branch: on, .. } => {
                on == branch
            }
        }
    }
}
