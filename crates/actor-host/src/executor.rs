use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use serde_json::Value;
use substructure::{Call, Command};

use crate::Host;

#[async_trait]
pub trait Executor: Send + Sync {
    /// Returns the command that answers the call: a close, or a decide for
    /// a decision.
    async fn run(&self, run: Run) -> Command;
}

pub type Executors = HashMap<String, Arc<dyn Executor>>;

/// One attempt at a call. `host` reads the session and sends progress.
pub struct Run {
    pub host: Arc<Host>,
    pub session: String,
    pub call: Call,
    pub body: Value,
    pub attempt: u32,
}
