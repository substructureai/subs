use serde::{Deserialize, Serialize};

use crate::{BranchName, CallId, NodeId, Time};

/// The kind of call that asks a branch to work on a request.
pub const BRANCH: &str = "branch";
/// The kind of call that asks a branch's worker what to do next.
pub const DECIDE: &str = "decide";

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Call {
    pub id: CallId,
    pub kind: String,
    pub branch: BranchName,
    /// The branch that made it, or `None` from outside.
    pub maker: Option<BranchName>,
    /// The call it runs under. Closing the parent cancels it.
    pub parent: Option<CallId>,
    /// The first call of its tree.
    pub root: CallId,
    /// For a send, the request its maker was working on.
    pub cause: Option<CallId>,
    /// The node it was made from. It is cancelled if a reset takes that
    /// node off its maker's path.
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

impl Outcome {
    /// Its name, as serde writes it.
    pub fn as_str(&self) -> &'static str {
        match self {
            Outcome::Ok => "ok",
            Outcome::Error => "error",
            Outcome::Cancelled => "cancelled",
            Outcome::TimedOut => "timed_out",
        }
    }
}
