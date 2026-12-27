mod support;

use std::time::Duration;

use std::sync::Arc;

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header};
use axum::{Extension, Router};
use futures_util::StreamExt;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use substructure::{Action, BRANCH, Branch, Close, DECIDE, Event, Fork, NewCall, Outcome};
use substructure_host::{Blob, Caller, Executors, SqliteBlobs, router};
use support::*;
use tempfile::tempdir;
use tower::ServiceExt;

async fn send(app: &Router, request: Request<Body>) -> (StatusCode, Vec<u8>) {
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    (status, body.to_vec())
}

/// Posts `action`, with `fields` beside its own.
async fn post_with(app: &Router, action: &Action, fields: Value) -> (StatusCode, Vec<u8>) {
    let mut posted = serde_json::to_value(action).unwrap();
    for (field, value) in fields.as_object().unwrap() {
        posted[field] = value.clone();
    }
    post_json(app, posted).await
}

async fn post(app: &Router, action: &Action) -> (StatusCode, Vec<u8>) {
    post_with(app, action, json!({})).await
}

async fn post_json(app: &Router, posted: Value) -> (StatusCode, Vec<u8>) {
    let request = Request::post("/sessions/session")
        .header("content-type", "application/json")
        .body(Body::from(serde_json::to_vec(&posted).unwrap()));
    send(app, request.unwrap()).await
}

/// The routes, with no caller.
fn routes(dir: &std::path::Path, host: Arc<substructure_host::Host>) -> Router {
    let blobs = SqliteBlobs::open(dir.join("sessions.db"), 1024).unwrap();
    router(host, Arc::new(blobs), 1024)
}

