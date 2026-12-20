use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use actor_host::{Owner, StoreError, Tokens};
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
use rmcp::transport::auth::{AuthError, AuthorizationMetadataSource, OAuthClientConfig};
use rmcp::transport::{
    AuthClient, AuthorizationManager, AuthorizationRequest, AuthorizationSession, CredentialStore,
    StoredCredentials,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::Sha256;
use substructure::Time;
use thiserror::Error;
use tokio::time::timeout;

use crate::error::say;
use crate::mcp::http;
use crate::{Catalog, McpServer};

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

/// What a sign-in gave, as kept: when it was made and last refreshed, the
/// account its ID token names, the scopes the server has asked for since,
/// and why it can no longer be used.
#[derive(Serialize, Deserialize)]
struct Login {
    credentials: StoredCredentials,
    connected_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    refreshed_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    account: Option<Value>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    scopes_wanted: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    error_at: Option<u64>,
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
    /// link, and once it signs in, what [`Login`] keeps but the tokens, the
    /// scopes granted, whether it can be refreshed, and until when.
    pub async fn shown(&self, owner: &Owner, server: &str) -> Map<String, Value> {
        let mut shown = Map::from_iter([("connect".into(), json!(self.link(owner, server)))]);
        match read(&*self.tokens, owner, server).await {
            Ok(Some(login)) => shown.extend(login.shown()),
            Ok(None) => {}
            Err(error) => {
                let tenant = &owner.tenant;
                tracing::warn!(%error, tenant, server, "could not read a login");
            }
        }
        shown
    }

    /// When `owner` signed in to `server`, if it has. Refused if its
    /// sign-in can no longer be used.
    pub async fn connected(&self, owner: &Owner, server: &str) -> Result<Option<u64>, String> {
        match read(&*self.tokens, owner, server).await? {
            Some(login) if login.error.is_some() => Err(again(server)),
            login => Ok(login.map(|login| login.connected_at)),
        }
    }

    /// A client that sends the token of `owner`'s sign-in to `server`, as
    /// the app it signed in as, refreshing it as it nears its expiry or
    /// when the server refuses it.
    pub async fn client(
        &self,
        owner: &Owner,
        server: &str,
        settings: &McpServer,
    ) -> Result<AuthClient<reqwest::Client>, String> {
        let login = read(&*self.tokens, owner, server).await?;
        let login = login.ok_or_else(|| again(server))?;
        let manager = AuthorizationManager::new(settings.url.as_str()).await;
        let mut manager = manager.map_err(say)?;
        let resolved = manager.resolve_metadata().await.map_err(say)?;
        manager.set_metadata(resolved.metadata);
        let client_id = login.credentials.client_id;
        let callback = self.at(&["oauth", "callback"]);
        let mut app = OAuthClientConfig::new(client_id.clone(), callback.as_str());
        let configured = settings
            .oauth
            .as_ref()
            .filter(|app| app.client_id == client_id);
        if let Some(secret) = configured.and_then(|app| app.secret.as_ref()) {
            app = app.with_client_secret(&secret.0);
        }
        manager.configure_client(app).map_err(say)?;
        manager.set_credential_store(Kept {
            tokens: self.tokens.clone(),
            owner: owner.clone(),
            server: server.into(),
            refreshes: Some(login.connected_at),
        });
        Ok(AuthClient::new(http().map_err(say)?, manager))
    }

    /// Refused, and kept as the sign-in's `error`, if `client`'s token has
    /// expired and can't be refreshed: `expired` if it has no refresh
    /// token, and otherwise `refresh_rejected`.
    pub async fn fresh(
        &self,
        owner: &Owner,
        server: &str,
        client: &AuthClient<reqwest::Client>,
    ) -> Result<(), String> {
        match client.get_access_token().await {
            Ok(_) => return Ok(()),
            Err(AuthError::AuthorizationRequired) => {}
            Err(error) => return Err(format!("server {server}: {error}")),
        }
        let login = read(&*self.tokens, owner, server).await.ok().flatten();
        let token = login.as_ref();
        let token = token.and_then(|login| login.credentials.token_response.as_ref());
        let error = match token.is_some_and(|token| token.refresh_token().is_some()) {
            true => "refresh_rejected",
            false => "expired",
        };
        self.failed(owner, server, error).await;
        Err(again(server))
    }

    /// Forgets `owner`'s sign-in to `server`, then revokes its token where
    /// the sign-in server names a `revocation_endpoint` (RFC 7009). A
    /// revocation that fails is logged.
    pub async fn sign_out(&self, owner: &Owner, server: &str) -> Result<(), StoreError> {
        let login = read(&*self.tokens, owner, server).await.ok().flatten();
        self.tokens.delete(owner, server).await?;
        if let Some(login) = login
            && let Err(error) = self.revoke(owner, server, login).await
        {
            tracing::warn!(%error, server, "could not revoke a token");
        }
        Ok(())
    }

    /// Revokes `login`'s refresh token, or else its access token, at the
    /// revocation endpoint of the sign-in server that issued it, if it
    /// names one, as the app it signed in as.
    async fn revoke(&self, owner: &Owner, server: &str, login: Login) -> Result<(), String> {
        let settings = self.catalog.mcp(&owner.tenant, server).await?;
        let Some(settings) = settings else {
            return Ok(());
        };
        let revoke = async {
            let manager = AuthorizationManager::new(settings.url.as_str())
                .await
                .map_err(say)?;
            let metadata = manager.resolve_metadata().await.map_err(say)?.metadata;
            let endpoint = metadata.additional_fields.get("revocation_endpoint");
            let (Some(endpoint), Some(token)) = (endpoint, &login.credentials.token_response)
            else {
                return Ok(());
            };
            if metadata.issuer.is_none() || metadata.issuer != login.credentials.issuer {
                return Err(format!(
                    "its sign-in server is no longer {:?}",
                    login.credentials.issuer
                ));
            }
            let endpoint = endpoint
                .as_str()
                .ok_or("its revocation_endpoint is not a URL")?;
            let (token, hint) = match token.refresh_token() {
                Some(refresh) => (refresh.secret(), "refresh_token"),
                None => (token.access_token().secret(), "access_token"),
            };
            let client_id = &login.credentials.client_id;
            let configured = settings
                .oauth
                .as_ref()
                .filter(|app| app.client_id == *client_id);
            let secret = configured.and_then(|app| app.secret.as_ref());
            let mut form = vec![("token", token.as_str()), ("token_type_hint", hint)];
            let request = http().map_err(say)?.post(endpoint);
            let encode = |value: &str| form_urlencoded::byte_serialize(value.as_bytes()).collect();
            let request = match secret {
                Some(secret) => {
                    request.basic_auth::<String, String>(encode(client_id), Some(encode(&secret.0)))
                }
                None => {
                    form.push(("client_id", client_id));
                    request
                }
            };
            let response = request.form(&form).send().await.map_err(say)?;
            match response.status().is_success() {
                true => Ok(()),
                false => Err(format!("it answered {}", response.status())),
            }
        };
        timeout(settings.timeout, revoke).await.map_err(say)?
    }

    /// Keeps `error` as why `owner`'s sign-in to `server` can no longer be
    /// used, until it signs in again.
    pub async fn failed(&self, owner: &Owner, server: &str, error: &str) {
        self.change(owner, server, |login| {
            login.error = Some(error.into());
            login.error_at = Some(Time::now().0);
        })
        .await;
    }

    /// Keeps that `server` asked `owner` for `scope` too, beyond what it
    /// granted, so the next sign-in asks for it.
    pub async fn want(&self, owner: &Owner, server: &str, scope: &str) {
        self.change(owner, server, |login| {
            let granted = &login.credentials.granted_scopes;
            let asked = scope.split_whitespace().map(str::to_owned);
            let wanted = granted.iter().chain(&login.scopes_wanted).cloned();
            let wanted = union(wanted.chain(asked));
            if wanted.iter().any(|scope| !granted.contains(scope)) {
                login.scopes_wanted = wanted;
            }
        })
        .await;
    }

    /// Changes `owner`'s sign-in to `server` with `change`, if it has one.
    async fn change(&self, owner: &Owner, server: &str, change: impl FnOnce(&mut Login)) {
        let changed = async {
            let Some(mut login) = read(&*self.tokens, owner, server).await? else {
                return Ok(());
            };
            change(&mut login);
            write(&*self.tokens, owner, server, &login).await
        };
        if let Err(error) = changed.await {
            let tenant = &owner.tenant;
            tracing::warn!(%error, tenant, server, "could not keep a change to a login");
        }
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
        let supported = resolved.metadata.scopes_supported.iter().flatten();
        let openid = supported.into_iter().any(|scope| scope == "openid");
        manager.set_metadata(resolved.metadata);
        let before = read(&*self.tokens, &owner, server).await.ok().flatten();
        let wanted = before.map(|login| login.scopes_wanted).unwrap_or_default();
        let mut scopes = union(manager.select_scopes(None, &[]).into_iter().chain(wanted));
        if openid && !scopes.is_empty() {
            scopes = union(scopes.into_iter().chain(["openid".to_owned()]));
        }
        manager.set_credential_store(Kept {
            tokens: self.tokens.clone(),
            owner: owner.clone(),
            server: server.into(),
            refreshes: None,
        });
        let callback = self.at(&["oauth", "callback"]);
        let mut request = AuthorizationRequest::new(callback.as_str())
            .with_client_name(NAME)
            .with_application_type(self.application_type());
        if !scopes.is_empty() {
            request = request.with_scopes(scopes);
        }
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
    /// A login made now from `credentials`.
    fn new(credentials: StoredCredentials) -> Self {
        Self {
            account: account(&credentials),
            credentials,
            connected_at: Time::now().0,
            refreshed_at: None,
            scopes_wanted: Vec::new(),
            error: None,
            error_at: None,
        }
    }

    fn shown(&self) -> Map<String, Value> {
        let credentials = &self.credentials;
        let Ok(Value::Object(mut shown)) = serde_json::to_value(self) else {
            return Map::new();
        };
        shown.remove("credentials");
        shown.insert("scopes".into(), json!(credentials.granted_scopes));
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

/// Where a sign-in's tokens are kept: `owner`'s, for `server`. A refresh
/// of the sign-in made at `refreshes` keeps the rest of it, unless the
/// owner has signed in again since.
struct Kept {
    tokens: Arc<dyn Tokens>,
    owner: Owner,
    server: String,
    refreshes: Option<u64>,
}

#[async_trait]
impl CredentialStore for Kept {
    async fn load(&self) -> Result<Option<StoredCredentials>, AuthError> {
        let login = read(&*self.tokens, &self.owner, &self.server).await;
        Ok(login.map_err(internal)?.map(|login| login.credentials))
    }

    async fn save(&self, credentials: StoredCredentials) -> Result<(), AuthError> {
        let (owner, server) = (&self.owner, &self.server);
        let login = match self.refreshes {
            None => Login::new(credentials),
            Some(connected_at) => {
                let login = read(&*self.tokens, owner, server).await.map_err(internal)?;
                let Some(mut login) = login.filter(|login| login.connected_at == connected_at)
                else {
                    return Ok(());
                };
                login.credentials = credentials;
                login.refreshed_at = Some(Time::now().0);
                login
            }
        };
        let written = write(&*self.tokens, owner, server, &login).await;
        written.map_err(internal)
    }

    async fn clear(&self) -> Result<(), AuthError> {
        let deleted = self.tokens.delete(&self.owner, &self.server).await;
        deleted.map_err(internal)
    }
}

fn internal(error: impl std::fmt::Display) -> AuthError {
    AuthError::InternalError(say(error))
}

async fn read(tokens: &dyn Tokens, owner: &Owner, server: &str) -> Result<Option<Login>, String> {
    let login = tokens.get(owner, server).await.map_err(say)?;
    let login = login.map(serde_json::from_value).transpose();
    login.map_err(say)
}

async fn write(
    tokens: &dyn Tokens,
    owner: &Owner,
    server: &str,
    login: &Login,
) -> Result<(), String> {
    let login = serde_json::to_value(login).map_err(say)?;
    tokens.put(owner, server, &login).await.map_err(say)
}

fn again(server: &str) -> String {
    format!("server {server} needs its owner to sign in again")
}

/// `scopes`, each once, in their order.
fn union(scopes: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut union = Vec::new();
    for scope in scopes {
        if !union.contains(&scope) {
            union.push(scope);
        }
    }
    union
}

/// The account `credentials`' OpenID ID token names, its `sub` as `id`,
/// with its `name` and `email`, if it was issued by the sign-in server, to
/// subs, and has not expired. It came straight from the token endpoint,
/// so its signature is not checked, as OpenID allows.
fn account(credentials: &StoredCredentials) -> Option<Value> {
    let token = credentials.token_response.as_ref()?;
    let id_token = token.extra_fields().0.get("id_token")?.as_str()?;
    let claims = URL_SAFE_NO_PAD.decode(id_token.split('.').nth(1)?).ok()?;
    let claims: Value = serde_json::from_slice(&claims).ok()?;
    let subs = json!(credentials.client_id);
    let audience = &claims["aud"];
    let to_subs = *audience == subs || audience.as_array().is_some_and(|aud| aud.contains(&subs));
    let issuer = credentials.issuer.as_ref();
    let issued = issuer.is_some_and(|issuer| claims["iss"] == json!(issuer));
    let live = claims["exp"]
        .as_u64()
        .is_some_and(|exp| exp * 1000 > Time::now().0);
    let id = claims["sub"]
        .as_str()
        .filter(|_| to_subs && issued && live)?;
    let mut account = json!({ "id": id });
    for field in ["name", "email"] {
        if let Some(value) = claims[field].as_str() {
            account[field] = json!(value);
        }
    }
    Some(account)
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
