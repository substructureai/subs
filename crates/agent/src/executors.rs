use std::sync::Arc;

use actor_host::{Blobs, Executor, Registry};
use async_trait::async_trait;
use substructure::DECIDE;

use crate::remote::{Remote, Unfound};
use crate::{
    Catalog, FILES, FilesExecutor, MCP, MODEL, McpExecutor, ModelExecutor, Profiles, Toolbox,
    Workers,
};

/// Each kind's executor: its own, or else the remote executor the catalog
/// has for it when its call runs.
pub struct Executors {
    /// The kinds that run here. None of them is sent to a remote.
    pub local: actor_host::Executors,
    catalog: Arc<dyn Catalog>,
    http: reqwest::Client,
}

/// The executors of model, MCP and file calls on `catalog` and `blobs`,
/// with text over `max_text_part` bytes in a tool's output kept in
/// `blobs`; of decisions, by the default worker, `worker` made from their
/// toolbox, or a remote one; and of any other kind the catalog names a
/// remote executor for.
pub fn executors(
    catalog: Arc<dyn Catalog>,
    blobs: Arc<dyn Blobs>,
    max_text_part: u64,
    worker: impl FnOnce(Toolbox) -> Arc<dyn Executor>,
) -> Executors {
    let http = reqwest::Client::new();
    let mcp = Arc::new(McpExecutor::new(
        catalog.clone(),
        blobs.clone(),
        max_text_part,
    ));
    let profiles = Arc::new(Profiles::new(catalog.clone(), http.clone()));
    let toolbox = Toolbox::new(
        catalog.clone(),
        blobs.clone(),
        mcp.clone(),
        profiles.clone(),
    );
    let model = ModelExecutor::new(catalog.clone(), blobs.clone(), profiles);
    let workers = Workers::new(worker(toolbox), catalog.clone(), http.clone());
    let local = actor_host::Executors::from([
        (MODEL.to_owned(), Arc::new(model) as Arc<dyn Executor>),
        (MCP.to_owned(), mcp),
        (
            FILES.to_owned(),
            Arc::new(FilesExecutor::new(blobs, max_text_part)),
        ),
        (DECIDE.to_owned(), Arc::new(workers)),
    ]);
    Executors {
        local,
        catalog,
        http,
    }
}

#[async_trait]
impl Registry for Executors {
    async fn executor(&self, kind: &str) -> Option<Arc<dyn Executor>> {
        if let Some(local) = self.local.get(kind) {
            return Some(local.clone());
        }
        let remote = match self.catalog.executor(kind).await {
            Ok(remote) => remote?,
            Err(reason) => return Some(Arc::new(Unfound(reason))),
        };
        Some(Arc::new(Remote {
            kind: kind.to_owned(),
            remote,
            http: self.http.clone(),
        }))
    }
}
