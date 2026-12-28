use std::future::pending;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, FixedOffset};
use serde_json::{Value, json};
use subs::{Api, Config, Log, events, serve, sessions, watch};
use substructure::{Event, Time};
use tokio::net::TcpListener;

/// 2026-12-27 05:32:00 UTC.
const START: u64 = 1_798_349_520_000;

fn utc(time: Time) -> DateTime<FixedOffset> {
    let time = DateTime::from_timestamp_millis(time.0 as i64).unwrap();
    time.fixed_offset()
}

/// A call `id` of `kind` under `parent`, in the tree of `turn`.
fn call(id: &str, kind: &str, parent: Option<&str>) -> Value {
    let maker = parent.map(|_| "main");
    json!({"id": id, "kind": kind, "branch": "main", "maker": maker, "parent": parent,
           "root": if parent.is_some() { "turn" } else { id }, "cause": null, "from": null,
           "trace": null, "deadline": null})
}

fn opened(ms: u64, call: Value, body: Value) -> Value {
    json!({"type": "call.opened", "at": START + ms, "call": call, "body": body})
}

fn closed(ms: u64, call: Value, outcome: &str, body: Value, attributes: Value) -> Value {
    json!({"type": "call.closed", "at": START + ms, "call": call, "outcome": outcome,
           "body": body, "attributes": attributes, "by": null})
}

fn text(text: &str) -> Value {
    json!([{"type": "text", "text": text}])
}

/// A request whose model asks for a tool a person refuses, and has a
/// subagent whose tool fails, and a second request that waits for a person.
fn log() -> Vec<Event> {
    let turn = || call("turn", "branch", None);
    let model = || call("m1", "model", Some("turn"));
    let decide = || call("d1", "decide", Some("turn"));
    let ask = || call("ask", "interrupt", Some("turn"));
    let sub = || {
        let mut sub = call("sub", "branch", Some("turn"));
        sub["branch"] = json!("research");
        sub
    };
    let tool = || call("t1", "mcp", Some("sub"));
    let search = || call("s1", "tool_search", Some("turn"));
    let delete = json!({"kind": "mcp", "server": "db", "name": "Delete", "arguments": {"id": 7}});
    let used = json!({"input": 100, "cache_read": 900, "output": 20, "cost": 0.0125});
    let said = json!({"role": "assistant", "content": [
        {"type": "text", "text": "I'll delete it."},
        {"type": "tool_call", "id": "x", "name": "run_code",
         "arguments": "{\"code\":\"a();\\nb();\"}"}]});
    let mut second = opened(
        70_000,
        call("turn-2", "branch", None),
        json!({"content": "And 8?"}),
    );
    let mut again = opened(
        71_000,
        call("ask-2", "interrupt", Some("turn-2")),
        delete.clone(),
    );
    again["call"]["root"] = json!("turn-2");
    second["call"]["maker"] = Value::Null;
    let events = json!([
        opened(0, turn(), json!({"content": text("Delete row 7.")})),
        opened(10, decide(), json!({})),
        closed(20, decide(), "ok", json!({}), Value::Null),
        opened(20, model(), json!({"cache_key": "s1"})),
        closed(2_020, model(), "ok", said, used),
        opened(2_030, ask(), delete),
        closed(
            9_030,
            ask(),
            "error",
            json!({"message": "Ana said no.\nAsk again."}),
            Value::Null
        ),
        opened(9_100, sub(), json!({"content": "Look."})),
        opened(
            9_200,
            tool(),
            json!({"server": "db", "name": "Count", "arguments": {}})
        ),
        closed(
            9_300,
            tool(),
            "timed_out",
            json!({"message": "x".repeat(200)}),
            Value::Null
        ),
        closed(9_400, sub(), "ok", json!({}), Value::Null),
        opened(9_400, search(), json!({"name": "tool_search"})),
        closed(9_400, search(), "ok", json!({}), Value::Null),
        closed(
            65_000,
            turn(),
            "ok",
            json!({"content": "Refused."}),
            Value::Null
        ),
        second,
        again,
    ]);
    serde_json::from_value(events).unwrap()
}

