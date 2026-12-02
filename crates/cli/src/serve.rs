use std::sync::Arc;

use actor_host::{Executor, Host, SqliteBlobs, router};
use anyhow::Result;
use substructure_agent::{Catalog, Worker, executors};
use tokio::net::TcpListener;

use crate::Config;

/// Runs the sessions in `config`'s database with the settings in
/// `catalog`, and serves them on `listener` until it fails.
pub async fn serve(
    config: &Config,
    catalog: Arc<dyn Catalog>,
    listener: TcpListener,
) -> Result<()> {
    let blobs = Arc::new(SqliteBlobs::open(&config.database, config.max_blob)?);
    let worker = |toolbox| Arc::new(Worker(toolbox)) as Arc<dyn Executor>;
    let executors = executors(catalog, blobs.clone(), config.max_text_part, worker);
    let host = Host::start(&config.database, executors)?;
    tracing::info!(address = %listener.local_addr()?, "serving");
    axum::serve(listener, router(host, blobs, config.max_blob)).await?;
    Ok(())
}
