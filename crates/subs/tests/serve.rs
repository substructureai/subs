use std::sync::Arc;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use serde_json::{Value, json};
use std::future::pending;
use subs::{Config, guard, serve};
use substructure_agent::Secret;
use substructure_host::{Executors, Host, SqliteBlobs, router};

use tokio::net::TcpListener;
use tokio::sync::oneshot;
use tower::ServiceExt;

/// The routes on a new database in `dir`, guarded by `key`.
fn app(dir: &std::path::Path, key: Option<&str>) -> Router {
    let database = dir.join("sessions.db");
    let host = Host::start(&database, Executors::new()).unwrap();
    let blobs = SqliteBlobs::open(&database, 1024).unwrap();
    let key = key.map(|key| Secret(key.into()));
    guard(router(host, Arc::new(blobs), 1024), key)
}

/// Sends `request`, with `Authorization: Bearer KEY` if given.
async fn send(app: &Router, request: Request<Body>, key: Option<&str>) -> (StatusCode, Value) {
    let mut request = request;
    if let Some(key) = key {
        let bearer = format!("Bearer {key}").parse().unwrap();
        request.headers_mut().insert(header::AUTHORIZATION, bearer);
    }
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let body = serde_json::from_slice(&body)
        .unwrap_or(Value::String(String::from_utf8_lossy(&body).into_owned()));
    (status, body)
}

fn fork(owner: Option<&str>) -> Request<Body> {
    let mut fork = json!({"type": "fork", "branch": "main", "tip": null, "worker": "default"});
    if let Some(owner) = owner {
        fork["owner"] = json!(owner);
    }
    let request = Request::post("/sessions/s1").header(header::CONTENT_TYPE, "application/json");
    request.body(Body::from(fork.to_string())).unwrap()
}

fn read() -> Request<Body> {
    Request::get("/sessions/s1").body(Body::empty()).unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn the_api_key_makes_a_caller_the_tenant_who_starts_sessions_for_owners_it_names() {
    let dir = tempfile::tempdir().unwrap();
    let app = app(dir.path(), Some("k1"));

    let unkeyed = app.clone().oneshot(fork(Some("ana"))).await.unwrap();
    let (wrong, _) = send(&app, fork(Some("ana")), Some("k2")).await;
    let (unnamed, why) = send(&app, fork(None), Some("k1")).await;
    let (started, _) = send(&app, fork(Some("ana")), Some("k1")).await;
    let (read, session) = send(&app, read(), Some("k1")).await;

    assert_eq!(unkeyed.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(unkeyed.headers()[header::WWW_AUTHENTICATE], "Bearer");
    assert_eq!(wrong, StatusCode::UNAUTHORIZED);
    assert_eq!(
        (unnamed, why),
        (
            StatusCode::BAD_REQUEST,
            json!("a session starts with an owner")
        )
    );
    assert_eq!((started, read), (StatusCode::OK, StatusCode::OK));
    assert_eq!(session["owner"], "ana");
}

#[tokio::test(flavor = "multi_thread")]
async fn with_no_api_key_every_request_is_the_tenants_unchecked() {
    let dir = tempfile::tempdir().unwrap();
    let app = app(dir.path(), None);

    let (unnamed, why) = send(&app, fork(None), None).await;
    let (started, _) = send(&app, fork(Some("ana")), None).await;
    let (read, session) = send(&app, read(), None).await;

    assert_eq!(
        (unnamed, why),
        (
            StatusCode::BAD_REQUEST,
            json!("a session starts with an owner")
        )
    );
    assert_eq!((started, read), (StatusCode::OK, StatusCode::OK));
    assert_eq!(session["owner"], "ana");
}

#[tokio::test(flavor = "multi_thread")]
async fn sign_ins_and_health_are_served_beside_the_api_and_take_no_api_key_but_connections_do() {
    let dir = tempfile::tempdir().unwrap();
    let text = format!(
        "database = {:?}\nport = 0\npublic_url = \"https://subs.example\"\n\
         token_key = {{ env = \"TOKEN_KEY\" }}\napi_key = {{ env = \"API_KEY\" }}\n\
         [llm.gpt]\nprovider = \"openai\"\n[agent.default]\nllm = \"gpt\"\nmodel = \"m\"\n",
        dir.path().join("sessions.db")
    );
    let config = Config::parse(&text).unwrap();
    let keys = config.keys(|name| match name {
        "TOKEN_KEY" => Some(STANDARD.encode([5; 32])),
        _ => Some("k1".into()),
    });
    let (keys, manifest) = (keys.unwrap(), config.manifest(|_| None).unwrap());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let manifest = Arc::new(manifest);
    tokio::spawn(async move { serve(&config, manifest, keys, listener, pending()).await });

    let get = async |path: &str| reqwest::get(format!("{url}{path}")).await.unwrap();
    let health = get("/health").await;
    let client = get("/oauth/client.json").await;
    let session = get("/sessions/s1").await;
    let link = get("/connect/github?t=forged.link").await;
    let connections = get("/connections?owner=ana").await;
    let keyed = reqwest::Client::new().get(format!("{url}/connections?owner=ana"));
    let keyed = keyed.bearer_auth("k1").send().await.unwrap();
    let signed_out = reqwest::Client::new().delete(format!("{url}/connections/github?owner=ana"));
    let signed_out = signed_out.send().await.unwrap();

    assert_eq!(health.status(), StatusCode::OK);
    assert_eq!(client.status(), StatusCode::OK);
    let client: Value = client.json().await.unwrap();
    assert_eq!(
        client["client_id"],
        "https://subs.example/oauth/client.json"
    );
    assert_eq!(session.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(link.status(), StatusCode::FORBIDDEN);
    assert_eq!(connections.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(signed_out.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(keyed.status(), StatusCode::OK);
    assert_eq!(keyed.json::<Value>().await.unwrap(), json!({}));
}

#[tokio::test(flavor = "multi_thread")]
async fn once_stopped_it_takes_no_more_requests_and_ends() {
    let dir = tempfile::tempdir().unwrap();
    let text = format!(
        "database = {:?}\nport = 0\n[llm.gpt]\nprovider = \"openai\"\n\
         [agent.default]\nllm = \"gpt\"\nmodel = \"m\"\n",
        dir.path().join("sessions.db")
    );
    let config = Config::parse(&text).unwrap();
    let (keys, manifest) = (
        config.keys(|_| None).unwrap(),
        config.manifest(|_| None).unwrap(),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/health", listener.local_addr().unwrap());
    let (stop, stopped) = oneshot::channel::<()>();
    let stopped = async move {
        let _ = stopped.await;
    };
    let served =
        tokio::spawn(
            async move { serve(&config, Arc::new(manifest), keys, listener, stopped).await },
        );

    let before = reqwest::get(&url).await.unwrap().status();
    stop.send(()).unwrap();
    let ended = served.await.unwrap();
    let after = reqwest::get(&url).await;

    assert_eq!(before, StatusCode::OK);
    assert!(ended.is_ok());
    assert!(after.is_err());
}
