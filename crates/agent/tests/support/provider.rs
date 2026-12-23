use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::{DefaultBodyLimit, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use futures_util::{StreamExt, stream};
use serde_json::Value;
use tokio::sync::Notify;

use super::listen;

/// What the provider answers a request with.
pub enum Answer {
    Stream(String),
    Status(StatusCode, String),
    /// Starts a stream that never ends, then notifies when it is dropped.
    Hang(String, Arc<Notify>),
}

/// A provider on a local port that plays answers in order, and keeps the
/// request bodies.
pub struct Provider {
    pub url: String,
    pub requests: Arc<Mutex<Vec<Bytes>>>,
}

impl Provider {
    /// The requests it was sent, in order.
    pub fn sent(&self) -> Vec<Value> {
        parsed(&self.requests)
    }
}

fn parsed(requests: &Mutex<Vec<Bytes>>) -> Vec<Value> {
    let requests = requests.lock().unwrap();
    let requests = requests.iter().map(|r| serde_json::from_slice(r).unwrap());
    requests.collect()
}

type Script = Arc<Mutex<(VecDeque<Answer>, Arc<Mutex<Vec<Bytes>>>)>>;

pub async fn serve(answers: Vec<Answer>) -> Provider {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let script: Script = Arc::new(Mutex::new((answers.into(), requests.clone())));
    let app = Router::new()
        .route("/v1/messages", post(answer))
        .route("/v1/chat/completions", post(answer))
        .with_state(script)
        .layer(DefaultBodyLimit::disable());
    let url = format!("{}/v1", listen(app).await);
    Provider { url, requests }
}

async fn answer(State(script): State<Script>, body: Bytes) -> Response {
    let refs = refs(std::str::from_utf8(&body).unwrap());
    let answer = {
        let mut script = script.lock().unwrap();
        script.1.lock().unwrap().push(body);
        script.0.pop_front().expect("an answer for each request")
    };
    respond(told(answer, &refs))
}

/// Each snapshot's id in `text`, once, in order.
pub fn refs(text: &str) -> Vec<String> {
    let mut refs: Vec<String> = Vec::new();
    for (at, _) in text.match_indices("ref") {
        let after = text[at + 3..].trim_start_matches([' ', '\\', '"', ':']);
        let id: String = after.chars().take_while(char::is_ascii_hexdigit).collect();
        if id.len() == 8 && !refs.contains(&id) {
            refs.push(id);
        }
    }
    refs
}

/// `answer` with `$REF1` as the first of `refs`, and so on, and `$REF` as
/// the last.
fn told(answer: Answer, refs: &[String]) -> Answer {
    let Answer::Stream(mut sse) = answer else {
        return answer;
    };
    for (at, id) in refs.iter().enumerate().rev() {
        sse = sse.replace(&format!("$REF{}", at + 1), id);
    }
    Answer::Stream(match refs.last() {
        Some(last) => sse.replace("$REF", last),
        None => sse,
    })
}

/// A provider on a local port that answers each model from its own
/// script, in order, waiting up to 10 s for an answer to be pushed, and
/// keeps the request bodies.
pub struct Live {
    pub url: String,
    pub requests: Arc<Mutex<Vec<Bytes>>>,
    answers: Answers,
}

type Answers = Arc<Mutex<HashMap<String, VecDeque<Answer>>>>;

impl Live {
    pub fn push(&self, model: &str, answer: Answer) {
        let mut answers = self.answers.lock().unwrap();
        answers.entry(model.into()).or_default().push_back(answer);
    }

    /// The requests sent for `model`, in order.
    pub fn sent(&self, model: &str) -> Vec<Value> {
        let requests = parsed(&self.requests).into_iter();
        requests
            .filter(|request| request["model"] == model)
            .collect()
    }
}

pub async fn serve_live() -> Live {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let answers = Answers::default();
    let app = Router::new()
        .route("/v1/messages", post(live))
        .with_state((answers.clone(), requests.clone()))
        .layer(DefaultBodyLimit::disable());
    let url = format!("{}/v1", listen(app).await);
    Live {
        url,
        requests,
        answers,
    }
}

async fn live(
    State((answers, requests)): State<(Answers, Arc<Mutex<Vec<Bytes>>>)>,
    body: Bytes,
) -> Response {
    let request: Value = serde_json::from_slice(&body).unwrap();
    let model = request["model"].as_str().unwrap().to_owned();
    requests.lock().unwrap().push(body);
    for _ in 0..1000 {
        let answer = answers
            .lock()
            .unwrap()
            .get_mut(&model)
            .and_then(VecDeque::pop_front);
        if let Some(answer) = answer {
            return respond(answer);
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    (StatusCode::BAD_REQUEST, format!("no answer for {model}")).into_response()
}

fn respond(answer: Answer) -> Response {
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
