mod support;

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use axum::body::{Body, to_bytes};
use axum::extract::{Form, Path, Request, State};
use axum::http::{HeaderMap, Method, StatusCode, header};
use axum::middleware::{Next, from_fn_with_state};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Extension, Json, Router};
use base64::Engine;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use reqwest::Url;
use reqwest::redirect::Policy;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use substructure::{BRANCH, Outcome, Time};
use substructure_agent::{Agent, Connections, Manifest, McpServer, OAuthApp, SignIns};
use substructure_host::{Caller, Host, Owner, SqliteTokens, Tokens};
use support::host::{SESSION, answer, ask, asks, closed, host_signing, owner, tool_use, turn_in};
use support::provider::{Answer, Provider, serve};
use support::{agent, listen, manifest, mcp, tools};
use tempfile::TempDir;
use tokio::net::TcpListener;

/// An MCP server at `{url}/mcp`, with a tool `search`, whose sign-in
/// server is `{url}/as`, or `{url}/as2` once `moved`; what it was sent;
/// and how it behaves. Each refresh replaces the refresh token.
#[derive(Clone, Default)]
struct SignInServer {
    url: String,
    registered: Arc<Mutex<Vec<Value>>>,
    /// How registration answers, and what it adds to the client.
    registers: Arc<Mutex<(StatusCode, Value)>>,
    exchanged: Arc<Mutex<Vec<HashMap<String, String>>>>,
    /// The tokens the MCP server was sent its messages with.
    sent: Arc<Mutex<Vec<String>>>,
    /// The token the MCP server takes: the last one issued.
    issued: Arc<Mutex<Option<String>>>,
    /// How long a sign-in's token lasts, in seconds; a refreshed one
    /// lasts an hour.
    lasts: Arc<AtomicU64>,
    /// Refuses to refresh.
    refuses: Arc<AtomicBool>,
    /// Refuses to give tokens, as it does not know the client.
    refuses_client: Arc<AtomicBool>,
    /// The refresh token it takes: the last one issued.
    refresh: Arc<Mutex<String>>,
    /// Fails a tool call for want of scope `write`.
    scoped: Arc<AtomicBool>,
    /// What a sign-in's token response also has.
    adds: Arc<Mutex<Value>>,
    /// What its revocation endpoint was sent.
    revoked: Arc<Mutex<Vec<HashMap<String, String>>>>,
    /// Its MCP server names the sign-in server at `{url}/as2`.
    moved: Arc<AtomicBool>,
}

impl SignInServer {
    /// Takes Client ID Metadata Documents if `cimd`.
    async fn serve(cimd: bool) -> Self {
        let mut server = Self {
            lasts: Arc::new(AtomicU64::new(3600)),
            adds: Arc::new(Mutex::new(json!({}))),
            registers: Arc::new(Mutex::new((StatusCode::CREATED, json!({})))),
            ..Self::default()
        };
        let resource = |State(server): State<SignInServer>, headers: HeaderMap| async move {
            let host = host(&headers);
            let at = match server.moved.load(Ordering::SeqCst) {
                true => "as2",
                false => "as",
            };
            Json(
                json!({"resource": format!("{host}/mcp"), "authorization_servers": [format!("{host}/{at}")],
                        "scopes_supported": ["read"]}),
            )
        };
        let metadata = move |Path(at): Path<String>, headers: HeaderMap| async move {
            let issuer = format!("{}/{at}", host(&headers));
            Json(json!({"issuer": issuer,
                "revocation_endpoint": format!("{issuer}/revoke"),
                "authorization_endpoint": format!("{issuer}/authorize"),
                "token_endpoint": format!("{issuer}/token"),
                "registration_endpoint": format!("{issuer}/register"),
                "scopes_supported": ["read", "write", "openid"],
                "response_types_supported": ["code"], "code_challenge_methods_supported": ["S256"],
                "client_id_metadata_document_supported": cimd}))
        };
        let register = |State(server): State<SignInServer>, Json(asked): Json<Value>| async move {
            server.registered.lock().unwrap().push(asked.clone());
            let (status, adds) = server.registers.lock().unwrap().clone();
            let mut client = json!({"client_id": "registered", "redirect_uris": asked["redirect_uris"],
                                    "grant_types": asked["grant_types"]});
            let client_fields = client.as_object_mut().unwrap();
            client_fields.extend(adds.as_object().unwrap().clone());
            (status, Json(client))
        };
        let tools = mcp::tools_app(vec!["search".into()]);
        let tools = tools.layer(from_fn_with_state(server.clone(), takes_tokens));
        let app = Router::new()
            .route("/.well-known/oauth-protected-resource/mcp", get(resource))
            .route(
                "/.well-known/oauth-authorization-server/{at}",
                get(metadata),
            )
            .route("/{at}/register", post(register))
            .route("/{at}/token", post(token))
            .route("/{at}/revoke", post(revoke))
            .with_state(server.clone())
            .merge(tools);
        server.url = listen(app).await;
        server
    }

    fn exchanged(&self) -> Vec<HashMap<String, String>> {
        self.exchanged.lock().unwrap().clone()
    }

