use std::fmt::Display;
use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Extension, Path, Query, State};
use axum::http::{HeaderMap, HeaderName, StatusCode, header};
use axum::response::sse::{self, Sse};
use axum::routing::{get, post};
use axum::{Json, Router};
use futures_util::{Stream, StreamExt};
use serde::Deserialize;
use serde_json::{Value, json};
use substructure::{Action, Branch, BranchName, CallId, Event, Node, NodeId, Position};

use crate::{ActError, Blob, BlobError, Blobs, Caller, Error, Host, Update};

/// The sessions and blobs over HTTP, taking uploads of at most `max_blob`
/// bytes. It has no auth: whoever mounts it puts a [`Caller`] in each
/// request's extensions, and every route fails without one. A session the
/// caller cannot reach is not found, nor is a blob of another tenant's.
pub fn router(host: Arc<Host>, blobs: Arc<dyn Blobs>, max_blob: u64) -> Router {
    let limit = DefaultBodyLimit::max(max_blob as usize);
    let blobs = Router::new()
        .route("/blobs", post(upload).layer(limit))
        .route("/blobs/{hash}", get(download))
        .with_state(blobs);
    Router::new()
        .route(
            "/sessions/{session}/branches/{branch}",
            get(branch).post(act),
        )
        .route("/sessions/{session}/head", get(head))
        .route("/sessions/{session}/nodes/{node}/path", get(path))
        .route("/sessions/{session}/events", get(events))
        .route("/sessions/{session}/stream", get(stream))
        .route("/sessions/{session}/calls/{call}/progress", post(progress))
        .with_state(host)
        .merge(blobs)
}

async fn upload(
    State(blobs): State<Arc<dyn Blobs>>,
    Extension(caller): Extension<Caller>,
    bytes: Bytes,
) -> Result<Json<Blob>, (StatusCode, String)> {
    match blobs.put(caller.tenant(), bytes.into()).await {
        Ok(blob) => Ok(Json(blob)),
        Err(error @ BlobError::TooBig(_)) => {
            Err((StatusCode::PAYLOAD_TOO_LARGE, error.to_string()))
        }
        Err(error) => Err((failed(error), String::new())),
    }
}

