mod support;

use std::collections::HashMap;
use std::future::pending;
use std::path::Path;
use std::sync::{Arc, Mutex};

use axum::extract::{Form, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::routing::{get, post};
use axum::{Json, Router};
use base64::Engine;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use reqwest::redirect::Policy;
use reqwest::{Client, Response};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use subs::{Config, serve};
use support::servers;
use tempfile::{TempDir, tempdir};
use tokio::net::TcpListener;
use url::Url;

const CLAUDE: &str = "https://claude.example/callback";
const VERIFIER: &str = "a-verifier-of-43-characters-or-more-as-pkce-says";

/// An OpenID provider, which says a person is who `claims` says.
#[derive(Clone)]
struct Provider {
    url: String,
    claims: Arc<Mutex<Value>>,
    exchanged: Arc<Mutex<Vec<HashMap<String, String>>>>,
}

impl Provider {
    async fn serve() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let provider = Self {
            url: format!("http://{}", listener.local_addr().unwrap()),
            claims: Arc::new(Mutex::new(
                json!({"email": "Ana@acme.dev", "email_verified": true}),
            )),
            exchanged: Arc::default(),
        };
        let configuration = |State(provider): State<Provider>| async move {
            let url = provider.url;
            Json(
                json!({"issuer": url, "authorization_endpoint": format!("{url}/authorize"),
                        "token_endpoint": format!("{url}/token"),
                        "token_endpoint_auth_methods_supported": ["client_secret_post"]}),
            )
        };
        // The code is the nonce, so the token is for the login that asked.
        let token = |State(provider): State<Provider>,
                     Form(form): Form<HashMap<String, String>>| async move {
            let mut claims = json!({"iss": provider.url, "aud": "subs-id", "sub": "1",
                                    "nonce": form["code"], "exp": 32_503_680_000_u64});
            let says = provider.claims.lock().unwrap().clone();
            let all = claims.as_object_mut().unwrap();
            all.extend(says.as_object().unwrap().clone());
            provider.exchanged.lock().unwrap().push(form);
            let claims = URL_SAFE_NO_PAD.encode(claims.to_string());
            Json(json!({"id_token": format!("e30.{claims}.sig")}))
        };
        let app = Router::new()
            .route("/.well-known/openid-configuration", get(configuration))
            .route("/token", post(token))
            .with_state(provider.clone());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        provider
    }

    fn says(&self, claims: Value) {
        *self.claims.lock().unwrap() = claims;
    }
}

/// A subs with toolset `shop`, of server `github` and volume `code`, and
/// toolset `other`, which Ana may log in to; and a client's browser.
struct Subs {
    url: String,
    provider: Provider,
    browser: Client,
    dir: TempDir,
}

fn browser() -> Client {
    Client::builder().redirect(Policy::none()).build().unwrap()
}

/// Serves `dir`'s sessions, for `allow` to log in to.
async fn start(dir: &Path, provider: &str, github: &str, allow: &str) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let text = format!(
        r#"database = "{database}"
port = 0
public_url = "{url}"
api_key = {{ env = "API_KEY" }}
token_key = {{ env = "TOKEN_KEY" }}

[login]
issuer = "{provider}"
client_id = "subs-id"
client_secret = {{ env = "SECRET" }}
allow = ["{allow}"]
redirect_uris = ["{CLAUDE}"]

[mcp.github]
url = "{github}/mcp"

[volume.code]
url = "http://127.0.0.1:9/{{ref}}"

[toolset.shop]
mcp = ["github"]
volumes = ["code"]

[toolset.other]
volumes = ["code"]
"#,
        database = dir.join("sessions.db").display()
    );
    let config = Config::parse(&text).unwrap();
    let env = |name: &str| {
        Some(match name {
            "TOKEN_KEY" => STANDARD.encode([5; 32]),
            "SECRET" => "provider-secret".into(),
            _ => "k1".into(),
        })
    };
    let (manifest, keys) = (config.manifest(env).unwrap(), config.keys(env).unwrap());
    tokio::spawn(
        async move { serve(&config, Arc::new(manifest), keys, listener, pending()).await },
    );
    url
}

fn query(url: &str) -> HashMap<String, String> {
    Url::parse(url)
        .unwrap()
        .query_pairs()
        .into_owned()
        .collect()
}

fn to(response: &Response) -> String {
    let to = &response.headers()[header::LOCATION];
    to.to_str().unwrap().to_owned()
}

