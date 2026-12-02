use serde::Serialize;
use serde_json::{Value, json};

use crate::{Message, ModelCall, Part};

/// `messages` goes last, so a longer path only adds bytes at the end.
#[derive(Serialize)]
struct Request<'a> {
    model: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_completion_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning_effort: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    prompt_cache_key: Option<&'a str>,
    stream: bool,
    stream_options: Value,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tools: Vec<Value>,
    messages: Vec<Value>,
}

pub fn render(path: &[Message], call: &ModelCall) -> Vec<u8> {
    let system =
        (!call.system.is_empty()).then(|| json!({"role": "system", "content": call.system}));
    let request = Request {
        model: &call.model,
        max_completion_tokens: call.max_tokens,
        reasoning_effort: call.effort.as_deref(),
        prompt_cache_key: call.cache_key.as_deref(),
        stream: true,
        stream_options: json!({"include_usage": true}),
        tools: call
            .tools
            .iter()
            .map(|t| {
                json!({"type": "function", "function": {
                    "name": t.name, "description": t.description, "parameters": t.input_schema,
                }})
            })
            .collect(),
        messages: system.into_iter().chain(path.iter().map(message)).collect(),
    };
    serde_json::to_vec(&request).expect("a request serializes")
}

/// Text and tool calls; reasoning is not sent back.
fn message(message: &Message) -> Value {
    let mut text = Vec::new();
    let mut calls = Vec::new();
    for part in &message.content {
        match part {
            Part::Text { text: t } => text.push(json!({"type": "text", "text": t})),
            Part::ToolCall {
                id,
                name,
                arguments,
            } => {
                let arguments = match arguments {
                    Value::String(raw) => raw.clone(),
                    json => json.to_string(),
                };
                calls.push(json!({"id": id, "type": "function", "function": {"name": name, "arguments": arguments}}));
            }
            Part::Reasoning { .. } => {}
        }
    }
    let mut out = json!({
        "role": message.role,
        "content": if text.is_empty() { json!("") } else { json!(text) },
    });
    if !calls.is_empty() {
        out["tool_calls"] = json!(calls);
    }
    if let Some(id) = &message.tool_call_id {
        out["tool_call_id"] = json!(id);
    }
    out
}
