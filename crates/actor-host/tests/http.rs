mod support;

use actor_host::{Executors, router};
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use serde::de::DeserializeOwned;
use substructure::{Action, BRANCH, Branch, Event};
use support::*;
use tempfile::tempdir;
use tower::ServiceExt;

async fn send(app: &Router, request: Request<Body>) -> (StatusCode, Vec<u8>) {
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    (status, body.to_vec())
}

async fn post(app: &Router, path: &str, action: &Action) -> (StatusCode, Vec<u8>) {
    let request = Request::post(path)
        .header("content-type", "application/json")
        .body(Body::from(serde_json::to_vec(action).unwrap()));
    send(app, request.unwrap()).await
}

async fn read<T: DeserializeOwned>(app: &Router, path: &str) -> T {
    let request = Request::get(path).body(Body::empty());
    let (status, body) = send(app, request.unwrap()).await;
    assert_eq!(status, StatusCode::OK);
    serde_json::from_slice(&body).unwrap()
}

#[tokio::test]
async fn a_session_starts_takes_a_send_and_reads_back_over_http() {
    let dir = tempdir().unwrap();
    let app = router(start(dir.path(), Executors::new(), Executors::new()));
    let main = "/sessions/session/branches/main";

    let (forked, _) = post(&app, main, &fork("main")).await;
    let (sent, body) = post(&app, main, &Action::Send(call(BRANCH))).await;
    let (refused, reason) = post(&app, main, &fork("main")).await;

    assert_eq!((forked, sent), (StatusCode::OK, StatusCode::OK));
    let sent: Vec<Event> = serde_json::from_slice(&body).unwrap();
    let events: Vec<Event> = read(&app, "/sessions/session/events?since=1&branch=main").await;
    assert_eq!(events, sent);
    let branch: Branch = read(&app, main).await;
    assert_eq!(branch.current.map(|call| call.id), Some(BRANCH.into()));
    assert_eq!(refused, StatusCode::BAD_REQUEST);
    assert_eq!(reason, b"the branch main exists already");
}