fn cookie(response: &Response) -> String {
    let cookie = response.headers()[header::SET_COOKIE].to_str().unwrap();
    cookie.split(';').next().unwrap().to_owned()
}

impl Subs {
    async fn new() -> Self {
        let (dir, provider) = (tempdir().unwrap(), Provider::serve().await);
        let github = servers().await;
        let url = start(dir.path(), &provider.url, &github, "ana@ACME.dev").await;
        Self {
            url,
            provider,
            browser: browser(),
            dir,
        }
    }

    fn at(&self, toolset: &str) -> String {
        format!("{}/toolsets/{toolset}/mcp", self.url)
    }

    async fn register(&self, uri: &str) -> Response {
        let asked = json!({"client_name": "<b>Claude</b>", "redirect_uris": [uri]});
        let request = self.browser.post(format!("{}/login/register", self.url));
        request.json(&asked).send().await.unwrap()
    }

    async fn client(&self, uri: &str) -> String {
        let client: Value = self.register(uri).await.json().await.unwrap();
        client["client_id"].as_str().unwrap().to_owned()
    }

    async fn authorize(&self, client: &str, uri: &str, toolset: &str) -> Response {
        let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(VERIFIER));
        let resource = self.at(toolset);
        let query = [
            ("client_id", client),
            ("redirect_uri", uri),
            ("response_type", "code"),
            ("code_challenge", &challenge),
            ("code_challenge_method", "S256"),
            ("resource", &resource),
            ("state", "s&1"),
        ];
        let at = format!("{}/login/authorize", self.url);
        let at = Url::parse_with_params(&at, query).unwrap();
        self.browser.get(at).send().await.unwrap()
    }

    /// Where the provider sends the person `asked` asks about.
    fn answered(&self, asked: &Response) -> String {
        let asked = query(&to(asked));
        let mut back = Url::parse(&asked["redirect_uri"]).unwrap();
        back.query_pairs_mut()
            .append_pair("code", &asked["nonce"])
            .append_pair("state", &asked["state"]);
        back.into()
    }

    async fn open(&self, url: &str, cookie: &str) -> Response {
        let request = self.browser.get(url).header(header::COOKIE, cookie);
        request.send().await.unwrap()
    }

    /// The page of a login of the client at `uri` to `shop`, and the cookie
    /// of the browser it is in.
    async fn page(&self, client: &str, uri: &str) -> (String, String) {
        let asked = self.authorize(client, uri, "shop").await;
        let cookie = cookie(&asked);
        let answered = self.open(&self.answered(&asked), &cookie).await;
        assert_eq!(answered.status(), StatusCode::SEE_OTHER);
        (to(&answered), cookie)
    }

    /// Where the client is sent once the person lets it in.
    async fn allow(&self, page: &str, cookie: &str) -> Response {
        let request = self.browser.post(page).header(header::COOKIE, cookie);
        request.send().await.unwrap()
    }

    async fn token(&self, form: &[(&str, &str)]) -> (StatusCode, Value) {
        let request = self.browser.post(format!("{}/login/token", self.url));
        let answer = request.form(form).send().await.unwrap();
        (answer.status(), answer.json().await.unwrap())
    }

    async fn exchange(&self, client: &str, code: &str, verifier: &str) -> (StatusCode, Value) {
        self.token(&[
            ("grant_type", "authorization_code"),
            ("client_id", client),
            ("code", code),
            ("redirect_uri", CLAUDE),
            ("code_verifier", verifier),
        ])
        .await
    }

    async fn refresh(&self, client: &str, token: &str) -> (StatusCode, Value) {
        self.token(&[
            ("grant_type", "refresh_token"),
            ("client_id", client),
            ("refresh_token", token),
        ])
        .await
    }

    /// A client, a code it may use, and the tokens Ana's login gives it.
    async fn log_in(&self) -> (String, Value) {
        let client = self.client(CLAUDE).await;
        let (page, cookie) = self.page(&client, CLAUDE).await;
        let back = query(&to(&self.allow(&page, &cookie).await));
        let (status, tokens) = self.exchange(&client, &back["code"], VERIFIER).await;
        assert_eq!(status, StatusCode::OK, "{tokens}");
        (client, tokens)
    }

    async fn ask(&self, url: &str, token: &str, method: &str, params: Value) -> Response {
        let asked = json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params});
        let request = self.browser.post(url).bearer_auth(token).json(&asked);
        let accept = "application/json, text/event-stream";
        request.header(header::ACCEPT, accept).send().await.unwrap()
    }

    async fn list(&self, toolset: &str, token: &str) -> StatusCode {
        let url = self.at(toolset);
        let list = self.ask(&url, token, "tools/list", json!({}));
        list.await.status()
    }
}

