mod support;

use std::collections::HashMap;

use serde_json::{Value, json};
use substructure_agent::{
    Delta, Llm, Message, Parser, Part, Provider, Settings, Stop, Usage, render,
};
use support::*;

fn request(path: &[Message], settings: &Settings) -> Value {
    serde_json::from_slice(
        &render(
            path,
            &model_call(Provider::Openai),
            settings,
            &Llm::new(Provider::Openai),
            &HashMap::new(),
        )
        .unwrap(),
    )
    .unwrap()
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
    let request = request(&path, &settings(Provider::Openai));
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
fn an_assistant_message_with_nothing_in_it_sends_empty_content() {
    let path = [
        Message::user("Hi"),
        assistant(Vec::new()),
        Message::user("Again"),
    ];
    let request = request(&path, &settings(Provider::Openai));
    assert_eq!(request["messages"][2]["content"], "");
}

#[test]
fn a_delta_may_carry_both_reasoning_fields() {
    let mut parser = Parser::new(Provider::Openai);
    let line = r#"data: {"choices":[{"delta":{"reasoning":"x","reasoning_content":"x"}}]}"#;
    assert_eq!(parser.line(line), Ok(vec![Delta::Reasoning("x".into())]));
}

#[test]
fn any_index_and_token_count_parse() {
    let mut parser = Parser::new(Provider::Openai);
    let max = u64::MAX;
    let call =
        json!({"index": max, "id": "call_01", "function": {"name": "ls", "arguments": "{}"}});
    let chunk = json!({
        "choices": [{"delta": {"tool_calls": [call]}, "finish_reason": "tool_calls"}],
        "usage": {"prompt_tokens": 1, "completion_tokens": 1,
            "prompt_tokens_details": {"cached_tokens": max, "cache_write_tokens": max}},
    });
    parser.line(&format!("data: {chunk}")).unwrap();
    let reply = parser.finish().unwrap();
    let called = Part::ToolCall {
        id: "call_01".into(),
        name: "ls".into(),
        arguments: json!({}),
    };
    assert_eq!(reply.message.content, [called]);
    assert_eq!(reply.usage.input, 0);
}

#[test]
fn a_tool_results_images_follow_the_tool_results_as_a_user_message() {
    let (path, contents) = attached(Provider::Openai);
    let given = settings(Provider::Openai);
    let bytes = render(
        &path[..4],
        &model_call(Provider::Openai),
        &given,
        &Llm::new(Provider::Openai),
        &contents,
    )
    .unwrap();
    let request: Value = serde_json::from_slice(&bytes).unwrap();

    let messages = request["messages"].as_array().unwrap();
    let roles: Vec<&Value> = messages.iter().map(|m| &m["role"]).collect();
    assert_eq!(
        roles,
        ["system", "user", "assistant", "tool", "tool", "user"]
    );
    let notes = json!({"type": "text", "text": "# Notes\nRead src first.\n"});
    assert_eq!(
        messages[3]["content"],
        json!([{"type": "text", "text": "lib.rs main.rs"}, notes])
    );
    let image =
        json!({"type": "image_url", "image_url": {"url": "data:image/png;base64,iVBORw=="}});
    assert_eq!(messages[5]["content"], json!([image]));
    assert_eq!(messages[1]["content"][1], image);
    assert_eq!(messages[1]["content"][2], notes);
}
