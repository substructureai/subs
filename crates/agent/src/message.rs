use serde::{Deserialize, Serialize};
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
}

impl Message {
    pub fn user(text: impl Into<String>) -> Self {
        Self::new(Role::User, text)
    }

    pub fn assistant(text: impl Into<String>) -> Self {
        Self::new(Role::Assistant, text)
    }

    pub fn tool(call_id: impl Into<String>, text: impl Into<String>) -> Self {
        Self {
            tool_call_id: Some(call_id.into()),
            ..Self::new(Role::Tool, text)
        }
    }

    /// Its tool calls: id, name and arguments.
    pub fn tool_calls(&self) -> Vec<(&str, &str, &Value)> {
        let calls = self.content.iter().filter_map(|part| match part {
            Part::ToolCall {
                id,
                name,
                arguments,
            } => Some((id.as_str(), name.as_str(), arguments)),
            _ => None,
        });
        calls.collect()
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
            content: vec![Part::Text { text: text.into() }],
            tool_call_id: None,
            error: false,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    User,
    Assistant,
    Tool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Part {
    Text {
        text: String,
    },
    ToolCall {
        id: String,
        name: String,
        arguments: Value,
    },
    /// One block of what the model thought, as `provider` sent it. It goes
    /// back only to that provider, unchanged: Anthropic checks signatures.
    Reasoning {
        provider: Provider,
        block: Value,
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

fn yes() -> bool {
    true
}

fn is_true(value: &bool) -> bool {
    *value
}
