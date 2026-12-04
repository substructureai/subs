use std::sync::Arc;

use actor_host::{Blobs, Executor, Run};
use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};
use substructure::{Action, Close, Command, Outcome};

use crate::error::say;
use crate::rules::set_rules;
use crate::{
    Agent, Catalog, Config, Context, McpExecutor, SubagentTools, Tool, call_tool, config,
    read_attachment, subagent_tools, tool_search,
};

/// Reads an agent.
pub const AGENT: &str = "agent";

/// An `agent` call's body.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Read {
    agent: String,
    #[serde(default)]
    depth: u64,
    llm: Option<String>,
    model: Option<String>,
}

/// Runs `agent` calls, `{"agent": NAME, "depth": n, "llm"?, "model"?}`:
/// closes with `{"blob": HASH}`, the [`Config`] the default worker starts a
/// path with, stored in `blobs`, as the catalog has the agent now and its
/// MCP servers list their tools, through the MCP executor's cache.
pub struct AgentExecutor {
    pub catalog: Arc<dyn Catalog>,
    pub blobs: Arc<dyn Blobs>,
    pub mcp: Arc<McpExecutor>,
}

impl AgentExecutor {
    /// The config of agent `body.agent` on a path `body.depth` below a
    /// request from outside, on `body.llm` and `body.model` if given, else
    /// its own: its model and that model's limits; its system text, effort
    /// and cache TTL; `max_tokens`, its own or its model's most, whichever
    /// is less; a section saying what each of its MCP servers is for; their
    /// tools, all deferred if it defers, then `tool_search` and
    /// `call_tool`; `read_attachment` if its text has a limit; below
    /// `max_depth`, its subagents' tools, each described; its rules; and
    /// the depth. Tools are kept by name.
    ///
    /// Refused if it, or a subagent of its, is not an agent, a forked
    /// subagent is another agent, its model does not take its cache TTL,
    /// two tools have one name, or `include` or `exclude` names a tool its
    /// server does not have.
    pub async fn read(&self, body: &Value) -> Result<Config, String> {
        let read = Read::deserialize(body).map_err(|error| format!("an agent call: {error}"))?;
        let name = &read.agent;
        let mut agent = self.agent(name).await?;
        agent.llm = read.llm.unwrap_or(agent.llm);
        agent.model = read.model.unwrap_or(agent.model);
        let mut limits = self.catalog.model(&agent.llm, &agent.model).await?;
        limits.price = None;
        if let (Some(ttl), Some(cache)) = (&agent.cache_ttl, &limits.cache)
            && !cache.contains(ttl)
        {
            let (model, cache) = (&agent.model, cache.join(" or "));
            return Err(format!("{model} takes cache_ttl {cache}, not {ttl}"));
        }
        for subagent in &mut agent.subagents {
            if subagent.context == Context::Fork && subagent.agent != *name {
                let fork = &subagent.agent;
                return Err(format!("{name} forks {fork}: a fork keeps {name}'s config"));
            }
            let own = self.agent(&subagent.agent).await?.description;
            subagent.description = subagent.description.take().or(own);
        }
        let mut config = Config {
            llm: agent.llm.clone(),
            model: agent.model.clone(),
            system: agent.system.clone(),
            servers: String::new(),
            tools: Vec::new(),
            deferred: Vec::new(),
            max_tokens: agent.max_tokens.into_iter().chain(limits.max_output).min(),
            effort: agent.effort.clone(),
            cache_ttl: agent.cache_ttl.clone(),
            limits,
            max_inline: None,
            depth: read.depth,
            max_depth: config::max_depth(),
            subagent_tools: SubagentTools::default(),
            compact_at: config::compact_at(),
            subagents: agent.subagents.clone(),
        };
        set_rules(&mut config, &agent)?;
        let mut servers = agent.mcp.clone();
        servers.sort();
        let mut about = Vec::new();
        for server in servers {
            let (tools, said) = self.server(&server).await?;
            for tool in tools {
                config.offer(tool, agent.defer)?;
            }
            about.extend(said.map(|said| format!("- {server}: {}", said.trim())));
        }
        if !about.is_empty() {
            config.servers = format!("MCP servers:\n{}", about.join("\n"));
        }
        if config.max_inline.is_some() {
            config.offer(read_attachment(), false)?;
        }
        if read.depth < config.max_depth {
            for tool in subagent_tools(&agent.subagents, config.subagent_tools) {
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

    async fn agent(&self, name: &str) -> Result<Agent, String> {
        let agent = self.catalog.agent(name).await?;
        agent.ok_or_else(|| format!("no agent is named {name}"))
    }

    /// Server `name`'s tools, as its settings filter them, and what a model
    /// is told it is for: its `description`, or else what it said of
    /// itself.
    async fn server(&self, name: &str) -> Result<(Vec<Tool>, Option<String>), String> {
        let (server, tools, instructions) = self.mcp.listed(name).await?;
        for (setting, names) in [("include", &server.include), ("exclude", &server.exclude)] {
            if let Some(unknown) = names.iter().find(|n| !tools.iter().any(|t| t.name == **n)) {
                return Err(format!(
                    "[mcp.{name}] {setting}: no tool is named {unknown}"
                ));
            }
        }
        let tools = tools.into_iter().filter(|tool| {
            (server.include.is_empty() || server.include.contains(&tool.name))
                && !server.exclude.contains(&tool.name)
        });
        Ok((tools.collect(), server.description.or(instructions)))
    }
}

#[async_trait]
impl Executor for AgentExecutor {
    async fn run(&self, run: Run) -> Command {
        let id = run.call.id;
        let read = async {
            let config = serde_json::to_value(self.read(&run.body).await?).map_err(say)?;
            let config = serde_json::to_vec(&config).map_err(say)?;
            let stored = self.blobs.put(config).await.map_err(say)?;
            Ok::<_, String>(stored.hash)
        };
        let close = match read.await {
            Ok(hash) => Close {
                body: Some(json!({ "blob": hash })),
                ..Close::new(id, Outcome::Ok)
            },
            Err(reason) => Close::failed(id, reason, None),
        };
        Command::Act(Action::Close(close))
    }
}