fn text(token: &Value) -> &str {
    token.as_str().unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_client_learns_where_to_log_in_from_a_toolset_that_refuses_it() {
    let subs = Subs::new().await;
    let read = async |url: &str| -> Value {
        let read = subs.browser.get(url).send().await.unwrap();
        read.json().await.unwrap()
    };

    let refused = subs.browser.post(subs.at("shop")).send().await.unwrap();
    let asks = refused.headers()[header::WWW_AUTHENTICATE]
        .to_str()
        .unwrap();
    let at = asks.split('"').nth(1).unwrap();
    let resource = read(at).await;
    let issuer = resource["authorization_servers"][0].as_str().unwrap();
    let server = read(&format!("{issuer}/.well-known/oauth-authorization-server")).await;

    assert_eq!(refused.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(resource["resource"], subs.at("shop"));
    assert_eq!(server["issuer"], issuer);
    assert_eq!(server["code_challenge_methods_supported"], json!(["S256"]));
    for (endpoint, path) in [
        ("authorization_endpoint", "authorize"),
        ("token_endpoint", "token"),
        ("registration_endpoint", "register"),
    ] {
        assert_eq!(server[endpoint], format!("{}/login/{path}", subs.url));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_person_who_logs_in_is_an_owner_and_reaches_that_toolset_alone() {
    let subs = Subs::new().await;
    let client = subs.client(CLAUDE).await;

    let (page, cookie) = subs.page(&client, CLAUDE).await;
    let shown = subs.open(&page, &cookie).await.text().await.unwrap();
    let back = subs.allow(&page, &cookie).await;
    let sent = query(&to(&back));
    let (status, tokens) = subs.exchange(&client, &sent["code"], VERIFIER).await;
    let token = text(&tokens["access_token"]);

    assert!(shown.contains("&lt;b&gt;Claude&lt;/b&gt;") && !shown.contains("<b>"));
    assert!(shown.contains("ana@acme.dev") && shown.contains("claude.example"));
    assert!(to(&back).starts_with(CLAUDE));
    assert_eq!((&*sent["state"], &sent["iss"]), ("s&1", &subs.url));
    assert_eq!(status, StatusCode::OK);
    let exchanged = subs.provider.exchanged.lock().unwrap()[0].clone();
    assert_eq!(exchanged["client_secret"], "provider-secret");

    assert_eq!(subs.list("shop", token).await, StatusCode::OK);
    assert_eq!(subs.list("shop", "k1").await, StatusCode::BAD_REQUEST);
    assert_eq!(subs.list("other", token).await, StatusCode::UNAUTHORIZED);
    let refresh = text(&tokens["refresh_token"]);
    assert_eq!(subs.list("shop", refresh).await, StatusCode::UNAUTHORIZED);
    let posing = format!("{}?owner=bo@acme.dev", subs.at("shop"));
    let posing = subs.ask(&posing, token, "tools/list", json!({})).await;
    assert_eq!(posing.status(), StatusCode::NOT_FOUND);

    let asked = json!({"name": "file_list", "arguments": {"volume": "code", "ref": "main"}});
    let called = subs.ask(&subs.at("shop"), token, "tools/call", asked).await;
    called.text().await.unwrap();
    let sessions = async |key: &str| {
        let sessions = subs.browser.get(format!("{}/sessions", subs.url));
        sessions.bearer_auth(key).send().await.unwrap()
    };
    assert_eq!(sessions(token).await.status(), StatusCode::UNAUTHORIZED);
    let kept: Value = sessions("k1").await.json().await.unwrap();
    assert!(
        kept.to_string().contains("\"owner\":\"ana@acme.dev\""),
        "{kept}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_person_connects_their_accounts_on_the_way_in() {
    let subs = Subs::new().await;
    let client = subs.client(CLAUDE).await;
    let (page, cookie) = subs.page(&client, CLAUDE).await;
    let link = |shown: &str| {
        let link = shown.split("href=\"").nth(1)?.split('"').next()?;
        Some(link.to_owned())
    };

    let before = subs.open(&page, &cookie).await.text().await.unwrap();
    let started = subs.open(&link(&before).unwrap(), "").await;
    let asked = query(&to(&started));
    let callback = format!("{}?code=c1&state={}", asked["redirect_uri"], asked["state"]);
    let back = subs.open(&callback, &self::cookie(&started)).await;
    let after = subs.open(&to(&back), &cookie).await.text().await.unwrap();

    assert!(to(&back).starts_with(&page), "{}", to(&back));
    assert_eq!(link(&after), None, "{after}");
    assert!(after.contains("Connected"));
}

#[tokio::test(flavor = "multi_thread")]
async fn only_those_the_settings_allow_log_in_and_only_as_the_provider_says_they_are() {
    let subs = Subs::new().await;
    let client = subs.client(CLAUDE).await;
    let ana = json!({"email": "ana@acme.dev", "email_verified": true});
    let with = |claim: &str, value: Value| {
        let mut claims = ana.clone();
        claims[claim] = value;
        claims
    };

    for (claims, status) in [
        (with("email", json!("bo@acme.dev")), StatusCode::FORBIDDEN),
        (
            with("email_verified", json!(false)),
            StatusCode::BAD_GATEWAY,
        ),
        (with("nonce", json!("another")), StatusCode::BAD_GATEWAY),
        (with("aud", json!("another")), StatusCode::BAD_GATEWAY),
        (
            with("iss", json!("https://another")),
            StatusCode::BAD_GATEWAY,
        ),
        (with("exp", json!(1)), StatusCode::BAD_GATEWAY),
    ] {
        subs.provider.says(claims.clone());
        let asked = subs.authorize(&client, CLAUDE, "shop").await;
        let answered = subs.answered(&asked);
        let answered = subs.open(&answered, &cookie(&asked)).await;
        assert_eq!(answered.status(), status, "{claims}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_login_goes_on_only_in_the_browser_that_started_it() {
    let subs = Subs::new().await;
    let client = subs.client(CLAUDE).await;
    let asked = subs.authorize(&client, CLAUDE, "shop").await;
    let (page, _) = subs.page(&client, CLAUDE).await;

    let mut statuses = Vec::new();
    for other in ["", "subs_login=another"] {
        let answered = subs.open(&subs.answered(&asked), other).await;
        let shown = subs.open(&page, other).await;
        let allowed = subs.allow(&page, other).await;
        statuses.extend([answered.status(), shown.status(), allowed.status()]);
    }

    assert_eq!(statuses, [StatusCode::BAD_REQUEST; 6]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_client_gets_codes_only_where_the_settings_say_or_on_the_persons_machine() {
    let subs = Subs::new().await;
    for (uri, status) in [
        (CLAUDE, StatusCode::CREATED),
        ("http://localhost:1234/callback", StatusCode::CREATED),
        ("http://127.0.0.1/callback", StatusCode::CREATED),
        ("https://evil.example/callback", StatusCode::BAD_REQUEST),
        ("http://localhost@evil.example/", StatusCode::BAD_REQUEST),
        ("http://localhost.evil.example/", StatusCode::BAD_REQUEST),
        ("https://claude.example/callback/2", StatusCode::BAD_REQUEST),
        ("javascript:alert(1)", StatusCode::BAD_REQUEST),
    ] {
        assert_eq!(subs.register(uri).await.status(), status, "{uri}");
    }

    let local = subs.client("http://localhost:1234/callback").await;
    for (client, uri, taken) in [
        (&*local, "http://localhost:4321/callback", true),
        (&local, "http://localhost:4321/other", false),
        (&local, "http://127.0.0.1:1234/callback", false),
        (&local, CLAUDE, false),
        ("made-up", CLAUDE, false),
    ] {
        let asked = subs.authorize(client, uri, "shop").await;
        let status = asked.status();
        assert_eq!(status.is_redirection(), taken, "{uri} {status}");
    }
    let unknown = subs
        .authorize(&local, "http://localhost:1/callback", "none")
        .await;
    assert_eq!(query(&to(&unknown))["error"], "invalid_target");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_code_works_once_for_the_client_that_has_its_verifier() {
    let subs = Subs::new().await;
    let client = subs.client(CLAUDE).await;
    let other = subs.client("http://localhost/callback").await;
    let code = async || {
        let (page, cookie) = subs.page(&client, CLAUDE).await;
        let back = subs.allow(&page, &cookie).await;
        let again = subs.allow(&page, &cookie).await;
        assert_eq!(again.status(), StatusCode::BAD_REQUEST);
        query(&to(&back))["code"].clone()
    };
    let refused = |(status, said): (StatusCode, Value)| {
        assert_eq!(
            (status, &said["error"]),
            (StatusCode::BAD_REQUEST, &json!("invalid_grant"))
        );
    };

    refused(subs.exchange(&client, &code().await, "another").await);
    refused(subs.exchange(&other, &code().await, VERIFIER).await);
    let once = code().await;
    let (status, _) = subs.exchange(&client, &once, VERIFIER).await;
    assert_eq!(status, StatusCode::OK);
    refused(subs.exchange(&client, &once, VERIFIER).await);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_refresh_replaces_its_token_and_a_token_used_twice_ends_the_login() {
    let subs = Subs::new().await;
    let (client, first) = subs.log_in().await;
    let other = subs.client("http://localhost/callback").await;
    let first = text(&first["refresh_token"]);

    let (stolen, _) = subs.refresh(&other, first).await;
    let (status, second) = subs.refresh(&client, first).await;
    let second = text(&second["refresh_token"]);
    let (_, third) = subs.refresh(&client, second).await;
    let (reused, said) = subs.refresh(&client, first).await;
    let (ended, _) = subs.refresh(&client, text(&third["refresh_token"])).await;

    assert_eq!((stolen, status), (StatusCode::BAD_REQUEST, StatusCode::OK));
    assert_eq!(
        subs.list("shop", text(&third["access_token"])).await,
        StatusCode::OK
    );
    assert_eq!(
        (reused, &said["error"]),
        (StatusCode::BAD_REQUEST, &json!("invalid_grant"))
    );
    assert_eq!(ended, StatusCode::BAD_REQUEST);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_person_no_longer_allowed_is_out_at_once() {
    let subs = Subs::new().await;
    let (client, tokens) = subs.log_in().await;
    let (access, refresh) = (
        text(&tokens["access_token"]),
        text(&tokens["refresh_token"]),
    );
    let after = |allow: &'static str| {
        let (dir, provider) = (subs.dir.path(), &subs.provider);
        async move {
            Subs {
                url: start(dir, &provider.url, "http://127.0.0.1:9", allow).await,
                provider: provider.clone(),
                browser: browser(),
                dir: tempdir().unwrap(),
            }
        }
    };

    let still = after("ana@acme.dev").await;
    let gone = after("bo@acme.dev").await;

    assert_eq!(still.list("shop", access).await, StatusCode::OK);
    assert_eq!(gone.list("shop", access).await, StatusCode::UNAUTHORIZED);
    assert_eq!(
        gone.refresh(&client, refresh).await.0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(still.refresh(&client, refresh).await.0, StatusCode::OK);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_page_runs_no_script_and_is_in_no_frame() {
    let subs = Subs::new().await;
    let client = subs.client(CLAUDE).await;
    let (page, cookie) = subs.page(&client, CLAUDE).await;

    let shown = subs.open(&page, &cookie).await;

    let headers: &HeaderMap = shown.headers();
    let policy = headers[header::CONTENT_SECURITY_POLICY].to_str().unwrap();
    assert!(policy.contains("default-src 'none'") && policy.contains("frame-ancestors 'none'"));
    assert_eq!(headers[header::CACHE_CONTROL], "no-store");
}

/// Another subs is the client, through rmcp, which does as MCP says.
#[tokio::test(flavor = "multi_thread")]
async fn an_mcp_client_logs_in_with_nothing_but_the_toolsets_url() {
    let subs = Subs::new().await;
    let dir = tempdir().unwrap();
    let shop = format!("{}/toolsets/shop", subs.url);
    let client = start(dir.path(), &subs.provider.url, &shop, "bo@acme.dev").await;
    let connection = async || -> Value {
        let url = format!("{client}/connections?owner=bo");
        let read = subs
            .browser
            .get(url)
            .bearer_auth("k1")
            .send()
            .await
            .unwrap();
        read.json::<Value>().await.unwrap()["github"].clone()
    };

    let before = connection().await;
    let started = subs.open(text(&before["connect"]), "").await;
    let asked = subs.open(&to(&started), "").await;
    let ours = cookie(&asked);
    let answered = subs.open(&subs.answered(&asked), &ours).await;
    let allowed = subs.allow(&to(&answered), &ours).await;
    let done = subs.open(&to(&allowed), &cookie(&started)).await;

    assert_eq!(before["issuer"], subs.url);
    let said = done.text().await.unwrap();
    assert!(said.starts_with("Signed in to github"), "{said}");
    let after = connection().await;
    assert!(
        after["connected_at"].is_u64() && after["refreshable"] == true,
        "{after}"
    );
}
