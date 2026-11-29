use serde::{Deserialize, Serialize};

use crate::{BranchName, CallId, NodeId, Time};

pub const BRANCH: &str = "branch";
pub const DECIDE: &str = "decide";

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Call {
    pub id: CallId,
    pub kind: String,
    pub branch: BranchName,
    /// The branch that made it, or `None` from outside.
    pub maker: Option<BranchName>,
    pub parent: Option<CallId>,
    pub root: CallId,
    pub cause: Option<CallId>,
    pub from: Option<NodeId>,
    pub trace: Option<String>,
    pub deadline: Option<Time>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Ok,
    Error,
    Cancelled,
    TimedOut,
}
