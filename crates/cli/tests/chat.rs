use std::collections::{HashMap, VecDeque};
use std::path::Path;
use std::sync::{Arc, Mutex};

use actor_host::{Executor, Host, router};
use axum::Router;
use axum::extract::State;
use axum::routing::post;
use futures_util::stream;
use serde_json::{Value, json};
use subs_v2::{Config, chat, serve};
use substructure::DECIDE;
use substructure_agent::{
    Gate, MODEL, Manifest, McpExecutor, ModelExecutor, TOOL, ToolUse, Worker,
};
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

/// Agent `default` on the provider at `url`, keeping sessions in `dir`.
fn config(dir: &Path, url: &str) -> (Config, Manifest) {
    let database = dir.join("sessions.db");
    let config = Config::parse(&format!(
        "database = {database:?}\nlisten = \"127.0.0.1:0\"\n\
         [llm.gpt]\nprovider = \"openai\"\nbase_url = {url:?}\n\
         [agent.default]\nllm = \"gpt\"\nmodel = \"gpt-5.1\"\n"
    ))
    .unwrap();
    let manifest = config
        .manifest(|name| (name == "OPENAI_API_KEY").then(|| "key".into()))
        .unwrap();
    (config, manifest)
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
    let (config, manifest) = config(dir.path(), &provider);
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

/// Asks before every tool, and runs it if approved.
struct Approvals;

impl Gate for Approvals {
    fn ask(&self, _: &str, tool: &ToolUse) -> Option<Value> {
        Some(tool.arguments.clone())
    }

    fn answer(&self, _: &str, _: &ToolUse, answer: &Value) -> Result<(), String> {
        match &answer["approve"] {
            Value::Bool(true) => Ok(()),
            _ => Err(answer["text"].as_str().unwrap_or_default().to_owned()),
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_question_is_answered_with_the_next_line() {
    let read = include_str!("../../agent/tests/streams/openai.sse").to_owned();
    let provider = provider(vec![
        read.clone(),
        answer("It declares one module."),
        read,
        answer("I won't."),
    ])
    .await;
    let dir = tempdir().unwrap();
    let (config, manifest) = config(dir.path(), &provider);
    let catalog = Arc::new(manifest);
    let mcp = Arc::new(McpExecutor::new(catalog.clone()));
    let executors = HashMap::from([
        (
            MODEL.to_owned(),
            Arc::new(ModelExecutor::new(catalog.clone())) as Arc<dyn Executor>,
        ),
        (TOOL.to_owned(), mcp.clone()),
        (
            DECIDE.to_owned(),
            Arc::new(Worker::new(catalog, mcp).with_gate(Approvals)),
        ),
    ]);
    let host = Host::start(&config.database, executors).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, router(host)).await });

    let lines = ["What is in lib.rs?", "y", "And again?", "no, leave it"];
    let mut out = Vec::new();
    let lines = stream::iter(lines.map(str::to_owned));
    chat(&url, "s1", None, lines, &mut out).await.unwrap();

    let asked = r#"[read?] {"path":"src/lib.rs"}"#;
    assert_eq!(
        String::from_utf8(out).unwrap(),
        format!(
            "session s1\nI'll read it.\n{asked}\n[read]\n[read error]\nIt declares one module.\n\
             I'll read it.\n{asked}\nI won't.\n"
        )
    );
}
