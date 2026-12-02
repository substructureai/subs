use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{BranchName, Call, CallId, NodeId, Position};

/// A branch as it is now: its tip, the worker that decides for it, and its
/// open calls.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Branch {
    pub name: BranchName,
    pub tip: Option<NodeId>,
    pub worker: String,
    /// The request it is working on.
    pub current: Option<Call>,
    /// Requests waiting their turn, oldest first.
    pub queue: Vec<Call>,
    pub decision: Option<Call>,
    /// Its other open calls: the branch calls it made, and the non-branch
    /// calls that work on it.
    pub open: Vec<Call>,
    /// Something happened that its worker has not seen, so it needs a new
    /// decision.
    pub due: bool,
    pub last_decision: Option<CallId>,
    /// Where its last decision opened, or where it was forked. The next
    /// decision is told what happened from here on.
    pub since: Position,
    /// The state of the last decide that came with one. A decision that
    /// fails, or is closed from outside, leaves it as it was.
    pub state: Option<Value>,
}
