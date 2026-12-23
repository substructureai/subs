use serde::Deserialize;
use serde_json::value::RawValue;
use serde_json::{Value, json};

use crate::error::ended;
use crate::reply::arguments;
use crate::{Delta, Error, Message, Part, Provider, Reply, Stop, Usage};

#[derive(Default)]
pub struct Stream {
    blocks: Vec<Block>,
    stop: Option<Stop>,
    usage: Usage,
    transformations: Vec<Value>,
}

enum Block {
    Text(String),
    Thinking {
        thinking: String,
        signature: String,
    },
    RedactedThinking(String),
    ToolUse {
        id: String,
        name: String,
        json: String,
    },
    Other,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Event {
    MessageStart {
        message: Start,
    },
    ContentBlockStart {
        content_block: StartBlock,
    },
    ContentBlockDelta {
        index: usize,
        delta: BlockDelta,
    },
    MessageDelta {
        delta: Stopped,
        usage: Option<Counts>,
        input_transformations: Option<Vec<Value>>,
    },
    Error {
        error: Failure,
    },
    #[serde(other)]
    Other,
}

#[derive(Deserialize)]
struct Start {
    usage: Option<Counts>,
    input_transformations: Option<Vec<Value>>,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum StartBlock {
    Text,
    Thinking,
    RedactedThinking {
        data: String,
    },
    ToolUse {
        id: String,
        name: String,
    },
    #[serde(other)]
    Other,
}

/// A block's start, for a tool call's input as sent, which a tagged enum
/// can't keep.
#[derive(Deserialize)]
struct Started<'a> {
    #[serde(borrow)]
    content_block: Given<'a>,
}

#[derive(Deserialize)]
struct Given<'a> {
    #[serde(borrow)]
    input: Option<&'a RawValue>,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum BlockDelta {
    TextDelta {
        text: String,
    },
    ThinkingDelta {
        thinking: String,
    },
    SignatureDelta {
        signature: String,
    },
    InputJsonDelta {
        partial_json: String,
    },
    #[serde(other)]
    Other,
}

#[derive(Deserialize)]
struct Stopped {
    stop_reason: Option<String>,
}

#[derive(Deserialize)]
struct Counts {
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    cache_read_input_tokens: Option<u64>,
    cache_creation_input_tokens: Option<u64>,
}

#[derive(Deserialize)]
struct Failure {
    #[serde(rename = "type")]
    kind: String,
    message: String,
}

impl Stream {
    pub fn data(&mut self, data: &str) -> Result<Vec<Delta>, Error> {
        let event =
            serde_json::from_str(data).map_err(|e| Error::Failed(format!("stream: {e}")))?;
        let delta = match event {
            Event::MessageStart { message } => {
                self.count(message.usage);
                self.transform(message.input_transformations);
                None
            }
            Event::ContentBlockStart { content_block } => {
                self.blocks.push(match content_block {
                    StartBlock::Text => Block::Text(String::new()),
                    StartBlock::Thinking => Block::Thinking {
                        thinking: String::new(),
                        signature: String::new(),
                    },
                    StartBlock::RedactedThinking { data } => Block::RedactedThinking(data),
                    StartBlock::ToolUse { id, name } => {
                        let given = serde_json::from_str::<Started>(data).ok();
                        let given = given.and_then(|started| started.content_block.input);
                        let given = given.map(RawValue::get).filter(|input| *input != "{}");
                        Block::ToolUse {
                            id,
                            name,
                            json: given.unwrap_or_default().to_owned(),
                        }
                    }
                    StartBlock::Other => Block::Other,
                });
                None
            }
            Event::ContentBlockDelta { index, delta } => {
                match (self.blocks.get_mut(index), delta) {
                    (Some(Block::Text(text)), BlockDelta::TextDelta { text: more }) => {
                        text.push_str(&more);
                        Some(Delta::Text(more))
                    }
                    (
                        Some(Block::Thinking { thinking, .. }),
                        BlockDelta::ThinkingDelta { thinking: more },
                    ) => {
                        thinking.push_str(&more);
                        Some(Delta::Reasoning(more))
                    }
                    (
                        Some(Block::Thinking { signature, .. }),
                        BlockDelta::SignatureDelta { signature: more },
                    ) => {
                        signature.push_str(&more);
                        None
                    }
                    (
                        Some(Block::ToolUse { id, name, json }),
                        BlockDelta::InputJsonDelta { partial_json },
                    ) => {
                        json.push_str(&partial_json);
                        Some(Delta::ToolCall {
                            id: id.clone(),
                            name: name.clone(),
                            arguments: partial_json,
                        })
                    }
                    _ => None,
                }
            }
            Event::MessageDelta {
                delta,
                usage,
                input_transformations,
            } => {
                self.count(usage);
                self.transform(input_transformations);
                self.stop = delta.stop_reason.map(|reason| match reason.as_str() {
                    "end_turn" | "stop_sequence" => Stop::End,
                    "tool_use" => Stop::ToolUse,
                    "max_tokens" => Stop::MaxTokens,
                    "refusal" => Stop::Refusal,
                    _ => Stop::Other(reason),
                });
                None
            }
            Event::Error { error } => {
                let reason = format!("{}: {}", error.kind, error.message);
                return Err(match error.kind.as_str() {
                    "overloaded_error" | "api_error" => Error::Unfinished(reason),
                    _ => Error::Failed(format!("stream: {reason}")),
                });
            }
            Event::Other => None,
        };
        Ok(delta.into_iter().collect())
    }

    fn count(&mut self, counts: Option<Counts>) {
        let Some(counts) = counts else { return };
        let usage = &mut self.usage;
        usage.input = counts.input_tokens.unwrap_or(usage.input);
        usage.output = counts.output_tokens.unwrap_or(usage.output);
        usage.cache_read = counts.cache_read_input_tokens.unwrap_or(usage.cache_read);
        usage.cache_write = counts
            .cache_creation_input_tokens
            .unwrap_or(usage.cache_write);
    }

    /// A later list, as after a fallback mid-stream, replaces the first.
    fn transform(&mut self, transformations: Option<Vec<Value>>) {
        if let Some(transformations) = transformations {
            self.transformations = transformations;
        }
    }

    /// Thinking cut off has no signature, and the API takes none back
    /// without one.
    pub fn finish(self) -> Result<Reply, Error> {
        let stop = self.stop.ok_or_else(ended)?;
        let cut = stop == Stop::MaxTokens;
        let reasoning = |block| Part::Reasoning {
            provider: Provider::Anthropic,
            block,
            binding: None,
        };
        let content = self
            .blocks
            .into_iter()
            .filter_map(|block| match block {
                Block::Text(text) => Some(Part::text(text)),
                Block::Thinking { signature, .. } if cut && signature.is_empty() => None,
                Block::Thinking {
                    thinking,
                    signature,
                } => Some(reasoning(
                    json!({"type": "thinking", "thinking": thinking, "signature": signature}),
                )),
                Block::RedactedThinking(data) => Some(reasoning(
                    json!({"type": "redacted_thinking", "data": data}),
                )),
                Block::ToolUse { id, name, json } => Some(Part::ToolCall {
                    id,
                    name,
                    arguments: arguments(json),
                }),
                Block::Other => None,
            })
            .collect();
        Ok(Reply {
            message: Message {
                content,
                ..Message::assistant("")
            },
            stop,
            usage: self.usage,
            cost: None,
            input_transformations: self.transformations,
        })
    }
}
