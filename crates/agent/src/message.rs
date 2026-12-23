use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;

use crate::Provider;

/// A node's body.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Message {
    pub role: Role,
    /// In the order the model produced it.
    #[serde(default)]
    pub content: Vec<Part>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    /// The tool call failed.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub error: bool,
    /// An answer's: the tokens its model call used, input, cache and
    /// output.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokens: Option<u64>,
    /// An answer's: it was cut off at the output token limit.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub truncated: bool,
    /// The worker's own words in a user message, such as a summary.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub note: bool,
    /// A background subagent's answer's: the id of the call it answers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub call_id: Option<String>,
}

impl Message {
    pub fn user(text: impl Into<String>) -> Self {
        Self::new(Role::User, text)
    }

    /// A user message of the worker's own words.
    pub fn note(text: impl Into<String>) -> Self {
        Self {
            note: true,
            ..Self::user(text)
        }
    }

    pub fn assistant(text: impl Into<String>) -> Self {
        Self::new(Role::Assistant, text)
    }

    pub fn system(text: impl Into<String>) -> Self {
        Self::new(Role::System, text)
    }

    pub fn tool(call_id: impl Into<String>, text: impl Into<String>) -> Self {
        Self {
            tool_call_id: Some(call_id.into()),
            ..Self::new(Role::Tool, text)
        }
    }

    /// Its tool calls: id, name and arguments, as JSON, or as a string of
    /// their text if it is not JSON.
    pub fn tool_calls(&self) -> Vec<(&str, &str, Value)> {
        let calls = self.content.iter().filter_map(|part| match part {
            Part::ToolCall {
                id,
                name,
                arguments,
            } => {
                let parsed = serde_json::from_str(arguments);
                let parsed = parsed.unwrap_or_else(|_| Value::String(arguments.clone()));
                Some((id.as_str(), name.as_str(), parsed))
            }
            _ => None,
        });
        calls.collect()
    }

    /// The answer, cut off at the output token limit. If it ends in a tool
    /// call, that call is not whole, and loses its arguments.
    pub fn cut_off(mut self) -> Self {
        self.truncated = true;
        if let Some(Part::ToolCall { arguments, .. }) = self.content.last_mut() {
            *arguments = "{}".into();
        }
        self
    }

    /// The id of the tool call the answer was cut off in, if it was.
    pub fn cut_call(&self) -> Option<&str> {
        match self.content.last() {
            Some(Part::ToolCall { id, .. }) if self.truncated => Some(id),
            _ => None,
        }
    }

    /// It has neither text nor a tool call.
    pub fn says_nothing(&self) -> bool {
        self.content.iter().all(|part| match part {
            Part::Reasoning { .. } => true,
            Part::Text { text, .. } => text.trim().is_empty(),
            _ => false,
        })
    }

    /// A tool result saying the call failed.
    pub fn failed(call_id: impl Into<String>, text: impl Into<String>) -> Self {
        Self {
            error: true,
            ..Self::tool(call_id, text)
        }
    }

    fn new(role: Role, text: impl Into<String>) -> Self {
        Self {
            role,
            content: vec![Part::text(text)],
            tool_call_id: None,
            error: false,
            tokens: None,
            truncated: false,
            note: false,
            call_id: None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    User,
    Assistant,
    Tool,
    /// Instructions from here on, beside the call's system text, which
    /// stays as it was.
    System,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Part {
    /// Text, inline or kept in a blob, as a big tool output is. Kept text
    /// means and renders the same as inline text.
    Text {
        #[serde(default, skip_serializing_if = "String::is_empty")]
        text: String,
        /// The hash of the blob that holds the text instead of `text`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        blob: Option<String>,
        /// The kept text's size in bytes.
        #[serde(default, skip_serializing_if = "is_zero")]
        size: u64,
        /// Sent to the model. Text not shown is named in a text part.
        #[serde(default = "yes", skip_serializing_if = "is_true")]
        shown: bool,
    },
    ToolCall {
        id: String,
        name: String,
        /// The text the model sent, which goes back byte for byte. A node's
        /// body is a `Value`, which keeps no raw JSON, so it is a string.
        #[serde(deserialize_with = "text")]
        arguments: String,
    },
    /// One block of what the model thought, as `provider` sent it. It goes
    /// back only to that provider, unchanged: Anthropic checks signatures.
    Reasoning {
        provider: Provider,
        block: Value,
        /// The [`Config::binding`](crate::Config::binding) of the call
        /// that made it. It goes back only under the same; with none, always.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        binding: Option<String>,
    },
    /// A file: stored bytes, and what they are.
    Blob {
        hash: String,
        size: u64,
        mime: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        /// Sent to the model. A file not shown is named in a text part.
        #[serde(default = "yes", skip_serializing_if = "is_true")]
        shown: bool,
    },
}

impl Part {
    /// The hash of the blob that holds it, a file or kept text.
    pub fn blob(&self) -> Option<&String> {
        match self {
            Part::Blob { hash, .. } => Some(hash),
            Part::Text { blob, .. } => blob.as_ref(),
            _ => None,
        }
    }

    /// Inline text.
    pub fn text(text: impl Into<String>) -> Self {
        Self::Text {
            text: text.into(),
            blob: None,
            size: 0,
            shown: true,
        }
    }
}

/// A string, or else the JSON of anything else, as arguments were stored
/// before.
fn text<'de, D: Deserializer<'de>>(deserializer: D) -> Result<String, D::Error> {
    Ok(match Value::deserialize(deserializer)? {
        Value::String(text) => text,
        json => json.to_string(),
    })
}

fn yes() -> bool {
    true
}

fn is_true(value: &bool) -> bool {
    *value
}

fn is_zero(value: &u64) -> bool {
    *value == 0
}
