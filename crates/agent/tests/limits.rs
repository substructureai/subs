//! Answers the model did not finish, or that say nothing.

mod support;

use std::path::Path;
use std::sync::Arc;

use serde_json::{Value, json};
use substructure::{BRANCH, Outcome, Position};
use substructure_agent::{
    Agent, CLIENT, CodeMode, Config, MODEL, Manifest, Message, ModelCall, OUTPUT_LIMIT, Price,
    Profile, Provider, RUN_CODE, Subagent, Tool, render,
};
use substructure_host::{Host, Update};
use support::host::*;
use support::provider::{Answer, serve};
use support::{LEAD, RESEARCHER, last_said, manifest, sse};
use tempfile::tempdir;

const LIMIT: &str = "response exceeded the 64,000 output token maximum";
const CUT_OFF: &str = "[The answer was cut off at the output token limit.]";
const NOT_RUN: &str = "This call was cut off at the output token limit, so it did not run. Call \
    again with less, in more than one call if need be.";

/// Agent `lead`, which may write 64,000 tokens, and its `researcher`.
fn host(dir: &Path, url: &str, codemode: Option<CodeMode>) -> Arc<Host> {
    let researcher = Subagent {
        name: "researcher".into(),
        description: "Finds sources.".into(),
        agent: Some("researcher".into()),
        config: None,
    };
    let lead = Agent {
        max_tokens: Some(64_000),
        subagents: Some(vec![researcher]),
        codemode,
        ..support::agent(LEAD)
    };
    let agents = vec![("lead", lead), ("researcher", support::agent(RESEARCHER))];
    let mut manifest = manifest(url, agents, vec![]);
    let priced = Profile {
        price: Some(Price {
            input: Some(1.0),
            output: Some(2.0),
            cache_read: None,
            cache_write: None,
        }),
        ..Profile::default()
    };
    let claude = manifest.llms.get_mut("claude").unwrap();
    claude.models.insert(LEAD.into(), priced);
    support::host::host(dir, Arc::new(manifest))
}

fn stopped(blocks: &[Vec<Value>], stop: &str) -> Answer {
    reply(json!({"input_tokens": 10}), blocks, stop)
}

/// The model thinking until it was cut off, so its thought is unsigned.
fn only_thinks(index: usize) -> Vec<Value> {
    let mut thought = thinking(index, "Where to start?");
    thought.pop();
    thought
}

