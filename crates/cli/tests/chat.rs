use std::collections::{HashMap, VecDeque};
use std::path::Path;
use std::sync::{Arc, Mutex};

use actor_host::{Executor, Host, Run, SqliteBlobs, router};
use async_trait::async_trait;
use axum::extract::State;
use axum::routing::post;
use axum::{Json, Router};
use futures_util::stream;
use serde_json::{Value, json};
use subs_v2::{Config, chat, serve};
use substructure::{
    Action, BRANCH, CallId, Close, Command, DECIDE, Decision, Event, NewCall, Outcome, Position,
};
use tempfile::tempdir;
use tokio::net::TcpListener;

type Answers = Arc<Mutex<VecDeque<String>>>;
type Requests = Arc<Mutex<Vec<Value>>>;

/// A provider that streams `answers` in order, one per request, and keeps
/// the requests.
async fn provider(answers: Vec<String>) -> (String, Requests) {
    let answers: Answers = Arc::new(Mutex::new(answers.into()));
    let requests = Requests::default();
    let next = |State((answers, requests)): State<(Answers, Requests)>,
                Json(request): Json<Value>| async move {
        requests.lock().unwrap().push(request);
        answers.lock().unwrap().pop_front().expect("an answer")
    };
    let app = Router::new()
        .route("/v1/chat/completions", post(next))
        .with_state((answers, requests.clone()));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (url, requests)
}

/// Serves agent `default` on `provider`, with its database in `dir`.
async fn served(provider: &str, dir: &Path) -> String {
    let database = dir.join("sessions.db");
    let config = Config::parse(&format!(
        "database = {database:?}\nlisten = \"127.0.0.1:0\"\n\
         [llm.gpt]\nprovider = \"openai\"\nbase_url = {provider:?}\n\
         [agent.default]\nllm = \"gpt\"\nmodel = \"gpt-5.1\"\n\
         [agent.default.default]\nmax_inline = 4096\n"
    ))
    .unwrap();
    let manifest = config
        .manifest(|name| (name == "OPENAI_API_KEY").then(|| "key".into()))
        .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { serve(&config, Arc::new(manifest), listener).await });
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
async fn a_typed_line_prints_the_models_answer_and_a_retry_starts_a_new_line() {
    let reads = include_str!("../../agent/tests/streams/openai.sse")
        .replace(r#""name":"read""#, r#""name":"read_attachment""#)
        .replace(r#"\"path\""#, r#"\"blob\""#);
    let cut_off = json!({"choices": [{"index": 0, "delta": {"content": "I'll"}}]});
    let (provider, _) = provider(vec![
        format!("data: {cut_off}\n\n"),
        reads,
        answer("It declares one module."),
        answer("You're welcome."),
    ])
    .await;
    let dir = tempdir().unwrap();
    let url = served(&provider, dir.path()).await;

    let first = chat_once(&url, "s1", "What is in lib.rs?").await;
    let again = chat_once(&url, "s1", "Thanks").await;

    assert_eq!(
        first,
        "session s1\nI'll\nI'll read it.\n[read_attachment]\n[read_attachment error]\nIt declares one module.\n"
    );
    assert_eq!(again, "session s1\nYou're welcome.\n");
    let other = chat(&url, "s1", Some("coder"), stream::empty(), Vec::new()).await;
    assert_eq!(
        other.err().unwrap().to_string(),
        "the session runs agent default, so it cannot run coder"
    );
}

/// A worker that asks a question for each request, and closes it with the
/// answer.
struct Asks;

#[async_trait]
impl Executor for Asks {
    async fn run(&self, run: Run) -> Command {
        let decision: Decision = serde_json::from_value(run.body).unwrap();
        let (since, until) = (decision.since, decision.until);
        let events = run
            .host
            .events(&run.session, since, until, Some(&decision.branch));
        let action = events
            .await
            .unwrap()
            .into_iter()
            .find_map(|event| match event {
                Event::CallOpened { call, .. } if call.id == decision.current => {
                    Some(Action::Call(NewCall {
                        id: CallId(format!("{}-question", call.id.0)),
                        kind: "interrupt".into(),
                        branch: decision.branch.clone(),
                        body: json!("Go on?"),
                        ..Default::default()
                    }))
                }
                Event::CallClosed { call, body, .. } if call.kind == "interrupt" => {
                    Some(Action::Close(Close {
                        body,
                        ..Close::new(decision.current.clone(), Outcome::Ok)
                    }))
                }
                _ => None,
            });
        Command::Decide {
            call: run.call.id,
            actions: action.into_iter().collect(),
            state: None,
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_question_is_answered_with_the_next_line() {
    let dir = tempdir().unwrap();
    let executors = HashMap::from([(DECIDE.to_owned(), Arc::new(Asks) as Arc<dyn Executor>)]);
    let host = Host::start(dir.path().join("sessions.db"), executors).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let blobs = SqliteBlobs::open(dir.path().join("sessions.db"), 1 << 20).unwrap();
    let app = router(host.clone(), Arc::new(blobs), 1 << 20);
    tokio::spawn(async move { axum::serve(listener, app).await });

    let lines = ["Start.", "yes", "Again.", " maybe later "].map(str::to_owned);
    let mut out = Vec::new();
    chat(&url, "s1", None, stream::iter(lines), &mut out)
        .await
        .unwrap();

    let question = "[?] \"Go on?\"\n";
    assert_eq!(
        String::from_utf8(out).unwrap(),
        format!("session s1\n{question}{question}")
    );
    let events = host.events("s1", 0, Position::MAX, None).await.unwrap();
    let answers: Vec<Value> = events
        .into_iter()
        .filter_map(|event| match event {
            Event::CallClosed { call, body, .. } if call.kind == BRANCH => body,
            _ => None,
        })
        .collect();
    assert_eq!(answers, [json!("yes"), json!("maybe later")]);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_attached_file_goes_with_the_next_line() {
    let (provider, requests) = provider(vec![answer("Read src first.")]).await;
    let dir = tempdir().unwrap();
    let url = served(&provider, dir.path()).await;
    let notes = dir.path().join("notes.md");
    std::fs::write(&notes, "# Notes\nRead src first.\n").unwrap();
    let missing = dir.path().join("missing.md");
    let lines = [
        format!("/attach {}", notes.display()),
        format!("/attach {}", missing.display()),
        "What do they say?".to_owned(),
    ];

    let mut out = Vec::new();
    chat(&url, "s1", None, stream::iter(lines), &mut out)
        .await
        .unwrap();

    let out = String::from_utf8(out).unwrap();
    let out: Vec<&str> = out.lines().collect();
    assert_eq!(out[1], "[attached notes.md, text/markdown, 24 bytes]");
    assert!(out[2].starts_with("[error] could not read "), "{}", out[2]);
    assert_eq!(out[3], "Read src first.");
    let sent = &requests.lock().unwrap()[0]["messages"][0]["content"];
    let file = json!({"type": "text", "text": "# Notes\nRead src first.\n"});
    let line = json!({"type": "text", "text": "What do they say?"});
    assert_eq!(*sent, json!([file, line]));
}
