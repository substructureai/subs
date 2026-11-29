use serde::{Deserialize, Serialize};

use crate::{BranchName, Call, CallId, NodeId, Position};

/// A branch keeps its whole present: where it points, who decides for it,
/// and the open calls it holds.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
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
    /// Where its last decision started.
    pub since: Position,
}

impl Branch {
    /// The open call `id`, if this branch holds it.
    pub fn find(&self, id: &CallId) -> Option<&Call> {
        let held = self.serving.iter().chain(&self.mailbox);
        let mut held = held.chain(&self.deciding).chain(&self.open);
        held.find(|call| &call.id == id)
    }

    /// The open calls made while serving `id`, oldest first.
    pub fn under<'a>(&'a self, id: &'a CallId) -> impl Iterator<Item = &'a Call> {
        let made = self.open.iter().chain(&self.deciding);
        made.filter(move |call| call.parent.as_ref() == Some(id))
    }

    pub fn serves(&self, id: &CallId) -> bool {
        self.serving.as_ref().is_some_and(|served| &served.id == id)
    }
}
