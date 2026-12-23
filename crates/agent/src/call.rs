use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::CLIENT;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Provider {
    Anthropic,
    Openai,
}

/// The body of a `model` call. Everything else its request needs is the
/// config of the path it is made from.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ModelCall {
    /// OpenAI's `prompt_cache_key`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_key: Option<String>,
    /// The answer may call no tool.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub no_tools: bool,
}

/// A tool, and how it runs. A model is sent only its name, description and
/// schema.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Tool {
    pub name: String,
    #[serde(default)]
    pub description: String,
    pub input_schema: Value,
    /// The kind of call that runs it: `client` unless given.
    #[serde(default = "client")]
    pub kind: String,
    /// The MCP server that offers it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server: Option<String>,
    /// The hints its MCP server gave, such as `destructiveHint`, as given.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub annotations: Option<Value>,
}

fn client() -> String {
    CLIENT.into()
}

impl Tool {
    /// What a model is sent of it.
    pub fn seen(&self) -> Value {
        json!({"name": self.name, "description": self.description, "input_schema": self.input_schema})
    }

    pub fn new(
        name: &str,
        description: impl Into<String>,
        input_schema: Value,
        kind: &str,
    ) -> Self {
        Self {
            name: name.into(),
            description: description.into(),
            input_schema,
            kind: kind.into(),
            server: None,
            annotations: None,
        }
    }
}
