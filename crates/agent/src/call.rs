use actor_host::{Blob, Blobs};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::Subagent;
use crate::blob::stored;
use crate::error::say;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Provider {
    Anthropic,
    Openai,
}

/// The body of a `model` call.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ModelCall {
    /// The model block whose key and base URL it runs on.
    pub llm: String,
    pub model: String,
    /// The hash of its [`Settings`], stored as a blob.
    pub settings: String,
    /// OpenAI's `prompt_cache_key`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_key: Option<String>,
}

/// What a model call sends besides its model and path.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Settings {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub system: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tools: Vec<Tool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    /// How long the cache keeps the request: Anthropic's breakpoint `ttl`,
    /// and OpenAI's `prompt_cache_retention`, `24h` or else `in_memory`.
    /// The provider's own unless given.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_ttl: Option<String>,
}

impl Settings {
    /// Adds `tool`, unless a tool has its name.
    pub fn offer(&mut self, tool: Tool) -> Result<(), String> {
        if let Some(had) = self.tool(&tool.name) {
            let by = |tool: &Tool| tool.server.clone().unwrap_or_else(|| tool.kind.clone());
            let (first, then, name) = (by(had), by(&tool), &tool.name);
            return Err(format!("{first} and {then} both offer tool {name}"));
        }
        self.tools.push(tool);
        Ok(())
    }

    /// Defers each tool `names` names, by its name or its MCP server's.
    /// Whether any is.
    pub fn defer(&mut self, names: &[String]) -> bool {
        let mut any = false;
        for tool in &mut self.tools {
            let named = |name: &String| *name == tool.name || tool.server.as_ref() == Some(name);
            tool.defer = names.iter().any(named);
            any |= tool.defer;
        }
        any
    }

    /// The settings stored as `hash`.
    pub async fn load(blobs: &dyn Blobs, hash: &str) -> Result<Self, String> {
        serde_json::from_slice(&stored(blobs, hash).await?).map_err(say)
    }

    pub fn tool(&self, name: &str) -> Option<&Tool> {
        self.tools.iter().find(|tool| tool.name == name)
    }

    /// Its JSON, the same for equal settings: tools by name, and keys
    /// sorted, as a `Value` keeps them.
    pub fn bytes(&self) -> Vec<u8> {
        let mut settings = self.clone();
        settings.tools.sort_by(|a, b| a.name.cmp(&b.name));
        let value = serde_json::to_value(settings).expect("plain data");
        serde_json::to_vec(&value).expect("plain data")
    }

    /// The binding of the settings stored as `stored`, which a provider
    /// binds reasoning to: the hash of their system text and tools as
    /// stored.
    pub fn binding(stored: &[u8]) -> Result<String, String> {
        let stored: Value = serde_json::from_slice(stored).map_err(say)?;
        let bound = json!({"system": stored["system"], "tools": stored["tools"]});
        Ok(Blob::new(bound.to_string().as_bytes()).hash)
    }
}

/// A tool, and how it runs. A model is sent only its name, description and
/// schema.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Tool {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
    /// The kind of call that runs it.
    pub kind: String,
    /// The MCP server that offers it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server: Option<String>,
    /// The name its server gives it, if the model is sent another.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub original: Option<String>,
    /// Its definition is loaded only once a search finds it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub defer: bool,
    /// The subagents a `branch` tool may start.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub subagents: Vec<Subagent>,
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
            original: None,
            defer: false,
            subagents: Vec::new(),
        }
    }
}
