mod support;

use std::collections::HashMap;
use std::sync::Arc;

use axum::http::header;
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use reqwest::redirect::Policy;
use std::future::pending;

use subs::{Config, connect, serve};
use support::servers;
use tokio::net::TcpListener;
use url::Url;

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
