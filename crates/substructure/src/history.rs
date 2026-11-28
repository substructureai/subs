use std::collections::HashMap;
use std::iter;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{CallId, NodeId};

/// A reply to a call made from a node becomes a node with the call's id.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Node {
    pub id: NodeId,
    pub parent: Option<NodeId>,
    pub body: Value,
    pub answers: Option<CallId>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct History(HashMap<NodeId, Node>);

impl History {
    pub fn get(&self, id: &NodeId) -> Option<&Node> {
        self.0.get(id)
    }

    pub fn insert(&mut self, node: Node) {
        self.0.insert(node.id.clone(), node);
    }

    /// The nodes from the root to `tip`, root first.
    pub fn path(&self, tip: Option<&NodeId>) -> Vec<&Node> {
        let mut path: Vec<_> = iter::successors(tip.and_then(|id| self.get(id)), |node| {
            node.parent.as_ref().and_then(|id| self.get(id))
        })
        .collect();
        path.reverse();
        path
    }

    pub fn on_path(&self, node: &NodeId, tip: Option<&NodeId>) -> bool {
        self.path(tip).iter().any(|on_path| &on_path.id == node)
    }
}
