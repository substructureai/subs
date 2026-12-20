use std::sync::Arc;

use anyhow::{Result, anyhow, bail};
use axum::Router;
use axum::extract::{Query, State};
use axum::routing::get;
use serde::Deserialize;
use substructure_agent::{Catalog, Connections, SignIns};
use substructure_host::{Owner, SqliteTokens};
use tokio::net::TcpListener;
use tokio::sync::mpsc::{Sender, channel};
use url::Url;

use crate::{Config, Keys, LOCAL};

/// Signs owner `owner` in to server `name` through a callback on this
/// machine, once the person opens the link `show` is given, and keeps the
/// tokens in `config`'s database, sealed with the token key. Says who it
/// signed in as.
pub async fn connect(
    config: &Config,
    catalog: Arc<dyn Catalog>,
    keys: Keys,
    owner: &str,
    name: &str,
    show: impl FnOnce(&str),
) -> Result<String> {
    let key = keys
        .token_key
        .ok_or_else(|| anyhow!("subs connect needs the config's token_key"))?;
    let owner = Owner {
        tenant: LOCAL.into(),
        id: owner.into(),
    };
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let url = Url::parse(&format!("http://{}", listener.local_addr()?))?;
    let tokens = Arc::new(SqliteTokens::open(&config.database, &key)?);
    let done = url.join("done")?;
    let sign_ins = SignIns::new(catalog.clone(), tokens, &key, url, Some(done));
    let sign_ins = Arc::new(sign_ins);
    let connections = Connections::new(catalog, config.max_blob, Some(sign_ins.clone()))?;
    let connection = async || {
        let mut connections = connections
            .of(&owner)
            .await
            .map_err(|error| anyhow!(error))?;
        connections
            .remove(name)
            .ok_or_else(|| anyhow!("no mcp server is named {name}"))
    };
    let before = connection().await?;
    if before["auth"] != "oauth" {
        bail!("server {name} takes no sign-in");
    }
    let (finished, mut finish) = channel(1);
    let app = Router::new().route("/done", get(back)).with_state(finished);
    let app = app.merge(sign_ins.router());
    let served = tokio::spawn(async move { axum::serve(listener, app).await });
    show(&sign_ins.link(&owner, name));
    let back = finish.recv().await;
    served.abort();
    let Some(Back { server, error }) = back else {
        bail!("stopped before the sign-in finished");
    };
    if let Some(error) = error {
        bail!("could not sign in to {server}: {error}");
    }
    let connection = connection().await?;
    let account = &connection["account"];
    let who = ["email", "name", "id"]
        .iter()
        .find_map(|field| account[field].as_str());
    let connected = connection.get("connected_at");
    match (
        connected.is_some() && connected != before.get("connected_at"),
        who,
    ) {
        (false, _) => bail!("could not sign in to {name}"),
        (true, Some(who)) => Ok(format!("Signed in to {name} as {who}.")),
        (true, None) => Ok(format!("Signed in to {name}.")),
    }
}

#[derive(Deserialize)]
struct Back {
    server: String,
    error: Option<String>,
}

/// Where the callback sends the person: says how it went, and ends it.
async fn back(State(finished): State<Sender<Back>>, Query(back): Query<Back>) -> String {
    let said = match &back.error {
        None => format!("Signed in to {}. You can close this page.", back.server),
        Some(error) => format!("Could not sign in to {}: {error}.", back.server),
    };
    let _ = finished.try_send(back);
    said
}
