use serde::Serialize;
use serde_json::value::RawValue;
use serde_json::{Value, json};

use crate::blob::{Sent, found, sent};
use crate::{Contents, Error, Message, ModelCall, Part, Provider, Role, Settings, Target, Tool};

/// The beta that lets a request say what to do with reasoning bound to
/// another prefix.
pub const BINDING_BETA: &str = "thinking-binding-controls-2026-08-01";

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
    messages: Vec<Turn<'a>>,
}

#[derive(Serialize)]
struct Turn<'a> {
    role: &'static str,
    content: Vec<Block<'a>>,
}

/// A content block. A tool call's input is the model's own text.
#[derive(Serialize)]
#[serde(untagged)]
enum Block<'a> {
    Json(Value),
    ToolUse {
        r#type: &'static str,
        id: &'a str,
        name: &'a str,
        input: &'a RawValue,
    },
}

/// A `system` message must follow a user's or tool results, and come last
/// or before an answer.
pub fn render(
    path: &[Message],
    call: &ModelCall,
    settings: &Settings,
    target: &Target,
    contents: &Contents,
) -> Result<Vec<u8>, Error> {
    let mut system: Vec<Value> = match settings.system_text() {
        text if text.is_empty() => Vec::new(),
        text => vec![json!({"type": "text", "text": text})],
    };
    let mut tools: Vec<Value> = settings.tools.iter().map(seen).collect();
    let mut messages = turns(path, settings, &target.binding, contents)?;
    for (at, turn) in messages.iter().enumerate() {
        let after_user = at > 0 && messages[at - 1].role == "user";
        let before_answer = messages
            .get(at + 1)
            .is_none_or(|next| next.role == "assistant");
        if turn.role == "system" && !(after_user && before_answer) {
            let rule =
                "a system message follows a user's or tool results, last or before an answer";
            return Err(Error::Failed(rule.into()));
        }
    }

    let cache = match &settings.cache_ttl {
        Some(ttl) => json!({"type": "ephemeral", "ttl": ttl}),
        None => json!({"type": "ephemeral"}),
    };
    let last = messages.len().checked_sub(1);
    let previous_user =
        last.and_then(|last| messages[..last].iter().rposition(|t| t.role == "user"));
    for turn in [previous_user, last].into_iter().flatten() {
        if let Some(Block::Json(block)) = messages[turn].content.last_mut() {
            breakpoint(Some(block), &cache);
        }
    }
    breakpoint(system.last_mut(), &cache);
    let loaded = settings.tools.iter().rposition(|tool| !tool.defer);
    breakpoint(loaded.and_then(|at| tools.get_mut(at)), &cache);

    let request = Request {
        model: &call.model,
        max_tokens: settings.max_tokens,
        thinking: settings.effort.as_ref().map(|_| match target.drop_block {
            true => json!({"type": "adaptive", "block_binding": {"prefix_mismatch_behavior": "drop_block"}}),
            false => json!({"type": "adaptive"}),
        }),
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

/// A deferred tool is marked so; it takes no breakpoint.
fn seen(tool: &Tool) -> Value {
    let mut seen = tool.seen();
    if tool.defer {
        seen["defer_loading"] = json!(true);
    }
    seen
}

fn breakpoint(block: Option<&mut Value>, cache: &Value) {
    if let Some(Value::Object(block)) = block {
        block.insert("cache_control".into(), cache.clone());
    }
}

/// Tool results are user turns, and turns of one role merge. Reasoning
/// goes back only under the `binding` it was made with.
fn turns<'a>(
    path: &'a [Message],
    settings: &Settings,
    binding: &str,
    contents: &'a Contents,
) -> Result<Vec<Turn<'a>>, Error> {
    let mut turns: Vec<Turn> = Vec::new();
    for message in path {
        let blocks = blocks(&message.content, settings, binding, contents)?;
        let (role, content) = match message.role {
            Role::User => ("user", blocks),
            Role::Assistant => ("assistant", blocks),
            Role::System
                if blocks
                    .iter()
                    .any(|block| !matches!(block, Block::Json(json) if json["type"] == "text")) =>
            {
                return Err(Error::Failed("a system message holds only text".into()));
            }
            Role::System => ("system", blocks),
            Role::Tool => {
                let blocks = serde_json::to_value(blocks);
                let mut result = json!({
                    "type": "tool_result",
                    "tool_use_id": message.tool_call_id,
                    "content": blocks.map_err(|error| Error::Failed(error.to_string()))?,
                });
                if message.error {
                    result["is_error"] = json!(true);
                }
                ("user", vec![Block::Json(result)])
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

/// Empty text is refused, and a tool's input must be an object: its text
/// as the model sent it, or else `{}`. Tool references go as references
/// only if each names a tool `settings` defers, and else as text.
fn blocks<'a>(
    content: &'a [Part],
    settings: &Settings,
    binding: &str,
    contents: &'a Contents,
) -> Result<Vec<Block<'a>>, Error> {
    let referable = content.iter().all(|part| match part {
        Part::ToolReference { name } => settings.tool(name).is_some_and(|tool| tool.defer),
        _ => true,
    });
    let base64 = |mime: &str, data| json!({"type": "base64", "media_type": mime, "data": data});
    let document = |source, name: Option<&str>| {
        let mut document = json!({"type": "document", "source": source});
        if let Some(name) = name {
            document["title"] = json!(name);
        }
        document
    };
    let blocks = sent(content, contents)?.into_iter().filter_map(|part| {
        Some(Block::Json(match part {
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
            } => match serde_json::from_str::<&RawValue>(arguments) {
                Ok(input) if input.get().starts_with('{') => {
                    return Some(Block::ToolUse {
                        r#type: "tool_use",
                        id,
                        name,
                        input,
                    });
                }
                _ => json!({"type": "tool_use", "id": id, "name": name, "input": {}}),
            },
            Sent::Reasoning {
                provider: Provider::Anthropic,
                block,
                binding: made,
            } if made.is_none_or(|made| made == binding) => block.clone(),
            Sent::Reasoning { .. } => return None,
            Sent::ToolReference(name) if referable => {
                json!({"type": "tool_reference", "tool_name": name})
            }
            Sent::ToolReference(name) => json!({"type": "text", "text": found(name)}),
        }))
    });
    Ok(blocks.collect())
}
