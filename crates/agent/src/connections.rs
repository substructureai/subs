use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::routing::{delete, get};
use axum::{Extension, Json, Router};
use futures_util::future::join_all;
use reqwest::Url;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use substructure_host::{Caller, Owner};
use tokio::time::Instant;

use crate::error::say;
use crate::remote::Client;
use crate::{Catalog, McpServer, SignIns};

/// The fields of a Server Card (SEP-2127) a connection shows.
const CARD: [&str; 5] = ["name", "title", "description", "icons", "websiteUrl"];

/// What each of a tenant's MCP servers takes, as `owner.connections` has
/// it. What a server's public documents say is learned once for its URL.
pub struct Connections {
    catalog: Arc<dyn Catalog>,
    client: Client,
    learned: Mutex<HashMap<String, Learned>>,
    sign_ins: Option<Arc<SignIns>>,
}

/// What a server's public documents say of it.
#[derive(Clone)]
struct Learned {
    oauth: Option<Map<String, Value>>,
    card: Option<Map<String, Value>>,
}

impl Connections {
    /// Reads `catalog`'s servers, and their documents of at most
    /// `max_reply` bytes. An owner signs in to one that uses OAuth through
    /// `sign_ins`, if given.
    pub fn new(
        catalog: Arc<dyn Catalog>,
        max_reply: u64,
        sign_ins: Option<Arc<SignIns>>,
    ) -> Result<Self, reqwest::Error> {
        Ok(Self {
            catalog,
            client: Client::new(max_reply)?,
            learned: Mutex::default(),
            sign_ins,
        })
    }

    /// `GET /connections?owner=ID`, the owner's connections, and `DELETE
    /// /connections/{server}?owner=ID`, which signs it out of `server`. A
    /// tenant names the owner; an owner may name only itself.
    pub fn router(self: &Arc<Self>) -> Router {
        Router::new()
            .route("/connections", get(list))
            .route("/connections/{server}", delete(sign_out))
            .with_state(self.clone())
    }

    /// `owner` as it is sent: its tenant, its id and its connections.
    pub async fn owner(&self, owner: &Owner) -> Result<Value, String> {
        let connections = self.of(owner).await?;
        let sent = json!({"tenant": owner.tenant, "id": owner.id, "connections": connections});
        Ok(sent)
    }

    /// Each of the owner's tenant's servers that can be looked up, by name:
    /// its `url`; its `auth`, `config` if its settings give its
    /// `authorization`, else `oauth`, with the `issuer` and
    /// `scopes_supported` of its OAuth Protected Resource Metadata (RFC
    /// 9728), and what [`SignIns::shown`] shows, or else `none`; and the
    /// `card` its Server Card makes, if it has one.
    pub async fn of(&self, owner: &Owner) -> Result<Map<String, Value>, String> {
        let names = self.catalog.servers(&owner.tenant).await?;
        let read = names.iter().map(|name| self.connection(owner, name));
        let read = join_all(read).await;
        let named = names.into_iter().zip(read);
        Ok(named
            .filter_map(|(name, read)| Some((name, read?)))
            .collect())
    }

    async fn connection(&self, owner: &Owner, name: &str) -> Option<Value> {
        let tenant = &owner.tenant;
        let server = match self.catalog.mcp(tenant, name).await {
            Ok(server) => server?,
            Err(error) => {
                tracing::warn!(%error, tenant, server = name, "left out a server");
                return None;
            }
        };
        let learned = self.learned(name, &server).await;
        let mut connection = Map::from_iter([("url".into(), json!(server.url))]);
        let auth = match (server.keyed(), learned.oauth) {
            (true, _) => "config",
            (false, Some(oauth)) => {
                connection.extend(oauth);
                if let Some(sign_ins) = &self.sign_ins {
                    connection.extend(sign_ins.shown(owner, name).await);
                }
                "oauth"
            }
            (false, None) => "none",
        };
        connection.insert("auth".into(), json!(auth));
        if let Some(card) = learned.card {
            connection.insert("card".into(), Value::Object(card));
        }
        Some(Value::Object(connection))
    }

    /// What `server`'s documents say, read within its timeout. Kept for
    /// its URL once both are read; one that can't be read counts as none
    /// this time.
    async fn learned(&self, name: &str, server: &McpServer) -> Learned {
        if let Some(learned) = self.kept().get(&server.url) {
            return learned.clone();
        }
        let deadline = Instant::now() + server.timeout;
        let oauth = self.resource_metadata(&server.url, deadline);
        let card = self.card(&server.url, deadline);
        let (oauth, card) = tokio::join!(oauth, card);
        for error in [&oauth, &card]
            .into_iter()
            .filter_map(|read| read.as_ref().err())
        {
            tracing::warn!(%error, server = name, "could not learn what a server takes");
        }
        let learned = Learned {
            oauth: oauth.clone().ok().flatten(),
            card: card.clone().ok().flatten(),
        };
        if oauth.is_ok() && card.is_ok() {
            self.kept().insert(server.url.clone(), learned.clone());
        }
        learned
    }

