use std::sync::Arc;

use actor_host::{Blobs, Executor, Executors, Registry, Timer};
use async_trait::async_trait;
use reqwest::redirect::Policy;
use substructure::{BRANCH, DECIDE};

use crate::decide::DecideExecutor;
use crate::remote::{Client, Remote};
use crate::{
    AGENT, AgentExecutor, Catalog, FILES, FilesExecutor, MCP, MODEL, McpExecutor, ModelExecutor,
    Toolbox,
};

pub const TIMER: &str = "timer";

/// The kinds of call never sent to a remote executor: those built in, and
/// `branch`, which no executor runs.
pub const BUILT_IN: [&str; 7] = [MODEL, MCP, AGENT, FILES, DECIDE, TIMER, BRANCH];

/// The built-in executors, and for any other kind the remote executor the
/// catalog has for it when its call runs. A built-in kind is never sent
/// to a remote.
pub struct AgentExecutors {
    built_in: Executors,
    catalog: Arc<dyn Catalog>,
    blobs: Arc<dyn Blobs>,
    max_text_part: u64,
    client: Client,
}

/// The executors of timers; of model, MCP, agent and file calls on
/// `catalog` and `blobs`, with text over `max_text_part` bytes in a tool's
/// output kept in `blobs`; of decisions, by the default worker, `worker` made from their
/// toolbox, or a remote one; and of any other kind the catalog names a
/// remote executor for. A remote's reply is at most `max_reply` bytes.
pub fn executors(
    catalog: Arc<dyn Catalog>,
    blobs: Arc<dyn Blobs>,
    max_text_part: u64,
    max_reply: u64,
    worker: impl FnOnce(Toolbox) -> Arc<dyn Executor>,
) -> Result<AgentExecutors, reqwest::Error> {
    let http = reqwest::Client::builder()
        .redirect(Policy::none())
        .build()?;
    let mcp = Arc::new(McpExecutor::new(
        catalog.clone(),
        blobs.clone(),
        max_text_part,
    ));
    let toolbox = Toolbox::new(blobs.clone());
    let agent = AgentExecutor {
        catalog: catalog.clone(),
        mcp: mcp.clone(),
    };
    let model = ModelExecutor::new(catalog.clone(), blobs.clone(), http);
    let client = Client::new(max_reply)?;
    let decide = DecideExecutor {
        default: worker(toolbox),
        catalog: catalog.clone(),
        client: client.clone(),
    };
    let files = FilesExecutor::new(blobs.clone(), max_text_part);
    let built_in = Executors::from([
        (MODEL.to_owned(), Arc::new(model) as Arc<dyn Executor>),
        (MCP.to_owned(), mcp),
        (AGENT.to_owned(), Arc::new(agent)),
        (FILES.to_owned(), Arc::new(files)),
        (DECIDE.to_owned(), Arc::new(decide)),
        (TIMER.to_owned(), Arc::new(Timer)),
    ]);
    Ok(AgentExecutors {
        built_in,
        catalog,
        blobs,
        max_text_part,
        client,
    })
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
        }))
    }
}
