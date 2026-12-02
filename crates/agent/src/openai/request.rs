use serde::Serialize;
use serde_json::{Value, json};

use super::models::takes_temperature;
use crate::{Message, ModelCall};

/// `messages` goes last, so a longer path only adds bytes at the end.
#[derive(Serialize)]
struct Request<'a> {
    model: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_completion_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    temperature: Option<f64>,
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
    let effort = call.effort.as_deref();
    let system =
        (!call.system.is_empty()).then(|| json!({"role": "system", "content": call.system}));
    let request = Request {
        model: &call.model,
        max_completion_tokens: call.max_tokens,
        temperature: call
            .temperature
            .filter(|_| takes_temperature(&call.model, effort)),
        reasoning_effort: effort,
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

fn message(message: &Message) -> Value {
    let mut out = json!({
        "role": message.role,
        "content": (!message.content.is_empty()).then_some(&message.content),
    });
    if !message.tool_calls.is_empty() {
        out["tool_calls"] = message
            .tool_calls
            .iter()
            .map(|c| {
                let arguments = match &c.arguments {
                    Value::String(raw) => raw.clone(),
                    json => json.to_string(),
                };
                json!({"id": c.id, "type": "function", "function": {"name": c.name, "arguments": arguments}})
            })
            .collect();
    }
    if let Some(id) = &message.tool_call_id {
        out["tool_call_id"] = json!(id);
    }
    out
}