/// The log, and what it said as each event was added.
fn read(text: bool) -> (Log, Vec<Option<String>>) {
    let mut read = Log::new(utc, text);
    let shown = log().into_iter();
    let shown = shown.map(|event| read.add(event, Time(START + 72_000)));
    let shown = shown.collect();
    (read, shown)
}

#[test]
fn a_log_shows_each_request_and_its_calls_with_time_cost_and_why_one_failed() {
    let (log, _) = read(false);

    let long = "x".repeat(160);
    let expected = format!(
        "     0  2026-12-27 05:32:00  request  1m05s  ok  1 model call  $0.0125
     3  05:32:00  model                                2.0s  ok  1000 in, 20 out  $0.0125
     5  05:32:02  interrupt db.Delete                  7.0s  error  Ana said no.
     7  05:32:09  branch research                      0.3s  ok
     8  05:32:09    db.Count                           0.1s  timed_out  {long}…
    11  05:32:09  tool_search                          0.0s  ok

    14  2026-12-27 05:33:10  request  2.0s  running
    15  05:33:11  interrupt db.Delete                  1.0s  waiting
"
    );
    assert_eq!(log.show(Time(START + 72_000)), expected);
    assert_eq!(log.last(), 14);
}

#[test]
fn what_was_said_is_shown_only_when_asked_for() {
    let (quiet, _) = read(false);
    let (log, _) = read(true);
    let now = Time(START + 72_000);

    let shown = log.show(now);

    assert!(shown.contains("$0.0125\n                  Delete row 7.\n"));
    assert!(shown.contains("$0.0125\n                  I'll delete it.\n"));
    assert!(!quiet.show(now).contains("elete row"));
    assert!(!quiet.show(now).contains("delete it"));
}

#[test]
fn a_log_shows_calls_sent_on_their_own() {
    let find = json!({"toolset": "crm", "server": "crm", "name": "find"});
    let events = json!([
        opened(0, call("a", "mcp", None), find.clone()),
        closed(
            1_500,
            call("a", "mcp", None),
            "ok",
            text("Ana"),
            Value::Null
        ),
        opened(3_000, call("b", "mcp", None), find),
        closed(
            3_100,
            call("b", "mcp", None),
            "error",
            json!({"message": "no"}),
            Value::Null
        ),
    ]);
    let events: Vec<Event> = serde_json::from_value(events).unwrap();
    let mut log = Log::new(utc, true);
    for event in events {
        log.add(event, Time(START));
    }

    assert_eq!(
        log.show(Time(START)),
        "     0  2026-12-27 05:32:00  crm.find  1.5s  ok\n     \
         2  2026-12-27 05:32:03  crm.find  0.1s  error  no\n"
    );
}

#[test]
fn a_log_followed_shows_calls_as_they_close_and_requests_and_questions_as_they_open() {
    let (_, shown) = read(true);

    let shown: Vec<_> = shown.into_iter().map(Option::unwrap_or_default).collect();
    let empty: Vec<_> = shown.iter().map(String::is_empty).collect();

    let (some, none) = (false, true);
    let expected = [
        some, none, none, none, some, some, some, none, none, some, some, none, some, some, some,
        some,
    ];
    assert_eq!(empty, expected);
    assert!(shown[0].contains("Delete row 7."));
    assert!(!shown[13].contains("Delete row 7."));
    assert!(shown[5].contains("waiting"));
}

#[test]
fn one_call_shows_all_it_was_given_and_closed_with_as_plain_text() {
    let (log, _) = read(false);
    let now = Time(START + 72_000);

    let model = log.call(3, now).unwrap();
    let waiting = log.call(15, now).unwrap();

    let (_, given) = model.split_once("\n\n").unwrap();
    assert_eq!(
        given,
        "given:
  cache_key: s1

closed with:
  content:
    - text: I'll delete it.
      type: text
    - arguments:
        code:
          a();
          b();
      id: x
      name: run_code
      type: tool_call
  role: assistant

attributes:
  cache_read: 900
  cost: 0.0125
  input: 100
  output: 20
"
    );
    assert!(waiting.contains("given:\n  arguments:\n    id: 7\n"));
    assert!(!waiting.contains("closed with"));
    assert_eq!(log.call(4, now), None);
}