    fn sent(&self) -> Vec<String> {
        self.sent.lock().unwrap().clone()
    }

    fn mcp(&self) -> McpServer {
        McpServer::new(&format!("{}/mcp", self.url))
    }
}

fn host(headers: &HeaderMap) -> String {
    format!("http://{}", headers[header::HOST].to_str().unwrap())
}

/// What a client sent, with the sign-in server it sent it to as `at`,
/// and its `authorization` header, if it has one.
fn sent(
    at: String,
    headers: &HeaderMap,
    mut asked: HashMap<String, String>,
) -> HashMap<String, String> {
    asked.insert("at".into(), at);
    if let Some(authorization) = headers.get(header::AUTHORIZATION) {
        let authorization = authorization.to_str().unwrap().to_owned();
        asked.insert("authorization".into(), authorization);
    }
    asked
}

async fn token(
    State(server): State<SignInServer>,
    Path(at): Path<String>,
    headers: HeaderMap,
    Form(asked): Form<HashMap<String, String>>,
) -> Response {
    let refresh = asked["grant_type"] == "refresh_token";
    let issued = server.exchanged.lock().unwrap().len() + 1;
    let replaced = asked.get("refresh_token") != Some(&*server.refresh.lock().unwrap());
    server
        .exchanged
        .lock()
        .unwrap()
        .push(sent(at, &headers, asked));
    if server.refuses_client.load(Ordering::SeqCst) {
        let refused = Json(json!({"error": "invalid_client"}));
        return (StatusCode::UNAUTHORIZED, refused).into_response();
    }
    if refresh && (server.refuses.load(Ordering::SeqCst) || replaced) {
        let refused = Json(json!({"error": "invalid_grant"}));
        return (StatusCode::BAD_REQUEST, refused).into_response();
    }
    let token = format!("at-{issued}");
    *server.issued.lock().unwrap() = Some(token.clone());
    let refresh_token = format!("rt-{issued}");
    *server.refresh.lock().unwrap() = refresh_token.clone();
    let lasts = match refresh {
        true => 3600,
        false => server.lasts.load(Ordering::SeqCst),
    };
    let mut response = json!({"access_token": token, "token_type": "Bearer", "expires_in": lasts,
                              "refresh_token": refresh_token});
    if !refresh {
        let adds = server.adds.lock().unwrap().clone();
        response
            .as_object_mut()
            .unwrap()
            .extend(adds.as_object().unwrap().clone());
    }
    Json(response).into_response()
}

async fn revoke(
    State(server): State<SignInServer>,
    Path(at): Path<String>,
    headers: HeaderMap,
    Form(asked): Form<HashMap<String, String>>,
) {
    server
        .revoked
        .lock()
        .unwrap()
        .push(sent(at, &headers, asked));
}

/// The MCP server takes each message only with the token issued last,
/// and with `scoped`, no tool call. A sign-in server's probe of it and its
/// server card are public.
async fn takes_tokens(
    State(server): State<SignInServer>,
    request: Request,
    next: Next,
) -> Response {
    if request.uri().path() != "/mcp" || request.method() != Method::POST {
        return next.run(request).await;
    }
    let given = request.headers().get(header::AUTHORIZATION);
    let given = given.and_then(|given| given.to_str().ok()?.strip_prefix("Bearer "));
    let given = given.unwrap_or_default().to_owned();
    server.sent.lock().unwrap().push(given.clone());
    if Some(given) != *server.issued.lock().unwrap() {
        return (
            StatusCode::UNAUTHORIZED,
            [(header::WWW_AUTHENTICATE, "Bearer")],
        )
            .into_response();
    }
    let (parts, body) = request.into_parts();
    let body = to_bytes(body, usize::MAX).await.unwrap();
    let calls = String::from_utf8_lossy(&body).contains("tools/call");
    if calls && server.scoped.load(Ordering::SeqCst) {
        let wants = r#"Bearer error="insufficient_scope", scope="write""#;
        return (StatusCode::FORBIDDEN, [(header::WWW_AUTHENTICATE, wants)]).into_response();
    }
    next.run(Request::from_parts(parts, Body::from(body))).await
}

/// Sign-ins to the servers of `catalog`, served on a port, to subs at
/// `public_url`, or where it is served; and their tokens.
struct Subs {
    url: String,
    sign_ins: Arc<SignIns>,
    tokens: Arc<SqliteTokens>,
    catalog: Arc<Manifest>,
    dir: TempDir,
}

