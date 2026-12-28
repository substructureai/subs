use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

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
use rmcp::transport::auth::{
    AuthError, AuthorizationMetadata, AuthorizationMetadataSource, OAuthClientConfig,
};
use rmcp::transport::{
    AuthClient, AuthorizationManager, AuthorizationRequest, AuthorizationSession, CredentialStore,
    StoredCredentials,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::Sha256;
use substructure::Time;
use substructure_host::{Owner, StoreError, Tokens};
use thiserror::Error;
use tokio::time::timeout;

use crate::error::say;
use crate::mcp::http;
use crate::{Catalog, McpServer, OAuthApp};

/// How long a link can be opened.
const LINK: Duration = Duration::from_secs(24 * 60 * 60);
/// How long a sign-in can take.
const SIGN_IN: Duration = Duration::from_secs(10 * 60);
/// Ties a sign-in to the browser that started it.
const COOKIE: &str = "subs_sign_in";
/// What sign-in servers call subs.
const NAME: &str = "subs";
/// How an app authenticates to a sign-in server (RFC 7591 §2): with no
/// secret, or with its secret in HTTP Basic auth, or in the form.
const NONE: &str = "none";
const BASIC: &str = "client_secret_basic";
const POST: &str = "client_secret_post";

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
    clients: Mutex<HashMap<(String, String, String), Client>>,
}

/// The client of an owner's sign-in, made at `connected_at`, to a server
/// with `settings`: one per sign-in, so its refreshes, each of which may
/// replace the refresh token, take turns.
struct Client {
    connected_at: u64,
    settings: McpServer,
    client: AuthClient<reqwest::Client>,
}

/// A sign-in waiting for its callback, by its `state`, and the id of the
/// app subs registered that it signs in as, if one, and where the person
/// goes once done, if the link said.
struct Started {
    owner: Owner,
    server: String,
    session: AuthorizationSession,
    registered: Option<String>,
    back: Option<Url>,
    at: Instant,
}

/// What a link says: the tenant, the owner, the server, when it expires, in
/// seconds, and where to come back to.
type Claims = (String, String, String, u64, Option<String>);

/// How a sign-in went: the server it was to, its error, if it failed, and
/// where the person goes next, if anywhere.
struct Finished {
    server: String,
    error: Option<String>,
    to: Option<Url>,
}

/// What an owner's connection to a server keeps: the app subs registered
/// for it, which outlasts its sign-ins, its sign-in, and why the last
/// attempt to sign in failed, until one succeeds.
#[derive(Default, Serialize, Deserialize)]
struct Connection {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    registered: Option<App>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    login: Option<Login>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    failed_sign_in: Option<FailedSignIn>,
}

/// Why an attempt to sign in failed, as the callback was told, and when.
#[derive(Serialize, Deserialize)]
struct FailedSignIn {
    error: String,
    at: u64,
}

/// What a sign-in gave, as kept: the app it signed in as, if subs
/// registered it, when it was made and last refreshed, the account its ID
/// token names, the scopes the server has asked for since, and why it can
/// no longer be used.
#[derive(Serialize, Deserialize)]
struct Login {
    credentials: StoredCredentials,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    registered: Option<App>,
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

/// The app subs signs in as, in RFC 7591's terms: its id, its secret and
/// until when it lasts, in seconds, 0 for ever, how it authenticates, and
/// where it calls back and the scopes it may ask for, as registered; and
/// the sign-in server it is registered with, if subs registered it.
#[derive(Clone, Serialize, Deserialize)]
struct App {
    client_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    client_secret: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    client_secret_expires_at: Option<u64>,
    token_endpoint_auth_method: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    redirect_uris: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    scope: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    issuer: Option<String>,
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
            clients: Mutex::default(),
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

