use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use actor_host::{Owner, Tokens};
use async_trait::async_trait;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::get;
use axum::{Json, Router};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use hmac::{Hmac, Mac};
use oauth2::TokenResponse;
use reqwest::Url;
use rmcp::transport::auth::{AuthError, AuthorizationMetadataSource};
use rmcp::transport::{
    AuthorizationManager, AuthorizationRequest, AuthorizationSession, CredentialStore,
    StoredCredentials,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::Sha256;
use substructure::Time;
use thiserror::Error;

use crate::Catalog;
use crate::error::say;

/// How long a link can be opened.
const LINK: Duration = Duration::from_secs(24 * 60 * 60);
/// How long a sign-in can take.
const SIGN_IN: Duration = Duration::from_secs(10 * 60);
/// Ties a sign-in to the browser that started it.
const COOKIE: &str = "subs_sign_in";
/// What sign-in servers call subs.
const NAME: &str = "subs";

/// Owners' sign-ins to MCP servers that use OAuth, to subs at
/// `public_url`, through rmcp's `auth`: the links that start them, and
/// what each gives, kept in `tokens`.
pub struct SignIns {
    catalog: Arc<dyn Catalog>,
    tokens: Arc<dyn Tokens>,
    links: Hmac<Sha256>,
    public_url: Url,
    return_to: Option<Url>,
    started: Mutex<HashMap<String, Started>>,
}

/// A sign-in waiting for its callback, by its `state`.
struct Started {
    owner: Owner,
    server: String,
    session: AuthorizationSession,
    at: Instant,
}

/// What a sign-in gave, as kept.
#[derive(Serialize, Deserialize)]
struct Login {
    credentials: StoredCredentials,
    connected_at: u64,
}

/// Why a link or a callback is refused.
#[derive(Debug, Error)]
enum Refused {
    #[error("this link is not valid, or has expired")]
    Link,
    #[error("no mcp server is named {0}")]
    NoServer(String),
    #[error("server {0} takes no sign-in")]
    NoSignIn(String),
    #[error("could not look up the server: {0}")]
    Unavailable(String),
    #[error("could not start signing in to {0}: {1}")]
    Start(String, String),
    #[error("this sign-in has expired, was used, or was started in another browser")]
    SignIn,
}

impl IntoResponse for Refused {
    fn into_response(self) -> Response {
        let status = match self {
            Refused::Link => StatusCode::FORBIDDEN,
            Refused::NoServer(_) | Refused::NoSignIn(_) => StatusCode::NOT_FOUND,
            Refused::Unavailable(_) => StatusCode::SERVICE_UNAVAILABLE,
            Refused::Start(..) => StatusCode::BAD_GATEWAY,
            Refused::SignIn => StatusCode::BAD_REQUEST,
        };
        (status, self.to_string()).into_response()
    }
}

impl SignIns {
    /// Sign-ins to `catalog`'s servers, with links signed by a key made
    /// from `key`, back to `return_to` once done, if given.
    pub fn new(
        catalog: Arc<dyn Catalog>,
        tokens: Arc<dyn Tokens>,
        key: &[u8; 32],
        public_url: Url,
        return_to: Option<Url>,
    ) -> Self {
        let links: [u8; 32] = hmac(key)
            .chain_update(b"links")
            .finalize()
            .into_bytes()
            .into();
        Self {
            catalog,
            tokens,
            links: hmac(&links),
            public_url,
            return_to,
            started: Mutex::default(),
        }
    }

    /// `/connect/{server}`, where a link starts a sign-in;
    /// `/oauth/callback`, where the sign-in server sends the person back;
    /// and `/oauth/client.json`, subs' Client ID Metadata Document.
    pub fn router(self: &Arc<Self>) -> Router {
        Router::new()
            .route("/connect/{server}", get(connect))
            .route("/oauth/callback", get(callback))
            .route("/oauth/client.json", get(client))
            .with_state(self.clone())
    }

    /// A link that starts `owner`'s sign-in to `server`, for a day.
    pub fn link(&self, owner: &Owner, server: &str) -> String {
        let expires = Time::now().0 / 1000 + LINK.as_secs();
        let claims = json!([owner.tenant, owner.id, server, expires]).to_string();
        let tag = self.links.clone().chain_update(&claims).finalize();
        let claims = URL_SAFE_NO_PAD.encode(claims);
        let tag = URL_SAFE_NO_PAD.encode(tag.into_bytes());
        let mut link = self.at(&["connect", server]);
        link.query_pairs_mut()
            .append_pair("t", &format!("{claims}.{tag}"));
        link.into()
    }

    /// What `owner`'s connection to `server`, which uses OAuth, shows: the
    /// link, and once it signs in, when, to what, and until when.
    pub async fn shown(&self, owner: &Owner, server: &str) -> Map<String, Value> {
        let mut shown = Map::from_iter([("connect".into(), json!(self.link(owner, server)))]);
        let login = self.tokens.get(owner, server).await.map_err(say);
        let login = login.and_then(|login| {
            let login = login.map(serde_json::from_value::<Login>);
            login.transpose().map_err(say)
        });
        match login {
            Ok(Some(login)) => shown.extend(login.shown()),
            Ok(None) => {}
            Err(error) => {
                let tenant = &owner.tenant;
                tracing::warn!(%error, tenant, server, "could not read a login");
            }
        }
        shown
    }

    /// Whose sign-in to `server` `token` starts, if a link of this key
    /// made it and it has not expired.
    fn whose(&self, server: &str, token: &str) -> Option<Owner> {
        let (claims, tag) = token.split_once('.')?;
        let claims = URL_SAFE_NO_PAD.decode(claims).ok()?;
        let tag = URL_SAFE_NO_PAD.decode(tag).ok()?;
        let links = self.links.clone().chain_update(&claims);
        links.verify_slice(&tag).ok()?;
        let claims = serde_json::from_slice(&claims);
        let (tenant, id, linked, expires): (String, String, String, u64) = claims.ok()?;
        let live = linked == server && Time::now().0 / 1000 < expires;
        live.then_some(Owner { tenant, id })
    }

    /// Where to send the person `token`'s link signs in to `server`, and
    /// the sign-in's `state`.
    async fn start(&self, server: &str, token: &str) -> Result<(String, String), Refused> {
        let owner = self.whose(server, token).ok_or(Refused::Link)?;
        let settings = self.catalog.mcp(&owner.tenant, server).await;
        let settings = settings.map_err(Refused::Unavailable)?;
        let settings = settings.ok_or_else(|| Refused::NoServer(server.into()))?;
        if settings.keyed() {
            return Err(Refused::NoSignIn(server.into()));
        }
        let failed = |error: AuthError| Refused::Start(server.into(), say(error));
        let manager = AuthorizationManager::new(settings.url.as_str()).await;
        let mut manager = manager.map_err(failed)?;
        let resolved = manager.resolve_metadata().await.map_err(failed)?;
        if resolved.source != AuthorizationMetadataSource::ProtectedResourceMetadata {
            return Err(Refused::NoSignIn(server.into()));
        }
        manager.set_metadata(resolved.metadata);
        manager.set_credential_store(Kept {
            tokens: self.tokens.clone(),
            owner: owner.clone(),
            server: server.into(),
            connected_at: Time::now().0,
        });
        let callback = self.at(&["oauth", "callback"]);
        let mut request = AuthorizationRequest::new(callback.as_str())
            .with_client_name(NAME)
            .with_application_type(self.application_type());
        if self.public_url.scheme() == "https" {
            let client = self.at(&["oauth", "client.json"]);
            request = request.with_client_metadata_url(client.as_str());
        }
        if let Some(app) = &settings.oauth {
            request = request.with_preregistered_client(&app.client_id);
            if let Some(secret) = &app.secret {
                request = request.with_client_secret(&secret.0);
            }
        }
        let session = AuthorizationSession::new(manager, request).await;
        let session = session.map_err(|(_, error)| failed(error))?;
        let to = session.get_authorization_url().to_owned();
        let state = Url::parse(&to).ok().and_then(|to| {
            let mut query = to.query_pairs();
            let state = query.find(|(name, _)| name == "state")?.1;
            Some(state.into_owned())
        });
        let state = state.ok_or_else(|| failed(AuthError::InternalError("no state".into())))?;
        let started = Started {
            owner,
            server: server.into(),
            session,
            at: Instant::now(),
        };
        let mut waiting = self.started();
        waiting.retain(|_, started| started.at.elapsed() < SIGN_IN);
        waiting.insert(state.clone(), started);
        Ok((to, state))
    }

    /// The server the callback's sign-in was to, and its error, if it
    /// failed. Refused unless it is a sign-in this browser started, in the
    /// last 10 minutes, and has not come back before.
    async fn finish(
        &self,
        callback: Callback,
        cookie: Option<&str>,
    ) -> Result<(String, Option<String>), Refused> {
        let state = callback.state.ok_or(Refused::SignIn)?;
        let started = self.started().remove(&state);
        let started = started
            .filter(|started| started.at.elapsed() < SIGN_IN && cookie == Some(state.as_str()));
        let Started {
            owner,
            server,
            session,
            ..
        } = started.ok_or(Refused::SignIn)?;
        let code = match (callback.error, callback.code) {
            (Some(error), _) => return Ok((server, Some(error))),
            (None, None) => return Ok((server, Some("invalid_request".into()))),
            (None, Some(code)) => code,
        };
        let issuer = callback.iss.as_deref();
        let signed = session.handle_callback_with_issuer(&code, &state, issuer);
        if let Err(error) = signed.await {
            let tenant = &owner.tenant;
            tracing::warn!(%error, tenant, server, "a sign-in failed");
            return Ok((server, Some("sign_in_failed".into())));
        }
        Ok((server, None))
    }

    /// The `application_type` that fits the callback: `web` on HTTPS, and
    /// otherwise `native`, the only one OpenID registration lets call back
    /// over HTTP, to a loopback address.
    fn application_type(&self) -> &'static str {
        match self.public_url.scheme() {
            "https" => "web",
            _ => "native",
        }
    }

    /// `public_url` with `path` after its own.
    fn at(&self, path: &[&str]) -> Url {
        let mut url = self.public_url.clone();
        if let Ok(mut segments) = url.path_segments_mut() {
            segments.pop_if_empty().extend(path);
        }
        url
    }

    /// The cookie that holds `state` for the callback, for `lasts`.
    fn cookie(&self, state: &str, lasts: Duration) -> String {
        let path = self.at(&["oauth", "callback"]);
        let path = path.path();
        let lasts = lasts.as_secs();
        let secure = match self.public_url.scheme() {
            "https" => "; Secure",
            _ => "",
        };
        format!("{COOKIE}={state}; Path={path}; Max-Age={lasts}; HttpOnly; SameSite=Lax{secure}")
    }

    fn started(&self) -> MutexGuard<'_, HashMap<String, Started>> {
        self.started.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Login {
    fn shown(&self) -> Map<String, Value> {
        let credentials = &self.credentials;
        let mut shown = Map::from_iter([
            ("connected_at".into(), json!(self.connected_at)),
            ("scopes".into(), json!(credentials.granted_scopes)),
        ]);
        if let Some(token) = &credentials.token_response {
            let refreshable = token.refresh_token().is_some();
            shown.insert("refreshable".into(), json!(refreshable));
            if let (Some(received), Some(lasts)) =
                (credentials.token_received_at, token.expires_in())
            {
                let expires = (received + lasts.as_secs()) * 1000;
                shown.insert("expires_at".into(), json!(expires));
            }
        }
        shown
    }
}

/// Where a sign-in's tokens are kept: `owner`'s, for `server`.
struct Kept {
    tokens: Arc<dyn Tokens>,
    owner: Owner,
    server: String,
    connected_at: u64,
}

#[async_trait]
impl CredentialStore for Kept {
    async fn load(&self) -> Result<Option<StoredCredentials>, AuthError> {
        let login = self.tokens.get(&self.owner, &self.server).await;
        let login = login
            .map_err(internal)?
            .map(serde_json::from_value::<Login>);
        let login = login.transpose().map_err(internal)?;
        Ok(login.map(|login| login.credentials))
    }

    async fn save(&self, credentials: StoredCredentials) -> Result<(), AuthError> {
        let login = Login {
            credentials,
            connected_at: self.connected_at,
        };
        let login = serde_json::to_value(login).map_err(internal)?;
        let put = self.tokens.put(&self.owner, &self.server, &login).await;
        put.map_err(internal)
    }

    async fn clear(&self) -> Result<(), AuthError> {
        let deleted = self.tokens.delete(&self.owner, &self.server).await;
        deleted.map_err(internal)
    }
}

fn internal(error: impl std::fmt::Display) -> AuthError {
    AuthError::InternalError(say(error))
}

/// HMAC-SHA256 keyed with `key`, padded with zeros to a block as HMAC
/// pads a shorter key.
fn hmac(key: &[u8; 32]) -> Hmac<Sha256> {
    let mut block = [0; 64];
    block[..32].copy_from_slice(key);
    <Hmac<Sha256> as hmac::digest::KeyInit>::new(&block.into())
}

#[derive(Deserialize)]
struct Link {
    t: String,
}

/// What a sign-in server sends back, as OAuth and RFC 9207 have it.
#[derive(Deserialize)]
struct Callback {
    code: Option<String>,
    state: Option<String>,
    iss: Option<String>,
    error: Option<String>,
}

async fn connect(
    State(sign_ins): State<Arc<SignIns>>,
    Path(server): Path<String>,
    Query(link): Query<Link>,
) -> Response {
    match sign_ins.start(&server, &link.t).await {
        Ok((to, state)) => {
            let cookie = sign_ins.cookie(&state, SIGN_IN);
            ([(header::SET_COOKIE, cookie)], Redirect::to(&to)).into_response()
        }
        Err(refused) => refused.into_response(),
    }
}

/// Sends the person to `return_to` with `server`, and `error` if it
/// failed; or, with none, says how it went.
async fn callback(
    State(sign_ins): State<Arc<SignIns>>,
    headers: HeaderMap,
    Query(callback): Query<Callback>,
) -> Response {
    let cookies = headers.get_all(header::COOKIE).iter();
    let mut cookies = cookies
        .filter_map(|cookies| cookies.to_str().ok())
        .flat_map(|cookies| cookies.split(';'));
    let cookie = cookies.find_map(|cookie| cookie.trim().strip_prefix(COOKIE)?.strip_prefix('='));
    let finished = sign_ins.finish(callback, cookie).await;
    let forget = [(header::SET_COOKIE, sign_ins.cookie("", Duration::ZERO))];
    let (server, error) = match finished {
        Ok(finished) => finished,
        Err(refused) => return (forget, refused).into_response(),
    };
    let Some(to) = &sign_ins.return_to else {
        let said = match error {
            None => format!("Signed in to {server}. You can close this page."),
            Some(error) => format!("Could not sign in to {server}: {error}."),
        };
        return (forget, said).into_response();
    };
    let mut to = to.clone();
    to.query_pairs_mut().append_pair("server", &server);
    if let Some(error) = error {
        to.query_pairs_mut().append_pair("error", &error);
    }
    (forget, Redirect::to(to.as_str())).into_response()
}

/// Subs' Client ID Metadata Document: its id is where it is served.
async fn client(State(sign_ins): State<Arc<SignIns>>) -> Json<Value> {
    Json(json!({
        "client_id": sign_ins.at(&["oauth", "client.json"]).as_str(),
        "client_name": NAME,
        "redirect_uris": [sign_ins.at(&["oauth", "callback"]).as_str()],
        "grant_types": ["authorization_code", "refresh_token"],
        "response_types": ["code"],
        "token_endpoint_auth_method": "none",
        "application_type": sign_ins.application_type(),
    }))
}
