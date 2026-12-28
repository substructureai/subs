use std::sync::Arc;

use async_trait::async_trait;
use reqwest::redirect::Policy;
use substructure::{Action, BRANCH, DECIDE, Fork};
use substructure_host::{Blobs, Executor, Executors, Registry, Timer};
use substructure_volumes::Volumes;

use crate::decide::DecideExecutor;
use crate::files::Files;
use crate::remote::{Client, Remote};
use crate::{
    Catalog, Connections, DEFAULT, MCP, MODEL, McpExecutor, ModelExecutor, SignIns, Toolbox,
    Toolsets, enter,
};

pub const TIMER: &str = "timer";

/// The kinds of call never sent to a remote executor: those built in, and
/// `branch`, which no executor runs.
pub const BUILT_IN: [&str; 5] = [MODEL, MCP, DECIDE, TIMER, BRANCH];

/// The built-in executors, and for any other kind the remote executor the
/// catalog has for it when its call runs. A built-in kind is never sent
/// to a remote. An action from outside enters as [`enter`] has it, and a
/// send to a session with no events forks its branch first, an empty
/// root, with the worker its config names, or `default`.
pub struct AgentExecutors {
    built_in: Executors,
    catalog: Arc<dyn Catalog>,
    blobs: Arc<dyn Blobs>,
    max_text_part: u64,
    client: Client,
    connections: Arc<Connections>,
    toolsets: Arc<Toolsets>,
}

/// The executors of timers; of model and MCP calls on `catalog` and
/// `blobs`, with text over `max_text_part` bytes in a tool's output kept
/// in `blobs`; of decisions, by the default worker, `worker` made from
/// their toolbox, or a remote one; and of any other kind the catalog names a
/// remote executor for. Sessions' files, and the catalog's volumes, are in
/// `volumes`. A remote's reply is at most `max_reply` bytes.
/// Owners sign in to servers that use OAuth through `sign_ins`, if given.
pub fn executors(
    catalog: Arc<dyn Catalog>,
    blobs: Arc<dyn Blobs>,
    volumes: Volumes,
    max_text_part: u64,
    max_reply: u64,
    sign_ins: Option<Arc<SignIns>>,
    worker: impl FnOnce(Toolbox) -> Arc<dyn Executor>,
) -> Result<AgentExecutors, reqwest::Error> {
    let http = reqwest::Client::builder()
        .redirect(Policy::none())
        .build()?;
    let mcp = Arc::new(McpExecutor::new(
        catalog.clone(),
        blobs.clone(),
        max_text_part,
        sign_ins.clone(),
        Files::new(volumes, catalog.clone(), blobs.clone())?,
    ));
    let toolsets = Arc::new(Toolsets::new(catalog.clone(), blobs.clone(), mcp.clone()));
    let model = ModelExecutor::new(catalog.clone(), blobs.clone(), http);
    let client = Client::new(max_reply)?;
    let connections = Arc::new(Connections::new(catalog.clone(), max_reply, sign_ins)?);
    let toolbox = Toolbox::new(catalog.clone(), blobs.clone(), connections.clone());
    let decide = DecideExecutor {
        default: worker(toolbox),
        catalog: catalog.clone(),
        client: client.clone(),
        connections: connections.clone(),
    };
    let built_in = Executors::from([
        (MODEL.to_owned(), Arc::new(model) as Arc<dyn Executor>),
        (MCP.to_owned(), mcp),
        (DECIDE.to_owned(), Arc::new(decide)),
        (TIMER.to_owned(), Arc::new(Timer)),
    ]);
    Ok(AgentExecutors {
        built_in,
        catalog,
        blobs,
        max_text_part,
        client,
        connections,
        toolsets,
    })
}

impl AgentExecutors {
    /// What each server takes, for each owner.
    pub fn connections(&self) -> Arc<Connections> {
        self.connections.clone()
    }

    /// The toolsets, for MCP clients.
    pub fn toolsets(&self) -> Arc<Toolsets> {
        self.toolsets.clone()
    }
}

#[async_trait]
impl Registry for AgentExecutors {
    /// None, so the call waits, if the catalog can't be read.
    async fn executor(&self, tenant: &str, kind: &str) -> Option<Arc<dyn Executor>> {
        if let Some(built_in) = self.built_in.get(kind) {
            return Some(built_in.clone());
        }
        let remote = self.catalog.executor(tenant, kind).await;
        let remote = remote.inspect_err(|error| {
            tracing::error!(%error, tenant, kind, "could not look up a remote executor");
        });
        Some(Arc::new(Remote {
            kind: kind.to_owned(),
            remote: remote.ok()??,
            client: self.client.clone(),
            blobs: self.blobs.clone(),
            max_text_part: self.max_text_part,
            connections: self.connections.clone(),
        }))
    }

    async fn enter(
        &self,
        tenant: &str,
        empty: bool,
        action: Action,
    ) -> Result<Vec<Action>, String> {
        let mut actions = enter(&*self.catalog, tenant, vec![action]).await?;
        if let [Action::Send(send)] = &actions[..]
            && empty
            && send.kind == BRANCH
        {
            let worker = send.body["config"]["worker"].as_str().unwrap_or(DEFAULT);
            let fork = Action::Fork(Fork {
                branch: send.branch.clone(),
                tip: None,
                worker: worker.into(),
            });
            actions.insert(0, fork);
        }
        Ok(actions)
    }
}
