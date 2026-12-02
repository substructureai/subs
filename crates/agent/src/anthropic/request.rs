use serde::Serialize;
use serde_json::{Value, json};

use crate::{Message, ModelCall, Part, Provider, Role};

const MAX_TOKENS: u64 = 64_000;

/// `messages` goes last, so a longer path only adds bytes at the end.
#[derive(Serialize)]
struct Request<'a> {
    model: &'a str,
    max_tokens: u64,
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

pub fn render(path: &[Message], call: &ModelCall) -> Vec<u8> {
    let mut system: Vec<Value> = match call.system.as_str() {
        "" => Vec::new(),
        text => vec![json!({"type": "text", "text": text})],
    };
    let mut tools: Vec<Value> = call
        .tools
        .iter()
        .map(|t| json!({"name": t.name, "description": t.description, "input_schema": t.input_schema}))
        .collect();
    let mut messages = turns(path);

    let cache = match &call.cache_ttl {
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
        max_tokens: call.max_tokens.unwrap_or(MAX_TOKENS),
        thinking: call.effort.as_ref().map(|_| json!({"type": "adaptive"})),
        output_config: call
            .effort
            .as_ref()
            .map(|effort| json!({ "effort": effort })),
        stream: true,
        system,
        tools,
        messages,
    };
    serde_json::to_vec(&request).expect("a request serializes")
}

fn breakpoint(block: Option<&mut Value>, cache: &Value) {
    if let Some(block) = block {
        block["cache_control"] = cache.clone();
    }
}

/// Tool results are user turns, and turns of one role merge.
fn turns(path: &[Message]) -> Vec<Turn> {
    let mut turns: Vec<Turn> = Vec::new();
    for message in path {
        let (role, content) = match message.role {
            Role::User => ("user", blocks(&message.content)),
            Role::Assistant => ("assistant", blocks(&message.content)),
            Role::Tool => {
                let mut result = json!({
                    "type": "tool_result",
                    "tool_use_id": message.tool_call_id,
                    "content": blocks(&message.content),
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
    turns
}

/// Empty text is refused, and a tool's input must be an object.
fn blocks(content: &[Part]) -> Vec<Value> {
    content
        .iter()
        .filter_map(|part| match part {
            Part::Text { text } if text.is_empty() => None,
            Part::Text { text } => Some(json!({"type": "text", "text": text})),
            Part::ToolCall {
                id,
                name,
                arguments,
            } => {
                let input = match arguments {
                    Value::Object(_) => arguments.clone(),
                    _ => json!({}),
                };
                Some(json!({"type": "tool_use", "id": id, "name": name, "input": input}))
            }
            Part::Reasoning {
                provider: Provider::Anthropic,
                block,
            } => Some(block.clone()),
            Part::Reasoning { .. } => None,
        })
        .collect()
}
