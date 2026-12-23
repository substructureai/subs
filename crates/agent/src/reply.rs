use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{Error, Message, Provider, anthropic, openai};

/// A model's answer, read from its stream.
#[derive(Clone, Debug, PartialEq)]
pub struct Reply {
    pub message: Message,
    pub stop: Stop,
    pub usage: Usage,
    /// What the provider says it charged, in dollars.
    pub cost: Option<f64>,
    /// What the provider changed of the request before the model read it,
    /// as Anthropic reports reasoning it dropped.
    pub input_transformations: Vec<Value>,
}

/// Why the model stopped: `end`, `tool_use`, `max_tokens`, `refusal`, for
/// safety, or the provider's own reason.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(from = "String", into = "String")]
pub enum Stop {
    End,
    ToolUse,
    MaxTokens,
    Refusal,
    Other(String),
}

impl From<String> for Stop {
    fn from(reason: String) -> Self {
        match reason.as_str() {
            "end" => Self::End,
            "tool_use" => Self::ToolUse,
            "max_tokens" => Self::MaxTokens,
            "refusal" => Self::Refusal,
            _ => Self::Other(reason),
        }
    }
}

impl From<Stop> for String {
    fn from(stop: Stop) -> Self {
        match stop {
            Stop::End => "end".into(),
            Stop::ToolUse => "tool_use".into(),
            Stop::MaxTokens => "max_tokens".into(),
            Stop::Refusal => "refusal".into(),
            Stop::Other(reason) => reason,
        }
    }
}

/// Token counts. `input` excludes what was read from or written to the
/// cache.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Usage {
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
}

impl Usage {
    /// Every token the call used: input, cache and output.
    pub fn total(&self) -> u64 {
        let counts = [self.input, self.output, self.cache_read, self.cache_write];
        counts.into_iter().fold(0, u64::saturating_add)
    }
}

/// What the model writes, as it streams in.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Delta {
    Text(String),
    Reasoning(String),
    /// More of a tool call's `arguments`.
    ToolCall {
        id: String,
        name: String,
        arguments: String,
    },
}

/// Reads a streamed response one SSE line at a time.
pub enum Parser {
    Anthropic(anthropic::Stream),
    Openai(openai::Stream),
}

impl Parser {
    pub fn new(provider: Provider) -> Self {
        match provider {
            Provider::Anthropic => Self::Anthropic(anthropic::Stream::default()),
            Provider::Openai => Self::Openai(openai::Stream::default()),
        }
    }

    pub fn line(&mut self, line: &str) -> Result<Vec<Delta>, Error> {
        let Some(data) = line.strip_prefix("data:") else {
            return Ok(Vec::new());
        };
        let data = data.strip_prefix(' ').unwrap_or(data);
        match self {
            Self::Anthropic(stream) => stream.data(data),
            Self::Openai(stream) => stream.data(data),
        }
    }

    pub fn finish(self) -> Result<Reply, Error> {
        match self {
            Self::Anthropic(stream) => stream.finish(),
            Self::Openai(stream) => stream.finish(),
        }
    }
}

/// Tool call arguments as the model sent them, `{}` if none.
pub fn arguments(raw: String) -> String {
    match raw.trim() {
        "" => "{}".into(),
        _ => raw,
    }
}
