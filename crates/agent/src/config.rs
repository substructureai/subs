use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use substructure::Node;
use substructure_host::Blob;

use crate::code::{self, CodeMode, codemode};
use crate::error::say;
use crate::space::At;
use crate::units::strict;
use crate::{Profile, Subagent, Tool};

/// The kind of a tool a client offers. No executor runs it: the client
/// closes its calls.
pub const CLIENT: &str = "client";

/// The kind of a call that asks a person, which a client closes with the
/// answer. See [`Closed::answers`](crate::Closed::answers).
pub const INTERRUPT: &str = "interrupt";

/// What a path's model calls are made with: everything a request needs
/// besides the path's messages, and the default worker's rules. A path's
/// config is [`fold`]ed from its config nodes. Written, it names every
/// field, so it is a whole config as a patch. Read, it passes over fields
/// it does not have, so a stored one outlives a field taken out.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Config {
    /// The model block whose key and base URL it runs on.
    pub llm: String,
    pub model: String,
    /// The agent's own system text.
    #[serde(default)]
    pub system: String,
    /// What each MCP server is for, sent after `system`.
    #[serde(default)]
    pub servers: String,
    /// The tools sent.
    #[serde(default)]
    pub tools: Vec<Tool>,
    /// Tools not sent: a search tells the model of them, to call with
    /// `call_tool`.
    #[serde(default)]
    pub deferred: Vec<Tool>,
    #[serde(default)]
    pub max_tokens: Option<u64>,
    #[serde(default)]
    pub effort: Option<String>,
    /// How long the cache keeps the request: Anthropic's breakpoint `ttl`,
    /// and OpenAI's `prompt_cache_retention`, `24h` or else `in_memory`.
    /// The provider's own unless given.
    #[serde(default)]
    pub cache_ttl: Option<String>,
    /// The model's profile, but its price.
    #[serde(default)]
    pub limits: Profile,
    /// The workspace of the path's files, at the version the path has, or
    /// none for no files.
    #[serde(default)]
    pub workspace: Option<At>,
    /// The directory a user's files are added to.
    #[serde(default = "attachments_dir")]
    pub attachments_dir: String,
    /// The directory a tool's files are added to, and its text when that
    /// is not sent whole.
    #[serde(default = "results_dir")]
    pub results_dir: String,
    /// The mounts it reads, by name: each is a folder of that
    /// name among the path's files, in place of any there.
    #[serde(default)]
    pub mounts: Vec<String>,
    /// Its model can send files, with `file_send`: its clients show a file
    /// a `files` call closed with.
    #[serde(default)]
    pub send_files: bool,
    /// The largest text file of a user's sent whole, in bytes: by default a
    /// tenth of the model's context at about 4 bytes a token, and with no
    /// context known, any. A larger one is named, to read with `file_read`.
    #[serde(default)]
    pub max_attachment_in_context: Option<u64>,
    /// The largest tool result sent whole, and the most one `file_read`
    /// reads, in bytes, by default as `max_attachment_in_context`.
    #[serde(default)]
    pub max_result_in_context: Option<u64>,
    /// How deep its path is: 0 for a request from outside, and a
    /// subagent's one below its caller's.
    #[serde(default)]
    pub depth: u64,
    /// Subagents start only on a path less deep than this.
    #[serde(default = "max_depth")]
    pub max_depth: u64,
    /// The share of the model's context a model call may use before the
    /// path is compacted: above 0 and at most 1, or 0, never.
    #[serde(default = "compact_at")]
    pub compact_at: f64,
    /// A patch over the path's config for the request that summarises it,
    /// such as another model.
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    pub compaction: Map<String, Value>,
    /// The subagents its `subagent` tool may start.
    #[serde(default)]
    pub subagents: Vec<Subagent>,
    /// The MCP servers whose tools it offers, by name.
    #[serde(default)]
    pub mcp: Vec<String>,
    /// Its MCP servers' tools are deferred, found with `tool_search`.
    #[serde(default)]
    pub defer: bool,
    /// The worker of a branch it starts: `default` unless given.
    #[serde(default)]
    pub worker: Option<String>,
    /// Code mode: the model is sent only `run_code`, and calls every other
    /// tool from a script.
    #[serde(default, deserialize_with = "codemode")]
    pub codemode: Option<CodeMode>,
}

pub fn attachments_dir() -> String {
    "attachments".into()
}

pub fn results_dir() -> String {
    "results".into()
}

pub fn max_depth() -> u64 {
    2
}

pub fn compact_at() -> f64 {
    0.8
}

/// The config of the path `nodes`: each config node's `config` is a JSON
/// Merge Patch (RFC 7386), applied in order from `{}`. None for a path with
/// no config node.
pub fn fold(nodes: &[Node]) -> Result<Option<Config>, String> {
    let mut config = None;
    for node in nodes {
        if let Some(patch) = node.body.get("config") {
            merge_patch(config.get_or_insert_with(|| json!({})), patch);
        }
    }
    let config = config.map(Config::deserialize);
    config
        .transpose()
        .map_err(|error| format!("the path's config: {error}"))
}

