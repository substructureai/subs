use std::collections::BTreeMap;

use serde::Deserialize;
use serde_json::Value;

use crate::error::ended;
use crate::reply::arguments;
use crate::{Delta, Error, Message, Part, Reply, Stop, Usage};

#[derive(Default)]
pub struct Stream {
    text: String,
    calls: BTreeMap<usize, Call>,
    stop: Option<Stop>,
    usage: Option<Usage>,
    cost: Option<f64>,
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
    error: Option<Value>,
}

#[derive(Deserialize)]
struct Choice {
    delta: Option<ChunkDelta>,
    finish_reason: Option<String>,
}

#[derive(Deserialize)]
struct ChunkDelta {
    content: Option<String>,
    reasoning: Option<String>,
    reasoning_content: Option<String>,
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
    /// OpenRouter's: what it charged, and if it called the provider with
    /// the account's own key, what the provider charged besides.
    cost: Option<f64>,
    #[serde(default)]
    is_byok: bool,
    cost_details: Option<CostDetails>,
}

#[derive(Deserialize)]
struct CostDetails {
    upstream_inference_cost: Option<f64>,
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
        let chunk: Chunk =
            serde_json::from_str(data).map_err(|e| Error::Failed(format!("stream: {e}")))?;
        if let Some(error) = chunk.error {
            let code = &error["code"];
            let busy = code.as_u64().is_some_and(|code| code >= 500)
                || code == "server_error"
                || error["type"] == "server_error";
            let reason = error.to_string();
            return Err(if busy {
                Error::Unfinished(reason)
            } else {
                Error::Failed(format!("stream: {reason}"))
            });
        }
        if let Some(counts) = chunk.usage {
            let upstream = counts.cost_details.filter(|_| counts.is_byok);
            let upstream = upstream.and_then(|it| it.upstream_inference_cost);
            self.cost = counts.cost.map(|cost| cost + upstream.unwrap_or_default());
            let details = counts.prompt_tokens_details.unwrap_or_default();
            let (read, write) = (details.cached_tokens, details.cache_write_tokens);
            self.usage = Some(Usage {
                input: counts
                    .prompt_tokens
                    .saturating_sub(read.saturating_add(write)),
                output: counts.completion_tokens,
                cache_read: read,
                cache_write: write,
            });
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
                    "content_filter" => Stop::Refusal,
                    _ => Stop::Other(reason),
                });
            }
        }
        Ok(deltas)
    }

    fn read(&mut self, delta: ChunkDelta, deltas: &mut Vec<Delta>) {
        let thought = delta.reasoning.or(delta.reasoning_content);
        if let Some(thought) = thought.filter(|t| !t.is_empty()) {
            deltas.push(Delta::Reasoning(thought));
        }
        if let Some(text) = delta.content.filter(|t| !t.is_empty()) {
            self.text.push_str(&text);
            deltas.push(Delta::Text(text));
        }
        for part in delta.tool_calls.into_iter().flatten() {
            let call = self.calls.entry(part.index).or_default();
            let function = part.function.unwrap_or_default();
            if let Some(id) = part.id {
                call.id = id;
            }
            if let Some(name) = function.name {
                call.name = name;
            }
            let more = function.arguments.unwrap_or_default();
            call.arguments.push_str(&more);
            deltas.push(Delta::ToolCall {
                id: call.id.clone(),
                name: call.name.clone(),
                arguments: more,
            });
        }
    }

    /// Unfinished without a stop or the usage chunk asked for.
    pub fn finish(self) -> Result<Reply, Error> {
        let (Some(stop), Some(usage)) = (self.stop, self.usage) else {
            return Err(ended());
        };
        let text = Some(self.text).filter(|t| !t.is_empty()).map(Part::text);
        let calls = self.calls.into_values().map(|c| Part::ToolCall {
            id: c.id,
            name: c.name,
            arguments: arguments(c.arguments),
        });
        Ok(Reply {
            message: Message {
                content: text.into_iter().chain(calls).collect(),
                ..Message::assistant("")
            },
            stop,
            usage,
            cost: self.cost,
            input_transformations: Vec::new(),
        })
    }
}