/// The model cut off as it calls `name`.
fn cut_call(name: &str) -> Answer {
    let mut call = tool_use(0, "t1", name, json!({}));
    call[1]["delta"]["partial_json"] = json!(r#"{"path": "a.html", "text": "<h"#);
    stopped(&[call], "max_tokens")
}

fn failed(reason: &str) -> (Outcome, Option<Value>) {
    (Outcome::Error, Some(json!({ "message": reason })))
}

#[tokio::test(flavor = "multi_thread")]
async fn a_model_that_uses_its_limit_thinking_fails_the_turn_untried_again_and_keeps_its_cost() {
    let cut = stopped(&[only_thinks(0)], "max_tokens");
    let provider = serve(vec![cut, answer("Hello.")]).await;
    let dir = tempdir().unwrap();
    let host = host(dir.path(), &provider.url, None);

    let mut updates = turn_in(&host, SESSION, "lead", json!("Hi.")).await;

    let attributes = model_closed(&mut updates).await;
    assert_eq!(attributes["stop"], "max_tokens");
    assert_eq!(attributes["output"], 5);
    assert!(attributes["cost"].as_f64().unwrap() > 0.0);
    assert_eq!(closed(&mut updates, BRANCH).await, failed(LIMIT));
    let events = host.events(SESSION, 0, Position::MAX, None).await.unwrap();
    let body = json!({"message": LIMIT, "code": OUTPUT_LIMIT});
    assert!(events.iter().any(|event| json!(event)["body"] == body));

    ask(&host, &mut updates, "two", "Again?").await;
    let sent = provider.sent();
    assert_eq!(sent.len(), 2);
    assert_eq!(last_said(&sent[1]), "Again?");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cut_off_answer_is_kept_and_marked_without_the_thought_it_was_cut_off_in() {
    let cut = stopped(&[text(0, "First,"), only_thinks(1)], "max_tokens");
    let provider = serve(vec![cut, answer("second.")]).await;
    let dir = tempdir().unwrap();
    let host = host(dir.path(), &provider.url, None);

    let mut updates = turn_in(&host, SESSION, "lead", json!("Go.")).await;

    let mut kept = finished("First,");
    kept["truncated"] = json!(true);
    assert_eq!(
        closed(&mut updates, BRANCH).await,
        (Outcome::Ok, Some(kept))
    );
    ask(&host, &mut updates, "two", "continue").await;
    let sent = &provider.sent()[1]["messages"][1];
    assert_eq!(sent["role"], "assistant");
    assert_eq!(sent["content"].as_array().unwrap().len(), 1);
    assert_eq!(sent["content"][0]["text"], "First,");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_tool_call_cut_off_does_not_run_and_the_model_is_told_once() {
    let codemode = Some(CodeMode::default());
    for (name, codemode) in [("file_write", None), (RUN_CODE, codemode)] {
        let again = [cut_call(name), answer("Smaller.")];
        let twice = [cut_call(name), cut_call(name)];
        for (answers, ends) in [(again, None), (twice, Some(LIMIT))] {
            let provider = serve(answers.into()).await;
            let dir = tempdir().unwrap();
            let host = host(dir.path(), &provider.url, codemode.clone());

            let mut updates = turn_in(&host, SESSION, "lead", json!("Go.")).await;

            let ended = closed(&mut updates, BRANCH).await;
            match ends {
                Some(reason) => assert_eq!(ended, failed(reason)),
                None => assert_eq!(ended, (Outcome::Ok, Some(finished("Smaller.")))),
            }
            let sent = provider.sent();
            assert_eq!(sent.len(), 2);
            assert_eq!(last_said(&sent[1]), NOT_RUN);
            assert_eq!(sent[1]["messages"][1]["content"][0]["input"], json!({}));
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_answer_that_used_the_whole_limit_was_cut_off_whatever_the_provider_says() {
    let mut call = tool_use(0, "t1", "file_write", json!({}));
    call[1]["delta"]["partial_json"] = json!(r#"{"path": "a.html", "text": "<h"#);
    let cut = || asks(std::slice::from_ref(&call));
    let provider = serve(vec![cut(), cut()]).await;
    let dir = tempdir().unwrap();
    let host = host(dir.path(), &provider.url, None);
    // Each answer uses 5 tokens.
    let few = json!({"content": "Go.", "config": {"max_tokens": 5}});
    let mut updates = turn_in(&host, SESSION, "lead", few).await;
    assert_eq!(model_closed(&mut updates).await["stop"], "max_tokens");
    let reason = "response exceeded the 5 output token maximum";
    assert_eq!(closed(&mut updates, BRANCH).await, failed(reason));
    assert_eq!(last_said(&provider.sent()[1]), NOT_RUN);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_empty_response_is_tried_once_more_and_both_are_paid_for() {
    let empty = || stopped(&[text(0, "\n")], "end_turn");
    let provider = serve(vec![
        answer("Hi."),
        empty(),
        answer("Hello."),
        empty(),
        empty(),
    ])
    .await;
    let dir = tempdir().unwrap();
    let host = host(dir.path(), &provider.url, None);

    let mut updates = turn_in(&host, SESSION, "lead", json!("One.")).await;
    let once = model_closed(&mut updates).await["cost"].as_f64().unwrap();
    closed(&mut updates, BRANCH).await;

    send(&host, SESSION, "two", json!("Two.")).await;
    let mut progress = Vec::new();
    let twice = loop {
        match next(&mut updates).await {
            Update::Progress { body, .. } => progress.push(body),
            Update::Event { event, .. } => {
                let event = json!(*event);
                if event["type"] == "call.closed" && event["call"]["kind"] == MODEL {
                    break event["attributes"]["cost"].as_f64().unwrap();
                }
            }
        }
    };
    let restarted = [
        json!({"text": "\n"}),
        json!({"restart": true}),
        json!({"text": "Hello."}),
    ];
    assert_eq!(progress, restarted);
    assert!((twice - 2.0 * once).abs() < 1e-12);
    let answered = (Outcome::Ok, Some(finished("Hello.")));
    assert_eq!(closed(&mut updates, BRANCH).await, answered);

    send(&host, SESSION, "three", json!("Three.")).await;
    let nothing = failed("the model returned an empty response");
    assert_eq!(closed(&mut updates, BRANCH).await, nothing);
    assert_eq!(provider.sent().len(), 5);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_response_stopped_for_safety_fails_the_turn_whatever_it_said() {
    let provider = serve(vec![stopped(&[text(0, "Well,")], "refusal")]).await;
    let dir = tempdir().unwrap();
    let host = host(dir.path(), &provider.url, None);
    let mut updates = turn_in(&host, SESSION, "lead", json!("Hi.")).await;
    let refused = failed("response stopped due to safety reasons");
    assert_eq!(closed(&mut updates, BRANCH).await, refused);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_subagents_cut_off_answer_says_so_to_its_caller() {
    let cut = || stopped(&[text(0, "Two papers:")], "max_tokens");
    let background = json!({"agent": "researcher", "task": "Find.", "background": true});
    let background = asks(&[tool_use(0, "t1", "subagent", background)]);
    let blocking = vec![delegates("researcher", "Find."), cut(), answer("Done.")];
    let provider = serve(blocking).await;
    let dir = tempdir().unwrap();
    let host_ = host(dir.path(), &provider.url, None);
    let mut updates = turn_in(&host_, SESSION, "lead", json!("Go.")).await;
    ended(&mut updates, "turn").await;
    let sent = json!(provider.sent()[2]["messages"][2]).to_string();
    assert!(
        sent.contains("Two papers:") && sent.contains(CUT_OFF),
        "{sent}"
    );

    let live = support::provider::serve_live().await;
    live.push(LEAD, background);
    live.push(RESEARCHER, cut());
    live.push(LEAD, answer("Waiting."));
    live.push(LEAD, answer("Done."));
    let dir = tempdir().unwrap();
    let host = host(dir.path(), &live.url, None);
    let mut updates = turn_in(&host, SESSION, "lead", json!("Go.")).await;
    ended(&mut updates, "turn").await;
    let sent = json!(live.sent(LEAD).last().unwrap()["messages"]).to_string();
    assert!(
        sent.contains("Two papers:") && sent.contains(CUT_OFF),
        "{sent}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn openais_length_and_filter_are_the_same_stops() {
    let gpt = |delta: Value, finish: &str| {
        let events = [
            json!({"choices": [{"delta": delta, "finish_reason": finish}]}),
            json!({"choices": [], "usage": {"prompt_tokens": 10, "completion_tokens": 5}}),
        ];
        support::parse(substructure_agent::Provider::Openai, &sse(&events)).unwrap()
    };
    let (_, cut) = gpt(json!({"reasoning": "Hm."}), "length");
    assert_eq!(json!(cut.stop), "max_tokens");
    assert!(cut.message.says_nothing());
    let (_, filtered) = gpt(json!({"content": "Well,"}), "content_filter");
    assert_eq!(json!(filtered.stop), "refusal");
}

/// Agent `lead`, which one request may ask three times.
fn thrice(url: &str) -> Manifest {
    let lead = Agent {
        max_model_calls: Some(3),
        ..support::agent(LEAD)
    };
    manifest(url, vec![("lead", lead)], vec![])
}

fn lists(id: &str) -> Answer {
    asks(&[tool_use(0, id, "file_list", json!({"ref": "main"}))])
}

const LAST: &str = "The limit of 3 model calls for one request is reached, so no more tools can \
    run. Answer now with what you have, say that the limit stopped you, and say what is left to do.";

#[tokio::test(flavor = "multi_thread")]
async fn the_last_model_call_a_request_may_make_calls_no_tool_and_the_next_request_starts_over() {
    let provider = serve(vec![
        lists("t1"),
        lists("t2"),
        answer("So far, nothing."),
        lists("t3"),
        answer("Done."),
    ])
    .await;
    let dir = tempdir().unwrap();
    let host = support::host::host(dir.path(), Arc::new(thrice(&provider.url)));

    let mut updates = turn_in(&host, SESSION, "lead", json!("Go.")).await;

    assert_eq!(ended(&mut updates, "turn").await.0, Outcome::Ok);
    ask(&host, &mut updates, "two", "Go on.").await;
    let sent = provider.sent();
    let choices: Vec<&Value> = sent.iter().map(|sent| &sent["tool_choice"]).collect();
    let none = json!({"type": "none"});
    assert_eq!(
        choices,
        [
            &Value::Null,
            &Value::Null,
            &none,
            &Value::Null,
            &Value::Null
        ]
    );
    assert_eq!(sent[2]["tools"], sent[1]["tools"]);
    assert_eq!(last_said(&sent[2]), LAST);
    assert_eq!(last_said(&sent[3]), "Go on.");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_model_that_calls_a_tool_in_its_last_call_fails_the_request() {
    let provider = serve(vec![lists("t1"), lists("t2"), lists("t3")]).await;
    let dir = tempdir().unwrap();
    let host = support::host::host(dir.path(), Arc::new(thrice(&provider.url)));

    let mut updates = turn_in(&host, SESSION, "lead", json!("Go.")).await;

    let over = "the limit of 3 model calls for one request is reached";
    assert_eq!(ended(&mut updates, "turn").await, failed(over));
    assert_eq!(provider.sent().len(), 3);
}

#[test]
fn openai_is_told_that_no_tool_can_be_called_if_any_is_offered() {
    let choice = |tools: Vec<Tool>| {
        let config = Config {
            tools,
            ..support::config(Provider::Openai)
        };
        let call = ModelCall {
            no_tools: true,
            ..ModelCall::default()
        };
        let path = [Message::user("Hi.")];
        let target = support::target(Provider::Openai, &config);
        let bytes = render(&path, &call, &config, &target, &Default::default()).unwrap();
        serde_json::from_slice::<Value>(&bytes).unwrap()["tool_choice"].take()
    };
    let tool = Tool::new("look", "", json!({"type": "object"}), CLIENT);
    assert_eq!(choice(vec![tool]), "none");
    assert_eq!(choice(vec![]), Value::Null);
}
