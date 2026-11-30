use serde::{Deserialize, Serialize};

use crate::{BranchName, Call, CallId, NodeId, Position};

/// A branch keeps its whole present: where it points, who decides for it,
/// and the open calls it holds.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Branch {
    pub name: BranchName,
    pub tip: Option<NodeId>,
    pub worker: String,
    /// The request it is working on.
    pub current: Option<Call>,
    /// Requests waiting their turn, oldest first.
    pub queue: Vec<Call>,
    /// Its open decision.
    pub decision: Option<Call>,
    /// The other open calls it holds: those it made, and those of other
    /// kinds that work on it.
    pub open: Vec<Call>,
    /// A decision is needed.
    pub due: bool,
    /// Its last decision, and where it started.
    pub last_decision: Option<CallId>,
    pub since: Position,
}
