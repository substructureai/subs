use actor_host::{Blob, Blobs};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::blob::stored;
use crate::error::say;
use crate::{CLIENT, MCP, Subagent, call_tool, tool_search};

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
    /// The agent's own system text.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub system: String,
    /// The system text's section that says what each MCP server is for,
    /// after `system`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub servers: String,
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

    /// The system text a model is sent: `system`, then `servers`.
    pub fn system_text(&self) -> String {
        let parts = [&self.system, &self.servers].into_iter();
        let parts: Vec<&str> = parts
            .filter(|part| !part.is_empty())
            .map(String::as_str)
            .collect();
        parts.join("\n\n")
    }

    /// Defers every MCP tool and every client's tool if `on`, else none.
    pub fn defer(&mut self, on: bool) {
        for tool in &mut self.tools {
            tool.defer = on && [MCP, CLIENT].contains(&&*tool.kind);
        }
    }

    /// Offers `tool_search` and `call_tool`, if a tool is deferred.
    pub fn offer_search(&mut self) -> Result<(), String> {
        if self.deferred().next().is_none() {
            return Ok(());
        }
        self.offer(tool_search())?;
        self.offer(call_tool())
    }

    /// The deferred tools, which a model is not sent, for a search to find.
    pub fn deferred(&self) -> impl Iterator<Item = &Tool> {
        self.tools.iter().filter(|tool| tool.defer)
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

    /// What a provider binds reasoning to: the hash of the system text and
    /// the tools a model is sent.
    pub fn binding(&self) -> String {
        let system = self.system_text();
        let system = (!system.is_empty()).then_some(system);
        let tools: Vec<Value> = self
            .tools
            .iter()
            .filter(|t| !t.defer)
            .map(Tool::seen)
            .collect();
        let bound = json!({"system": system, "tools": tools});
        Blob::new(bound.to_string().as_bytes()).hash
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
    /// It is not sent in `tools`: a search tells the model of it, to call
    /// with `call_tool`.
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
            defer: false,
            subagents: Vec::new(),
        }
    }
}