impl Subs {
    async fn serve(catalog: Manifest, public_url: Option<&str>) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let tokens = SqliteTokens::open(dir.path().join("sessions.db"), &[3; 32]);
        let tokens = Arc::new(tokens.unwrap());
        let catalog = Arc::new(catalog);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let public_url = Url::parse(public_url.unwrap_or(&url)).unwrap();
        let return_to = Url::parse("https://app.example/done?tab=1").ok();
        let sign_ins = SignIns::new(
            catalog.clone(),
            tokens.clone(),
            &[3; 32],
            public_url,
            return_to,
        );
        let sign_ins = Arc::new(sign_ins);
        let router = sign_ins.router();
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        Self {
            url,
            sign_ins,
            tokens,
            catalog,
            dir,
        }
    }

    /// With `server` as `github`.
    async fn of(server: McpServer, public_url: Option<&str>) -> Self {
        let manifest = Manifest {
            mcp: [("github".to_owned(), server)].into(),
            ..Manifest::default()
        };
        Self::serve(manifest, public_url).await
    }

    /// Opens `link` on this server, as a browser would.
    async fn open(&self, link: &str) -> reqwest::Response {
        let link = Url::parse(link).unwrap();
        let at = format!(
            "{}{}?{}",
            self.url,
            link.path(),
            link.query().unwrap_or_default()
        );
        browser().get(at).send().await.unwrap()
    }

    /// Comes back from the sign-in server with `query`, and `cookie`.
    async fn back(&self, query: &str, cookie: Option<&str>) -> reqwest::Response {
        let back = browser().get(format!("{}/oauth/callback?{query}", self.url));
        let back = match cookie {
            Some(cookie) => back.header(header::COOKIE, format!("subs_sign_in={cookie}")),
            None => back,
        };
        back.send().await.unwrap()
    }

    /// Signs the session owner in to `github`, as the person would.
    async fn sign_in(&self) {
        assert_eq!(
            self.signs_in(&owner(), "code=c1").await.as_str(),
            "https://app.example/done?tab=1&server=github"
        );
    }

    /// Where `owner` is sent once the sign-in server sends them back with
    /// `back`.
    async fn signs_in(&self, owner: &Owner, back: &str) -> Url {
        let opened = self.open(&self.sign_ins.link(owner, "github", None)).await;
        let state = query(&location(&opened))["state"].clone();
        let back = format!("{back}&state={state}");
        location(&self.back(&back, Some(&state)).await)
    }

    /// The session owner's connection to `github`.
    async fn github(&self) -> Value {
        let sign_ins = Some(self.sign_ins.clone());
        let connections = Connections::new(self.catalog.clone(), 1 << 20, sign_ins).unwrap();
        connections
            .of(&owner())
            .await
            .unwrap()
            .remove("github")
            .unwrap()
    }
}

fn browser() -> reqwest::Client {
    reqwest::Client::builder()
        .redirect(Policy::none())
        .build()
        .unwrap()
}

fn location(response: &reqwest::Response) -> Url {
    Url::parse(response.headers()[header::LOCATION].to_str().unwrap()).unwrap()
}

fn query(url: &Url) -> HashMap<String, String> {
    url.query_pairs().into_owned().collect()
}

/// An unsigned OpenID ID token with `claims`.
fn id_token(claims: Value) -> String {
    let part = |value: Value| URL_SAFE_NO_PAD.encode(value.to_string());
    format!("{}.{}.sig", part(json!({"alg": "none"})), part(claims))
}

