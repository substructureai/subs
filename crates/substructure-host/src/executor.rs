use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use serde_json::Value;
use substructure::{Action, Call, Command};

use crate::{Host, Owner};

#[async_trait]
pub trait Executor: Send + Sync {
    /// Returns the command that answers the call: a close, or a decide for
    /// a decision.
    async fn run(&self, run: Run) -> Command;
}

/// Where the host finds the executor for a kind of call of a tenant's
/// session, each time one runs. A kind with none stays open.
#[async_trait]
pub trait Registry: Send + Sync {
    async fn executor(&self, tenant: &str, kind: &str) -> Option<Arc<dyn Executor>>;

    /// The actions an action from outside on a session of `tenant` is
    /// applied as, in order: by default, itself. `empty`: the session has
    /// no events. Refused, with why, it applies nothing.
    async fn enter(
        &self,
        tenant: &str,
        empty: bool,
        action: Action,
    ) -> Result<Vec<Action>, String> {
        let _ = (tenant, empty);
        Ok(vec![action])
    }
}

pub type Executors = HashMap<String, Arc<dyn Executor>>;

#[async_trait]
impl Registry for Executors {
    async fn executor(&self, _: &str, kind: &str) -> Option<Arc<dyn Executor>> {
        self.get(kind).cloned()
    }
}

/// One attempt at a call. `host` reads the session and sends progress.
#[derive(Clone)]
pub struct Run {
    pub host: Arc<Host>,
    pub session: String,
    pub owner: Owner,
    pub call: Call,
    pub body: Value,
    pub attempt: u32,
}
