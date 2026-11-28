use crate::{Actor, Branch, BranchName, Node, NodeId};

impl Actor {
    pub fn path(&self, node: &NodeId) -> Vec<&Node> {
        self.history.path(Some(node))
    }

    pub fn branch(&self, name: &BranchName) -> Option<&Branch> {
        self.branches.get(name)
    }
}