/// A host whose sessions' default agent uses `server` as `github`, whose
/// owners sign in through the `Subs` it gives, with a model that answers
/// `answers`.
async fn signing_host(server: &SignInServer, answers: Vec<Answer>) -> (Subs, Arc<Host>, Provider) {
    let provider = serve(answers).await;
    let default = Agent {
        mcp: Some(vec!["github".into()]),
        ..agent("claude-opus-5-5")
    };
    let servers = vec![("github", server.mcp())];
    let catalog = manifest(&provider.url, vec![("default", default)], servers);
    let subs = Subs::serve(catalog, None).await;
    let host = host_signing(subs.dir.path(), subs.catalog.clone(), subs.sign_ins.clone());
    (subs, host, provider)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_link_signs_its_owner_in_and_the_tokens_are_kept_for_them() {
    let server = SignInServer::serve(false).await;
    let subs = Subs::of(server.mcp(), None).await;
    let link = subs.sign_ins.link(&owner(), "github", None);

    let opened = subs.open(&link).await;
    let to = location(&opened);
    let asked = query(&to);
    let state = &asked["state"];
    let cookie = opened.headers()[header::SET_COOKIE].to_str().unwrap();
    let iss = format!("{}/as", server.url);
    let back = subs
        .back(&format!("code=c1&state={state}&iss={iss}"), Some(state))
        .await;
    let again = subs
        .back(&format!("code=c1&state={state}"), Some(state))
        .await;

    assert!(link.starts_with(&format!("{}/connect/github?t=", subs.url)));
    assert_eq!(opened.status(), StatusCode::SEE_OTHER);
    assert_eq!(
        to.as_str().split('?').next(),
        Some(format!("{iss}/authorize").as_str())
    );
    assert_eq!(asked["client_id"], "registered");
    assert_eq!(
        asked["redirect_uri"],
        format!("{}/oauth/callback", subs.url)
    );
    assert_eq!(asked["resource"], format!("{}/mcp", server.url));
    let scope = (
        asked["scope"].as_str(),
        asked["code_challenge_method"].as_str(),
    );
    assert_eq!(scope, ("read openid", "S256"));
    let set =
        format!("subs_sign_in={state}; Path=/oauth/callback; Max-Age=600; HttpOnly; SameSite=Lax");
    assert_eq!(cookie, set);
    let registered = server.registered.lock().unwrap()[0]["redirect_uris"].clone();
    assert_eq!(registered, json!([asked["redirect_uri"]]));
    assert_eq!(back.status(), StatusCode::SEE_OTHER);
    assert_eq!(
        location(&back).as_str(),
        "https://app.example/done?tab=1&server=github"
    );
    let exchanged = server.exchanged();
    let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(&exchanged[0]["code_verifier"]));
    assert_eq!(challenge, asked["code_challenge"]);
    assert_eq!(exchanged[0]["code"], "c1");
    assert_eq!(exchanged[0]["resource"], asked["resource"]);
    assert_eq!(again.status(), StatusCode::BAD_REQUEST);
    assert_eq!(exchanged.len(), 1);
    let kept = subs.tokens.get(&owner(), "github").await.unwrap().unwrap();
    assert_eq!(
        kept["login"]["credentials"]["token_response"]["access_token"],
        "at-1"
    );
    assert_eq!(kept["registered"]["client_id"], "registered");

    let github = subs.github().await;
    let fields = (&github["auth"], &github["scopes"], &github["refreshable"]);
    assert_eq!(
        fields,
        (&json!("oauth"), &json!(["read", "openid"]), &json!(true))
    );
    let connected = github["connected_at"].as_u64().unwrap();
    assert_eq!(
        github["expires_at"].as_u64().unwrap() / 1000,
        connected / 1000 + 3600
    );
    let link = format!("{}/connect/github?t=", subs.url);
    assert!(github["connect"].as_str().unwrap().starts_with(&link));
    assert!(!github.to_string().contains("at-1") && !github.to_string().contains("rt-1"));
    assert_eq!(github.get("account"), None);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_link_that_was_changed_or_names_another_server_and_a_callback_from_another_browser_are_refused()
 {
    let server = SignInServer::serve(false).await;
    let subs = Subs::of(server.mcp(), None).await;
    let link = subs.sign_ins.link(&owner(), "github", None);
    let bo = Owner {
        id: "bo".into(),
        ..owner()
    };
    let other = subs.sign_ins.link(&bo, "github", None);
    let end = if link.ends_with('A') { "BB" } else { "AA" };
    let changed = format!("{}{end}", &link[..link.len() - 2]);
    let (claims, tag) = (
        link.rsplit_once('.').unwrap().0,
        other.rsplit_once('.').unwrap().1,
    );
    let spliced = format!("{claims}.{tag}");

    let refused = [
        subs.open(&changed).await.status(),
        subs.open(&spliced).await.status(),
        subs.open(&link.replace("/connect/github", "/connect/gmail"))
            .await
            .status(),
    ];
    let state = query(&location(&subs.open(&link).await))["state"].clone();
    let elsewhere = subs
        .back(&format!("code=c1&state={state}"), None)
        .await
        .status();
    let after = subs
        .back(&format!("code=c1&state={state}"), Some(&state))
        .await
        .status();
    let denied = query(&location(&subs.open(&link).await))["state"].clone();
    let denied = subs
        .back(
            &format!("error=access_denied&state={denied}"),
            Some(&denied),
        )
        .await;

    assert_eq!(refused, [StatusCode::FORBIDDEN; 3]);
    assert_eq!(
        (elsewhere, after),
        (StatusCode::BAD_REQUEST, StatusCode::BAD_REQUEST)
    );
    let denied = location(&denied);
    assert_eq!(
        denied.as_str(),
        "https://app.example/done?tab=1&server=github&error=access_denied"
    );
    assert!(server.exchanged().is_empty());
    let kept = subs.tokens.get(&owner(), "github").await.unwrap().unwrap();
    assert_eq!(kept.get("login"), None);
    assert_eq!(server.registered.lock().unwrap().len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_sign_in_is_shown_until_one_succeeds_and_leaves_a_working_one_alone() {
    let server = SignInServer::serve(false).await;
    let subs = Subs::of(server.mcp(), None).await;

    subs.signs_in(&owner(), "error=access_denied").await;
    let denied = subs.github().await;
    subs.sign_in().await;
    let signed_in = subs.github().await;
    subs.signs_in(&owner(), "error=access_denied").await;
    let denied_again = subs.github().await;

    assert_eq!(denied["failed_sign_in"]["error"], "access_denied");
    assert!(denied["failed_sign_in"]["at"].as_u64().is_some());
    assert_eq!(denied.get("connected_at"), None);
    assert_eq!(signed_in.get("failed_sign_in"), None);
    assert_eq!(denied_again["failed_sign_in"]["error"], "access_denied");
    assert_eq!(denied_again["connected_at"], signed_in["connected_at"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn subs_signs_in_as_the_configured_app_else_by_its_metadata_document_else_registers() {
    let server = SignInServer::serve(true).await;
    let app = McpServer {
        oauth: Some(OAuthApp {
            client_id: "Iv1.app".into(),
            client_secret: None,
            secret: None,
        }),
        ..server.mcp()
    };
    let client_id = async |server: McpServer, public_url: Option<&str>| {
        let subs = Subs::of(server, public_url).await;
        let opened = subs
            .open(&subs.sign_ins.link(&owner(), "github", None))
            .await;
        (query(&location(&opened))["client_id"].clone(), subs)
    };

    let (configured, _) = client_id(app, Some("https://subs.example")).await;
    let (documented, subs) = client_id(server.mcp(), Some("https://subs.example")).await;
    let (registered, _) = client_id(server.mcp(), None).await;
    let document = browser()
        .get(format!("{}/oauth/client.json", subs.url))
        .send();
    let document: Value = document.await.unwrap().json().await.unwrap();

    assert_eq!(configured, "Iv1.app");
    assert_eq!(documented, "https://subs.example/oauth/client.json");
    assert_eq!(registered, "registered");
    assert_eq!(server.registered.lock().unwrap().len(), 1);
    assert_eq!(
        document,
        json!({"client_id": "https://subs.example/oauth/client.json", "client_name": "subs",
               "redirect_uris": ["https://subs.example/oauth/callback"],
               "grant_types": ["authorization_code", "refresh_token"], "response_types": ["code"],
               "token_endpoint_auth_method": "none", "application_type": "web"})
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_id_token_names_the_account_if_the_sign_in_server_issued_it_to_subs_and_it_is_live() {
    let server = SignInServer::serve(false).await;
    let subs = Subs::of(server.mcp(), None).await;
    let live = Time::now().0 / 1000 + 600;
    let claims = json!({"iss": format!("{}/as", server.url), "aud": ["registered"], "exp": live,
                        "sub": "u1", "name": "Ana", "email": "ana@acme.dev"});
    let account = async |change: Value| {
        let mut claims = claims.clone();
        claims
            .as_object_mut()
            .unwrap()
            .extend(change.as_object().unwrap().clone());
        *server.adds.lock().unwrap() = json!({"id_token": id_token(claims)});
        subs.sign_in().await;
        subs.github().await.get("account").cloned()
    };

    let named = account(json!({})).await;
    let elsewhere = account(json!({"iss": "https://evil.example"})).await;
    let not_ours = account(json!({"aud": "another-app"})).await;
    let expired = account(json!({"exp": live - 1200})).await;

    let ana = json!({"id": "u1", "name": "Ana", "email": "ana@acme.dev"});
    assert_eq!(named, Some(ana));
    assert_eq!((elsewhere, not_ours, expired), (None, None, None));
}

#[tokio::test(flavor = "multi_thread")]
async fn once_signed_in_a_server_is_listed_on_the_next_request_and_reached_with_a_refreshed_token()
{
    let server = SignInServer::serve(false).await;
    server.lasts.store(10, Ordering::SeqCst);
    let (subs, host, provider) = signing_host(&server, vec![answer("One."), answer("Two.")]).await;

    let mut updates = turn_in(&host, SESSION, "default", json!("One?")).await;
    assert_eq!(closed(&mut updates, BRANCH).await.0, Outcome::Ok);
    subs.sign_in().await;
    ask(&host, &mut updates, "two", "Two?").await;

    let sent = provider.sent();
    assert_eq!((tools(&sent[0]), tools(&sent[1])), (vec![], vec!["search"]));
    let grants = server
        .exchanged()
        .into_iter()
        .map(|asked| asked["grant_type"].clone());
    assert_eq!(
        grants.collect::<Vec<_>>(),
        ["authorization_code", "refresh_token"]
    );
    assert!(!server.sent().is_empty());
    assert!(server.sent().iter().all(|token| token == "at-2"));
    let github = subs.github().await;
    assert!(github["refreshed_at"].as_u64().unwrap() >= github["connected_at"].as_u64().unwrap());
    assert_eq!(github.get("error"), None);
    assert_eq!(github["scopes"], json!(["read", "openid"]));
}

#[tokio::test(flavor = "multi_thread")]
async fn connections_made_at_once_refresh_a_sign_in_once() {
    let server = SignInServer::serve(false).await;
    server.lasts.store(10, Ordering::SeqCst);
    let subs = Subs::of(server.mcp(), None).await;
    subs.sign_in().await;
    let (settings, alex) = (server.mcp(), owner());
    let client = || subs.sign_ins.client(&alex, "github", &settings);

    let (one, two) = tokio::join!(client(), client());
    let (one, two) = (one.unwrap(), two.unwrap());
    let fresh = tokio::join!(
        subs.sign_ins.fresh(&alex, "github", &one),
        subs.sign_ins.fresh(&alex, "github", &two),
    );

    assert_eq!(fresh, (Ok(()), Ok(())));
    let grants = server
        .exchanged()
        .into_iter()
        .map(|asked| asked["grant_type"].clone());
    assert_eq!(
        grants.collect::<Vec<_>>(),
        ["authorization_code", "refresh_token"]
    );
    assert_eq!(subs.github().await.get("error"), None);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_sign_in_that_cant_be_refreshed_is_kept_as_failed_and_its_server_left_out() {
    let server = SignInServer::serve(false).await;
    server.lasts.store(10, Ordering::SeqCst);
    server.refuses.store(true, Ordering::SeqCst);
    let answers = vec![answer("One."), answer("Two.")];
    let (subs, host, provider) = signing_host(&server, answers).await;
    subs.sign_in().await;

    let mut updates = turn_in(&host, SESSION, "default", json!("One?")).await;
    assert_eq!(closed(&mut updates, BRANCH).await.0, Outcome::Ok);
    let failed = subs.github().await;
    ask(&host, &mut updates, "two", "Two?").await;

    let sent = provider.sent();
    assert_eq!((tools(&sent[0]), tools(&sent[1])), (vec![], vec![]));
    assert_eq!(failed["error"], "refresh_rejected");
    assert!(failed["error_at"].as_u64().unwrap() >= failed["connected_at"].as_u64().unwrap());
    assert!(server.sent().is_empty());
    assert_eq!(server.exchanged().len(), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_server_that_wants_more_scopes_has_them_kept_and_the_next_sign_in_asks_for_them() {
    let server = SignInServer::serve(false).await;
    server.scoped.store(true, Ordering::SeqCst);
    let search = asks(&[tool_use(0, "t1", "search", json!({}))]);
    let (subs, host, _provider) = signing_host(&server, vec![search, answer("Done.")]).await;
    subs.sign_in().await;

    let mut updates = turn_in(&host, SESSION, "default", json!("Search?")).await;
    assert_eq!(closed(&mut updates, BRANCH).await.0, Outcome::Ok);
    let github = subs.github().await;
    let opened = subs
        .open(&subs.sign_ins.link(&owner(), "github", None))
        .await;

    assert_eq!(github["scopes"], json!(["read", "openid"]));
    assert_eq!(github["scopes_wanted"], json!(["read", "openid", "write"]));
    assert_eq!(query(&location(&opened))["scope"], "read openid write");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_sign_in_whose_token_the_server_revokes_is_kept_as_failed_and_its_server_left_out() {
    let server = SignInServer::serve(false).await;
    let answers = vec![answer("One."), answer("Two.")];
    let (subs, host, provider) = signing_host(&server, answers).await;
    subs.sign_in().await;
    *server.issued.lock().unwrap() = None;
    server.refuses.store(true, Ordering::SeqCst);

    let mut updates = turn_in(&host, SESSION, "default", json!("One?")).await;
    assert_eq!(closed(&mut updates, BRANCH).await.0, Outcome::Ok);
    let failed = subs.github().await;
    let tried = server.sent().len();
    ask(&host, &mut updates, "two", "Two?").await;

    let sent = provider.sent();
    assert_eq!((tools(&sent[0]), tools(&sent[1])), (vec![], vec![]));
    assert_eq!(failed["error"], "token_rejected");
    assert!(tried > 0 && server.sent().iter().all(|token| token == "at-1"));
    assert_eq!(server.sent().len(), tried);
    let grants = server
        .exchanged()
        .into_iter()
        .map(|asked| asked["grant_type"].clone());
    assert_eq!(
        grants.collect::<Vec<_>>(),
        ["authorization_code", "refresh_token"]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_tenant_reads_an_owners_connections_and_signs_it_out_and_an_owner_reaches_only_its_own() {
    let server = SignInServer::serve(false).await;
    let subs = Subs::of(server.mcp(), None).await;
    subs.sign_in().await;
    let connections = Connections::new(subs.catalog.clone(), 1 << 20, Some(subs.sign_ins.clone()));
    let routes = Arc::new(connections.unwrap()).router();
    let as_caller = async |caller: Caller| listen(routes.clone().layer(Extension(caller))).await;
    let tenant = as_caller(Caller::Tenant("tenant".into())).await;
    let alex = as_caller(Caller::Owner(owner())).await;
    let bo = as_caller(Caller::Owner(Owner {
        id: "bo".into(),
        ..owner()
    }))
    .await;
    let client = reqwest::Client::new();
    let get = async |url: String| {
        let response = client.get(url).send().await.unwrap();
        (response.status(), response.text().await.unwrap())
    };
    let github = |listed: &str| serde_json::from_str::<Value>(listed).unwrap()["github"].clone();

    let (read, listed) = get(format!("{tenant}/connections?owner=alex")).await;
    let (own, own_listed) = get(format!("{alex}/connections")).await;
    let unnamed = get(format!("{tenant}/connections")).await;
    let others = get(format!("{bo}/connections?owner=alex")).await.0;
    let refused = client
        .delete(format!("{bo}/connections/github?owner=alex"))
        .send();
    let refused = refused.await.unwrap().status();
    let kept = subs.tokens.get(&owner(), "github").await.unwrap().is_some();
    let out = client
        .delete(format!("{tenant}/connections/github?owner=alex"))
        .send();
    let out = out.await.unwrap().status();
    let (_, after) = get(format!("{tenant}/connections?owner=alex")).await;

    assert_eq!((read, own), (StatusCode::OK, StatusCode::OK));
    assert!(github(&listed)["connected_at"].is_u64());
    assert_eq!(
        github(&own_listed)["connected_at"],
        github(&listed)["connected_at"]
    );
    let unnamed_why = "name the owner, with ?owner=ID".to_owned();
    assert_eq!(unnamed, (StatusCode::BAD_REQUEST, unnamed_why));
    assert_eq!(
        (others, refused),
        (StatusCode::NOT_FOUND, StatusCode::NOT_FOUND)
    );
    assert!(kept);
    assert_eq!(out, StatusCode::NO_CONTENT);
    let kept = subs.tokens.get(&owner(), "github").await.unwrap().unwrap();
    let registered = &kept["registered"]["client_id"];
    assert_eq!(
        (kept.get("login"), registered),
        (None, &json!("registered"))
    );
    let revoked = HashMap::from([
        ("token".to_owned(), "rt-1".to_owned()),
        ("token_type_hint".into(), "refresh_token".into()),
        ("client_id".into(), "registered".into()),
        ("at".into(), "as".into()),
    ]);
    assert_eq!(*server.revoked.lock().unwrap(), [revoked]);
    let after = github(&after);
    assert_eq!(
        (after.get("connected_at"), &after["auth"]),
        (None, &json!("oauth"))
    );
    assert!(after["connect"].is_string());
}

#[tokio::test(flavor = "multi_thread")]
async fn once_signed_out_a_server_is_left_out_of_the_next_request() {
    let server = SignInServer::serve(false).await;
    let (subs, host, provider) = signing_host(&server, vec![answer("One."), answer("Two.")]).await;
    subs.sign_in().await;

    let mut updates = turn_in(&host, SESSION, "default", json!("One?")).await;
    assert_eq!(closed(&mut updates, BRANCH).await.0, Outcome::Ok);
    subs.sign_ins.sign_out(&owner(), "github").await.unwrap();
    let tried = server.sent().len();
    ask(&host, &mut updates, "two", "Two?").await;

    let sent = provider.sent();
    assert_eq!((tools(&sent[0]), tools(&sent[1])), (vec!["search"], vec![]));
    assert_eq!(server.sent().len(), tried);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_token_goes_to_no_sign_in_server_but_the_one_that_issued_it() {
    let server = SignInServer::serve(false).await;
    server.lasts.store(10, Ordering::SeqCst);
    let subs = Subs::of(server.mcp(), None).await;
    subs.sign_in().await;
    server.moved.store(true, Ordering::SeqCst);

    let refused = subs
        .sign_ins
        .client(&owner(), "github", &server.mcp())
        .await;
    let failed = subs.github().await;
    subs.sign_ins.sign_out(&owner(), "github").await.unwrap();

    let again = "server github needs its owner to sign in again";
    assert_eq!(refused.err().as_deref(), Some(again));
    assert_eq!(failed["error"], "issuer_changed");
    let sent_to = server
        .exchanged()
        .into_iter()
        .map(|asked| asked["at"].clone());
    assert_eq!(sent_to.collect::<Vec<_>>(), ["as"]);
    let kept = subs.tokens.get(&owner(), "github").await.unwrap().unwrap();
    assert_eq!(kept.get("login"), None);
    assert!(server.revoked.lock().unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn subs_registers_as_rfc_7591_has_it_and_authenticates_as_it_was_registered() {
    let server = SignInServer::serve(false).await;
    server.lasts.store(10, Ordering::SeqCst);
    let subs = Subs::of(server.mcp(), None).await;
    let signed = async |method: &str, id: &str| {
        let client = json!({"client_id": "c:1", "client_secret": "s/1", "client_secret_expires_at": 0,
                            "token_endpoint_auth_method": method});
        *server.registers.lock().unwrap() = (StatusCode::CREATED, client);
        let settings = server.mcp();
        let who = Owner {
            id: id.into(),
            ..owner()
        };
        subs.signs_in(&who, "code=c1").await;
        let client = subs.sign_ins.client(&who, "github", &settings);
        let client = client.await.unwrap();
        subs.sign_ins.fresh(&who, "github", &client).await.unwrap();
        let shown = subs.sign_ins.shown(&who, "github").await;
        let shown = serde_json::to_string(&shown).unwrap();
        subs.sign_ins.sign_out(&who, "github").await.unwrap();
        let exchanged = std::mem::take(&mut *server.exchanged.lock().unwrap());
        let revoked = std::mem::take(&mut *server.revoked.lock().unwrap());
        (exchanged, revoked, shown)
    };

    let (basic, basic_revoked, shown) = signed("client_secret_basic", "alex").await;
    let (post, post_revoked, _) = signed("client_secret_post", "bo").await;

    let asked = server.registered.lock().unwrap()[0].clone();
    assert_eq!(
        asked,
        json!({"redirect_uris": [format!("{}/oauth/callback", subs.url)],
               "token_endpoint_auth_method": "none",
               "grant_types": ["authorization_code", "refresh_token"], "response_types": ["code"],
               "client_name": "subs", "application_type": "native", "scope": "read openid"})
    );
    let basic_auth = format!("Basic {}", STANDARD.encode("c%3A1:s%2F1"));
    let grants = basic.iter().map(|asked| asked["grant_type"].as_str());
    assert_eq!(
        grants.collect::<Vec<_>>(),
        ["authorization_code", "refresh_token"]
    );
    for asked in basic.iter().chain(&basic_revoked) {
        assert_eq!(asked.get("authorization"), Some(&basic_auth));
        assert_eq!(asked.get("client_secret"), None);
    }
    assert_eq!((basic.len(), post.len(), post_revoked.len()), (2, 2, 1));
    for asked in post.iter().chain(&post_revoked) {
        assert_eq!(asked.get("authorization"), None);
        let app = (asked["client_id"].as_str(), asked["client_secret"].as_str());
        assert_eq!(app, ("c:1", "s/1"));
    }
    assert!(!shown.contains("s/1") && shown.contains("connected_at"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_registration_subs_cant_sign_in_with_is_refused_with_why() {
    let server = SignInServer::serve(false).await;
    let subs = Subs::of(server.mcp(), None).await;
    let refused = async |status: StatusCode, client: Value| {
        *server.registers.lock().unwrap() = (status, client);
        let opened = subs
            .open(&subs.sign_ins.link(&owner(), "github", None))
            .await;
        (opened.status(), opened.text().await.unwrap())
    };

    let said = [
        refused(
            StatusCode::BAD_REQUEST,
            json!({"error": "invalid_client_metadata", "error_description": "no native apps"}),
        )
        .await,
        refused(
            StatusCode::CREATED,
            json!({"redirect_uris": ["https://elsewhere.example/back"]}),
        )
        .await,
        refused(
            StatusCode::CREATED,
            json!({"grant_types": ["client_credentials"]}),
        )
        .await,
        refused(
            StatusCode::CREATED,
            json!({"token_endpoint_auth_method": "private_key_jwt"}),
        )
        .await,
        refused(
            StatusCode::CREATED,
            json!({"token_endpoint_auth_method": "client_secret_basic"}),
        )
        .await,
    ];

    let start = "could not start signing in to github: ";
    let unusable = format!("{start}it registered subs as an app that can't sign in");
    let jwt = format!("{start}it registered subs to authenticate by private_key_jwt");
    let no_secret = format!("{start}it registered subs to authenticate by client_secret_basic");
    let why = format!(
        "{start}registration answered 400 Bad Request, invalid_client_metadata: no native apps"
    );
    assert_eq!(
        said.map(|(status, said)| (status.as_u16(), said)),
        [
            (502, why),
            (502, unusable.clone()),
            (502, unusable),
            (502, jwt),
            (502, no_secret),
        ]
    );
    assert!(server.exchanged().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_sign_in_whose_registered_secret_has_expired_is_kept_as_failed() {
    let server = SignInServer::serve(false).await;
    server.lasts.store(10, Ordering::SeqCst);
    let client = json!({"client_secret": "s1", "client_secret_expires_at": 1,
                        "token_endpoint_auth_method": "client_secret_basic"});
    *server.registers.lock().unwrap() = (StatusCode::CREATED, client);
    let subs = Subs::of(server.mcp(), None).await;
    subs.sign_in().await;
    server.refuses_client.store(true, Ordering::SeqCst);

    let (settings, alex) = (server.mcp(), owner());
    let client = subs.sign_ins.client(&alex, "github", &settings);
    let client = client.await.unwrap();
    let refused = subs.sign_ins.fresh(&owner(), "github", &client).await;

    let again = "server github needs its owner to sign in again";
    assert_eq!(refused.err().as_deref(), Some(again));
    assert_eq!(subs.github().await["error"], "client_expired");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_owner_signs_in_again_as_the_app_registered_for_them_while_it_serves_even_signed_out() {
    let server = SignInServer::serve(false).await;
    let subs = Subs::of(server.mcp(), None).await;
    let bo = Owner {
        id: "bo".into(),
        ..owner()
    };
    let failed = "https://app.example/done?tab=1&server=github&error=";
    let mut registrations = Vec::new();
    let mut counted = || registrations.push(server.registered.lock().unwrap().len());

    subs.sign_in().await;
    subs.sign_in().await;
    counted();
    subs.signs_in(&bo, "code=c1").await;
    counted();
    subs.sign_ins.want(&owner(), "github", "write").await;
    subs.sign_in().await;
    counted();
    server.refuses_client.store(true, Ordering::SeqCst);
    let refused = subs.signs_in(&owner(), "code=c1").await;
    server.refuses_client.store(false, Ordering::SeqCst);
    subs.sign_in().await;
    counted();
    let unauthorized = subs.signs_in(&owner(), "error=unauthorized_client").await;
    subs.sign_in().await;
    counted();
    let denied = subs.signs_in(&owner(), "error=access_denied").await;
    subs.sign_in().await;
    counted();
    subs.sign_ins.sign_out(&owner(), "github").await.unwrap();
    subs.sign_in().await;
    counted();

    assert_eq!(registrations, [1, 2, 3, 4, 5, 5, 5]);
    assert_eq!(refused.as_str(), format!("{failed}sign_in_failed"));
    assert_eq!(
        unauthorized.as_str(),
        format!("{failed}unauthorized_client")
    );
    assert_eq!(denied.as_str(), format!("{failed}access_denied"));
    let asked = server.registered.lock().unwrap()[2]["scope"].clone();
    assert_eq!(asked, "read openid write");
}
