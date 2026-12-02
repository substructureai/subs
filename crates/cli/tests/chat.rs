use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::extract::State;
use axum::routing::post;
use futures_util::stream;
use serde_json::json;
use subs_v2::{Config, chat, serve};
use tempfile::tempdir;
use tokio::net::TcpListener;

type Answers = Arc<Mutex<VecDeque<String>>>;

/// A provider that streams `answers` in order, one per request.
async fn provider(answers: Vec<String>) -> String {
    let answers: Answers = Arc::new(Mutex::new(answers.into()));
    let next = |State(answers): State<Answers>| async move {
        answers.lock().unwrap().pop_front().expect("an answer")
    };
    let app = Router::new()
        .route("/v1/chat/completions", post(next))
        .with_state(answers);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    url
}

fn answer(text: &str) -> String {
    let chunks = [
        json!({"choices": [{"index": 0, "delta": {"content": text}, "finish_reason": null}]}),
        json!({"choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]}),
        json!({"choices": [], "usage": {"prompt_tokens": 10, "completion_tokens": 5}}),
    ];
    let chunks = chunks.iter().map(|chunk| format!("data: {chunk}\n\n"));
    chunks.collect::<String>() + "data: [DONE]\n\n"
}

async fn chat_once(url: &str, session: &str, line: &str) -> String {
    let mut out = Vec::new();
    let lines = stream::iter([line.to_owned()]);
    chat(url, session, None, lines, &mut out).await.unwrap();
    String::from_utf8(out).unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_typed_line_prints_the_models_answer() {
    let provider = provider(vec![
        include_str!("../../agent/tests/streams/openai.sse").to_owned(),
        answer("It declares one module."),
        answer("You're welcome."),
    ])
    .await;
    let dir = tempdir().unwrap();
    let database = dir.path().join("sessions.db");
    let config = Config::parse(&format!(
        "database = {database:?}\nlisten = \"127.0.0.1:0\"\n\
         [llm.gpt]\nprovider = \"openai\"\nbase_url = {provider:?}\n\
         [agent.default]\nllm = \"gpt\"\nmodel = \"gpt-5.1\"\n"
    ))
    .unwrap();
    let manifest = config
        .manifest(|name| (name == "OPENAI_API_KEY").then(|| "key".into()))
        .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { serve(&config.database, Arc::new(manifest), listener).await });

    let first = chat_once(&url, "s1", "What is in lib.rs?").await;
    let again = chat_once(&url, "s1", "Thanks").await;

    assert_eq!(
        first,
        "session s1\nI'll read it.\n[read]\n[read error]\nIt declares one module.\n"
    );
    assert_eq!(again, "session s1\nYou're welcome.\n");
    let other = chat(&url, "s1", Some("coder"), stream::empty(), Vec::new()).await;
    assert_eq!(
        other.err().unwrap().to_string(),
        "the session runs agent default, so it cannot run coder"
    );
}
