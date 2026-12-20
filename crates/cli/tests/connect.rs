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
use subs_v2::{Config, connect};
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

/// A config in `dir` with `github` at `url` and `docs`, and a token key
/// unless `keyless`.
fn config(dir: &std::path::Path, url: &str, keyless: bool) -> Config {
    let keyed = match keyless {
        true => "",
        false => "public_url = \"https://subs.example\"\ntoken_key = { env = \"TOKEN_KEY\" }\n",
    };
    let text = format!(
        r#"database = "{database}"
port = 7420
{keyed}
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

/// Signs `owner` in to `name`, with the person answering the sign-in
/// server with `answer`, as a browser would.
async fn connected(
    config: &Config,
    owner: &str,
    name: &str,
    answer: &str,
) -> Result<String, String> {
    let env = |name: &str| (name == "TOKEN_KEY").then(|| STANDARD.encode([5; 32]));
    let (manifest, keys) = (config.manifest(env).unwrap(), config.keys(env).unwrap());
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
            let back = browser
                .get(back)
                .header(header::COOKIE, cookie)
                .send()
                .await
                .unwrap();
            let done = back.headers()[header::LOCATION].to_str().unwrap();
            browser.get(done).send().await.unwrap();
        });
    };
    let connected = connect(config, Arc::new(manifest), keys, owner, name, browse).await;
    connected.map_err(|error| error.to_string())
}

#[tokio::test(flavor = "multi_thread")]
async fn connect_signs_an_owner_in_through_a_callback_on_this_machine_and_says_as_whom() {
    let url = servers().await;
    let dir = tempfile::tempdir().unwrap();
    let config = config(dir.path(), &url, false);

    let signed_in = connected(&config, "ana", "github", "code=c1").await;
    let denied = connected(&config, "ana", "github", "error=access_denied").await;

    assert_eq!(signed_in, Ok("Signed in to github as ana@acme.dev.".into()));
    assert_eq!(
        denied,
        Err("could not sign in to github: access_denied".into())
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn connect_refuses_a_server_that_takes_no_sign_in_one_not_named_and_a_config_with_no_token_key()
 {
    let url = servers().await;
    let dir = tempfile::tempdir().unwrap();

    let docs = connected(&config(dir.path(), &url, false), "ana", "docs", "code=c1").await;
    let unnamed = connected(&config(dir.path(), &url, false), "ana", "gmail", "code=c1").await;
    let keyless = connected(&config(dir.path(), &url, true), "ana", "github", "code=c1").await;

    assert_eq!(docs, Err("server docs takes no sign-in".into()));
    assert_eq!(unnamed, Err("no mcp server is named gmail".into()));
    assert_eq!(
        keyless,
        Err("subs connect needs the config's token_key".into())
    );
}
