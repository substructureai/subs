use std::collections::HashMap;
use std::sync::Arc;

use actor_host::{Blobs, Executor};
use substructure::DECIDE;

use crate::{
    Catalog, FILES, FilesExecutor, MCP, MODEL, McpExecutor, ModelExecutor, Profiles, Toolbox,
};

/// The executors of model, MCP and file calls on `catalog` and `blobs`,
/// with text over `max_text_part` bytes in a tool's output kept in
/// `blobs`; and of decisions, `worker` made from their toolbox.
pub fn executors(
    catalog: Arc<dyn Catalog>,
    blobs: Arc<dyn Blobs>,
    max_text_part: u64,
    worker: impl FnOnce(Toolbox) -> Arc<dyn Executor>,
) -> HashMap<String, Arc<dyn Executor>> {
    let mcp = Arc::new(McpExecutor::new(
        catalog.clone(),
        blobs.clone(),
        max_text_part,
    ));
    let profiles = Arc::new(Profiles::new(catalog.clone(), reqwest::Client::new()));
    let toolbox = Toolbox::new(
        catalog.clone(),
        blobs.clone(),
        mcp.clone(),
        profiles.clone(),
    );
    let model = ModelExecutor::new(catalog, blobs.clone(), profiles);
    HashMap::from([
        (MODEL.to_owned(), Arc::new(model) as Arc<dyn Executor>),
        (MCP.to_owned(), mcp),
        (
            FILES.to_owned(),
            Arc::new(FilesExecutor::new(blobs, max_text_part)),
        ),
        (DECIDE.to_owned(), worker(toolbox)),
    ])
}
