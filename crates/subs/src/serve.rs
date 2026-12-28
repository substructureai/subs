use std::sync::Arc;

use anyhow::{Context as _, Result};
use axum::extract::{Request, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::middleware::{Next, from_fn_with_state};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Extension, Router};
use substructure_agent::{Catalog, Secret, SignIns, Worker, executors};
use substructure_host::{Caller, Executor, Host, Logins, SqliteBlobs, SqliteTokens, router};
use substructure_volumes::Volumes;
use subtle::ConstantTimeEq;
use tokio::net::TcpListener;

use crate::login::{Login, LoginKeys, logged_in};
use crate::{Config, Keys, LOCAL};

/// Runs the sessions in `config`'s database, with their files in another
/// next to it, `NAME.files.db`, and the settings in `catalog`, and serves them on `listener`, to callers the api key lets
/// in, until it fails, or `stopped` and the requests it is serving have
/// finished. With a token key, owners sign in to servers that use OAuth,
/// and their tokens are sealed with it. With `[login]`, people log in to
/// toolsets, and each acts as an owner of their own. `GET /health` answers `200` to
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
    let volumes = Volumes::open(files, config.max_blob)?;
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
        catalog.clone(),
        blobs.clone(),
        volumes,
        max_text_part,
        max_blob,
        sign_ins.clone(),
        worker,
    )?;
    let connections = executors.connections();
    let login = match (&config.login, &config.public_url, &sign_ins) {
        (Some(settings), Some(public_url), Some(sign_ins)) => {
            let missing = "login needs api_key, token_key and client_secret";
            let login_keys = LoginKeys {
                api_key: keys.api_key.clone().context(missing)?,
                client_secret: keys.client_secret.context(missing)?,
                token_key: keys.token_key.context(missing)?,
            };
            Some(Arc::new(Login::new(
                settings.clone(),
                login_keys,
                public_url.clone(),
                catalog,
                connections.clone(),
                sign_ins.clone(),
                Logins::open(&config.database)?,
            )?))
        }
        _ => None,
    };
    let toolsets = executors.toolsets();
    let host = Host::start(&config.database, executors)?;
    tracing::info!(address = %listener.local_addr()?, "serving");
    let toolsets = toolsets.router(host.clone(), keys.api_key.is_some());
    let routes = router(host, blobs, config.max_blob);
    let mut routes = routes.merge(connections.router());
    let mut open = Router::new().route("/health", get(|| async { "ok" }));
    match login {
        Some(login) => {
            open = open.merge(login.router());
            open = open.merge(toolsets.layer(from_fn_with_state(login, logged_in)));
        }
        None => routes = routes.merge(toolsets),
    }
    let mut app = guard(routes, keys.api_key).merge(open);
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
    if !bearer(request.headers()).is_some_and(|given| is(given, &key)) {
        let bearer = [(header::WWW_AUTHENTICATE, "Bearer")];
        return (StatusCode::UNAUTHORIZED, bearer).into_response();
    }
    request
        .extensions_mut()
        .insert(Caller::Tenant(LOCAL.into()));
    next.run(request).await
}

/// The token of `Authorization: Bearer TOKEN`.
pub fn bearer(headers: &HeaderMap) -> Option<&str> {
    let given = headers.get(header::AUTHORIZATION)?;
    given.to_str().ok()?.strip_prefix("Bearer ")
}

pub fn is(given: &str, key: &Secret) -> bool {
    given.as_bytes().ct_eq(key.0.as_bytes()).into()
}
