use serde::Serialize;
use serde_json::{Value, json};

use super::models::Rules;
use crate::{Message, ModelCall, Part, Provider, Role};

const MAX_TOKENS: u64 = 4096;

/// `messages` goes last, so a longer path only adds bytes at the end.
#[derive(Serialize)]
struct Request<'a> {
    model: &'a str,
    max_tokens: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    temperature: Option<f64>,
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
    let rules = Rules::of(&call.model);
    let (thinking, output_config) = match &call.effort {
        Some(effort) => (
            rules.adaptive.then(|| json!({"type": "adaptive"})),
            Some(json!({ "effort": effort })),
        ),
        None => (
            rules.thinks_unasked.then(|| json!({"type": "disabled"})),
            None,
        ),
    };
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

    let last = messages.len().checked_sub(1);
    let previous_user =
        last.and_then(|last| messages[..last].iter().rposition(|t| t.role == "user"));
    for turn in [previous_user, last].into_iter().flatten() {
        breakpoint(messages[turn].content.last_mut());
    }
    breakpoint(system.last_mut());
    breakpoint(tools.last_mut());

    let request = Request {
        model: &call.model,
        max_tokens: call.max_tokens.unwrap_or(MAX_TOKENS).min(rules.max_output),
        temperature: call.temperature.filter(|_| rules.temperature),
        thinking,
        output_config,
        stream: true,
        system,
        tools,
        messages,
    };
    serde_json::to_vec(&request).expect("a request serializes")
}

fn breakpoint(block: Option<&mut Value>) {
    if let Some(block) = block {
        block["cache_control"] = json!({"type": "ephemeral"});
    }
}

/// Tool results are user turns, and turns of one role merge.
fn turns(path: &[Message]) -> Vec<Turn> {
    let mut turns: Vec<Turn> = Vec::new();
    for message in path {
        let (role, content) = match message.role {
            Role::User => ("user", text(&message.content)),
            Role::Tool => (
                "user",
                vec![json!({
                    "type": "tool_result",
                    "tool_use_id": message.tool_call_id,
                    "content": text(&message.content),
                })],
            ),
            Role::Assistant => {
                let thoughts = message
                    .reasoning
                    .iter()
                    .filter(|r| r.provider == Provider::Anthropic)
                    .flat_map(|r| r.blocks.iter().cloned());
                let calls = message.tool_calls.iter().map(|c| {
                    json!({"type": "tool_use", "id": c.id, "name": c.name, "input": c.arguments})
                });
                (
                    "assistant",
                    thoughts
                        .chain(text(&message.content))
                        .chain(calls)
                        .collect(),
                )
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

/// Empty text blocks are refused.
fn text(content: &[Part]) -> Vec<Value> {
    content
        .iter()
        .map(|Part::Text { text }| text)
        .filter(|text| !text.is_empty())
        .map(|text| json!({"type": "text", "text": text}))
        .collect()
}
