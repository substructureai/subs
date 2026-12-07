use actor_host::{Blob, Run};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use substructure::NodeId;

use crate::error::say;
use crate::turn::nodes;
use crate::units::strict;
use crate::{Profile, Subagent, Tool};

/// The kind of a tool a client offers. No executor runs it: the client
/// closes its calls.
pub const CLIENT: &str = "client";

/// What a path's model calls are made with: everything a request needs
/// besides the path's messages, and the default worker's rules. A path's
/// config is [`fold`]ed from its config nodes. Read, it passes over fields
/// it does not have, so a stored one outlives a field taken out.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Config {
    /// The model block whose key and base URL it runs on.
    pub llm: String,
    pub model: String,
    /// The agent's own system text.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub system: String,
    /// What each MCP server is for, sent after `system`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub servers: String,
    /// The tools sent.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tools: Vec<Tool>,
    /// Tools not sent: a search tells the model of them, to call with
    /// `call_tool`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub deferred: Vec<Tool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    /// How long the cache keeps the request: Anthropic's breakpoint `ttl`,
    /// and OpenAI's `prompt_cache_retention`, `24h` or else `in_memory`.
    /// The provider's own unless given.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_ttl: Option<String>,
    /// The model's profile, but its price.
    #[serde(default)]
    pub limits: Profile,
    /// The largest text file sent whole, in bytes; none sends any whole.
    /// A larger one is named, and read with `read_attachment`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_inline: Option<u64>,
    /// How deep its path is: 0 for a request from outside, and a
    /// subagent's one below its caller's.
    #[serde(default)]
    pub depth: u64,
    /// Subagents start only on a path less deep than this.
    #[serde(default = "max_depth")]
    pub max_depth: u64,
    /// The share of the model's context a model call may use before the
    /// path is compacted: above 0 and at most 1.
    #[serde(default = "compact_at")]
    pub compact_at: f64,
    /// The subagents its `subagent` tool may start.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub subagents: Vec<Subagent>,
}

pub fn max_depth() -> u64 {
    2
}

pub fn compact_at() -> f64 {
    0.8
}

/// The config of the path to node `tip` in `run`'s session, from its config
/// nodes in order: `{"config": {...}, "full": true}` is a whole config, and
/// `{"config": {...}}` an update whose fields replace the config's. In
/// either, `null` takes a field out. None for a path with no config node.
pub async fn fold(run: &Run, tip: Option<&NodeId>) -> Result<Option<Config>, String> {
    let mut config: Option<Map<String, Value>> = None;
    for node in nodes(run, tip).await? {
        let Some(fields) = node.body.get("config") else {
            continue;
        };
        let Value::Object(fields) = fields else {
            return Err("a config node's config is an object".into());
        };
        let full = node.body["full"] == true;
        let mut merged = config.take().filter(|_| !full).unwrap_or_default();
        merge(&mut merged, fields);
        config = Some(merged);
    }
    let config = config.map(|config| Config::deserialize(Value::Object(config)));
    config
        .transpose()
        .map_err(|error| format!("the path's config: {error}"))
}

/// `update`'s fields over `config`'s, `null` taking one out.
fn merge(config: &mut Map<String, Value>, update: &Map<String, Value>) {
    for (key, value) in update {
        match value {
            Value::Null => config.remove(key),
            value => config.insert(key.clone(), value.clone()),
        };
    }
}

impl Config {
    /// Adds `tool`, to `deferred` if `defer`, else to `tools`, unless a
    /// tool has its name.
    pub fn offer(&mut self, tool: Tool, defer: bool) -> Result<(), String> {
        if let Some(had) = self.tool(&tool.name) {
            let by = |tool: &Tool| tool.server.clone().unwrap_or_else(|| tool.kind.clone());
            let (first, then, name) = (by(had), by(&tool), &tool.name);
            return Err(format!("{first} and {then} both offer tool {name}"));
        }
        match defer {
            true => self.deferred.push(tool),
            false => self.tools.push(tool),
        }
        Ok(())
    }

    /// The tool named `name`, sent or deferred.
    pub fn tool(&self, name: &str) -> Option<&Tool> {
        let mut tools = self.tools.iter().chain(&self.deferred);
        tools.find(|tool| tool.name == name)
    }

    /// Sorts `tools` and `deferred` by name.
    pub fn sort_tools(&mut self) {
        self.tools.sort_by(|a, b| a.name.cmp(&b.name));
        self.deferred.sort_by(|a, b| a.name.cmp(&b.name));
    }

    /// This with `update`'s fields over its own, `null` taking one out, as
    /// [`fold`] does. Refused if that is not a config, or has a field a
    /// config does not.
    pub fn merge(&self, update: &Map<String, Value>) -> Result<Self, String> {
        let Ok(Value::Object(mut config)) = serde_json::to_value(self) else {
            return Err("a config is an object".into());
        };
        merge(&mut config, update);
        let config = strict(Value::Object(config));
        config.map_err(|error| format!("config: {error}"))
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

    /// What a provider binds reasoning to: the hash of `system`, `servers`
    /// and `tools`, as they are stored.
    pub fn binding(&self) -> Result<String, String> {
        let tools = serde_json::to_value(&self.tools).map_err(say)?;
        let bound = json!({"system": self.system, "servers": self.servers, "tools": tools});
        Ok(Blob::new(bound.to_string().as_bytes()).hash)
    }
}
