use std::collections::HashMap;
use std::sync::Arc;

use actor_host::{Executor, Host, SqliteBlobs, router};
use anyhow::Result;
use substructure::DECIDE;
use substructure_agent::{
    Catalog, FILES, FilesExecutor, MCP, MODEL, McpExecutor, ModelExecutor, Toolbox, Worker,
};
use tokio::net::TcpListener;

use crate::Config;

/// Runs the sessions in `config`'s database with the settings in
/// `catalog`, and serves them on `listener` until it fails.
pub async fn serve(
    config: &Config,
    catalog: Arc<dyn Catalog>,
    listener: TcpListener,
) -> Result<()> {
    let (database, max_text_part) = (&config.database, config.max_text_part);
    let blobs = Arc::new(SqliteBlobs::open(database)?);
    let mcp = McpExecutor::new(catalog.clone(), blobs.clone(), max_text_part);
    let mcp = Arc::new(mcp);
    let toolbox = Toolbox::new(catalog.clone(), blobs.clone(), mcp.clone());
    let executors = HashMap::from([
        (
            MODEL.to_owned(),
            Arc::new(ModelExecutor::new(catalog, blobs.clone())) as Arc<dyn Executor>,
        ),
        (MCP.to_owned(), mcp),
        (
            FILES.to_owned(),
            Arc::new(FilesExecutor::new(blobs.clone(), max_text_part)),
        ),
        (DECIDE.to_owned(), Arc::new(Worker(toolbox))),
    ]);
    let host = Host::start(database, executors)?;
    tracing::info!(address = %listener.local_addr()?, "serving");
    axum::serve(listener, router(host, blobs)).await?;
    Ok(())
}
