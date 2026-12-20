mod support;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use actor_host::{Owner, SqliteTokens, Tokens};
use axum::extract::{Form, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::routing::{get, post};
use axum::{Json, Router};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use reqwest::Url;
use reqwest::redirect::Policy;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use substructure_agent::{Connections, Manifest, McpServer, OAuthApp, SignIns};
use support::listen;
use tempfile::TempDir;
use tokio::net::TcpListener;

/// An MCP server at `{url}/mcp` whose sign-in server is `{url}/as`, and
/// what that was sent.
#[derive(Clone, Default)]
struct SignInServer {
    url: String,
    registered: Arc<Mutex<Vec<Value>>>,
    exchanged: Arc<Mutex<Vec<HashMap<String, String>>>>,
}

impl SignInServer {
    /// Takes Client ID Metadata Documents if `cimd`.
    async fn serve(cimd: bool) -> Self {
        let mut server = Self::default();
        let host =
            |headers: &HeaderMap| format!("http://{}", headers[header::HOST].to_str().unwrap());
        let resource = move |headers: HeaderMap| async move {
            let host = host(&headers);
            Json(
                json!({"resource": format!("{host}/mcp"), "authorization_servers": [format!("{host}/as")],
                        "scopes_supported": ["read"]}),
            )
        };
        let metadata = move |headers: HeaderMap| async move {
            let host = host(&headers);
            Json(json!({"issuer": format!("{host}/as"),
                "authorization_endpoint": format!("{host}/as/authorize"),
                "token_endpoint": format!("{host}/as/token"),
                "registration_endpoint": format!("{host}/as/register"),
                "response_types_supported": ["code"], "code_challenge_methods_supported": ["S256"],
                "client_id_metadata_document_supported": cimd}))
        };
        let register = |State(server): State<SignInServer>, Json(asked): Json<Value>| async move {
            server.registered.lock().unwrap().push(asked.clone());
            Json(json!({"client_id": "registered", "redirect_uris": asked["redirect_uris"]}))
        };
        let token = |State(server): State<SignInServer>,
                     Form(asked): Form<HashMap<String, String>>| async move {
            server.exchanged.lock().unwrap().push(asked);
            Json(
                json!({"access_token": "at-1", "token_type": "Bearer", "expires_in": 3600,
                        "refresh_token": "rt-1"}),
            )
        };
        let app = Router::new()
            .route("/.well-known/oauth-protected-resource/mcp", get(resource))
            .route("/.well-known/oauth-authorization-server/as", get(metadata))
            .route("/as/register", post(register))
            .route("/as/token", post(token))
            .with_state(server.clone());
        server.url = listen(app).await;
        server
    }

    fn exchanged(&self) -> Vec<HashMap<String, String>> {
        self.exchanged.lock().unwrap().clone()
    }
}

/// Sign-ins to `server` as `github`, served on a port, to subs at
/// `public_url`, or where it is served; and their tokens.
struct Subs {
    url: String,
    sign_ins: Arc<SignIns>,
    tokens: Arc<SqliteTokens>,
    catalog: Arc<Manifest>,
    _dir: TempDir,
}

impl Subs {
    async fn serve(server: McpServer, public_url: Option<&str>) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let tokens = Arc::new(SqliteTokens::open(dir.path().join("s.db"), &[3; 32]).unwrap());
        let manifest = Manifest {
            mcp: [("github".to_owned(), server)].into(),
            ..Manifest::default()
        };
        let catalog = Arc::new(manifest);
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
            _dir: dir,
        }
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
}

fn browser() -> reqwest::Client {
    reqwest::Client::builder()
        .redirect(Policy::none())
        .build()
        .unwrap()
}

fn ana() -> Owner {
    Owner {
        tenant: "acme".into(),
        id: "ana".into(),
    }
}

fn location(response: &reqwest::Response) -> Url {
    Url::parse(response.headers()[header::LOCATION].to_str().unwrap()).unwrap()
}

