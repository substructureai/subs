use std::sync::Arc;

use actor_host::{Caller, Executor, Host, Owner, SqliteBlobs, router};
use anyhow::Result;
use axum::Extension;
use substructure_agent::{Catalog, Worker, executors};
use tokio::net::TcpListener;

use crate::Config;

/// Runs the sessions in `config`'s database with the settings in
/// `catalog`, and serves them on `listener` until it fails. It has no auth:
/// every request is from one local owner.
pub async fn serve(
    config: &Config,
    catalog: Arc<dyn Catalog>,
    listener: TcpListener,
) -> Result<()> {
    let blobs = Arc::new(SqliteBlobs::open(&config.database, config.max_blob)?);
    let worker = |toolbox| Arc::new(Worker(toolbox)) as Arc<dyn Executor>;
    let (max_text_part, max_blob) = (config.max_text_part, config.max_blob);
    let executors = executors(catalog, blobs.clone(), max_text_part, max_blob, worker)?;
    let host = Host::start(&config.database, executors)?;
    tracing::info!(address = %listener.local_addr()?, "serving");
    let local = Caller::Owner(Owner {
        tenant: "local".into(),
        id: "local".into(),
    });
    let app = router(host, blobs, config.max_blob).layer(Extension(local));
    axum::serve(listener, app).await?;
    Ok(())
}
