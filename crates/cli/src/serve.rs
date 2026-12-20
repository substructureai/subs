use std::sync::Arc;

use actor_host::{Caller, Executor, Host, SqliteBlobs, router};
use anyhow::Result;
use axum::extract::{Request, State};
use axum::http::{StatusCode, header};
use axum::middleware::{Next, from_fn_with_state};
use axum::response::{IntoResponse, Response};
use axum::{Extension, Router};
use substructure_agent::{Catalog, Secret, Worker, executors};
use subtle::ConstantTimeEq;
use tokio::net::TcpListener;

use crate::Config;

/// The tenant every request is from.
const LOCAL: &str = "local";

/// Runs the sessions in `config`'s database with the settings in
/// `catalog`, and serves them on `listener`, to callers `key` lets in, until
/// it fails.
pub async fn serve(
    config: &Config,
    catalog: Arc<dyn Catalog>,
    key: Option<Secret>,
    listener: TcpListener,
) -> Result<()> {
    let blobs = Arc::new(SqliteBlobs::open(&config.database, config.max_blob)?);
    let worker = |toolbox| Arc::new(Worker(toolbox)) as Arc<dyn Executor>;
    let (max_text_part, max_blob) = (config.max_text_part, config.max_blob);
    let executors = executors(catalog, blobs.clone(), max_text_part, max_blob, worker)?;
    let host = Host::start(&config.database, executors)?;
    tracing::info!(address = %listener.local_addr()?, "serving");
    let app = guard(router(host, blobs, config.max_blob), key);
    axum::serve(listener, app).await?;
    Ok(())
}

/// `routes`, where every request is the tenant's: with `key`, only one
/// with `Authorization: Bearer KEY`, and any other is refused.
pub fn guard(routes: Router, key: Option<Secret>) -> Router {
    match key {
        Some(key) => routes.layer(from_fn_with_state(Arc::new(key), keyed)),
        None => routes.layer(Extension(Caller::Tenant(LOCAL.into()))),
    }
}

async fn keyed(State(key): State<Arc<Secret>>, mut request: Request, next: Next) -> Response {
    let given = request.headers().get(header::AUTHORIZATION);
    let given = given.and_then(|given| given.to_str().ok());
    let given = given.and_then(|given| given.strip_prefix("Bearer "));
    let right = given.is_some_and(|given| given.as_bytes().ct_eq(key.0.as_bytes()).into());
    if !right {
        let bearer = [(header::WWW_AUTHENTICATE, "Bearer")];
        return (StatusCode::UNAUTHORIZED, bearer).into_response();
    }
    request
        .extensions_mut()
        .insert(Caller::Tenant(LOCAL.into()));
    next.run(request).await
}