/// As a download, so a browser never runs it as a page on this origin.
async fn download(
    State(blobs): State<Arc<dyn Blobs>>,
    Extension(caller): Extension<Caller>,
    Path(hash): Path<String>,
) -> Result<([(HeaderName, &'static str); 3], Vec<u8>), StatusCode> {
    let bytes = blobs.get(caller.tenant(), &hash).await.map_err(failed)?;
    let headers = [
        (header::CONTENT_TYPE, "application/octet-stream"),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        (header::CONTENT_DISPOSITION, "attachment"),
    ];
    Ok((headers, bytes.ok_or(StatusCode::NOT_FOUND)?))
}

/// An owner's first action makes the session theirs.
async fn act(
    State(host): State<Arc<Host>>,
    Extension(caller): Extension<Caller>,
    Path((session, branch)): Path<(String, BranchName)>,
    Json(action): Json<Action>,
) -> Result<Json<Vec<Event>>, (StatusCode, String)> {
    if let Caller::Owner(owner) = &caller {
        let owned = host.own(&session, owner).await;
        owned.map_err(|error| (failed(error), String::new()))?;
    }
    let reached = reach(&host, &caller, &session).await;
    reached.map_err(|status| (status, String::new()))?;
    match host.act(&session, &branch, action).await {
        Ok(events) => Ok(Json(events)),
        Err(ActError::Entry(refused)) => Err((StatusCode::BAD_REQUEST, refused)),
        Err(ActError::Apply(Error::Refused(refused))) => {
            Err((StatusCode::BAD_REQUEST, refused.to_string()))
        }
        Err(ActError::Apply(Error::Store(error))) => Err((failed(error), String::new())),
    }
}

async fn branch(
    State(host): State<Arc<Host>>,
    Extension(caller): Extension<Caller>,
    Path((session, branch)): Path<(String, BranchName)>,
) -> Result<Json<Branch>, StatusCode> {
    reach(&host, &caller, &session).await?;
    let branch = host.branch(&session, &branch).await.map_err(failed)?;
    branch.map(Json).ok_or(StatusCode::NOT_FOUND)
}

async fn head(
    State(host): State<Arc<Host>>,
    Extension(caller): Extension<Caller>,
    Path(session): Path<String>,
) -> Result<Json<Position>, StatusCode> {
    reach(&host, &caller, &session).await?;
    host.head(&session).await.map(Json).map_err(failed)
}

async fn path(
    State(host): State<Arc<Host>>,
    Extension(caller): Extension<Caller>,
    Path((session, node)): Path<(String, NodeId)>,
) -> Result<Json<Vec<Node>>, StatusCode> {
    reach(&host, &caller, &session).await?;
    let path = host.path(&session, &node).await.map_err(failed)?;
    if path.is_empty() {
        return Err(StatusCode::NOT_FOUND);
    }
    Ok(Json(path))
}

/// Shows the body to the session's subscribers, if the call is open.
async fn progress(
    State(host): State<Arc<Host>>,
    Extension(caller): Extension<Caller>,
    Path((session, call)): Path<(String, CallId)>,
    Json(body): Json<Value>,
) -> StatusCode {
    if let Err(status) = reach(&host, &caller, &session).await {
        return status;
    }
    match host.progress_if_open(&session, &call, body).await {
        Ok(true) => StatusCode::NO_CONTENT,
        Ok(false) => StatusCode::NOT_FOUND,
        Err(error) => failed(error),
    }
}

#[derive(Deserialize)]
struct EventsQuery {
    since: Option<Position>,
    until: Option<Position>,
    branch: Option<BranchName>,
}

async fn events(
    State(host): State<Arc<Host>>,
    Extension(caller): Extension<Caller>,
    Path(session): Path<String>,
    Query(query): Query<EventsQuery>,
) -> Result<Json<Vec<Event>>, StatusCode> {
    reach(&host, &caller, &session).await?;
    let since = query.since.unwrap_or(0);
    let until = query.until.unwrap_or(Position::MAX);
    let events = host.events(&session, since, until, query.branch.as_ref());
    events.await.map(Json).map_err(failed)
}

#[derive(Deserialize)]
struct StreamQuery {
    since: Option<Position>,
}

/// `Last-Event-ID` is the last position read, and wins over `since`.
async fn stream(
    State(host): State<Arc<Host>>,
    Extension(caller): Extension<Caller>,
    Path(session): Path<String>,
    Query(query): Query<StreamQuery>,
    headers: HeaderMap,
) -> Result<Sse<impl Stream<Item = Result<sse::Event, axum::Error>>>, StatusCode> {
    reach(&host, &caller, &session).await?;
    let since = match headers.get("last-event-id") {
        Some(last) => {
            let last = last.to_str().ok().and_then(|last| last.parse().ok());
            let last: Position = last.ok_or(StatusCode::BAD_REQUEST)?;
            last.saturating_add(1)
        }
        None => query.since.unwrap_or(0),
    };
    let updates = host.subscribe(&session, since).await;
    Ok(Sse::new(updates.map_err(failed)?.map(server_sent)))
}

fn server_sent(update: Update) -> Result<sse::Event, axum::Error> {
    let sent = sse::Event::default();
    match update {
        Update::Event { position, event } => sent.id(position.to_string()).json_data(event),
        Update::Progress { call, body } => sent
            .event("progress")
            .json_data(json!({ "call": call.0, "body": body })),
    }
}

/// A session `caller` cannot reach is not found, as is one that is no
/// one's.
async fn reach(host: &Host, caller: &Caller, session: &str) -> Result<(), StatusCode> {
    let owner = host.owner(session).await.map_err(failed)?;
    match owner.is_some_and(|owner| caller.reaches(&owner)) {
        true => Ok(()),
        false => Err(StatusCode::NOT_FOUND),
    }
}

fn failed(error: impl Display) -> StatusCode {
    tracing::error!(%error, "the store failed");
    StatusCode::INTERNAL_SERVER_ERROR
}
