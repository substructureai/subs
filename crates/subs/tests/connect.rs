use std::collections::HashMap;
use std::sync::Arc;

use axum::extract::Form;
use axum::http::{HeaderMap, header};
use axum::routing::{get, post};
use axum::{Json, Router};
use base64::Engine;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use reqwest::redirect::Policy;
use serde_json::{Value, json};
use std::future::pending;

use subs::{Config, connect, serve};
use tokio::net::TcpListener;
use url::Url;

/// An MCP server at `{url}/mcp` whose sign-in server is `{url}/as`, and
/// whose token response names Ana in an ID token; and a server `docs`
/// that takes no sign-in.
async fn servers() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let host = |headers: &HeaderMap| format!("http://{}", headers[header::HOST].to_str().unwrap());
    let resource = move |headers: HeaderMap| async move {
        let host = host(&headers);
        Json(
            json!({"resource": format!("{host}/mcp"), "authorization_servers": [format!("{host}/as")]}),
        )
    };
    let metadata = move |headers: HeaderMap| async move {
        let host = host(&headers);
        Json(json!({"issuer": format!("{host}/as"),
            "authorization_endpoint": format!("{host}/as/authorize"),
            "token_endpoint": format!("{host}/as/token"),
            "registration_endpoint": format!("{host}/as/register"),
            "response_types_supported": ["code"], "code_challenge_methods_supported": ["S256"]}))
    };
    let register = |Json(asked): Json<Value>| async move {
        Json(json!({"client_id": "registered", "redirect_uris": asked["redirect_uris"]}))
    };
    let issuer = format!("{url}/as");
    let token = move |Form(_): Form<HashMap<String, String>>| async move {
        let part = |value: Value| URL_SAFE_NO_PAD.encode(value.to_string());
        let exp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap();
        let claims = json!({"iss": issuer, "aud": "registered", "exp": exp.as_secs() + 600,
                            "sub": "u1", "email": "ana@acme.dev"});
        let id_token = format!("{}.{}.sig", part(json!({"alg": "none"})), part(claims));
        Json(
            json!({"access_token": "at-1", "token_type": "Bearer", "expires_in": 3600,
                    "refresh_token": "rt-1", "id_token": id_token}),
        )
    };
    let app = Router::new()
        .route("/.well-known/oauth-protected-resource/mcp", get(resource))
        .route("/.well-known/oauth-authorization-server/as", get(metadata))
        .route("/as/register", post(register))
        .route("/as/token", post(token));
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    url
}

/// A config in `dir` whose subs is at `public` with `github` at `url`
/// and `docs`, or with no `public_url` if not given; its keys are in
/// `TOKEN_KEY` and `API_KEY`.
fn config(dir: &std::path::Path, public: Option<&str>, url: &str) -> Config {
    let public = match public {
        Some(public) => format!(
            "public_url = \"{public}\"\ntoken_key = {{ env = \"TOKEN_KEY\" }}\n\
             api_key = {{ env = \"API_KEY\" }}\n"
        ),
        None => String::new(),
    };
    let text = format!(
        r#"database = "{database}"
port = 0
{public}
[llm.claude]
provider = "anthropic"

[agent.default]
llm = "claude"
model = "claude-opus-5-5"

[mcp.github]
url = "{url}/mcp"

[mcp.docs]
url = "http://127.0.0.1:9/mcp"
"#,
        database = dir.join("sessions.db").display()
    );
    Config::parse(&text).unwrap()
}

/// A subs serving `dir`'s sessions with `github` at `url`, and the config
/// a laptop has of it.
async fn served(dir: &std::path::Path, url: &str) -> Config {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let public = format!("http://{}", listener.local_addr().unwrap());
    let config = config(dir, Some(&public), url);
    let env = |name: &str| match name {
        "TOKEN_KEY" => Some(STANDARD.encode([5; 32])),
        _ => Some("k1".into()),
    };
    let (manifest, keys) = (config.manifest(env).unwrap(), config.keys(env).unwrap());
    tokio::spawn(
        async move { serve(&config, Arc::new(manifest), keys, listener, pending()).await },
    );
    self::config(dir, Some(&public), url)
}

/// Signs `owner` in to `name` with `api_key` alone, as a laptop that has
/// no other secret would, with the person answering the sign-in server
/// with `answer`, as a browser would.
async fn connected(
    config: &Config,
    api_key: &str,
    owner: &str,
    name: &str,
    answer: &str,
) -> Result<String, String> {
    let env = |name: &str| (name == "API_KEY").then(|| api_key.to_owned());
    let answer = answer.to_owned();
    let browse = move |link: &str| {
        let link = link.to_owned();
        tokio::spawn(async move {
            let browser = reqwest::Client::builder()
                .redirect(Policy::none())
                .build()
                .unwrap();
            let opened = browser.get(&link).send().await.unwrap();
            let to = Url::parse(opened.headers()[header::LOCATION].to_str().unwrap()).unwrap();
            let asked: HashMap<String, String> = to.query_pairs().into_owned().collect();
            let cookie = opened.headers()[header::SET_COOKIE].to_str().unwrap();
            let cookie = cookie.split(';').next().unwrap().to_owned();
            let back = format!(
                "{}?{answer}&state={}",
                asked["redirect_uri"], asked["state"]
            );
            browser
                .get(back)
                .header(header::COOKIE, cookie)
                .send()
                .await
                .unwrap();
        });
    };
    let connected = connect(config, env, owner, name, browse).await;
    connected.map_err(|error| error.to_string())
}

#[tokio::test(flavor = "multi_thread")]
async fn connect_signs_an_owner_in_through_the_subs_at_public_url_with_only_its_api_key_or_says_why_not()
 {
    let url = servers().await;
    let dir = tempfile::tempdir().unwrap();
    let config = served(dir.path(), &url).await;

    let denied = connected(&config, "k1", "ana", "github", "error=access_denied").await;
    let signed_in = connected(&config, "k1", "ana", "github", "code=c1").await;

    assert_eq!(
        denied,
        Err("could not sign in to github: access_denied".into())
    );
    assert_eq!(signed_in, Ok("Signed in to github as ana@acme.dev.".into()));
}

#[tokio::test(flavor = "multi_thread")]
async fn connect_refuses_a_wrong_key_a_server_with_no_sign_in_one_not_named_and_no_public_url() {
    let url = servers().await;
    let dir = tempfile::tempdir().unwrap();
    let config = served(dir.path(), &url).await;
    let unpublic = self::config(dir.path(), None, &url);

    let wrong = connected(&config, "k2", "ana", "github", "code=c1").await;
    let docs = connected(&config, "k1", "ana", "docs", "code=c1").await;
    let unnamed = connected(&config, "k1", "ana", "gmail", "code=c1").await;
    let unreachable = connected(&unpublic, "k1", "ana", "github", "code=c1").await;

    assert!(wrong.unwrap_err().contains("401 Unauthorized"));
    assert_eq!(docs, Err("server docs takes no sign-in".into()));
    assert_eq!(unnamed, Err("no mcp server is named gmail".into()));
    assert_eq!(
        unreachable,
        Err("subs connect needs the config's public_url, where it signs in through subs".into())
    );
}
