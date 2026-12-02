mod support;

use serde_json::{Value, json};
use substructure_agent::{Delta, Error, Message, ModelCall, Provider, Stop, Usage, render};
use support::*;

fn request(path: &[Message]) -> Value {
    serde_json::from_slice(&render(path, &model_call(Provider::Anthropic)).unwrap()).unwrap()
}

#[test]
fn breakpoints_sit_on_the_system_the_last_tool_and_the_last_two_user_turns() {
    let path = conversation(Provider::Anthropic);
    for end in 1..=path.len() {
        let Ok(bytes) = render(&path[..end], &model_call(Provider::Anthropic)) else {
            continue;
        };
        let request: Value = serde_json::from_slice(&bytes).unwrap();
        let turns = request["messages"].as_array().unwrap();
        let last = turns.len() - 1;
        let mut expected = vec!["/system/0".to_string(), "/tools/1".to_string()];
        if let Some(user) = turns[..last].iter().rposition(|t| t["role"] == "user") {
            expected.push(format!(
                "/messages/{user}/content/{}",
                turns[user]["content"].as_array().unwrap().len() - 1
            ));
        }
        expected.push(format!(
            "/messages/{last}/content/{}",
            turns[last]["content"].as_array().unwrap().len() - 1
        ));

        let mut found = Vec::new();
        breakpoints(&request, String::new(), &mut found);
        found.sort();
        expected.sort();
        assert_eq!(found, expected);
        assert!(found.len() <= 4);
    }
}

fn breakpoints(value: &Value, at: String, found: &mut Vec<String>) {
    match value {
        Value::Object(map) => {
            if map.contains_key("cache_control") {
                found.push(at.clone());
            }
            for (key, value) in map {
                breakpoints(value, format!("{at}/{key}"), found);
            }
        }
        Value::Array(items) => {
            for (i, value) in items.iter().enumerate() {
                breakpoints(value, format!("{at}/{i}"), found);
            }
        }
        _ => {}
    }
}

#[test]
fn a_streamed_reply_renders_back_as_the_next_assistant_turn() {
    let (deltas, reply) =
        parse(Provider::Anthropic, include_str!("streams/anthropic.sse")).unwrap();
    assert_eq!(
        deltas,
        [
            Delta::Reasoning("The user wants ".into()),
            Delta::Reasoning("the file.".into()),
            Delta::Text("I'll read ".into()),
            Delta::Text("it.".into()),
        ]
    );
    assert_eq!(reply.stop, Stop::ToolUse);
    assert_eq!(
        reply.usage,
        Usage {
            input: 12,
            output: 40,
            cache_read: 1000,
            cache_write: 50
        }
    );

    let stored: Message =
        serde_json::from_value(serde_json::to_value(&reply.message).unwrap()).unwrap();
    let path = [
        Message::user("Read lib.rs"),
        stored,
        Message::tool("toolu_01", "mod a;"),
    ];
    assert_eq!(
        request(&path)["messages"][1],
        json!({"role": "assistant", "content": [
            {"type": "thinking", "thinking": "The user wants the file.", "signature": "EqQBCgIYAhIM1gbcDa9GJwZA2b3hGgxBdjrkzLoky3dl1pkiMOYds"},
            {"type": "text", "text": "I'll read it."},
            {"type": "tool_use", "id": "toolu_01", "name": "read", "input": {"path": "src/lib.rs"}},
        ]})
    );
}

#[test]
fn reasoning_goes_back_only_to_the_provider_that_wrote_it() {
    let turn = &request(&conversation(Provider::Openai))["messages"][1]["content"];
    assert!(
        turn.as_array()
            .unwrap()
            .iter()
            .all(|block| block["type"] != "thinking")
    );
    let turn = &request(&conversation(Provider::Anthropic))["messages"][1]["content"];
    assert_eq!(turn[0]["type"], "thinking");
}

#[test]
fn a_stream_that_fails_or_stops_short_is_an_error() {
    let failed = "data: {\"type\":\"error\",\"error\":{\"type\":\"overloaded_error\",\"message\":\"Overloaded\"}}";
    assert_eq!(
        parse(Provider::Anthropic, failed).unwrap_err(),
        Error::Stream("overloaded_error: Overloaded".into())
    );
    let stream = include_str!("streams/anthropic.sse");
    let cut = &stream[..stream.find("event: message_delta").unwrap()];
    assert_eq!(
        parse(Provider::Anthropic, cut).unwrap_err(),
        Error::Unfinished
    );
}

#[test]
fn settings_are_sent_as_each_model_accepts_them() {
    let settings = |model: &str, effort: Option<&str>| {
        let call = ModelCall {
            model: model.into(),
            max_tokens: Some(100_000),
            temperature: Some(0.5),
            effort: effort.map(Into::into),
            ..model_call(Provider::Anthropic)
        };
        let request: Value =
            serde_json::from_slice(&render(&[Message::user("Hi")], &call).unwrap()).unwrap();
        ["max_tokens", "temperature", "thinking", "output_config"].map(|key| request[key].clone())
    };
    assert_eq!(
        settings("claude-sonnet-4-5-20250929", None),
        [json!(64_000), json!(0.5), Value::Null, Value::Null]
    );
    assert_eq!(
        settings("claude-opus-4-7", Some("high")),
        [
            json!(100_000),
            Value::Null,
            json!({"type": "adaptive"}),
            json!({"effort": "high"})
        ]
    );
    assert_eq!(
        settings("claude-opus-5", None),
        [
            json!(100_000),
            Value::Null,
            json!({"type": "disabled"}),
            Value::Null
        ]
    );
}
