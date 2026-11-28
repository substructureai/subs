use serde::{Deserialize, Serialize};

use crate::NodeId;

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Branch {
    pub tip: Option<NodeId>,
    pub worker: String,
}