/// A subs on `dir`'s database, and its config, whose key is `k1`.
async fn served(dir: &Path) -> (Config, String) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let text = format!(
        "database = {:?}\nport = {port}\napi_key = {{ env = \"API_KEY\" }}\n\
         [llm.gpt]\nprovider = \"openai\"\nbase_url = \"http://127.0.0.1:9\"\n\
         [agent.default]\nllm = \"gpt\"\nmodel = \"m\"\n",
        dir.join("sessions.db")
    );
    std::fs::write(dir.join("subs.toml"), &text).unwrap();
    let config = Config::parse(&text).unwrap();
    let key = |_: &str| Some("k1".to_owned());
    let (keys, manifest) = (config.keys(key).unwrap(), config.manifest(key).unwrap());
    tokio::spawn(
        async move { serve(&config, Arc::new(manifest), keys, listener, pending()).await },
    );
    (
        Config::parse(&text).unwrap(),
        format!("http://127.0.0.1:{port}"),
    )
}

async fn act(url: &str, session: &str, action: Value) {
    let posted = reqwest::Client::new().post(format!("{url}/sessions/{session}"));
    let answer = posted.bearer_auth("k1").json(&action).send().await.unwrap();
    assert!(answer.status().is_success());
}

fn fork(branch: &str, owner: &str) -> Value {
    json!({"type": "fork", "branch": branch, "tip": null, "worker": "default", "owner": owner})
}

#[tokio::test(flavor = "multi_thread")]
async fn sessions_are_listed_read_and_watched_with_the_configs_key() {
    let dir = tempfile::tempdir().unwrap();
    let (config, url) = served(dir.path()).await;
    let api = Api::of(&config, |_| Some("k1".into())).unwrap();
    let wrong = Api::of(&config, |_| Some("k2".into())).unwrap();
    act(&url, "s1", fork("main", "ana")).await;
    act(&url, "s2", fork("main", "sam")).await;

    let anas = sessions(&api, Some("ana"), None, 50).await.unwrap();
    let running = sessions(&api, None, Some("running"), 50).await.unwrap();
    let refused = sessions(&wrong, None, None, 50).await.unwrap_err();
    let stored = events(&api, "s1").await.unwrap();
    let later = async {
        tokio::time::sleep(Duration::from_millis(100)).await;
        act(&url, "s1", fork("b", "ana")).await;
    };
    let mut seen = Vec::new();
    let see = |event| {
        seen.push(event);
        Ok(seen.len() < 2)
    };
    let (watched, ()) = tokio::join!(watch(&api, "s1", 0, see), later);
    watched.unwrap();

    let anas: Vec<_> = anas.iter().map(|s| (&*s.session, &*s.owner)).collect();
    assert_eq!(anas, [("s1", "ana")]);
    assert!(running.is_empty());
    assert!(refused.to_string().contains("401 Unauthorized"));
    assert_eq!(stored.len(), 1);
    assert_eq!(seen, events(&api, "s1").await.unwrap());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_session_is_shown_with_nothing_a_terminal_would_obey_and_a_missing_one_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let (_, url) = served(dir.path()).await;
    let send = json!({"type": "send", "id": "turn", "kind": "branch", "branch": "main",
                      "owner": "ana", "body": {"content": "Hi\u{1b}]0;owned\u{7} there"}});
    act(&url, "s1", send).await;
    let config = dir.path().join("subs.toml");
    let subs = async |args: &'static [&'static str]| {
        let mut subs = Command::new(env!("CARGO_BIN_EXE_subs"));
        subs.arg("session")
            .args(args)
            .arg("--config")
            .arg(&config)
            .env("API_KEY", "k1");
        tokio::task::spawn_blocking(move || subs.output().unwrap())
            .await
            .unwrap()
    };

    let shown = subs(&["show", "s1", "--text"]).await;
    let listed = subs(&["list", "--owner", "ana"]).await;
    let missing = subs(&["show", "s2"]).await;

    let shown = String::from_utf8(shown.stdout).unwrap();
    assert!(shown.contains("Hi]0;owned there"), "{shown}");
    assert!(
        String::from_utf8(listed.stdout)
            .unwrap()
            .contains("\ns1       ana")
    );
    assert!(!missing.status.success());
    let why = String::from_utf8(missing.stderr).unwrap();
    assert_eq!(why, "Error: there is no session s2\n");
}
