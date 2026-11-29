use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{BranchName, Call, CallId, Node, NodeId, Outcome, Time};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum Event {
    #[serde(rename = "call.opened")]
    CallOpened { call: Call, body: Value },
    #[serde(rename = "call.dispatched")]
    CallDispatched {
        call: Call,
        attempt: u32,
        executor: String,
    },
    #[serde(rename = "call.closed")]
    CallClosed {
        call: Call,
        outcome: Outcome,
        body: Option<Value>,
        attributes: Option<Value>,
    },
    #[serde(rename = "node.appended")]
    NodeAppended {
        node: Node,
        branch: BranchName,
        by: CallId,
    },
    #[serde(rename = "branch.moved")]
    BranchMoved {
        branch: BranchName,
        tip: Option<NodeId>,
        worker: Option<String>,
        by: Option<CallId>,
    },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Fact {
    pub at: Time,
    pub event: Event,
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