    /// The `issuer` and `scopes_supported` of `url`'s protected resource
    /// metadata, read from the well-known URI with its path, then at its
    /// root, as MCP's authorization spec says; none if neither names an
    /// authorization server for it.
    async fn resource_metadata(
        &self,
        url: &str,
        deadline: Instant,
    ) -> Result<Option<Map<String, Value>>, String> {
        let url = Url::parse(url).map_err(say)?;
        let path = url.path().trim_end_matches('/');
        let mut paths = vec![path];
        if !path.is_empty() {
            paths.push("");
        }
        for path in paths {
            let mut at = url.clone();
            at.set_path(&format!("/.well-known/oauth-protected-resource{path}"));
            at.set_query(None);
            let metadata = self
                .client
                .get("its resource metadata", at.as_str(), deadline);
            let Some(metadata) = metadata.await? else {
                continue;
            };
            let resource = metadata["resource"].as_str();
            let issuer = metadata["authorization_servers"][0].as_str();
            if let (Some(resource), Some(issuer)) = (resource, issuer)
                && covers(resource, &url)
            {
                let mut oauth = Map::from_iter([("issuer".into(), json!(issuer))]);
                if let Some(scopes) = metadata.get("scopes_supported") {
                    oauth.insert("scopes_supported".into(), scopes.clone());
                }
                return Ok(Some(oauth));
            }
        }
        Ok(None)
    }

    /// The display fields of `url`'s Server Card, at `<url>/server-card`.
    async fn card(
        &self,
        url: &str,
        deadline: Instant,
    ) -> Result<Option<Map<String, Value>>, String> {
        let mut at = Url::parse(url).map_err(say)?;
        at.set_path(&format!("{}/server-card", at.path().trim_end_matches('/')));
        at.set_query(None);
        let card = self
            .client
            .get("its server card", at.as_str(), deadline)
            .await?;
        let Some(Value::Object(card)) = card else {
            return Ok(None);
        };
        let shown = card
            .into_iter()
            .filter(|(field, _)| CARD.contains(&field.as_str()));
        Ok(Some(shown.collect()))
    }

    fn kept(&self) -> MutexGuard<'_, HashMap<String, Learned>> {
        self.learned.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// `resource` is `url`, or a more general URI of it: the same origin, and
/// a path `url`'s starts with, segment by segment.
fn covers(resource: &str, url: &Url) -> bool {
    let Ok(resource) = Url::parse(resource) else {
        return false;
    };
    let path = resource.path().trim_end_matches('/');
    let of = url.path().trim_end_matches('/');
    let under = of == path || of.starts_with(&format!("{path}/"));
    resource.origin() == url.origin() && resource.query().is_none() && under
}

#[derive(Deserialize)]
pub(crate) struct Named {
    owner: Option<String>,
}

pub(crate) type Refused = (StatusCode, String);

/// The owner `caller` names, or is.
pub(crate) fn named(caller: Caller, named: Named) -> Result<Owner, Refused> {
    match (caller, named.owner) {
        (Caller::Owner(owner), Some(id)) if id != owner.id => {
            Err((StatusCode::NOT_FOUND, String::new()))
        }
        (Caller::Owner(owner), _) => Ok(owner),
        (Caller::Tenant(tenant), Some(id)) => Ok(Owner { tenant, id }),
        (Caller::Tenant(_), None) => {
            let unnamed = "name the owner, with ?owner=ID".into();
            Err((StatusCode::BAD_REQUEST, unnamed))
        }
    }
}

async fn list(
    State(connections): State<Arc<Connections>>,
    Extension(caller): Extension<Caller>,
    Query(owner): Query<Named>,
) -> Result<Json<Map<String, Value>>, Refused> {
    let owner = named(caller, owner)?;
    let of = connections.of(&owner).await;
    Ok(Json(of.map_err(|error| {
        (StatusCode::SERVICE_UNAVAILABLE, error)
    })?))
}

async fn sign_out(
    State(connections): State<Arc<Connections>>,
    Extension(caller): Extension<Caller>,
    Path(server): Path<String>,
    Query(owner): Query<Named>,
) -> Result<StatusCode, Refused> {
    let owner = named(caller, owner)?;
    if let Some(sign_ins) = &connections.sign_ins {
        sign_ins.sign_out(&owner, &server).await.map_err(|error| {
            tracing::error!(%error, "could not sign out");
            (StatusCode::INTERNAL_SERVER_ERROR, String::new())
        })?;
    }
    Ok(StatusCode::NO_CONTENT)
}
