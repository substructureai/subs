mod support;

use std::time::Duration;

use std::sync::Arc;

use actor_host::{Blob, Caller, Executors, SqliteBlobs, router};
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header};
use axum::{Extension, Router};
use futures_util::StreamExt;
use serde::de::DeserializeOwned;
use serde_json::json;
use substructure::{Action, BRANCH, Branch, DECIDE, Event};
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

/// The routes, with no caller.
fn routes(dir: &std::path::Path, host: Arc<actor_host::Host>) -> Router {
    let blobs = SqliteBlobs::open(dir.join("sessions.db"), 1024).unwrap();
    router(host, Arc::new(blobs), 1024)
}

/// The routes, called by `owner("alex")`.
fn app(dir: &std::path::Path, host: Arc<actor_host::Host>) -> Router {
    let alex = Caller::Owner(owner("alex"));
    routes(dir, host).layer(Extension(alex))
}

async fn read<T: DeserializeOwned>(app: &Router, path: &str) -> T {
    let request = Request::get(path).body(Body::empty());
    let (status, body) = send(app, request.unwrap()).await;
    assert_eq!(status, StatusCode::OK);
    serde_json::from_slice(&body).unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_session_starts_takes_a_send_and_reads_back_over_http() {
    let dir = tempdir().unwrap();
    let app = app(dir.path(), start(dir.path(), Executors::new()));
    let main = "/sessions/session/branches/main";

    let (forked, _) = post(&app, main, &fork("main")).await;
    let (sent, body) = post(&app, main, &Action::Send(call(BRANCH))).await;
    let (refused, reason) = post(&app, main, &fork("main")).await;

    assert_eq!((forked, sent), (StatusCode::OK, StatusCode::OK));
    let sent: Vec<Event> = serde_json::from_slice(&body).unwrap();
    let events: Vec<Event> = read(&app, "/sessions/session/events?since=1&branch=main").await;
    assert_eq!(events, sent);
    let all: Vec<Event> = read(&app, "/sessions/session/events").await;
    let head: usize = read(&app, "/sessions/session/head").await;
    assert_eq!(head, all.len());
    let branch: Branch = read(&app, main).await;
    assert_eq!(branch.current.map(|call| call.id), Some(BRANCH.into()));
    assert_eq!(refused, StatusCode::BAD_REQUEST);
    assert_eq!(reason, b"the branch main exists already");
}

fn ids(text: &str) -> impl Iterator<Item = &str> {
    text.lines().filter_map(|line| line.strip_prefix("id: "))
}

/// The ids of the first `count` events the stream sends.
async fn stream_ids(app: &Router, request: Request<Body>, count: usize) -> Vec<String> {
    let response = app.clone().oneshot(request).await.unwrap();
    let mut body = response.into_body().into_data_stream();
    let mut text = String::new();
    while ids(&text).count() < count {
        let chunk = tokio::time::timeout(Duration::from_secs(10), body.next()).await;
        let chunk = chunk
            .expect("an event in time")
            .expect("the stream goes on");
        text.push_str(std::str::from_utf8(&chunk.unwrap()).unwrap());
    }
    ids(&text).map(str::to_owned).collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn the_stream_ids_events_by_position_and_resumes_after_the_last_event_id() {
    let dir = tempdir().unwrap();
    let host = start(dir.path(), Executors::new());
    for branch in ["a", "b", "c"] {
        act(&host, branch, fork(branch)).await;
    }
    let app = app(dir.path(), host.clone());
    let stream = "/sessions/session/stream";

    let first = stream_ids(&app, Request::get(stream).body(Body::empty()).unwrap(), 3).await;
    act(&host, "d", fork("d")).await;
    let resume = Request::get(format!("{stream}?since=0")).header("last-event-id", "1");
    let resumed = stream_ids(&app, resume.body(Body::empty()).unwrap(), 2).await;

    assert_eq!(first, ["0", "1", "2"]);
    assert_eq!(resumed, ["2", "3"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_blob_uploaded_downloads_as_bytes_a_browser_never_runs_and_only_for_its_tenant() {
    let dir = tempdir().unwrap();
    let routes = routes(dir.path(), start(dir.path(), Executors::new()));
    let app = routes
        .clone()
        .layer(Extension(Caller::Owner(owner("alex"))));
    let elsewhere = routes.layer(Extension(Caller::Tenant("elsewhere".into())));
    let page = b"<script>alert(document.cookie)</script>".to_vec();

    let upload = Request::post("/blobs")
        .header(header::CONTENT_TYPE, "text/html")
        .body(Body::from(page.clone()));
    let (status, body) = send(&app, upload.unwrap()).await;
    let blob: Blob = serde_json::from_slice(&body).unwrap();
    let download = || Request::get(format!("/blobs/{}", blob.hash)).body(Body::empty());
    let response = app.clone().oneshot(download().unwrap()).await.unwrap();
    let (unseen, _) = send(&elsewhere, download().unwrap()).await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(unseen, StatusCode::NOT_FOUND);
    assert_eq!(blob.size, page.len() as u64);
    let headers = response.headers();
    assert_eq!(headers[header::CONTENT_TYPE], "application/octet-stream");
    assert_eq!(headers[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
    assert_eq!(headers[header::CONTENT_DISPOSITION], "attachment");
    let downloaded = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    assert_eq!(downloaded, page);
    let missing = Request::get("/blobs/missing").body(Body::empty());
    let (status, _) = send(&app, missing.unwrap()).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test(flavor = "multi_thread")]
async fn progress_posted_for_an_open_call_reaches_subscribers_and_not_once_it_closes() {
    let dir = tempdir().unwrap();
    let host = start(dir.path(), only(DECIDE, CallsATool));
    act(&host, "main", fork("main")).await;
    let mut updates = host.subscribe(SESSION, 0).await.unwrap();
    act(&host, "main", Action::Send(call(BRANCH))).await;
    let app = app(dir.path(), host.clone());
    let progress = |call: &str| {
        let path = format!("/sessions/session/calls/{call}/progress");
        let request = Request::post(path).header(header::CONTENT_TYPE, "application/json");
        request.body(Body::from(r#"{"done":0.5}"#)).unwrap()
    };
    while host
        .opened(SESSION, &"tool".into())
        .await
        .unwrap()
        .is_none()
    {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    let (open, _) = send(&app, progress("tool")).await;
    let (unknown, _) = send(&app, progress("nothing")).await;
    act(&host, "main", close("tool", json!(1))).await;
    let (closed, _) = send(&app, progress("tool")).await;

    assert_eq!(open, StatusCode::NO_CONTENT);
    assert_eq!(
        (unknown, closed),
        (StatusCode::NOT_FOUND, StatusCode::NOT_FOUND)
    );
    assert_eq!(support::progress(&mut updates).await, json!({"done": 0.5}));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_session_is_reached_only_by_its_owner_and_its_tenant() {
    let dir = tempdir().unwrap();
    let routes = routes(dir.path(), start(dir.path(), Executors::new()));
    let by = |caller| routes.clone().layer(Extension(caller));
    let alex = by(Caller::Owner(owner("alex")));
    let sam = by(Caller::Owner(owner("sam")));
    let tenant = by(Caller::Tenant("tenant".into()));
    let elsewhere = by(Caller::Tenant("elsewhere".into()));
    let main = "/sessions/session/branches/main";

    let (unstarted, _) = post(&tenant, main, &fork("main")).await;
    let (started, _) = post(&alex, main, &fork("main")).await;
    let (taken, _) = post(&sam, main, &Action::Send(call(BRANCH))).await;
    let (sent, _) = post(&tenant, main, &Action::Send(call(BRANCH))).await;

    let (found, missing) = (StatusCode::OK, StatusCode::NOT_FOUND);
    assert_eq!(
        [unstarted, started, taken, sent],
        [missing, found, missing, found]
    );
    let head = |session: &str| Request::get(format!("/sessions/{session}/head"));
    let reads = [
        (&alex, "session", StatusCode::OK),
        (&tenant, "session", StatusCode::OK),
        (&sam, "session", StatusCode::NOT_FOUND),
        (&elsewhere, "session", StatusCode::NOT_FOUND),
        (&alex, "unknown", StatusCode::NOT_FOUND),
        (&routes, "session", StatusCode::INTERNAL_SERVER_ERROR),
    ];
    for (app, session, status) in reads {
        let (read, _) = send(app, head(session).body(Body::empty()).unwrap()).await;
        assert_eq!(read, status, "{session}");
    }
}
