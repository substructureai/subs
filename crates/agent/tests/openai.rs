mod support;

use serde_json::{Value, json};
use substructure_agent::{
    Delta, Error, Message, ModelCall, Parser, Part, Provider, Stop, Usage, render,
};
use support::*;

fn request(path: &[Message], call: &ModelCall) -> Value {
    serde_json::from_slice(&render(path, call, Provider::Openai).unwrap()).unwrap()
}

#[test]
fn a_streamed_reply_renders_back_as_the_next_assistant_message() {
    let (deltas, reply) = parse(Provider::Openai, include_str!("streams/openai.sse")).unwrap();
    assert_eq!(
        deltas,
        [
            Delta::Reasoning("Needs the file.".into()),
            Delta::Text("I'll read ".into()),
            Delta::Text("it.".into()),
        ]
    );
    assert_eq!(reply.stop, Stop::ToolUse);
    assert_eq!(
        reply.usage,
        Usage {
            input: 176,
            output: 30,
            cache_read: 1024,
            cache_write: 0
        }
    );
    assert!(
        !reply
            .message
            .content
            .iter()
            .any(|p| matches!(p, Part::Reasoning { .. }))
    );

    let stored: Message =
        serde_json::from_value(serde_json::to_value(&reply.message).unwrap()).unwrap();
    let path = [
        Message::user("Read lib.rs"),
        stored,
        Message::tool("call_01", "mod a;"),
    ];
    let request = request(&path, &model_call(Provider::Openai));
    assert_eq!(
        request["messages"][2],
        json!({"role": "assistant", "content": [{"type": "text", "text": "I'll read it."}],
            "tool_calls": [{"id": "call_01", "type": "function",
                "function": {"name": "read", "arguments": "{\"path\":\"src/lib.rs\"}"}}]})
    );
    assert_eq!(
        request["messages"][3],
        json!({"role": "tool", "tool_call_id": "call_01", "content": [{"type": "text", "text": "mod a;"}]})
    );
}

#[test]
fn settings_come_from_the_call() {
    let path = [Message::user("Hi")];
    let call = ModelCall {
        max_tokens: Some(8000),
        cache_key: Some("session-1".into()),
        ..model_call(Provider::Openai)
    };
    let asked = request(&path, &call);
    assert_eq!(asked["max_completion_tokens"], 8000);
    assert_eq!(asked["reasoning_effort"], "medium");
    assert_eq!(asked["prompt_cache_key"], "session-1");
    let plain = request(&path, &model_call(Provider::Openai));
    for key in ["max_completion_tokens", "prompt_cache_key", "temperature"] {
        assert_eq!(plain.get(key), None, "{key}");
    }
}

#[test]
fn an_assistant_message_with_nothing_in_it_sends_empty_content() {
    let path = [
        Message::user("Hi"),
        assistant(Vec::new()),
        Message::user("Again"),
    ];
    let request = request(&path, &model_call(Provider::Openai));
    assert_eq!(request["messages"][2]["content"], "");
}

#[test]
fn a_delta_may_carry_both_reasoning_fields() {
    let mut parser = Parser::new(Provider::Openai);
    let line = r#"data: {"choices":[{"delta":{"reasoning":"x","reasoning_content":"x"}}]}"#;
    assert_eq!(parser.line(line), Ok(vec![Delta::Reasoning("x".into())]));
}

#[test]
fn a_stream_that_fails_or_stops_short_is_an_error() {
    let mut parser = Parser::new(Provider::Openai);
    let line = r#"data: {"error":{"message":"upstream overloaded","code":502}}"#;
    assert!(matches!(parser.line(line), Err(Error::Stream(_))));

    let stream = include_str!("streams/openai.sse");
    let cut = &stream[..stream.find(r#""choices":[],"usage""#).unwrap()];
    let cut = &cut[..cut.rfind('\n').unwrap()];
    assert_eq!(parse(Provider::Openai, cut).unwrap_err(), Error::Unfinished);
}
