mod support;

use std::time::Duration;

use actor_host::{Executors, router};
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use futures_util::StreamExt;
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

#[tokio::test(flavor = "multi_thread")]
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
    let host = start(dir.path(), Executors::new(), Executors::new());
    for branch in ["a", "b", "c"] {
        act(&host, branch, fork(branch)).await;
    }
    let app = router(host.clone());
    let stream = "/sessions/session/stream";

    let first = stream_ids(&app, Request::get(stream).body(Body::empty()).unwrap(), 3).await;
    act(&host, "d", fork("d")).await;
    let resume = Request::get(format!("{stream}?since=0")).header("last-event-id", "1");
    let resumed = stream_ids(&app, resume.body(Body::empty()).unwrap(), 2).await;

    assert_eq!(first, ["0", "1", "2"]);
    assert_eq!(resumed, ["2", "3"]);
}
