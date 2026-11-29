use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::NodeId;

/// One entry in the history tree. A node never changes.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Node {
    pub id: NodeId,
    pub parent: Option<NodeId>,
    pub body: Value,
    /// How far it is from the root, which is 0.
    pub depth: usize,
}
