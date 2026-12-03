use serde::Serialize;
use serde_json::{Value, json};

use crate::blob::{Sent, sent};
use crate::{Contents, Error, Message, ModelCall, Part, Provider, Role, Settings};

/// `messages` goes last, so a longer path only adds bytes at the end.
#[derive(Serialize)]
struct Request<'a> {
    model: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    thinking: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    output_config: Option<Value>,
    stream: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    system: Vec<Value>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tools: Vec<Value>,
    messages: Vec<Turn>,
}

#[derive(Serialize)]
struct Turn {
    role: &'static str,
    content: Vec<Value>,
}

pub fn render(
    path: &[Message],
    call: &ModelCall,
    settings: &Settings,
    contents: &Contents,
) -> Result<Vec<u8>, Error> {
    let mut system: Vec<Value> = match settings.system.as_str() {
        "" => Vec::new(),
        text => vec![json!({"type": "text", "text": text})],
    };
    let mut tools: Vec<Value> = settings
        .tools
        .iter()
        .map(|t| json!({"name": t.name, "description": t.description, "input_schema": t.input_schema}))
        .collect();
    let mut messages = turns(path, contents)?;

    let cache = match &settings.cache_ttl {
        Some(ttl) => json!({"type": "ephemeral", "ttl": ttl}),
        None => json!({"type": "ephemeral"}),
    };
    let last = messages.len().checked_sub(1);
    let previous_user =
        last.and_then(|last| messages[..last].iter().rposition(|t| t.role == "user"));
    for turn in [previous_user, last].into_iter().flatten() {
        breakpoint(messages[turn].content.last_mut(), &cache);
    }
    breakpoint(system.last_mut(), &cache);
    breakpoint(tools.last_mut(), &cache);

    let request = Request {
        model: &call.model,
        max_tokens: settings.max_tokens,
        thinking: settings
            .effort
            .as_ref()
            .map(|_| json!({"type": "adaptive"})),
        output_config: settings
            .effort
            .as_ref()
            .map(|effort| json!({ "effort": effort })),
        stream: true,
        system,
        tools,
        messages,
    };
    Ok(serde_json::to_vec(&request).expect("a request serializes"))
}

fn breakpoint(block: Option<&mut Value>, cache: &Value) {
    if let Some(Value::Object(block)) = block {
        block.insert("cache_control".into(), cache.clone());
    }
}

/// Tool results are user turns, and turns of one role merge.
fn turns(path: &[Message], contents: &Contents) -> Result<Vec<Turn>, Error> {
    let mut turns: Vec<Turn> = Vec::new();
    for message in path {
        let blocks = blocks(&message.content, contents)?;
        let (role, content) = match message.role {
            Role::User => ("user", blocks),
            Role::Assistant => ("assistant", blocks),
            Role::Tool => {
                let mut result = json!({
                    "type": "tool_result",
                    "tool_use_id": message.tool_call_id,
                    "content": blocks,
                });
                if message.error {
                    result["is_error"] = json!(true);
                }
                ("user", vec![result])
            }
        };
        match turns.last_mut() {
            _ if content.is_empty() => {}
            Some(turn) if turn.role == role => turn.content.extend(content),
            _ => turns.push(Turn { role, content }),
        }
    }
    Ok(turns)
}

/// Empty text is refused, and a tool's input must be an object.
fn blocks(content: &[Part], contents: &Contents) -> Result<Vec<Value>, Error> {
    let base64 = |mime: &str, data| json!({"type": "base64", "media_type": mime, "data": data});
    let document = |source, name: Option<&str>| {
        let mut document = json!({"type": "document", "source": source});
        if let Some(name) = name {
            document["title"] = json!(name);
        }
        document
    };
    let blocks = sent(content, contents)?.into_iter().filter_map(|part| {
        Some(match part {
            Sent::Text(text) if text.is_empty() => return None,
            Sent::Text(text) => json!({"type": "text", "text": text}),
            Sent::Image { mime, base64: data } => {
                json!({"type": "image", "source": base64(&mime, data)})
            }
            Sent::Pdf { name, base64: data } => document(base64("application/pdf", data), name),
            Sent::Document { name, text } => {
                let source = json!({"type": "text", "media_type": "text/plain", "data": text});
                document(source, name)
            }
            Sent::ToolCall {
                id,
                name,
                arguments,
            } => {
                let input = match arguments {
                    Value::Object(_) => arguments.clone(),
                    _ => json!({}),
                };
                json!({"type": "tool_use", "id": id, "name": name, "input": input})
            }
            Sent::Reasoning {
                provider: Provider::Anthropic,
                block,
            } => block.clone(),
            Sent::Reasoning { .. } => return None,
        })
    });
    Ok(blocks.collect())
}