    /// A link that starts `owner`'s sign-in to `server`, for a day, and
    /// comes back to `back`, if given, rather than `return_to`.
    pub fn link(&self, owner: &Owner, server: &str, back: Option<&Url>) -> String {
        let expires = Time::now().0 / 1000 + LINK.as_secs();
        let back = back.map(Url::as_str);
        let claims = json!([owner.tenant, owner.id, server, expires, back]).to_string();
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
    /// scopes granted, whether it can be refreshed, and until when; and
    /// why the last attempt to sign in failed, until one succeeds.
    pub async fn shown(&self, owner: &Owner, server: &str) -> Map<String, Value> {
        let mut shown = Map::from_iter([("connect".into(), json!(self.link(owner, server, None)))]);
        match read(&*self.tokens, owner, server).await {
            Ok(connection) => {
                shown.extend(connection.login.iter().flat_map(Login::shown));
                let failed = connection.failed_sign_in.as_ref();
                let failed = failed.and_then(|failed| serde_json::to_value(failed).ok());
                shown.extend(failed.map(|failed| ("failed_sign_in".into(), failed)));
            }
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
        match read(&*self.tokens, owner, server).await.map_err(say)?.login {
            Some(login) if login.error.is_some() => Err(again(server)),
            login => Ok(login.map(|login| login.connected_at)),
        }
    }

    /// The client that sends the token of `owner`'s sign-in to `server`,
    /// as the app it signed in as, refreshing it as it nears its expiry or
    /// when the server refuses it, at the sign-in server that issued it.
    /// Refused, and kept as failed with `issuer_changed`, if `server` now
    /// names another sign-in server.
    pub async fn client(
        &self,
        owner: &Owner,
        server: &str,
        settings: &McpServer,
    ) -> Result<AuthClient<reqwest::Client>, String> {
        let login = read(&*self.tokens, owner, server).await.map_err(say)?;
        let login = login.login.ok_or_else(|| again(server))?;
        let key = (owner.tenant.clone(), owner.id.clone(), server.to_owned());
        let current = |client: &Client| {
            client.connected_at == login.connected_at && client.settings == *settings
        };
        if let Some(client) = self.clients().get(&key).filter(|client| current(client)) {
            return Ok(client.client.clone());
        }
        let manager = AuthorizationManager::new(settings.url.as_str()).await;
        let mut manager = manager.map_err(say)?;
        let metadata = manager.resolve_metadata().await.map_err(say)?.metadata;
        if metadata.issuer.is_none() || metadata.issuer != login.credentials.issuer {
            self.failed(owner, server, "issuer_changed").await;
            return Err(again(server));
        }
        let app = login.app(settings, &metadata);
        let callback = self.at(&["oauth", "callback"]);
        let mut config = OAuthClientConfig::new(app.client_id.clone(), callback.as_str());
        if let Some(secret) = app.secret() {
            config = config.with_client_secret(secret);
        }
        manager.set_metadata(app.only(metadata));
        manager.configure_client(config).map_err(say)?;
        manager.set_credential_store(Kept {
            tokens: self.tokens.clone(),
            owner: owner.clone(),
            server: server.into(),
            refreshes: Some(login.connected_at),
            registered: None,
        });
        let made = Client {
            connected_at: login.connected_at,
            settings: settings.clone(),
            client: AuthClient::new(http().map_err(say)?, manager),
        };
        let mut clients = self.clients();
        if let Some(client) = clients.get(&key).filter(|client| current(client)) {
            return Ok(client.client.clone());
        }
        let client = made.client.clone();
        clients.insert(key, made);
        Ok(client)
    }

    /// Refused, and kept as the sign-in's `error`, if `client`'s token has
    /// expired and can't be refreshed: `expired` if it has no refresh
    /// token, `refresh_rejected` if the sign-in server refused it, and
    /// `client_expired` if the secret of the app it registered has
    /// expired.
    pub async fn fresh(
        &self,
        owner: &Owner,
        server: &str,
        client: &AuthClient<reqwest::Client>,
    ) -> Result<(), String> {
        let error = match client.get_access_token().await {
            Ok(_) => return Ok(()),
            Err(error) => error,
        };
        let login = read(&*self.tokens, owner, server).await.ok();
        let login = login.and_then(|connection| connection.login);
        let token = login.as_ref();
        let token = token.and_then(|login| login.credentials.token_response.as_ref());
        let refreshable = token.is_some_and(|token| token.refresh_token().is_some());
        let registered = login.as_ref().and_then(|login| login.registered.as_ref());
        let error = match error {
            AuthError::AuthorizationRequired if refreshable => "refresh_rejected",
            AuthError::AuthorizationRequired => "expired",
            _ if registered.is_some_and(App::expired) => "client_expired",
            error => return Err(format!("server {server}: {error}")),
        };
        self.failed(owner, server, error).await;
        Err(again(server))
    }

    /// Forgets `owner`'s sign-in to `server`, but not the app subs
    /// registered for it, then revokes its token where the sign-in server
    /// names a `revocation_endpoint` (RFC 7009). A revocation that fails is
    /// logged.
    pub async fn sign_out(&self, owner: &Owner, server: &str) -> Result<(), StoreError> {
        let login = match read(&*self.tokens, owner, server).await {
            Ok(mut connection) => {
                let login = connection.login.take();
                write(&*self.tokens, owner, server, &connection).await?;
                login
            }
            Err(_) => {
                self.tokens.delete(owner, server).await?;
                None
            }
        };
        let key = (owner.tenant.clone(), owner.id.clone(), server.to_owned());
        self.clients().remove(&key);
        if let Some(login) = login
            && let Err(error) = self.revoke(owner, server, login).await
        {
            tracing::warn!(%error, server, "could not revoke a token");
        }
        Ok(())
    }

    /// Revokes `login`'s refresh token, or else its access token, at the
    /// revocation endpoint of the sign-in server that issued it, if it
    /// names one, as the app it signed in as, authenticated as at the
    /// token endpoint.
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
            let app = login.app(&settings, &metadata);
            let mut form = vec![("token", token.as_str()), ("token_type_hint", hint)];
            let request = http().map_err(say)?.post(endpoint);
            let encode = |value: &str| form_urlencoded::byte_serialize(value.as_bytes()).collect();
            let request = match (app.token_endpoint_auth_method.as_str(), app.secret()) {
                (BASIC, Some(secret)) => request
                    .basic_auth::<String, String>(encode(&app.client_id), Some(encode(secret))),
                (_, secret) => {
                    form.push(("client_id", &app.client_id));
                    form.extend(secret.map(|secret| ("client_secret", secret)));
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
        self.change(owner, server, |connection| {
            if let Some(login) = &mut connection.login {
                login.error = Some(error.into());
                login.error_at = Some(Time::now().0);
            }
        })
        .await;
    }

    /// Keeps that `server` asked `owner` for `scope` too, beyond what it
    /// granted, so the next sign-in asks for it.
    pub async fn want(&self, owner: &Owner, server: &str, scope: &str) {
        self.change(owner, server, |connection| {
            let Some(login) = &mut connection.login else {
                return;
            };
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

    /// Changes `owner`'s connection to `server` with `change`.
    async fn change(&self, owner: &Owner, server: &str, change: impl FnOnce(&mut Connection)) {
        let changed = async {
            let mut connection = read(&*self.tokens, owner, server).await?;
            change(&mut connection);
            write(&*self.tokens, owner, server, &connection).await
        };
        if let Err(error) = changed.await {
            let tenant = &owner.tenant;
            tracing::warn!(%error, tenant, server, "could not keep a change to a connection");
        }
    }

    /// Whose sign-in to `server` `token` starts, and where it comes back to,
    /// if a link of this key made it and it has not expired.
    fn whose(&self, server: &str, token: &str) -> Option<(Owner, Option<Url>)> {
        let (claims, tag) = token.split_once('.')?;
        let claims = URL_SAFE_NO_PAD.decode(claims).ok()?;
        let tag = URL_SAFE_NO_PAD.decode(tag).ok()?;
        let links = self.links.clone().chain_update(&claims);
        links.verify_slice(&tag).ok()?;
        let claims: Claims = serde_json::from_slice(&claims).ok()?;
        let (tenant, id, linked, expires, back) = claims;
        let live = linked == server && Time::now().0 / 1000 < expires;
        let back = back.and_then(|back| Url::parse(&back).ok());
        live.then_some((Owner { tenant, id }, back))
    }

    /// Where to send the person `token`'s link signs in to `server`, and
    /// the sign-in's `state`.
    async fn start(&self, server: &str, token: &str) -> Result<(String, String), Refused> {
        let (owner, back) = self.whose(server, token).ok_or(Refused::Link)?;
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
        let metadata = resolved.metadata;
        let supported = metadata.scopes_supported.iter().flatten();
        let openid = supported.into_iter().any(|scope| scope == "openid");
        manager.set_metadata(metadata.clone());
        let before = read(&*self.tokens, &owner, server).await;
        let before = before.unwrap_or_default();
        let wanted = before.login.map(|login| login.scopes_wanted);
        let wanted = wanted.unwrap_or_default();
        let mut scopes = union(manager.select_scopes(None, &[]).into_iter().chain(wanted));
        if openid && !scopes.is_empty() {
            scopes = union(scopes.into_iter().chain(["openid".to_owned()]));
        }
        let cimd = metadata
            .additional_fields
            .get("client_id_metadata_document_supported");
        let cimd = self.public_url.scheme() == "https" && cimd == Some(&json!(true));
        let configured = settings
            .oauth
            .as_ref()
            .map(|app| App::configured(app, &metadata));
        let callback = self.at(&["oauth", "callback"]);
        let kept = before.registered;
        let kept = kept.filter(|app| app.serves(&metadata, &callback, &scopes));
        let registered = match (&configured, cimd, kept) {
            (None, false, Some(kept)) => Some(kept),
            (None, false, None) => {
                let registered = self.register(&metadata, &scopes);
                let registered = timeout(settings.timeout, registered).await;
                let registered = registered.map_err(say).and_then(|registered| registered);
                let registered =
                    registered.map_err(|error| Refused::Start(server.into(), error))?;
                let kept = registered.clone();
                self.change(&owner, server, |connection| {
                    connection.registered = Some(kept)
                })
                .await;
                Some(registered)
            }
            _ => None,
        };
        let registered_id = registered.as_ref().map(|app| app.client_id.clone());
        let mut request = AuthorizationRequest::new(callback.as_str())
            .with_client_name(NAME)
            .with_application_type(self.application_type());
        if !scopes.is_empty() {
            request = request.with_scopes(scopes);
        }
        match configured.as_ref().or(registered.as_ref()) {
            Some(app) => {
                manager.set_metadata(app.only(metadata));
                request = request.with_preregistered_client(&app.client_id);
                if let Some(secret) = app.secret() {
                    request = request.with_client_secret(secret);
                }
            }
            None => {
                let client = self.at(&["oauth", "client.json"]);
                request = request.with_client_metadata_url(client.as_str());
            }
        }
        manager.set_credential_store(Kept {
            tokens: self.tokens.clone(),
            owner: owner.clone(),
            server: server.into(),
            refreshes: None,
            registered,
        });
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
            registered: registered_id,
            back,
            at: Instant::now(),
        };
        let mut waiting = self.started();
        waiting.retain(|_, started| started.at.elapsed() < SIGN_IN);
        waiting.insert(state.clone(), started);
        Ok((to, state))
    }

    /// How the callback's sign-in went. A sign-in that failed as an app subs
    /// registered, at the token endpoint or as `unauthorized_client`, has the
    /// next register again. Refused unless it is a sign-in this browser started, in the
    /// last 10 minutes, and has not come back before.
    async fn finish(&self, callback: Callback, cookie: Option<&str>) -> Result<Finished, Refused> {
        let state = callback.state.ok_or(Refused::SignIn)?;
        let started = self.started().remove(&state);
        let started = started
            .filter(|started| started.at.elapsed() < SIGN_IN && cookie == Some(state.as_str()));
        let Started {
            owner,
            server,
            session,
            registered,
            back,
            ..
        } = started.ok_or(Refused::SignIn)?;
        let finished = |error| Finished {
            server: server.clone(),
            error,
            to: back.clone().or_else(|| self.return_to.clone()),
        };
        let register_again = async || {
            self.change(&owner, &server, |connection| {
                let kept = connection.registered.as_ref();
                if kept.map(|app| &app.client_id) == registered.as_ref() {
                    connection.registered = None;
                }
            })
            .await
        };
        let failed = async |error: String| {
            self.change(&owner, &server, |connection| {
                let at = Time::now().0;
                let error = error.clone();
                connection.failed_sign_in = Some(FailedSignIn { error, at });
            })
            .await;
            Ok(finished(Some(error)))
        };
        let code = match (callback.error, callback.code) {
            (Some(error), _) => {
                if error == "unauthorized_client" {
                    register_again().await;
                }
                return failed(error).await;
            }
            (None, None) => return failed("invalid_request".into()).await,
            (None, Some(code)) => code,
        };
        let issuer = callback.iss.as_deref();
        let signed = session.handle_callback_with_issuer(&code, &state, issuer);
        if let Err(error) = signed.await {
            let tenant = &owner.tenant;
            tracing::warn!(%error, tenant, server, "a sign-in failed");
            register_again().await;
            return failed("sign_in_failed".into()).await;
        }
        Ok(finished(None))
    }

    /// Registers subs with the sign-in server of `metadata` (RFC 7591), as
    /// a public client that calls back to subs and asks for `scopes`, and
    /// gives the app as the server registered it, which may differ from
    /// what was asked. Refused if it registered an app that can't sign in,
    /// or one that authenticates in a way subs does not.
    async fn register(
        &self,
        metadata: &AuthorizationMetadata,
        scopes: &[String],
    ) -> Result<App, String> {
        let endpoint = metadata.registration_endpoint.as_deref();
        let endpoint = endpoint.ok_or("its sign-in server takes no registration")?;
        let callback = self.at(&["oauth", "callback"]);
        let mut asked = Map::from_iter([
            ("redirect_uris".into(), json!([callback.as_str()])),
            ("token_endpoint_auth_method".into(), json!(NONE)),
            (
                "grant_types".into(),
                json!(["authorization_code", "refresh_token"]),
            ),
            ("response_types".into(), json!(["code"])),
            ("client_name".into(), json!(NAME)),
            ("application_type".into(), json!(self.application_type())),
        ]);
        if !scopes.is_empty() {
            asked.insert("scope".into(), json!(scopes.join(" ")));
        }
        let answer = http().map_err(say)?.post(endpoint).json(&asked).send();
        let answer = answer.await.map_err(say)?;
        let status = answer.status();
        let answer: Value = answer.json().await.unwrap_or_default();
        if !status.is_success() {
            let error = answer["error"].as_str().unwrap_or("no error");
            let described = answer["error_description"].as_str();
            let described = described
                .map(|said| format!(": {said}"))
                .unwrap_or_default();
            return Err(format!(
                "registration answered {status}, {error}{described}"
            ));
        }
        let Value::Object(answer) = answer else {
            return Err("registration answered with no client".into());
        };
        let mut registered = asked;
        registered.extend(answer);
        let has = |field: &str, value: &str| {
            let values = registered.get(field).and_then(Value::as_array);
            values.is_some_and(|values| values.contains(&json!(value)))
        };
        if !has("redirect_uris", callback.as_str())
            || !has("grant_types", "authorization_code")
            || !has("response_types", "code")
        {
            return Err("it registered subs as an app that can't sign in".into());
        }
        let mut app: App = serde_json::from_value(Value::Object(registered)).map_err(say)?;
        app.issuer = metadata.issuer.clone();
        match (app.token_endpoint_auth_method.as_str(), &app.client_secret) {
            (NONE, _) | (BASIC | POST, Some(_)) => Ok(app),
            (method, _) => Err(format!("it registered subs to authenticate by {method}")),
        }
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

    fn clients(&self) -> MutexGuard<'_, HashMap<(String, String, String), Client>> {
        self.clients.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl App {
    /// `app`, with the way to authenticate that the sign-in server of
    /// `metadata` takes: HTTP Basic auth unless it takes only the form,
    /// as RFC 8414's default has it.
    fn configured(app: &OAuthApp, metadata: &AuthorizationMetadata) -> Self {
        let methods = metadata
            .additional_fields
            .get("token_endpoint_auth_methods_supported");
        let only_post = methods.is_some_and(|methods| {
            methods.as_array().is_some_and(|methods| {
                methods.contains(&json!(POST)) && !methods.contains(&json!(BASIC))
            })
        });
        let method = match (&app.secret, only_post) {
            (None, _) => NONE,
            (Some(_), true) => POST,
            (Some(_), false) => BASIC,
        };
        Self {
            client_id: app.client_id.clone(),
            client_secret: app.secret.as_ref().map(|secret| secret.0.clone()),
            client_secret_expires_at: None,
            token_endpoint_auth_method: method.into(),
            redirect_uris: Vec::new(),
            scope: None,
            issuer: None,
        }
    }

    /// Its secret, if it authenticates with one.
    fn secret(&self) -> Option<&str> {
        let secret = self.client_secret.as_deref();
        secret.filter(|_| self.token_endpoint_auth_method != NONE)
    }

    /// Whether a sign-in to the sign-in server of `metadata` that calls
    /// back to `callback` and asks for `scopes` can use it: it was
    /// registered with that server, for both, or for any scope, and its
    /// secret has not expired.
    fn serves(&self, metadata: &AuthorizationMetadata, callback: &Url, scopes: &[String]) -> bool {
        let issued = self.issuer.is_some() && self.issuer == metadata.issuer;
        let registered = self.scope.as_deref().map(str::split_whitespace);
        let covers = registered.is_none_or(|registered| {
            let registered: Vec<_> = registered.collect();
            scopes
                .iter()
                .all(|scope| registered.contains(&scope.as_str()))
        });
        let calls_back = self
            .redirect_uris
            .iter()
            .any(|uri| uri == callback.as_str());
        issued && covers && calls_back && !self.expired()
    }

    fn expired(&self) -> bool {
        let expires = self.client_secret_expires_at.filter(|at| *at != 0);
        expires.is_some_and(|at| at.saturating_mul(1000) <= Time::now().0)
    }

    /// `metadata`, saying the token endpoint takes only this app's way to
    /// authenticate, so rmcp, which picks its way from the metadata,
    /// authenticates as this app registered.
    fn only(&self, mut metadata: AuthorizationMetadata) -> AuthorizationMetadata {
        let methods = json!([self.token_endpoint_auth_method]);
        let methods = ("token_endpoint_auth_methods_supported".into(), methods);
        metadata.additional_fields.extend([methods]);
        metadata
    }
}

impl Login {
    /// A login made now from `credentials`, as the app subs `registered`,
    /// if it did.
    fn new(credentials: StoredCredentials, registered: Option<App>) -> Self {
        Self {
            account: account(&credentials),
            credentials,
            registered,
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
        shown.remove("registered");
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

    /// The app it signed in to `settings`' server as: the one it
    /// registered, else the configured one, else one with no secret, as
    /// with a Client ID Metadata Document.
    fn app(&self, settings: &McpServer, metadata: &AuthorizationMetadata) -> App {
        let client_id = &self.credentials.client_id;
        let registered = self.registered.as_ref();
        if let Some(app) = registered.filter(|app| app.client_id == *client_id) {
            return app.clone();
        }
        let configured = settings.oauth.as_ref();
        match configured.filter(|app| app.client_id == *client_id) {
            Some(app) => App::configured(app, metadata),
            None => App {
                client_id: client_id.clone(),
                client_secret: None,
                client_secret_expires_at: None,
                token_endpoint_auth_method: NONE.into(),
                redirect_uris: Vec::new(),
                scope: None,
                issuer: None,
            },
        }
    }
}

/// Where a sign-in's tokens are kept: in `owner`'s connection to `server`,
/// with the app subs `registered` that it signs in as, if one. A refresh of the sign-in
/// made at `refreshes` keeps the rest of it, and the scopes granted if
/// the sign-in server does not say, as RFC 6749 §5.1 has it, unless the
/// owner has signed in again since.
struct Kept {
    tokens: Arc<dyn Tokens>,
    owner: Owner,
    server: String,
    refreshes: Option<u64>,
    registered: Option<App>,
}

#[async_trait]
impl CredentialStore for Kept {
    async fn load(&self) -> Result<Option<StoredCredentials>, AuthError> {
        let connection = read(&*self.tokens, &self.owner, &self.server).await;
        let login = connection.map_err(internal)?.login;
        Ok(login.map(|login| login.credentials))
    }

    async fn save(&self, credentials: StoredCredentials) -> Result<(), AuthError> {
        let (owner, server) = (&self.owner, &self.server);
        let mut connection = read(&*self.tokens, owner, server).await.map_err(internal)?;
        match self.refreshes {
            None => {
                connection.login = Some(Login::new(credentials, self.registered.clone()));
                connection.failed_sign_in = None;
            }
            Some(connected_at) => {
                let login = connection.login.as_mut();
                let Some(login) = login.filter(|login| login.connected_at == connected_at) else {
                    return Ok(());
                };
                let token = credentials.token_response.as_ref();
                let said = token.is_some_and(|token| token.scopes().is_some());
                let granted = std::mem::take(&mut login.credentials.granted_scopes);
                login.credentials = credentials;
                if !said {
                    login.credentials.granted_scopes = granted;
                }
                login.refreshed_at = Some(Time::now().0);
            }
        }
        let written = write(&*self.tokens, owner, server, &connection).await;
        written.map_err(internal)
    }

    async fn clear(&self) -> Result<(), AuthError> {
        let (owner, server) = (&self.owner, &self.server);
        let mut connection = read(&*self.tokens, owner, server).await.map_err(internal)?;
        connection.login = None;
        let written = write(&*self.tokens, owner, server, &connection).await;
        written.map_err(internal)
    }
}

fn internal(error: impl std::fmt::Display) -> AuthError {
    AuthError::InternalError(say(error))
}

async fn read(tokens: &dyn Tokens, owner: &Owner, server: &str) -> Result<Connection, StoreError> {
    let connection = tokens.get(owner, server).await?;
    let connection = connection.map(serde_json::from_value).transpose()?;
    Ok(connection.unwrap_or_default())
}

/// Keeps `connection`, or forgets it once it keeps nothing.
async fn write(
    tokens: &dyn Tokens,
    owner: &Owner,
    server: &str,
    connection: &Connection,
) -> Result<(), StoreError> {
    match connection {
        Connection {
            registered: None,
            login: None,
            failed_sign_in: None,
        } => tokens.delete(owner, server).await,
        connection => {
            tokens
                .put(owner, server, &serde_json::to_value(connection)?)
                .await
        }
    }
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

/// Sends the person where the sign-in goes back to, with `server`, and
/// `error` if it failed; or, with nowhere to go, says how it went.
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
    let Finished { server, error, to } = match finished {
        Ok(finished) => finished,
        Err(refused) => return (forget, refused).into_response(),
    };
    let Some(mut to) = to else {
        let said = match error {
            None => format!("Signed in to {server}. You can close this page."),
            Some(error) => format!("Could not sign in to {server}: {error}."),
        };
        return (forget, said).into_response();
    };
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
