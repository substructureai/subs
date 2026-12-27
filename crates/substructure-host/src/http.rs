use std::fmt::Display;
use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Extension, Path, Query, State};
use axum::http::{HeaderMap, HeaderName, StatusCode, header};
use axum::response::sse::{self, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use futures_util::StreamExt;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use substructure::{Action, BranchName, CallId, Event, Node, NodeId, Position};

use crate::{ActError, Blob, BlobError, Blobs, Caller, Error, Host, Owner, Summary, Update};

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
        .route("/sessions", get(sessions))
        .route("/sessions/{session}", get(session).post(act))
        .route("/sessions/{session}/events", get(events))
        .route("/sessions/{session}/nodes", get(nodes))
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

/// An action, or `{"type": "progress", "call", "body"}`, which shows
/// `body` to the session's subscribers while the call is open. `owner`,
/// if given, is the session's: an action naming one makes a session that
/// is no one's theirs, as an owner's first action makes it the owner's.
async fn act(
    State(host): State<Arc<Host>>,
    Extension(caller): Extension<Caller>,
    Path(session): Path<String>,
    Json(posted): Json<Value>,
) -> Result<Json<Vec<Event>>, (StatusCode, String)> {
    let named = match posted.get("owner") {
        None => None,
        Some(Value::String(owner)) => Some(owner.as_str()),
        Some(_) => return Err((StatusCode::BAD_REQUEST, "an owner is a string".into())),
    };
    if posted["type"] == "progress" {
        let Progress { call, body } = parse(posted.clone())?;
        let reached = reach(&host, &caller, &session, named).await;
        reached.map_err(|status| (status, String::new()))?;
        return match host.progress_if_open(&session, &call, body).await {
            Ok(true) => Ok(Json(Vec::new())),
            Ok(false) => Err((StatusCode::NOT_FOUND, String::new())),
            Err(error) => Err((failed(error), String::new())),
        };
    }
    let action: Action = parse(posted.clone())?;
    let owner = match (&caller, named) {
        (Caller::Owner(owner), Some(id)) if id != owner.id => None,
        (Caller::Owner(owner), _) => Some(owner.clone()),
        (Caller::Tenant(tenant), Some(id)) => Some(Owner {
            tenant: tenant.clone(),
            id: id.to_owned(),
        }),
        (Caller::Tenant(_), None) => None,
    };
    if let Some(owner) = owner {
        let owned = host.own(&session, &owner).await;
        owned.map_err(|error| (failed(error), String::new()))?;
    }
    let reached = reach(&host, &caller, &session, named).await;
    let unowned = || async {
        host.owner(&session)
            .await
            .is_ok_and(|owner| owner.is_none())
    };
    match reached {
        Ok(_) => {}
        Err(StatusCode::NOT_FOUND) if named.is_none() && unowned().await => {
            let starts = "a session starts with an owner".into();
            return Err((StatusCode::BAD_REQUEST, starts));
        }
        Err(status) => return Err((status, String::new())),
    }
    match host.act(&session, action).await {
        Ok(events) => Ok(Json(events)),
        Err(ActError::Entry(refused)) => Err((StatusCode::BAD_REQUEST, refused)),
        Err(ActError::Apply(Error::Refused(refused))) => {
            Err((StatusCode::BAD_REQUEST, refused.to_string()))
        }
        Err(ActError::Apply(Error::Store(error))) => Err((failed(error), String::new())),
    }
}

#[derive(Deserialize)]
struct Progress {
    call: CallId,
    body: Value,
}

fn parse<T: DeserializeOwned>(posted: Value) -> Result<T, (StatusCode, String)> {
    serde_json::from_value(posted).map_err(|error| (StatusCode::BAD_REQUEST, error.to_string()))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SessionsQuery {
    owner: Option<String>,
    status: Option<String>,
    limit: Option<usize>,
}

/// The sessions the caller reaches that were last active, the latest
/// first, 50 unless `limit` says.
async fn sessions(
    State(host): State<Arc<Host>>,
    Extension(caller): Extension<Caller>,
    Query(query): Query<SessionsQuery>,
) -> Result<Json<Vec<Summary>>, StatusCode> {
    let owner = match (&caller, query.owner) {
        (Caller::Owner(owner), Some(named)) if named != owner.id => return Ok(Json(Vec::new())),
        (Caller::Owner(owner), _) => Some(owner.id.clone()),
        (Caller::Tenant(_), named) => named,
    };
    let limit = query.limit.unwrap_or(50);
    let sessions = host.sessions(caller.tenant(), owner, query.status, limit);
    Ok(Json(sessions.await.map_err(failed)?))
}

/// Whose it is, where its next event will go, and its branches.
async fn session(
    State(host): State<Arc<Host>>,
    Extension(caller): Extension<Caller>,
    Path(session): Path<String>,
) -> Result<Json<Value>, StatusCode> {
    let owner = reach(&host, &caller, &session, None).await?;
    let head = host.head(&session).await.map_err(failed)?;
    let branches = host.branches(&session).await.map_err(failed)?;
    let read = json!({"owner": owner.id, "head": head, "branches": branches});
    Ok(Json(read))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NodesQuery {
    node: Option<NodeId>,
    branch: Option<BranchName>,
}

/// The path to `node`, or to `branch`'s tip, empty if it has none.
async fn nodes(
    State(host): State<Arc<Host>>,
    Extension(caller): Extension<Caller>,
    Path(session): Path<String>,
    Query(query): Query<NodesQuery>,
) -> Result<Json<Vec<Node>>, (StatusCode, String)> {
    let reached = reach(&host, &caller, &session, None).await;
    reached.map_err(|status| (status, String::new()))?;
    let failed = |error| (failed(error), String::new());
    let tip = match (query.node, query.branch) {
        (Some(node), None) => node,
        (None, Some(branch)) => {
            let branch = host.branch(&session, &branch).await.map_err(failed)?;
            let branch = branch.ok_or((StatusCode::NOT_FOUND, String::new()))?;
            match branch.tip {
                Some(tip) => tip,
                None => return Ok(Json(Vec::new())),
            }
        }
        _ => {
            let one = "nodes takes a node or a branch".into();
            return Err((StatusCode::BAD_REQUEST, one));
        }
    };
    let path = host.path(&session, &tip).await.map_err(failed)?;
    if path.is_empty() {
        return Err((StatusCode::NOT_FOUND, String::new()));
    }
    Ok(Json(path))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EventsQuery {
    since: Option<Position>,
    until: Option<Position>,
    branch: Option<BranchName>,
}

/// Its events from `since` up to `until` that concern `branch`; or with
/// `Accept: text/event-stream`, every event from `since`, then events and
/// progress as they happen, where `Last-Event-ID`, the last position read,
/// wins over `since`. A stream sends a comment every 15 s it is idle, so
/// proxies keep it open.
async fn events(
    State(host): State<Arc<Host>>,
    Extension(caller): Extension<Caller>,
    Path(session): Path<String>,
    Query(query): Query<EventsQuery>,
    headers: HeaderMap,
) -> Result<Response, (StatusCode, String)> {
    let reached = reach(&host, &caller, &session, None).await;
    reached.map_err(|status| (status, String::new()))?;
    let since = query.since.unwrap_or(0);
    let accept = headers
        .get(header::ACCEPT)
        .and_then(|accept| accept.to_str().ok());
    if !accept.is_some_and(|accept| accept.contains("text/event-stream")) {
        let until = query.until.unwrap_or(Position::MAX);
        let events = host.events(&session, since, until, query.branch.as_ref());
        let events = events
            .await
            .map_err(|error| (failed(error), String::new()))?;
        return Ok(Json(events).into_response());
    }
    if query.until.is_some() || query.branch.is_some() {
        let only = "a stream of events takes only since".into();
        return Err((StatusCode::BAD_REQUEST, only));
    }
    let since = match headers.get("last-event-id") {
        Some(last) => {
            let last = last.to_str().ok().and_then(|last| last.parse().ok());
            let last: Position = last.ok_or((StatusCode::BAD_REQUEST, String::new()))?;
            last.saturating_add(1)
        }
        None => since,
    };
    let updates = host.subscribe(&session, since).await;
    let updates = updates.map_err(|error| (failed(error), String::new()))?;
    let stream = Sse::new(updates.map(server_sent)).keep_alive(KeepAlive::default());
    Ok(stream.into_response())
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

/// The session's owner. One `caller` cannot reach, or that is not
/// `named`, if given, is not found, as is one that is no one's.
async fn reach(
    host: &Host,
    caller: &Caller,
    session: &str,
    named: Option<&str>,
) -> Result<Owner, StatusCode> {
    let owner = host.owner(session).await.map_err(failed)?;
    let named = |owner: &Owner| named.is_none_or(|id| id == owner.id);
    let owner = owner.filter(|owner| caller.reaches(owner) && named(owner));
    owner.ok_or(StatusCode::NOT_FOUND)
}

fn failed(error: impl Display) -> StatusCode {
    tracing::error!(%error, "the store failed");
    StatusCode::INTERNAL_SERVER_ERROR
}
