use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{BranchName, Call, CallId, Node, NodeId, Outcome, Time};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum Event {
    #[serde(rename = "call.opened")]
    CallOpened { call: Call },
    #[serde(rename = "call.dispatched")]
    CallDispatched {
        call: CallId,
        attempt: u32,
        executor: String,
    },
    #[serde(rename = "call.closed")]
    CallClosed {
        call: CallId,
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