fn query(url: &Url) -> HashMap<String, String> {
    url.query_pairs().into_owned().collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_link_signs_its_owner_in_and_the_tokens_are_kept_for_them() {
    let server = SignInServer::serve(false).await;
    let subs = Subs::serve(McpServer::new(&format!("{}/mcp", server.url)), None).await;
    let link = subs.sign_ins.link(&ana(), "github");

    let opened = subs.open(&link).await;
    let to = location(&opened);
    let asked = query(&to);
    let state = &asked["state"];
    let cookie = opened.headers()[header::SET_COOKIE].to_str().unwrap();
    let back = subs
        .back(
            &format!("code=c1&state={state}&iss={}/as", server.url),
            Some(state),
        )
        .await;
    let again = subs
        .back(&format!("code=c1&state={state}"), Some(state))
        .await;

    assert!(link.starts_with(&format!("{}/connect/github?t=", subs.url)));
    assert_eq!(opened.status(), StatusCode::SEE_OTHER);
    assert_eq!(
        to.as_str().split('?').next(),
        Some(format!("{}/as/authorize", server.url).as_str())
    );
    assert_eq!(asked["client_id"], "registered");
    assert_eq!(
        asked["redirect_uri"],
        format!("{}/oauth/callback", subs.url)
    );
    assert_eq!(asked["resource"], format!("{}/mcp", server.url));
    assert_eq!(
        (
            asked["scope"].as_str(),
            asked["code_challenge_method"].as_str()
        ),
        ("read", "S256")
    );
    let set =
        format!("subs_sign_in={state}; Path=/oauth/callback; Max-Age=600; HttpOnly; SameSite=Lax");
    assert_eq!(cookie, set);
    assert_eq!(
        server.registered.lock().unwrap()[0]["redirect_uris"],
        json!([asked["redirect_uri"]])
    );
    assert_eq!(back.status(), StatusCode::SEE_OTHER);
    assert_eq!(
        location(&back).as_str(),
        "https://app.example/done?tab=1&server=github"
    );
    let exchanged = server.exchanged();
    let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(&exchanged[0]["code_verifier"]));
    assert_eq!(challenge, asked["code_challenge"]);
    assert_eq!(
        (
            exchanged[0]["code"].as_str(),
            exchanged[0]["resource"].as_str()
        ),
        ("c1", asked["resource"].as_str())
    );
    assert_eq!(again.status(), StatusCode::BAD_REQUEST);
    assert_eq!(exchanged.len(), 1);
    let kept = subs.tokens.get(&ana(), "github").await.unwrap().unwrap();
    assert_eq!(
        kept["credentials"]["token_response"]["access_token"],
        "at-1"
    );

    let connections =
        Connections::new(subs.catalog.clone(), 1 << 20, Some(subs.sign_ins.clone())).unwrap();
    let github = connections
        .of(&ana())
        .await
        .unwrap()
        .remove("github")
        .unwrap();
    assert_eq!(
        (&github["auth"], &github["scopes"], &github["refreshable"]),
        (&json!("oauth"), &json!(["read"]), &json!(true))
    );
    let connected = github["connected_at"].as_u64().unwrap();
    assert_eq!(
        github["expires_at"].as_u64().unwrap() / 1000,
        connected / 1000 + 3600
    );
    assert!(
        github["connect"]
            .as_str()
            .unwrap()
            .starts_with(&format!("{}/connect/github?t=", subs.url))
    );
    assert!(!github.to_string().contains("at-1") && !github.to_string().contains("rt-1"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_link_that_was_changed_or_names_another_server_and_a_callback_from_another_browser_are_refused()
 {
    let server = SignInServer::serve(false).await;
    let subs = Subs::serve(McpServer::new(&format!("{}/mcp", server.url)), None).await;
    let link = subs.sign_ins.link(&ana(), "github");
    let other = subs.sign_ins.link(
        &Owner {
            id: "bo".into(),
            ..ana()
        },
        "github",
    );
    let changed = format!(
        "{}{}",
        &link[..link.len() - 2],
        if link.ends_with('A') { "BB" } else { "AA" }
    );
    let spliced = format!(
        "{}.{}",
        link.rsplit_once('.').unwrap().0,
        other.rsplit_once('.').unwrap().1
    );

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
    assert_eq!(
        location(&denied).as_str(),
        "https://app.example/done?tab=1&server=github&error=access_denied"
    );
    assert!(server.exchanged().is_empty());
    assert_eq!(subs.tokens.get(&ana(), "github").await.unwrap(), None);
}

#[tokio::test(flavor = "multi_thread")]
async fn subs_signs_in_as_the_configured_app_else_by_its_metadata_document_else_registers() {
    let server = SignInServer::serve(true).await;
    let mcp = McpServer::new(&format!("{}/mcp", server.url));
    let app = McpServer {
        oauth: Some(OAuthApp {
            client_id: "Iv1.app".into(),
            client_secret: None,
            secret: None,
        }),
        ..mcp.clone()
    };
    let client_id = async |server: McpServer, public_url: Option<&str>| {
        let subs = Subs::serve(server, public_url).await;
        let opened = subs.open(&subs.sign_ins.link(&ana(), "github")).await;
        (query(&location(&opened))["client_id"].clone(), subs)
    };

    let (configured, _) = client_id(app, Some("https://subs.example")).await;
    let (documented, subs) = client_id(mcp.clone(), Some("https://subs.example")).await;
    let (registered, _) = client_id(mcp, None).await;
    let document: Value = browser()
        .get(format!("{}/oauth/client.json", subs.url))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();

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
