use std::mem;

use serde::Serialize;
use serde_json::{Value, json};

use crate::blob::{Sent, found, sent};
use crate::{Contents, Error, Message, ModelCall, Role, Settings};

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
    #[serde(skip_serializing_if = "Option::is_none")]
    prompt_cache_retention: Option<&'a str>,
    stream: bool,
    stream_options: Value,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tools: Vec<Value>,
    messages: Vec<Value>,
}

pub fn render(
    path: &[Message],
    call: &ModelCall,
    settings: &Settings,
    contents: &Contents,
) -> Result<Vec<u8>, Error> {
    let system = settings.system_text();
    let system = (!system.is_empty()).then(|| json!({"role": "system", "content": system}));
    let request = Request {
        model: &call.model,
        max_completion_tokens: settings.max_tokens,
        reasoning_effort: settings.effort.as_deref(),
        prompt_cache_key: call.cache_key.as_deref(),
        prompt_cache_retention: settings
            .cache_ttl
            .as_ref()
            .map(|ttl| if ttl == "24h" { "24h" } else { "in_memory" }),
        stream: true,
        stream_options: json!({"include_usage": true}),
        tools: settings
            .tools
            .iter()
            .map(|t| {
                json!({"type": "function", "function": {
                    "name": t.name, "description": t.description, "parameters": t.input_schema,
                }})
            })
            .collect(),
        messages: system
            .into_iter()
            .chain(messages(path, contents)?)
            .collect(),
    };
    Ok(serde_json::to_vec(&request).expect("a request serializes"))
}

/// A tool message holds only text, so the images and files of a run of
/// tool results follow it as a user message.
fn messages(path: &[Message], contents: &Contents) -> Result<Vec<Value>, Error> {
    let mut messages = Vec::new();
    let mut held = Vec::new();
    for message in path {
        if message.role != Role::Tool && !held.is_empty() {
            messages.push(json!({"role": "user", "content": mem::take(&mut held)}));
        }
        let (message, files) = rendered(message, contents)?;
        messages.push(message);
        held.extend(files);
    }
    if !held.is_empty() {
        messages.push(json!({"role": "user", "content": held}));
    }
    Ok(messages)
}

/// Text, files and tool calls, with a tool message's files apart, and tool
/// references as text; reasoning is not sent back. A PDF with no name is
/// `document.pdf`, as OpenAI needs one.
fn rendered(message: &Message, contents: &Contents) -> Result<(Value, Vec<Value>), Error> {
    let mut content = Vec::new();
    let mut calls = Vec::new();
    for part in sent(&message.content, contents)? {
        match part {
            Sent::Text(text) | Sent::Document { text, .. } => {
                content.push(json!({"type": "text", "text": text}));
            }
            Sent::ToolReference(name) => {
                content.push(json!({"type": "text", "text": found(name)}));
            }
            Sent::Image { mime, base64 } => {
                let url = format!("data:{mime};base64,{base64}");
                content.push(json!({"type": "image_url", "image_url": {"url": url}}));
            }
            Sent::Pdf { name, base64 } => {
                let data = format!("data:application/pdf;base64,{base64}");
                let name = name.unwrap_or("document.pdf");
                let file = json!({"filename": name, "file_data": data});
                content.push(json!({"type": "file", "file": file}));
            }
            Sent::ToolCall {
                id,
                name,
                arguments,
            } => {
                calls.push(json!({"id": id, "type": "function", "function": {"name": name, "arguments": arguments}}));
            }
            Sent::Reasoning { .. } => {}
        }
    }
    let mut files = Vec::new();
    if message.role == Role::Tool {
        (content, files) = content
            .into_iter()
            .partition(|block| block["type"] == "text");
    }
    let mut out = json!({
        "role": message.role,
        "content": if content.is_empty() { json!("") } else { json!(content) },
    });
    if !calls.is_empty() {
        out["tool_calls"] = json!(calls);
    }
    if let Some(id) = &message.tool_call_id {
        out["tool_call_id"] = json!(id);
    }
    Ok((out, files))
}
