use actor_host::{Blob, Blobs, Run};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use substructure::NodeId;

use crate::blob::stored;
use crate::error::say;
use crate::{
    Profile, Resolved, Rules, Subagent, Tool, call_tool, read_attachment, subagent_tools,
    tool_search,
};

/// The kind of a tool a client offers. No executor runs it: the client
/// closes its calls.
pub const CLIENT: &str = "client";

/// What a path's model calls are made with: everything a request needs
/// besides the path's messages, and the default worker's rules. A path's
/// config is [`fold`]ed from its config nodes.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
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
    /// The model's profile.
    #[serde(default)]
    pub limits: Profile,
    #[serde(default)]
    pub rules: Rules,
    /// The subagents its `branch` tools may start.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub subagents: Vec<Subagent>,
}

/// The config of the path to node `tip` in `run`'s session, from its config
/// nodes in order: `{"config": HASH, "full": true}` is the config stored as
/// `HASH`, and `{"config": HASH}` an update whose fields replace the
/// config's, `null` taking one out. None for a path with no config node.
pub async fn fold(
    run: &Run,
    blobs: &dyn Blobs,
    tip: Option<&NodeId>,
) -> Result<Option<Config>, String> {
    let Some(tip) = tip else {
        return Ok(None);
    };
    let mut config: Option<Map<String, Value>> = None;
    for node in run.host.path(&run.session, tip).await.map_err(say)? {
        let Some(hash) = node.body["config"].as_str() else {
            continue;
        };
        let fields: Map<String, Value> = serde_json::from_slice(&stored(blobs, hash).await?)
            .map_err(|error| format!("config {hash}: {error}"))?;
        match &mut config {
            Some(config) if node.body["full"] != true => merge(config, fields),
            _ => config = Some(fields),
        }
    }
    let config = config.map(|config| Config::deserialize(Value::Object(config)));
    config
        .transpose()
        .map_err(|error| format!("the path's config: {error}"))
}

/// `update`'s fields over `config`'s, `null` taking one out.
fn merge(config: &mut Map<String, Value>, update: Map<String, Value>) {
    for (key, value) in update {
        match value {
            Value::Null => config.remove(&key),
            value => config.insert(key, value),
        };
    }
}

impl Config {
    /// The default worker's config of the agent `resolved` describes, on a
    /// path `depth` below a request from outside: its model, its system
    /// text, effort, cache TTL and `max_tokens`, by default its model's
    /// most; a section saying what each of its MCP servers is for; their
    /// tools, all deferred if it defers, then `tool_search` and
    /// `call_tool`; `read_attachment` if its text has a limit; and below
    /// `max_depth`, its subagents' tools. Tools are kept by name. Refused if
    /// its model does not take its cache TTL, or two tools have one name.
    pub fn of(resolved: &Resolved, depth: u64) -> Result<Self, String> {
        let (agent, limits) = (&resolved.agent, &resolved.limits);
        if let (Some(ttl), Some(cache)) = (&agent.cache_ttl, &limits.cache)
            && !cache.contains(ttl)
        {
            let (model, cache) = (&agent.model, cache.join(" or "));
            return Err(format!("{model} takes cache_ttl {cache}, not {ttl}"));
        }
        let rules = Rules::of(limits, agent)?;
        let mut config = Config {
            llm: agent.llm.clone(),
            model: agent.model.clone(),
            system: agent.system.clone(),
            servers: String::new(),
            tools: Vec::new(),
            deferred: Vec::new(),
            max_tokens: agent.max_tokens.or(limits.max_output),
            effort: agent.effort.clone(),
            cache_ttl: agent.cache_ttl.clone(),
            limits: limits.clone(),
            rules: rules.clone(),
            subagents: agent.subagents.clone(),
        };
        let mut about = Vec::new();
        for server in &resolved.servers {
            for tool in &server.tools {
                config.offer(tool.clone(), agent.defer)?;
            }
            let said = server.about.as_deref().map(str::trim);
            about.extend(said.map(|said| format!("- {}: {said}", server.name)));
        }
        if !about.is_empty() {
            config.servers = format!("MCP servers:\n{}", about.join("\n"));
        }
        if rules.max_inline.is_some() {
            config.offer(read_attachment(), false)?;
        }
        if depth < rules.max_depth {
            for tool in subagent_tools(&agent.subagents, rules.subagent_tools) {
                config.offer(tool, false)?;
            }
        }
        if !config.deferred.is_empty() {
            config.offer(tool_search(), false)?;
            config.offer(call_tool(), false)?;
        }
        config.tools.sort_by(|a, b| a.name.cmp(&b.name));
        config.deferred.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(config)
    }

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
        let tools = self.tools.iter().chain(&self.deferred);
        tools.into_iter().find(|tool| tool.name == name)
    }

    /// This with `update`'s fields over its own, `null` taking one out, as
    /// [`fold`] does. Refused if that is not a config.
    pub fn merge(&self, update: &Value) -> Result<Self, String> {
        let Some(update) = update.as_object() else {
            return Err("a config is an object".into());
        };
        let Ok(Value::Object(mut config)) = serde_json::to_value(self) else {
            return Err("a config is an object".into());
        };
        merge(&mut config, update.clone());
        let config = Self::deserialize(Value::Object(config));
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
    pub fn binding(&self) -> String {
        let bound = json!({"system": self.system, "servers": self.servers, "tools": self.tools});
        Blob::new(bound.to_string().as_bytes()).hash
    }
}
