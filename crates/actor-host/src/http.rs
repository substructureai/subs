use std::sync::Arc;

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::sse::{self, Sse};
use axum::routing::get;
use axum::{Json, Router};
use futures_util::{Stream, StreamExt};
use serde::Deserialize;
use serde_json::json;
use substructure::{Action, Branch, BranchName, Command, Event, Node, NodeId, Position};

use crate::{Error, Host, StoreError, Update};

/// The sessions over HTTP. It has no auth, so whoever mounts it adds that.
pub fn router(host: Arc<Host>) -> Router {
    Router::new()
        .route(
            "/sessions/{session}/branches/{branch}",
            get(branch).post(act),
        )
        .route("/sessions/{session}/head", get(head))
        .route("/sessions/{session}/nodes/{node}/path", get(path))
        .route("/sessions/{session}/events", get(events))
        .route("/sessions/{session}/stream", get(stream))
        .with_state(host)
}

async fn act(
    State(host): State<Arc<Host>>,
    Path((session, branch)): Path<(String, BranchName)>,
    Json(action): Json<Action>,
) -> Result<Json<Vec<Event>>, (StatusCode, String)> {
    match host.apply(&session, &branch, Command::Act(action)).await {
        Ok(events) => Ok(Json(events)),
        Err(Error::Refused(refused)) => Err((StatusCode::BAD_REQUEST, refused.to_string())),
        Err(Error::Store(error)) => Err((store_failed(error), String::new())),
    }
}

async fn branch(
    State(host): State<Arc<Host>>,
    Path((session, branch)): Path<(String, BranchName)>,
) -> Result<Json<Branch>, StatusCode> {
    let branch = host.branch(&session, &branch).map_err(store_failed)?;
    branch.map(Json).ok_or(StatusCode::NOT_FOUND)
}

async fn head(
    State(host): State<Arc<Host>>,
    Path(session): Path<String>,
) -> Result<Json<Position>, StatusCode> {
    host.head(&session).map(Json).map_err(store_failed)
}

async fn path(
    State(host): State<Arc<Host>>,
    Path((session, node)): Path<(String, NodeId)>,
) -> Result<Json<Vec<Node>>, StatusCode> {
    let path = host.path(&session, &node).map_err(store_failed)?;
    if path.is_empty() {
        return Err(StatusCode::NOT_FOUND);
    }
    Ok(Json(path))
}

#[derive(Deserialize)]
struct EventsQuery {
    since: Option<Position>,
    until: Option<Position>,
    branch: Option<BranchName>,
}

async fn events(
    State(host): State<Arc<Host>>,
    Path(session): Path<String>,
    Query(query): Query<EventsQuery>,
) -> Result<Json<Vec<Event>>, StatusCode> {
    let since = query.since.unwrap_or(0);
    let until = query.until.unwrap_or(Position::MAX);
    let events = host.events(&session, since, until, query.branch.as_ref());
    events.map(Json).map_err(store_failed)
}

#[derive(Deserialize)]
struct StreamQuery {
    since: Option<Position>,
}

/// `Last-Event-ID` is the last position read, and wins over `since`.
async fn stream(
    State(host): State<Arc<Host>>,
    Path(session): Path<String>,
    Query(query): Query<StreamQuery>,
    headers: HeaderMap,
) -> Result<Sse<impl Stream<Item = Result<sse::Event, axum::Error>>>, StatusCode> {
    let since = match headers.get("last-event-id") {
        Some(last) => {
            let last = last.to_str().ok().and_then(|last| last.parse().ok());
            let last: Position = last.ok_or(StatusCode::BAD_REQUEST)?;
            last.saturating_add(1)
        }
        None => query.since.unwrap_or(0),
    };
    let updates = host.subscribe(&session, since).await;
    Ok(Sse::new(updates.map_err(store_failed)?.map(server_sent)))
}

fn server_sent(update: Update) -> Result<sse::Event, axum::Error> {
    let sent = sse::Event::default();
    match update {
        Update::Event { position, event } => sent.id(position.to_string()).json_data(event),
        Update::Progress { call, body } => sent
            .event("progress")
            .json_data(json!({ "call": call, "body": body })),
    }
}

fn store_failed(error: StoreError) -> StatusCode {
    tracing::error!(%error, "the store failed");
    StatusCode::INTERNAL_SERVER_ERROR
}