/// The routes, called by `owner("alex")`.
fn app(dir: &std::path::Path, host: Arc<substructure_host::Host>) -> Router {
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

    let (forked, _) = post(&app, &fork("main")).await;
    let (sent, body) = post(&app, &Action::Send(call(BRANCH))).await;
    let another = Fork {
        branch: "main".into(),
        tip: None,
        worker: "another worker".into(),
    };
    let (refused, reason) = post(&app, &Action::Fork(another)).await;
    let (forked_b, _) = post(&app, &fork("b")).await;

    assert_eq!(
        (forked, sent, forked_b),
        (StatusCode::OK, StatusCode::OK, StatusCode::OK)
    );
    let sent: Vec<Event> = serde_json::from_slice(&body).unwrap();
    let events: Vec<Event> = read(&app, "/sessions/session/events?since=1&branch=main").await;
    assert_eq!(events, sent);
    let all: Vec<Event> = read(&app, "/sessions/session/events").await;
    let session: Value = read(&app, "/sessions/session").await;
    assert_eq!(session["owner"], "alex");
    assert_eq!(session["head"], all.len());
    let branches: Vec<Branch> = serde_json::from_value(session["branches"].clone()).unwrap();
    let names: Vec<_> = branches
        .iter()
        .map(|branch| branch.name.0.as_str())
        .collect();
    assert_eq!(names, ["b", "main"]);
    assert_eq!(
        branches[1].current.as_ref().map(|call| &call.id),
        Some(&BRANCH.into())
    );
    assert_eq!(refused, StatusCode::BAD_REQUEST);
    assert_eq!(reason, b"the branch main exists already");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_close_finds_its_calls_branch_and_one_of_a_call_never_opened_does_nothing() {
    let dir = tempdir().unwrap();
    let app = app(dir.path(), start(dir.path(), Executors::new()));
    post(&app, &fork("b")).await;
    let on_b = NewCall {
        branch: "b".into(),
        ..call(BRANCH)
    };
    let (sent, _) = post(&app, &Action::Send(on_b)).await;
    assert_eq!(sent, StatusCode::OK);
    let cancel = |id: &str| Action::Close(Close::new(id.into(), Outcome::Cancelled));

    let (status, body) = post(&app, &cancel(BRANCH)).await;
    let (never, nothing) = post(&app, &cancel("never")).await;

    assert_eq!((status, never), (StatusCode::OK, StatusCode::OK));
    let closed: Vec<Event> = serde_json::from_slice(&body).unwrap();
    let closed = closed
        .iter()
        .any(|event| matches!(event, Event::CallClosed { call, .. } if call.id == BRANCH.into()));
    assert!(closed);
    assert_eq!(nothing, b"[]");
}

#[tokio::test(flavor = "multi_thread")]
async fn nodes_are_the_path_to_a_node_or_a_branchs_tip() {
    let dir = tempdir().unwrap();
    let host = start(dir.path(), Executors::new());
    act(&host, "main", fork("main")).await;
    let app = app(dir.path(), host);
    let nodes = |query: &str| {
        Request::get(format!("/sessions/session/nodes?{query}"))
            .body(Body::empty())
            .unwrap()
    };

    let empty: Vec<Value> = read(&app, "/sessions/session/nodes?branch=main").await;
    let (unknown, _) = send(&app, nodes("branch=other")).await;
    let (no_node, _) = send(&app, nodes("node=n9")).await;
    let (neither, reason) = send(&app, nodes("")).await;
    let (both, _) = send(&app, nodes("node=n9&branch=main")).await;

    assert!(empty.is_empty());
    assert_eq!(
        (unknown, no_node),
        (StatusCode::NOT_FOUND, StatusCode::NOT_FOUND)
    );
    assert_eq!(
        (neither, both),
        (StatusCode::BAD_REQUEST, StatusCode::BAD_REQUEST)
    );
    assert_eq!(reason, b"nodes takes a node or a branch");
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
    let stream = |query: &str| {
        let request = Request::get(format!("/sessions/session/events{query}"));
        request.header(header::ACCEPT, "text/event-stream")
    };

    let first = stream_ids(&app, stream("").body(Body::empty()).unwrap(), 3).await;
    act(&host, "d", fork("d")).await;
    let resume = stream("?since=0").header("last-event-id", "1");
    let resumed = stream_ids(&app, resume.body(Body::empty()).unwrap(), 2).await;
    let (filtered, reason) = send(&app, stream("?branch=a").body(Body::empty()).unwrap()).await;

    assert_eq!(first, ["0", "1", "2"]);
    assert_eq!(resumed, ["2", "3"]);
    assert_eq!(filtered, StatusCode::BAD_REQUEST);
    assert_eq!(reason, b"a stream of events takes only since");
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
    let progress = |call: &str| json!({"type": "progress", "call": call, "body": {"done": 0.5}});
    while host
        .opened(SESSION, &"tool".into())
        .await
        .unwrap()
        .is_none()
    {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    let (open, shown) = post_json(&app, progress("tool")).await;
    let (unknown, _) = post_json(&app, progress("nothing")).await;
    act(&host, "main", close("tool", json!(1))).await;
    let (closed, _) = post_json(&app, progress("tool")).await;

    assert_eq!((open, shown.as_slice()), (StatusCode::OK, &b"[]"[..]));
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
    let send_main = Action::Send(call(BRANCH));

    let (claimed, _) = post_with(&alex, &fork("main"), json!({"owner": "sam"})).await;
    let (started, _) = post(&alex, &fork("main")).await;
    let (taken, _) = post(&sam, &send_main).await;
    let (misnamed, _) = post_with(&tenant, &send_main, json!({"owner": "sam"})).await;
    let (sent, _) = post_with(&tenant, &send_main, json!({"owner": "alex"})).await;

    let (found, missing) = (StatusCode::OK, StatusCode::NOT_FOUND);
    assert_eq!(
        [claimed, started, taken, misnamed, sent],
        [missing, found, missing, missing, found]
    );
    let read = |session: &str| Request::get(format!("/sessions/{session}"));
    let reads = [
        (&alex, "session", StatusCode::OK),
        (&tenant, "session", StatusCode::OK),
        (&sam, "session", StatusCode::NOT_FOUND),
        (&elsewhere, "session", StatusCode::NOT_FOUND),
        (&alex, "unknown", StatusCode::NOT_FOUND),
        (&routes, "session", StatusCode::INTERNAL_SERVER_ERROR),
    ];
    for (app, session, status) in reads {
        let (read, _) = send(app, read(session).body(Body::empty()).unwrap()).await;
        assert_eq!(read, status, "{session}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_tenant_starts_a_session_for_the_owner_it_names_and_none_without_one() {
    let dir = tempdir().unwrap();
    let routes = routes(dir.path(), start(dir.path(), Executors::new()));
    let tenant = routes
        .clone()
        .layer(Extension(Caller::Tenant("tenant".into())));
    let ana = routes.layer(Extension(Caller::Owner(substructure_host::Owner {
        tenant: "tenant".into(),
        id: "ana".into(),
    })));

    let (unnamed, reason) = post(&tenant, &fork("main")).await;
    let (bad, why) = post_with(&tenant, &fork("main"), json!({"owner": 7})).await;
    let (started, _) = post_with(&tenant, &fork("main"), json!({"owner": "ana"})).await;
    let (later, _) = post(&tenant, &Action::Send(call(BRANCH))).await;

    assert_eq!(
        (unnamed, reason.as_slice()),
        (
            StatusCode::BAD_REQUEST,
            &b"a session starts with an owner"[..]
        )
    );
    assert_eq!(
        (bad, why.as_slice()),
        (StatusCode::BAD_REQUEST, &b"an owner is a string"[..])
    );
    assert_eq!((started, later), (StatusCode::OK, StatusCode::OK));
    let session: Value = read(&ana, "/sessions/session").await;
    assert_eq!(session["owner"], "ana");
}

#[tokio::test(flavor = "multi_thread")]
async fn sessions_are_listed_latest_first_with_how_each_stands_to_who_reaches_them() {
    let dir = tempdir().unwrap();
    let host = start(dir.path(), Executors::new());
    let acts = async |session: &str, by: &str, actions: Vec<Action>| {
        host.own(session, &owner(by)).await.unwrap();
        for action in actions {
            host.act(session, action).await.unwrap();
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    };
    let ask = || vec![fork("main"), Action::Send(call(BRANCH))];
    let ends = |outcome| vec![Action::Close(Close::new(BRANCH.into(), outcome))];
    acts("asked", "alex", ask()).await;
    acts("failed", "alex", [ask(), ends(Outcome::Error)].concat()).await;
    acts("quiet", "sam", vec![fork("main")]).await;
    acts("asked", "alex", ends(Outcome::Ok)).await;
    acts("running", "sam", ask()).await;
    host.own("empty", &owner("sam")).await.unwrap();
    let routes = routes(dir.path(), host.clone());
    let list = async |caller: Caller, query: &str| -> Vec<(String, String, Value)> {
        let app = routes.clone().layer(Extension(caller));
        let sessions: Vec<Value> = read(&app, &format!("/sessions{query}")).await;
        let text = |value: &Value| value.as_str().unwrap().to_owned();
        let each = sessions.iter();
        each.map(|s| (text(&s["session"]), text(&s["owner"]), s["status"].clone()))
            .collect()
    };
    let names = |listed: Vec<(String, String, Value)>| -> Vec<String> {
        listed.into_iter().map(|(session, ..)| session).collect()
    };
    let tenant = || Caller::Tenant("tenant".into());

    let all = list(tenant(), "").await;
    let failed = names(list(tenant(), "?status=error").await);
    let sams = names(list(tenant(), "?owner=sam&limit=1").await);
    let own = names(list(Caller::Owner(owner("alex")), "").await);
    let others = names(list(Caller::Owner(owner("alex")), "?owner=sam").await);
    let elsewhere = names(list(Caller::Tenant("elsewhere".into()), "").await);

    let row = |session: &str, owner: &str, status| (session.into(), owner.into(), status);
    assert_eq!(
        all,
        [
            row("running", "sam", json!("running")),
            row("asked", "alex", json!("ok")),
            row("quiet", "sam", Value::Null),
            row("failed", "alex", json!("error")),
        ]
    );
    assert_eq!(failed, ["failed"]);
    assert_eq!(sams, ["running"]);
    assert_eq!(own, ["asked", "failed"]);
    assert!(others.is_empty() && elsewhere.is_empty());
}