/// RFC 7386's MergePatch.
pub fn merge_patch(target: &mut Value, patch: &Value) {
    let Value::Object(patch) = patch else {
        *target = patch.clone();
        return;
    };
    if !target.is_object() {
        *target = Value::Object(Map::new());
    }
    if let Value::Object(target) = target {
        for (key, value) in patch {
            if value.is_null() {
                target.remove(key);
            } else {
                merge_patch(target.entry(key).or_insert(Value::Null), value);
            }
        }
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

    /// The first field `patch` has that a config does not.
    pub fn unknown_field(patch: &Value) -> Option<String> {
        let mut unknown = None;
        let read: Result<Config, _> = serde_ignored::deserialize(patch, |path| {
            if let serde_ignored::Path::Map { parent, key } = path
                && matches!(parent, serde_ignored::Path::Root)
            {
                unknown.get_or_insert(key);
            }
        });
        drop(read);
        unknown
    }

    /// `patch` applied to `{}`, as [`fold`] applies a path's first config
    /// node. Refused as [`Config::patch`] is.
    pub fn from_patch(patch: &Value) -> Result<Self, String> {
        let mut config = json!({});
        merge_patch(&mut config, patch);
        strict(config).map_err(|error| format!("config: {error}"))
    }

    /// This with `patch` applied, as [`fold`] applies a config node's.
    /// Refused if that is not a config, or has a field a config does not.
    pub fn patch(&self, patch: &Value) -> Result<Self, String> {
        let mut config = serde_json::to_value(self).map_err(say)?;
        merge_patch(&mut config, patch);
        strict(config).map_err(|error| format!("config: {error}"))
    }

    /// Refused if `compact_at` is not 0, or above 0 and at most 1, or the model
    /// writes less than `max_tokens`, or takes no `cache_ttl` of this one, or
    /// a subagent names neither an agent nor a config, or files are added to
    /// a mount, or in code mode, a
    /// limit is 0, or a tool not a server's has a server's name.
    pub fn check(&self) -> Result<(), String> {
        if let Some(codemode) = &self.codemode {
            let limits = [
                ("timeout", codemode.timeout),
                ("max_heap", codemode.max_heap),
                ("max_output", codemode.max_output),
                ("max_tool_calls", codemode.max_tool_calls),
            ];
            if let Some((limit, _)) = limits.iter().find(|(_, value)| *value == 0) {
                return Err(format!("codemode's {limit} is more than 0"));
            }
            let mut own = self.tools.iter().chain(&self.deferred);
            if let Some(tool) =
                own.find(|tool| tool.server.is_none() && self.mcp.contains(&tool.name))
            {
                return Err(format!("tool {} has the name of a server", tool.name));
            }
        }
        let kept = [&self.attachments_dir, &self.results_dir];
        let mut kept = kept
            .iter()
            .filter_map(|dir| dir.trim_matches('/').split('/').next());
        if let Some(dir) = kept.find(|dir| self.mounts.iter().any(|mount| mount == dir)) {
            return Err(format!("{dir} is both a mount and where files are added"));
        }
        let mut subagents = self.subagents.iter();
        if let Some(sub) = subagents.find(|sub| sub.agent.is_none() && sub.config.is_none()) {
            return Err(format!(
                "subagent {} names no agent and no config",
                sub.name
            ));
        }
        let compact_at = self.compact_at;
        if !(0.0..=1.0).contains(&compact_at) {
            let range = "a share of the context, at most 1, or 0, never";
            return Err(format!("compact_at is {range}, not {compact_at}"));
        }
        let model = &self.model;
        if let (Some(asked), Some(most)) = (self.max_tokens, self.limits.max_output)
            && asked > most
        {
            return Err(format!("{model} writes at most {most} tokens, not {asked}"));
        }
        if let (Some(ttl), Some(cache)) = (&self.cache_ttl, &self.limits.cache)
            && !cache.contains(ttl)
        {
            let cache = cache.join(" or ");
            return Err(format!("{model} takes cache_ttl {cache}, not {ttl}"));
        }
        Ok(())
    }

    /// The largest text file of a user's sent whole: see
    /// [`Config::max_attachment_in_context`].
    pub fn attachment_limit(&self) -> Option<u64> {
        self.max_attachment_in_context.or(self.tenth())
    }

    /// The largest tool result sent whole: see
    /// [`Config::max_result_in_context`].
    pub fn result_limit(&self) -> Option<u64> {
        self.max_result_in_context.or(self.tenth())
    }

    /// A tenth of the model's context, in bytes at about 4 a token.
    fn tenth(&self) -> Option<u64> {
        self.limits.context.map(|tokens| tokens / 10 * 4)
    }

    /// The tools a model is sent: `tools`, or in code mode, `run_code`.
    pub fn offered(&self) -> Vec<Tool> {
        match self.codemode {
            Some(_) => vec![code::tool(self)],
            None => self.tools.clone(),
        }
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
    /// and `tools`, as they are stored, and `codemode` if set.
    pub fn binding(&self) -> Result<String, String> {
        let tools = serde_json::to_value(&self.tools).map_err(say)?;
        let mut bound = json!({"system": self.system, "servers": self.servers, "tools": tools});
        if let Some(codemode) = &self.codemode {
            bound["codemode"] = serde_json::to_value(codemode).map_err(say)?;
        }
        Ok(Blob::new(bound.to_string().as_bytes()).hash)
    }
}
