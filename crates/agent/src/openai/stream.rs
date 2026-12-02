use serde::Deserialize;
use serde_json::json;

use crate::reply::arguments;
use crate::{Delta, Error, Message, Part, Provider, Reasoning, Reply, Role, Stop, ToolCall, Usage};

#[derive(Default)]
pub struct Stream {
    text: String,
    reasoning: String,
    calls: Vec<Call>,
    stop: Option<Stop>,
    usage: Usage,
}

#[derive(Default)]
struct Call {
    id: String,
    name: String,
    arguments: String,
}

#[derive(Deserialize)]
struct Chunk {
    #[serde(default)]
    choices: Vec<Choice>,
    usage: Option<Counts>,
}

#[derive(Deserialize)]
struct Choice {
    delta: Option<ChunkDelta>,
    finish_reason: Option<String>,
}

#[derive(Deserialize)]
struct ChunkDelta {
    content: Option<String>,
    #[serde(alias = "reasoning_content")]
    reasoning: Option<String>,
    tool_calls: Option<Vec<CallDelta>>,
}

#[derive(Deserialize)]
struct CallDelta {
    index: usize,
    id: Option<String>,
    function: Option<FunctionDelta>,
}

#[derive(Default, Deserialize)]
struct FunctionDelta {
    name: Option<String>,
    arguments: Option<String>,
}

#[derive(Deserialize)]
struct Counts {
    #[serde(default)]
    prompt_tokens: u64,
    #[serde(default)]
    completion_tokens: u64,
    prompt_tokens_details: Option<Details>,
}

#[derive(Default, Deserialize)]
struct Details {
    #[serde(default)]
    cached_tokens: u64,
    #[serde(default)]
    cache_write_tokens: u64,
}

impl Stream {
    pub fn data(&mut self, data: &str) -> Result<Vec<Delta>, Error> {
        if data == "[DONE]" {
            return Ok(Vec::new());
        }
        let chunk: Chunk = serde_json::from_str(data).map_err(|e| Error::Stream(e.to_string()))?;
        if let Some(counts) = chunk.usage {
            let details = counts.prompt_tokens_details.unwrap_or_default();
            let (read, write) = (details.cached_tokens, details.cache_write_tokens);
            self.usage = Usage {
                input: counts.prompt_tokens.saturating_sub(read + write),
                output: counts.completion_tokens,
                cache_read: read,
                cache_write: write,
            };
        }
        let mut deltas = Vec::new();
        for choice in chunk.choices {
            if let Some(delta) = choice.delta {
                self.read(delta, &mut deltas);
            }
            if let Some(reason) = choice.finish_reason {
                self.stop = Some(match reason.as_str() {
                    "stop" => Stop::End,
                    "tool_calls" => Stop::ToolUse,
                    "length" => Stop::MaxTokens,
                    _ => Stop::Other(reason),
                });
            }
        }
        Ok(deltas)
    }

    fn read(&mut self, delta: ChunkDelta, deltas: &mut Vec<Delta>) {
        if let Some(thought) = delta.reasoning.filter(|t| !t.is_empty()) {
            self.reasoning.push_str(&thought);
            deltas.push(Delta::Reasoning(thought));
        }
        if let Some(text) = delta.content.filter(|t| !t.is_empty()) {
            self.text.push_str(&text);
            deltas.push(Delta::Text(text));
        }
        for part in delta.tool_calls.into_iter().flatten() {
            if self.calls.len() <= part.index {
                self.calls.resize_with(part.index + 1, Call::default);
            }
            let call = &mut self.calls[part.index];
            let function = part.function.unwrap_or_default();
            if let Some(id) = part.id {
                call.id = id;
            }
            if let Some(name) = function.name {
                call.name = name;
            }
            call.arguments
                .push_str(&function.arguments.unwrap_or_default());
        }
    }

    pub fn finish(self) -> Result<Reply, Error> {
        let stop = self.stop.ok_or(Error::Unfinished)?;
        let message = Message {
            role: Role::Assistant,
            content: match self.text.is_empty() {
                true => Vec::new(),
                false => vec![Part::Text { text: self.text }],
            },
            tool_calls: self
                .calls
                .into_iter()
                .map(|c| ToolCall {
                    id: c.id,
                    name: c.name,
                    arguments: arguments(c.arguments),
                })
                .collect(),
            tool_call_id: None,
            reasoning: (!self.reasoning.is_empty()).then(|| Reasoning {
                provider: Provider::Openai,
                blocks: vec![json!({ "reasoning": self.reasoning })],
            }),
        };
        Ok(Reply {
            message,
            stop,
            usage: self.usage,
        })
    }
}
