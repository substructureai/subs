use std::sync::Arc;

use anyhow::Result;
use axum::extract::{Request, State};
use axum::http::{StatusCode, header};
use axum::middleware::{Next, from_fn_with_state};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Extension, Router};
use substructure_agent::{Catalog, Secret, SignIns, Worker, executors};
use substructure_host::{Caller, Executor, Host, SqliteBlobs, SqliteTokens, router};
use substructure_workspaces::Workspaces;
use subtle::ConstantTimeEq;
use tokio::net::TcpListener;

use crate::{Config, Keys, LOCAL};

/// Runs the sessions in `config`'s database, with their files in another
/// next to it, `NAME.files.db`, with the settings in
/// `catalog`, and serves them on `listener`, to callers the api key lets
/// in, until it fails, or `stopped` and the requests it is serving have
/// finished. With a token key, owners sign in to servers that use OAuth,
/// and their tokens are sealed with it. `GET /health` answers `200` to
/// anyone while it serves.
pub async fn serve(
    config: &Config,
    catalog: Arc<dyn Catalog>,
    keys: Keys,
    listener: TcpListener,
    stopped: impl Future<Output = ()> + Send + 'static,
) -> Result<()> {
    let blobs = Arc::new(SqliteBlobs::open(&config.database, config.max_blob)?);
    let files = config.database.with_extension("files.db");
    let workspaces = Workspaces::open(files, config.max_blob)?;
    let sign_ins = match (keys.token_key, &config.public_url) {
        (Some(key), Some(public_url)) => {
            let tokens = Arc::new(SqliteTokens::open(&config.database, &key)?);
            let (public_url, return_to) = (public_url.clone(), config.return_to.clone());
            let sign_ins = SignIns::new(catalog.clone(), tokens, &key, public_url, return_to);
            Some(Arc::new(sign_ins))
        }
        _ => None,
    };
    let worker = |toolbox| Arc::new(Worker(toolbox)) as Arc<dyn Executor>;
    let (max_text_part, max_blob) = (config.max_text_part, config.max_blob);
    let executors = executors(
        catalog,
        blobs.clone(),
        workspaces,
        max_text_part,
        max_blob,
        sign_ins.clone(),
        worker,
    )?;
    let connections = executors.connections().router();
    let host = Host::start(&config.database, executors)?;
    tracing::info!(address = %listener.local_addr()?, "serving");
    let routes = router(host, blobs, config.max_blob).merge(connections);
    let mut app = guard(routes, keys.api_key).route("/health", get(|| async { "ok" }));
    if let Some(sign_ins) = sign_ins {
        app = app.merge(sign_ins.router());
    }
    axum::serve(listener, app)
        .with_graceful_shutdown(stopped)
        .await?;
    tracing::info!("stopped");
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
