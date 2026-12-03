use std::sync::Arc;

use actor_host::{Blobs, Executor, Run};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::json;
use substructure::{Action, Close, Command, Outcome};

use crate::error::say;
use crate::{Agent, Catalog, McpExecutor, Profile, Tool};

/// Reads an agent.
pub const AGENT: &str = "agent";

/// What an `agent` call reads of an agent: its settings, its subagents
/// each described, its model's profile, prices included, and its MCP
/// servers' tools. Nothing secret.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Resolved {
    pub name: String,
    pub agent: Agent,
    pub limits: Profile,
    /// By name.
    pub servers: Vec<ServerTools>,
}

/// An MCP server's tools, as its settings filter them, and what a model is
/// told it is for: its `description`, or else what it said of itself.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ServerTools {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub about: Option<String>,
    pub tools: Vec<Tool>,
}

/// Runs `agent` calls, `{"agent": NAME}`: closes with `{"blob": HASH}`, the
/// [`Resolved`] agent stored in `blobs`, as the catalog has it now and its
/// MCP servers list their tools, through the MCP executor's cache.
pub struct AgentExecutor {
    pub catalog: Arc<dyn Catalog>,
    pub blobs: Arc<dyn Blobs>,
    pub mcp: Arc<McpExecutor>,
}

impl AgentExecutor {
    /// Agent `name`. Refused if it, or a subagent of its, is not an agent,
    /// or `include` or `exclude` names a tool its server does not have.
    pub async fn read(&self, name: &str) -> Result<Resolved, String> {
        let mut agent = self.agent(name).await?;
        let limits = self.catalog.model(&agent.llm, &agent.model).await?;
        for subagent in &mut agent.subagents {
            let own = self.agent(&subagent.agent).await?.description;
            subagent.description = subagent.description.take().or(own);
        }
        let mut names = agent.mcp.clone();
        names.sort();
        let mut servers = Vec::new();
        for name in names {
            servers.push(self.server(&name).await?);
        }
        Ok(Resolved {
            name: name.into(),
            agent,
            limits,
            servers,
        })
    }

    async fn agent(&self, name: &str) -> Result<Agent, String> {
        let agent = self.catalog.agent(name).await?;
        agent.ok_or_else(|| format!("no agent is named {name}"))
    }

    async fn server(&self, name: &str) -> Result<ServerTools, String> {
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
        Ok(ServerTools {
            name: name.into(),
            about: server.description.or(instructions),
            tools: tools.collect(),
        })
    }
}

#[async_trait]
impl Executor for AgentExecutor {
    async fn run(&self, run: Run) -> Command {
        let id = run.call.id;
        let read = async {
            let name = run.body["agent"]
                .as_str()
                .ok_or("an agent call names an agent")?;
            let resolved = serde_json::to_vec(&self.read(name).await?).map_err(say)?;
            let stored = self.blobs.put(resolved).await.map_err(say)?;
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
