use std::sync::Arc;

use actor_host::{Executors, Host, SqliteBlobs, router};
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header};
use serde_json::{Value, json};
use subs_v2::guard;
use substructure_agent::Secret;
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
