use serde::{Deserialize, Serialize};

use crate::{BranchName, Call, CallId, NodeId, Position};

/// A branch keeps its whole present: where it points, who decides for it,
/// and the open calls it holds.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Branch {
    pub name: BranchName,
    pub tip: Option<NodeId>,
    pub worker: String,
    pub serving: Option<Call>,
    /// Branch calls waiting to be served, oldest first.
    pub mailbox: Vec<Call>,
    pub deciding: Option<Call>,
    /// The other open calls it holds: those it made, and those of other
    /// kinds that work on it.
    pub open: Vec<Call>,
    /// A decision is needed.
    pub due: bool,
    /// Its last decision, and where it started.
    pub decided: Option<CallId>,
    pub since: Position,
}
