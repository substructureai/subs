use serde::{Deserialize, Serialize};

use crate::{BranchName, CallId, Node, NodeId, Time};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum Event {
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
