mod support;

use serde_json::{Value, json};
use substructure_agent::{Delta, Message, ModelCall, Provider, Stop, Usage, render};
use support::*;

fn request(path: &[Message], call: &ModelCall) -> Value {
    serde_json::from_slice(&render(path, call).unwrap()).unwrap()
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
fn the_cache_key_and_settings_come_from_the_call() {
    let call = |model: &str, effort: Option<&str>| ModelCall {
        model: model.into(),
        temperature: Some(0.5),
        effort: effort.map(Into::into),
        cache_key: Some("session-1".into()),
        ..model_call(Provider::Openai)
    };
    let settings = |call: ModelCall| {
        let request = request(&[Message::user("Hi")], &call);
        ["prompt_cache_key", "temperature", "reasoning_effort"].map(|key| request[key].clone())
    };
    assert_eq!(
        settings(call("gpt-4.1", None)),
        [json!("session-1"), json!(0.5), Value::Null]
    );
    assert_eq!(
        settings(call("gpt-5", None)),
        [json!("session-1"), Value::Null, Value::Null]
    );
    assert_eq!(
        settings(call("gpt-5.1", Some("none"))),
        [json!("session-1"), json!(0.5), json!("none")]
    );
    assert!(
        request(&[Message::user("Hi")], &model_call(Provider::Openai))
            .get("prompt_cache_key")
            .is_none()
    );
}
