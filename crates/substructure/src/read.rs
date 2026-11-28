use crate::{Actor, Branch, BranchName, Call, CallId, Node, NodeId, Outcome};

impl Actor {
    pub fn path(&self, node: &NodeId) -> Vec<&Node> {
        self.history.path(Some(node))
    }

    pub fn branch(&self, name: &BranchName) -> Option<&Branch> {
        self.branches.get(name)
    }

    pub fn call(&self, id: &CallId) -> Option<&Call> {
        self.calls.get(id)
    }

    /// How a call closed, or `None` while it is open.
    pub fn outcome(&self, id: &CallId) -> Option<Outcome> {
        self.calls.outcome(id)
    }
}
