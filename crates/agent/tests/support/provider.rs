use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::{DefaultBodyLimit, Path, State};
use axum::http::{StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Extension, Json};
use futures_util::{StreamExt, stream};
use serde_json::{Value, json};
use tokio::sync::Notify;

/// What the provider answers a request with.
pub enum Answer {
    Stream(String),
    Status(StatusCode, String),
    /// Starts a stream that never ends, then notifies when it is dropped.
    Hang(String, Arc<Notify>),
}

/// A provider on a local port that plays answers in order, and keeps the
/// request bodies, and the paths of the models it was asked about.
pub struct Provider {
    pub url: String,
    pub requests: Arc<Mutex<Vec<Bytes>>>,
    pub looked_up: Arc<Mutex<Vec<String>>>,
}

type Script = Arc<Mutex<(VecDeque<Answer>, Arc<Mutex<Vec<Bytes>>>)>>;

/// A provider that knows no models.
pub async fn serve(answers: Vec<Answer>) -> Provider {
    serve_models(answers, Vec::new()).await
}

/// A provider that lists `models`, as OpenRouter does, and gives each by
/// its id, as Anthropic does.
pub async fn serve_models(answers: Vec<Answer>, models: Vec<Value>) -> Provider {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let looked_up = Arc::new(Mutex::new(Vec::new()));
    let script: Script = Arc::new(Mutex::new((answers.into(), requests.clone())));
    let models = (Arc::new(models), looked_up.clone());
    let app = Router::new()
        .route("/v1/messages", post(answer))
        .route("/v1/chat/completions", post(answer))
        .with_state(script)
        .route("/v1/models", get(list))
        .route("/v1/models/{id}", get(model))
        .layer(Extension(models))
        .layer(DefaultBodyLimit::disable());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    Provider {
        url,
        requests,
        looked_up,
    }
}

type Models = (Arc<Vec<Value>>, Arc<Mutex<Vec<String>>>);

async fn list(Extension((models, looked_up)): Extension<Models>, uri: Uri) -> Json<Value> {
    looked_up.lock().unwrap().push(uri.path().to_owned());
    Json(json!({ "data": *models }))
}

async fn model(
    Extension((models, looked_up)): Extension<Models>,
    Path(id): Path<String>,
    uri: Uri,
) -> Response {
    looked_up.lock().unwrap().push(uri.path().to_owned());
    match models.iter().find(|model| model["id"] == id) {
        Some(model) => Json(model.clone()).into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

async fn answer(State(script): State<Script>, body: Bytes) -> Response {
    let answer = {
        let mut script = script.lock().unwrap();
        script.1.lock().unwrap().push(body);
        script.0.pop_front().expect("an answer for each request")
    };
    let response = Response::builder().header("retry-after", "0");
    match answer {
        Answer::Stream(sse) => response.body(Body::from(sse)),
        Answer::Status(status, body) => response.status(status).body(Body::from(body)),
        Answer::Hang(start, dropped) => {
            let dropped = NotifyOnDrop(dropped);
            let pings = stream::unfold((), |()| async {
                tokio::time::sleep(Duration::from_millis(20)).await;
                Some((": ping\n\n".to_string(), ()))
            });
            let body = stream::once(async { start }).chain(pings).map(move |text| {
                let _ = &dropped;
                Ok::<_, std::convert::Infallible>(text)
            });
            response.body(Body::from_stream(body))
        }
    }
    .unwrap()
}

struct NotifyOnDrop(Arc<Notify>);

impl Drop for NotifyOnDrop {
    fn drop(&mut self) {
        self.0.notify_one();
    }
}
