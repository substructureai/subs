use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{Error, Message, Provider, anthropic, openai};

/// A model's answer, read from its stream.
#[derive(Clone, Debug, PartialEq)]
pub struct Reply {
    pub message: Message,
    pub stop: Stop,
    pub usage: Usage,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Stop {
    End,
    ToolUse,
    MaxTokens,
    Other(String),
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

/// Text as it streams in.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Delta {
    Text(String),
    Reasoning(String),
}

/// Reads a streamed response one SSE line at a time.
pub struct Parser(Stream);

enum Stream {
    Anthropic(anthropic::Stream),
    Openai(openai::Stream),
}

impl Parser {
    pub fn new(provider: Provider) -> Self {
        Self(match provider {
            Provider::Anthropic => Stream::Anthropic(anthropic::Stream::default()),
            Provider::Openai => Stream::Openai(openai::Stream::default()),
        })
    }

    pub fn line(&mut self, line: &str) -> Result<Vec<Delta>, Error> {
        let Some(data) = line.strip_prefix("data:") else {
            return Ok(Vec::new());
        };
        let data = data.strip_prefix(' ').unwrap_or(data);
        match &mut self.0 {
            Stream::Anthropic(stream) => stream.data(data),
            Stream::Openai(stream) => stream.data(data),
        }
    }

    pub fn finish(self) -> Result<Reply, Error> {
        match self.0 {
            Stream::Anthropic(stream) => stream.finish(),
            Stream::Openai(stream) => stream.finish(),
        }
    }
}

/// Tool call arguments as JSON, or the raw text if it is not JSON.
pub fn arguments(raw: String) -> Value {
    if raw.trim().is_empty() {
        return json!({});
    }
    serde_json::from_str(&raw).unwrap_or(Value::String(raw))
}
