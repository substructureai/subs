use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use anyhow::{Context as _, Result, anyhow, bail};
use axum::extract::{DefaultBodyLimit, Form, Path, Query, Request, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use hmac::{Hmac, Mac};
use reqwest::redirect::Policy;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use substructure::Time;
use substructure_agent::{Catalog, Connections, Secret, SignIns};
use substructure_host::{Caller, Logins, Owner, StoreError};
use tokio::sync::OnceCell;
use url::Url;
use uuid::Uuid;

use crate::config::{LoginSettings, loopback};
use crate::page::{self, Server};
use crate::{LOCAL, serve};

/// How long a person has to log in.
const LOGIN: Duration = Duration::from_secs(10 * 60);
/// How long a client has to use a code.
const CODE: Duration = Duration::from_secs(60);
/// How long an access token lasts.
const ACCESS: Duration = Duration::from_secs(60 * 60);
/// How long the provider has to answer.
const PROVIDER: Duration = Duration::from_secs(8);
/// The largest request a client sends.
const REQUEST: usize = 16 << 10;
/// Ties a login to the browser that started it.
const COOKIE: &str = "subs_login";

/// Logs people in to toolsets, as an OAuth 2.1 authorization server for MCP
/// clients. An OpenID provider says who a person is, and the settings who may
/// log in. A person is the owner whose id is their email.
pub struct Login {
    settings: LoginSettings,
    keys: LoginKeys,
    public_url: Url,
    signs: Hmac<Sha256>,
    catalog: Arc<dyn Catalog>,
    connections: Arc<Connections>,
    sign_ins: Arc<SignIns>,
    logins: Logins,
    http: reqwest::Client,
    provider: OnceCell<Provider>,
    /// Those who logged in, and have yet to let the client in.
    waiting: Mutex<HashMap<String, Waiting>>,
    codes: Mutex<HashMap<String, Granted>>,
}

/// The keys a login uses: the API key, which reaches every toolset too, the
/// provider's client secret, and the key its tokens are signed with one made
/// from.
pub struct LoginKeys {
    pub api_key: Secret,
    pub client_secret: Secret,
    pub token_key: [u8; 32],
}

/// Something subs signs, for itself to read later. Each kind has its own
/// tags, so one can't pass for another.
trait Signed: Serialize + DeserializeOwned {
    const KIND: &str;
}

/// What a client id says: the client, as it registered.
#[derive(Serialize, Deserialize)]
struct Client {
    name: String,
    redirect_uris: Vec<Url>,
}

/// What a client asked, kept in the provider's `state`.
#[derive(Clone, Serialize, Deserialize)]
struct Asked {
    client: String,
    redirect_uri: Url,
    state: Option<String>,
    challenge: String,
    toolset: String,
    browser: String,
    until: u64,
}

/// What an access token says.
#[derive(Serialize, Deserialize)]
struct Access {
    person: String,
    toolset: String,
    until: u64,
}

/// What a refresh token says. Only the `turn` its login is at can be used.
#[derive(Serialize, Deserialize)]
struct Refresh {
    login: String,
    turn: u64,
    person: String,
    toolset: String,
    client: String,
}

impl Signed for Client {
    const KIND: &str = "client";
}
impl Signed for Asked {
    const KIND: &str = "asked";
}
impl Signed for Access {
    const KIND: &str = "access";
}
impl Signed for Refresh {
    const KIND: &str = "refresh";
}

#[derive(Clone)]
struct Waiting {
    asked: Asked,
    person: String,
}

/// What a code gives, once.
struct Granted {
    asked: Asked,
    person: String,
    until: u64,
}

/// The provider's OpenID configuration.
#[derive(Deserialize)]
struct Provider {
    issuer: String,
    authorization_endpoint: Url,
    token_endpoint: Url,
    #[serde(default)]
    token_endpoint_auth_methods_supported: Vec<String>,
}

/// An ID token's claims.
#[derive(Deserialize)]
struct Claims {
    iss: String,
    aud: String,
    exp: u64,
    nonce: String,
    email: String,
    email_verified: bool,
}

/// An OAuth error: its code, and what is wrong.
struct Refused(&'static str, String);

impl IntoResponse for Refused {
    fn into_response(self) -> Response {
        let Refused(error, why) = self;
        let status = match error {
            "server_error" => StatusCode::INTERNAL_SERVER_ERROR,
            _ => StatusCode::BAD_REQUEST,
        };
        let said = json!({"error": error, "error_description": why});
        (status, NO_STORE, Json(said)).into_response()
    }
}

const NO_STORE: [(header::HeaderName, &str); 1] = [(header::CACHE_CONTROL, "no-store")];

impl Login {
    pub fn new(
        settings: LoginSettings,
        keys: LoginKeys,
        public_url: Url,
        catalog: Arc<dyn Catalog>,
        connections: Arc<Connections>,
        sign_ins: Arc<SignIns>,
        logins: Logins,
    ) -> Result<Self> {
        let made = hmac(&keys.token_key).chain_update(b"login").finalize();
        let http = reqwest::Client::builder()
            .redirect(Policy::none())
            .timeout(PROVIDER)
            .build()?;
        Ok(Self {
            settings,
            signs: hmac(&made.into_bytes()),
            keys,
            public_url,
            catalog,
            connections,
            sign_ins,
            logins,
            http,
            provider: OnceCell::new(),
            waiting: Mutex::default(),
            codes: Mutex::default(),
        })
    }

    /// What a client needs to log a person in: the documents that say how, and
    /// `/login`.
    pub fn router(self: &Arc<Self>) -> Router {
        Router::new()
            .route(
                "/.well-known/oauth-protected-resource/toolsets/{toolset}/mcp",
                get(resource),
            )
            .route("/.well-known/oauth-authorization-server", get(metadata))
            .route("/login/register", post(register))
            .route("/login/authorize", get(authorize))
            .route("/login/callback", get(callback))
            .route("/login/token", post(token))
            .route("/login/{id}", get(show).post(allow))
            .layer(DefaultBodyLimit::max(REQUEST))
            .with_state(self.clone())
    }

    /// The issuer: `public_url`, with no slash after it.
    fn issuer(&self) -> &str {
        self.public_url.as_str().trim_end_matches('/')
    }

    fn at(&self, path: &[&str]) -> Url {
        let mut url = self.public_url.clone();
        if let Ok(mut segments) = url.path_segments_mut() {
            segments.pop_if_empty().extend(path);
        }
        url
    }

    /// Where `toolset` is served, which is what its tokens are for.
    fn resource(&self, toolset: &str) -> Url {
        self.at(&["toolsets", toolset, "mcp"])
    }

    fn sign<T: Signed>(&self, said: &T) -> Result<String, Refused> {
        let said = serde_json::to_vec(said).map_err(internal)?;
        let tag = self.tag::<T>(&said).finalize().into_bytes();
        let (said, tag) = (URL_SAFE_NO_PAD.encode(said), URL_SAFE_NO_PAD.encode(tag));
        Ok(format!("{said}.{tag}"))
    }

    /// What `signed` says, if subs signed it as a `T`.
    fn read<T: Signed>(&self, signed: &str) -> Option<T> {
        let (said, tag) = signed.split_once('.')?;
        let said = URL_SAFE_NO_PAD.decode(said).ok()?;
        let tag = URL_SAFE_NO_PAD.decode(tag).ok()?;
        self.tag::<T>(&said).verify_slice(&tag).ok()?;
        serde_json::from_slice(&said).ok()
    }

    fn tag<T: Signed>(&self, said: &[u8]) -> Hmac<Sha256> {
        let tag = self.signs.clone().chain_update(T::KIND);
        tag.chain_update(b".").chain_update(said)
    }

    fn allows(&self, person: &str) -> bool {
        self.settings.allow.iter().any(|allowed| allowed == person)
    }

    /// Whether a client may be sent codes at `uri`: on the person's own
    /// machine, or where the settings say.
    fn sends_to(&self, uri: &Url) -> bool {
        uri.fragment().is_none() && (loopback(uri) || self.settings.redirect_uris.contains(uri))
    }

    /// Whose request `token` makes at `path`: one with a live access token of
    /// the toolset there, whom the settings still allow.
    fn person(&self, token: &str, path: &str) -> Option<Owner> {
        let access: Access = self.read(token)?;
        let right = access.until > now()
            && self.allows(&access.person)
            && self.resource(&access.toolset).path() == path;
        right.then(|| owner(access.person))
    }

    async fn provider(&self) -> Result<&Provider> {
        let read = async || {
            let issuer = self.settings.issuer.as_str().trim_end_matches('/');
            let at = format!("{issuer}/.well-known/openid-configuration");
            let provider = self.http.get(at).send().await?.error_for_status()?;
            let provider: Provider = provider.json().await?;
            if provider.issuer.trim_end_matches('/') != issuer {
                bail!("{issuer} says it is {}", provider.issuer);
            }
            Ok(provider)
        };
        self.provider.get_or_try_init(read).await
    }

    /// Where the provider asks who the person is.
    async fn ask(&self, asked: &Asked) -> Result<Url> {
        let mut to = self.provider().await?.authorization_endpoint.clone();
        let state = self.sign(asked).map_err(|Refused(_, why)| anyhow!(why))?;
        to.query_pairs_mut()
            .append_pair("response_type", "code")
            .append_pair("client_id", &self.settings.client_id)
            .append_pair("redirect_uri", self.at(&["login", "callback"]).as_str())
            .append_pair("scope", "openid email")
            .append_pair("prompt", "select_account")
            .append_pair("nonce", &hash(&asked.browser))
            .append_pair("state", &state);
        Ok(to)
    }

    /// The email of the person `code` is for, whose login `browser` started.
    /// The ID token's signature is not checked: it comes from the provider
    /// itself, over TLS (OpenID Connect Core §3.1.3.7).
    async fn identify(&self, code: &str, browser: &str) -> Result<String> {
        #[derive(Deserialize)]
        struct Reply {
            id_token: String,
        }
        let provider = self.provider().await?;
        let (id, secret) = (&self.settings.client_id, &self.keys.client_secret.0);
        let callback = self.at(&["login", "callback"]);
        let mut form = vec![
            ("grant_type", "authorization_code"),
            ("code", code),
            ("redirect_uri", callback.as_str()),
        ];
        let mut request = self.http.post(provider.token_endpoint.clone());
        let methods = &provider.token_endpoint_auth_methods_supported;
        match methods.iter().any(|method| method == "client_secret_post") {
            true => form.extend([("client_id", id.as_str()), ("client_secret", secret)]),
            false => request = request.basic_auth(encode(id), Some(encode(secret))),
        }
        let reply = request.form(&form).send().await?.error_for_status()?;
        let Reply { id_token } = reply.json().await?;
        let claims = id_token.split('.').nth(1).context("no claims")?;
        let claims: Claims = serde_json::from_slice(&URL_SAFE_NO_PAD.decode(claims)?)?;
        let right = claims.iss == provider.issuer
            && claims.aud == *id
            && claims.exp > now()
            && claims.nonce == hash(browser);
        match (right, claims.email_verified) {
            (false, _) => bail!("the ID token is not for this login"),
            (_, false) => bail!("the provider has not verified the person's email"),
            _ => Ok(claims.email.to_lowercase()),
        }
    }

    /// The servers of `toolset` that take a sign-in, as `person` has them.
    async fn servers(&self, waiting: &Waiting, page: &Url) -> Result<Vec<Server>, String> {
        let toolset = self.catalog.toolset(LOCAL, &waiting.asked.toolset).await?;
        let names = toolset.map(|toolset| toolset.mcp).unwrap_or_default();
        let owner = owner(waiting.person.clone());
        let connections = self.connections.of(&owner).await?;
        let servers = names.into_iter().filter_map(|name| {
            let connection = connections.get(&name)?;
            let connected = connection.get("connected_at").is_some();
            (connection["auth"] == "oauth").then(|| Server {
                connected: connected && connection.get("error").is_none(),
                title: connection["card"]["title"].as_str().unwrap_or(&name).into(),
                link: self.sign_ins.link(&owner, &name, Some(page)),
            })
        });
        Ok(servers.collect())
    }

    /// The login `id`, if this browser started it.
    fn waiting(&self, id: &str, headers: &HeaderMap) -> Option<Waiting> {
        let waiting = lock(&self.waiting).get(id).cloned()?;
        let live = waiting.asked.until > now();
        (live && browser(headers) == Some(&waiting.asked.browser)).then_some(waiting)
    }

    /// A new access token, and the refresh token of `login` at `turn`.
    fn tokens(&self, refresh: Refresh) -> Result<Response, Refused> {
        let access = Access {
            person: refresh.person.clone(),
            toolset: refresh.toolset.clone(),
            until: now() + ACCESS.as_secs(),
        };
        let tokens = json!({
            "access_token": self.sign(&access)?,
            "token_type": "Bearer",
            "expires_in": ACCESS.as_secs(),
            "refresh_token": self.sign(&refresh)?,
        });
        Ok((NO_STORE, Json(tokens)).into_response())
    }

    /// The cookie that names the browser, for as long as a login takes.
    fn cookie(&self, browser: &str) -> String {
        let secure = match self.public_url.scheme() {
            "https" => "; Secure",
            _ => "",
        };
        let lasts = LOGIN.as_secs();
        format!("{COOKIE}={browser}; Path=/login; Max-Age={lasts}; HttpOnly; SameSite=Lax{secure}")
    }

    /// Back to the client, with `answer`.
    fn back(&self, asked: &Asked, answer: (&str, &str)) -> Response {
        let mut to = asked.redirect_uri.clone();
        to.query_pairs_mut()
            .append_pair(answer.0, answer.1)
            .extend_pairs(asked.state.as_ref().map(|state| ("state", state)))
            .append_pair("iss", self.issuer());
        Redirect::to(to.as_str()).into_response()
    }
}

/// Lets a request to a toolset through with the API key, as the tenant's, or
/// with a person's access token, as theirs. Any other is told where to log in.
pub async fn logged_in(
    State(login): State<Arc<Login>>,
    mut request: Request,
    next: Next,
) -> Response {
    let path = request.uri().path().to_owned();
    let token = serve::bearer(request.headers());
    let caller = token.and_then(|token| match serve::is(token, &login.keys.api_key) {
        true => Some(Caller::Tenant(LOCAL.into())),
        false => login.person(token, &path).map(Caller::Owner),
    });
    let Some(caller) = caller else {
        let issuer = login.issuer();
        let at = format!("{issuer}/.well-known/oauth-protected-resource{path}");
        let error = token.map_or("", |_| "error=\"invalid_token\", ");
        let asks = format!("Bearer {error}resource_metadata=\"{at}\"");
        return (StatusCode::UNAUTHORIZED, [(header::WWW_AUTHENTICATE, asks)]).into_response();
    };
    request.extensions_mut().insert(caller);
    next.run(request).await
}

/// A toolset's Protected Resource Metadata (RFC 9728).
async fn resource(State(login): State<Arc<Login>>, Path(toolset): Path<String>) -> Json<Value> {
    Json(json!({
        "resource": login.resource(&toolset).as_str(),
        "authorization_servers": [login.issuer()],
        "bearer_methods_supported": ["header"],
    }))
}

/// The Authorization Server Metadata (RFC 8414).
async fn metadata(State(login): State<Arc<Login>>) -> Json<Value> {
    Json(json!({
        "issuer": login.issuer(),
        "authorization_endpoint": login.at(&["login", "authorize"]).as_str(),
        "token_endpoint": login.at(&["login", "token"]).as_str(),
        "registration_endpoint": login.at(&["login", "register"]).as_str(),
        "response_types_supported": ["code"],
        "grant_types_supported": ["authorization_code", "refresh_token"],
        "token_endpoint_auth_methods_supported": ["none"],
        "code_challenge_methods_supported": ["S256"],
        "authorization_response_iss_parameter_supported": true,
    }))
}

#[derive(Deserialize)]
struct Registering {
    #[serde(default)]
    client_name: Option<String>,
    redirect_uris: Vec<Url>,
}

/// Registers a client (RFC 7591). Its id says all there is to know of it, so
/// nothing is kept.
async fn register(
    State(login): State<Arc<Login>>,
    Json(asked): Json<Registering>,
) -> Result<Response, Refused> {
    let uris = asked.redirect_uris;
    if uris.is_empty() {
        let none = "a client has redirect_uris".into();
        return Err(Refused("invalid_redirect_uri", none));
    }
    if let Some(uri) = uris.iter().find(|uri| !login.sends_to(uri)) {
        tracing::warn!(%uri, "refused a client whose redirect_uri is not in [login]");
        let why = format!("{uri} is not one of this server's redirect_uris");
        return Err(Refused("invalid_redirect_uri", why));
    }
    let name = asked.client_name.unwrap_or_else(|| "An app".into());
    let client = Client {
        name: name.chars().take(80).collect(),
        redirect_uris: uris,
    };
    let registered = json!({
        "client_id": login.sign(&client)?,
        "client_name": client.name,
        "redirect_uris": client.redirect_uris,
        "grant_types": ["authorization_code", "refresh_token"],
        "response_types": ["code"],
        "token_endpoint_auth_method": "none",
    });
    Ok((StatusCode::CREATED, NO_STORE, Json(registered)).into_response())
}

#[derive(Deserialize)]
struct Authorizing {
    client_id: String,
    redirect_uri: Url,
    response_type: Option<String>,
    code_challenge: Option<String>,
    code_challenge_method: Option<String>,
    resource: Option<Url>,
    state: Option<String>,
}

/// Sends the person to the provider, to say who they are. A client that can't
/// be trusted with an answer gets none; the person is told instead.
async fn authorize(
    State(login): State<Arc<Login>>,
    headers: HeaderMap,
    Query(asked): Query<Authorizing>,
) -> Response {
    let client: Option<Client> = login.read(&asked.client_id);
    let known = client.is_some_and(|client| {
        let mut uris = client.redirect_uris.iter();
        uris.any(|uri| same(uri, &asked.redirect_uri)) && login.sends_to(&asked.redirect_uri)
    });
    if !known {
        let why =
            "This app isn't registered here. Remove the connection from it, and add it again.";
        return page::said(StatusCode::BAD_REQUEST, "Can't connect this app", why);
    }
    let browser = browser(&headers).map_or_else(|| Uuid::new_v4().to_string(), str::to_owned);
    let resource = asked.resource.as_ref();
    let toolset = resource.and_then(|url| url.path_segments()?.nth(1).map(str::to_owned));
    let toolset = toolset.filter(|name| resource == Some(&login.resource(name)));
    let s256 = asked.code_challenge_method.as_deref() == Some("S256");
    let asked = Asked {
        client: asked.client_id,
        redirect_uri: asked.redirect_uri,
        state: asked.state,
        challenge: match asked.response_type.as_deref() == Some("code") && s256 {
            true => asked.code_challenge.unwrap_or_default(),
            false => String::new(),
        },
        toolset: toolset.unwrap_or_default(),
        until: now() + LOGIN.as_secs(),
        browser,
    };
    if asked.challenge.is_empty() {
        return login.back(&asked, ("error", "invalid_request"));
    }
    match login.catalog.toolset(LOCAL, &asked.toolset).await {
        Ok(Some(_)) => {}
        Ok(None) => return login.back(&asked, ("error", "invalid_target")),
        Err(error) => {
            tracing::error!(%error, "could not look up a toolset");
            return login.back(&asked, ("error", "server_error"));
        }
    }
    match login.ask(&asked).await {
        Ok(to) => {
            let cookie = [(header::SET_COOKIE, login.cookie(&asked.browser))];
            (cookie, Redirect::to(to.as_str())).into_response()
        }
        Err(error) => {
            tracing::error!(
                error = format!("{error:#}"),
                "could not ask who a person is"
            );
            login.back(&asked, ("error", "server_error"))
        }
    }
}

#[derive(Deserialize)]
struct Callback {
    state: String,
    code: Option<String>,
    error: Option<String>,
}

/// The provider says who the person is. One the settings allow goes on to the
/// page of their login.
async fn callback(
    State(login): State<Arc<Login>>,
    headers: HeaderMap,
    Query(callback): Query<Callback>,
) -> Response {
    let asked: Option<Asked> = login.read(&callback.state);
    let asked = asked.filter(|it| it.until > now() && browser(&headers) == Some(&it.browser));
    let Some(asked) = asked else {
        return expired();
    };
    let code = match (callback.code, callback.error) {
        (Some(code), None) => code,
        (_, error) => {
            tracing::warn!(error, "a login failed at the provider");
            return login.back(&asked, ("error", "access_denied"));
        }
    };
    let person = match login.identify(&code, &asked.browser).await {
        Ok(person) => person,
        Err(error) => {
            tracing::warn!(
                error = format!("{error:#}"),
                "could not tell who a person is"
            );
            let why = "Your account could not be checked. Go back to the app and try again.";
            return page::said(StatusCode::BAD_GATEWAY, "Something went wrong", why);
        }
    };
    if !login.allows(&person) {
        tracing::warn!(person, "refused a person who is not in [login]");
        let why = format!(
            "{person} doesn't have access. Try again with another account, or ask whoever runs \
             this to add you."
        );
        return page::said(StatusCode::FORBIDDEN, "No access", &why);
    }
    let id = Uuid::new_v4().to_string();
    let to = login.at(&["login", &id]);
    let mut all = lock(&login.waiting);
    all.retain(|_, waiting| waiting.asked.until > now());
    all.insert(id, Waiting { asked, person });
    Redirect::to(to.as_str()).into_response()
}

#[derive(Deserialize)]
struct Shown {
    /// Why a sign-in to a server that came back here failed.
    error: Option<String>,
}

/// The page where a person signs in to the toolset's servers, and lets the
/// client in.
async fn show(
    State(login): State<Arc<Login>>,
    Path(id): Path<String>,
    headers: HeaderMap,
    Query(shown): Query<Shown>,
) -> Response {
    let Some(waiting) = login.waiting(&id, &headers) else {
        return expired();
    };
    let client: Option<Client> = login.read(&waiting.asked.client);
    let servers = login.servers(&waiting, &login.at(&["login", &id])).await;
    let (Some(client), Ok(servers)) = (client, servers) else {
        let why = "The tools could not be looked up. Reload this page to try again.";
        return page::said(StatusCode::SERVICE_UNAVAILABLE, "Something went wrong", why);
    };
    let to = match loopback(&waiting.asked.redirect_uri) {
        true => "an app on this computer",
        false => waiting.asked.redirect_uri.host_str().unwrap_or_default(),
    };
    let Waiting { asked, person } = &waiting;
    page::allow(
        &client.name,
        to,
        &asked.toolset,
        person,
        &servers,
        shown.error.is_some(),
    )
}

/// The person lets the client in: it gets a code.
async fn allow(
    State(login): State<Arc<Login>>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Response {
    let Some(Waiting { asked, person }) = login.waiting(&id, &headers) else {
        return expired();
    };
    lock(&login.waiting).remove(&id);
    let code = Uuid::new_v4().to_string();
    let back = login.back(&asked, ("code", &code));
    let until = now() + CODE.as_secs();
    let granted = Granted {
        asked,
        person,
        until,
    };
    let mut codes = lock(&login.codes);
    codes.retain(|_, granted| granted.until > now());
    codes.insert(code, granted);
    back
}

#[derive(Deserialize)]
struct Asking {
    grant_type: String,
    client_id: Option<String>,
    code: Option<String>,
    code_verifier: Option<String>,
    redirect_uri: Option<Url>,
    refresh_token: Option<String>,
    resource: Option<Url>,
}

async fn token(
    State(login): State<Arc<Login>>,
    Form(asking): Form<Asking>,
) -> Result<Response, Refused> {
    let ended = || Refused("invalid_grant", "it has ended, or was used".into());
    let client = asking.client_id.unwrap_or_default();
    let starts = asking.grant_type == "authorization_code";
    let refresh = match asking.grant_type.as_str() {
        "authorization_code" => {
            let granted = lock(&login.codes).remove(&asking.code.unwrap_or_default());
            let granted = granted.filter(|granted| granted.until > now());
            let Granted { asked, person, .. } = granted.ok_or_else(ended)?;
            let verifier = asking.code_verifier.unwrap_or_default();
            if asked.client != client
                || Some(&asked.redirect_uri) != asking.redirect_uri.as_ref()
                || asked.challenge != hash(&verifier)
            {
                return Err(ended());
            }
            Refresh {
                login: Uuid::new_v4().to_string(),
                turn: 0,
                person,
                toolset: asked.toolset,
                client: hash(&client),
            }
        }
        "refresh_token" => {
            let refresh = login.read(&asking.refresh_token.unwrap_or_default());
            let refresh: Refresh = refresh.ok_or_else(ended)?;
            if refresh.client != hash(&client) {
                return Err(ended());
            }
            refresh
        }
        _ => {
            let why = "a grant is an authorization_code or a refresh_token".into();
            return Err(Refused("unsupported_grant_type", why));
        }
    };
    if !login.allows(&refresh.person) {
        return Err(ended());
    }
    let resource = login.resource(&refresh.toolset);
    if asking.resource.is_some_and(|asked| asked != resource) {
        let why = format!("the token is for {resource}");
        return Err(Refused("invalid_target", why));
    }
    let turn = if starts {
        let started = login.logins.start(&refresh.login, Time::now()).await;
        started.map_err(internal)?;
        tracing::info!(
            person = refresh.person,
            toolset = refresh.toolset,
            "logged in"
        );
        0
    } else {
        let next = login
            .logins
            .refresh(&refresh.login, refresh.turn, Time::now());
        let next: Result<_, StoreError> = next.await;
        next.map_err(internal)?.ok_or_else(ended)?
    };
    login.tokens(Refresh { turn, ..refresh })
}

fn owner(person: String) -> Owner {
    Owner {
        tenant: LOCAL.into(),
        id: person,
    }
}

/// `asked` is `registered`; on the person's own machine, whatever its port
/// (RFC 8252 §7.3).
fn same(registered: &Url, asked: &Url) -> bool {
    let mut registered = registered.clone();
    if loopback(&registered) && loopback(asked) && registered.set_port(asked.port()).is_err() {
        return false;
    }
    registered == *asked
}

fn expired() -> Response {
    let why = "This login has expired, or was started in another browser. Go back to the app and \
               connect again.";
    page::said(StatusCode::BAD_REQUEST, "Start again", why)
}

fn browser(headers: &HeaderMap) -> Option<&str> {
    let cookies = headers.get_all(header::COOKIE).iter();
    let mut cookies = cookies
        .filter_map(|cookies| cookies.to_str().ok())
        .flat_map(|cookies| cookies.split(';'));
    cookies.find_map(|cookie| cookie.trim().strip_prefix(COOKIE)?.strip_prefix('='))
}

/// SHA-256 in base64url, as PKCE's S256 has it.
fn hash(text: &str) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(text))
}

fn encode(text: &str) -> String {
    url::form_urlencoded::byte_serialize(text.as_bytes()).collect()
}

/// HMAC-SHA256 keyed with `key`, padded with zeros to a block as HMAC pads a
/// shorter key.
fn hmac(key: &[u8]) -> Hmac<Sha256> {
    let mut block = [0; 64];
    for (to, from) in block.iter_mut().zip(key) {
        *to = *from;
    }
    <Hmac<Sha256> as hmac::digest::KeyInit>::new(&block.into())
}

fn internal(error: impl std::fmt::Display) -> Refused {
    tracing::error!(%error, "a login failed");
    Refused("server_error", "something went wrong".into())
}

/// Now, in seconds.
fn now() -> u64 {
    Time::now().0 / 1000
}

fn lock<T>(held: &Mutex<T>) -> MutexGuard<'_, T> {
    held.lock().unwrap_or_else(PoisonError::into_inner)
}
