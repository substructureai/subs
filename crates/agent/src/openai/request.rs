use std::mem;

use serde::Serialize;
use serde_json::{Value, json};

use crate::blob::{Inline, inline, text};
use crate::{Contents, Error, Message, ModelCall, Part, Role, Settings};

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
    let system = (!settings.system.is_empty())
        .then(|| json!({"role": "system", "content": settings.system}));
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

/// Text, files and tool calls, with a tool message's files apart;
/// reasoning is not sent back.
fn rendered(message: &Message, contents: &Contents) -> Result<(Value, Vec<Value>), Error> {
    let mut content = Vec::new();
    let mut calls = Vec::new();
    for part in &message.content {
        match part {
            Part::Text { shown: false, .. } => {}
            Part::Text {
                text: inline, blob, ..
            } => {
                let text = text(inline, blob.as_deref(), contents)?;
                content.push(json!({"type": "text", "text": text}));
            }
            Part::Blob { shown: false, .. } => {}
            Part::Blob {
                hash, mime, name, ..
            } => content.push(block(inline(hash, mime, name.as_deref(), contents)?)),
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

fn block(inline: Inline) -> Value {
    match inline {
        Inline::Text { text, .. } => json!({"type": "text", "text": text}),
        Inline::Image { mime, base64 } => {
            let url = format!("data:{mime};base64,{base64}");
            json!({"type": "image_url", "image_url": {"url": url}})
        }
        Inline::Pdf { name, base64 } => {
            let data = format!("data:application/pdf;base64,{base64}");
            json!({"type": "file", "file": {"filename": name, "file_data": data}})
        }
    }
}
