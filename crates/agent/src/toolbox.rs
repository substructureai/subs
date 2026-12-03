use std::sync::Arc;

use actor_host::Blobs;

use crate::attachment::{File, file, output};
use crate::error::say;
use crate::{
    Agent, Catalog, Closed, Limits, McpExecutor, Message, ModelCall, Part, Role, Settings,
    Subagent, SubagentTools, Tool, subagent_tools,
};

/// What workers are built from: settings and models' limits by name,
/// MCP servers' tools, and the blobs.
#[derive(Clone)]
pub struct Toolbox {
    catalog: Arc<dyn Catalog>,
    blobs: Arc<dyn Blobs>,
    mcp: Arc<McpExecutor>,
}

impl Toolbox {
    /// `mcp` lists servers' tools, and is best the executor that runs
    /// `mcp` calls, so they share connections.
    pub fn new(catalog: Arc<dyn Catalog>, blobs: Arc<dyn Blobs>, mcp: Arc<McpExecutor>) -> Self {
        Self {
            catalog,
            blobs,
            mcp,
        }
    }

    pub async fn agent(&self, name: &str) -> Result<Agent, String> {
        let agent = self.catalog.agent(name).await?;
        agent.ok_or_else(|| format!("no agent is named {name}"))
    }

    /// The limits of `agent`'s model, as the catalog has them now.
    pub async fn limits(&self, agent: &Agent) -> Result<Limits, String> {
        let profile = self.catalog.model(&agent.llm, &agent.model).await?;
        Ok(profile.limits(&agent.llm, &agent.model))
    }

    /// `agent`'s settings: its system text, effort, cache TTL, MCP
    /// servers' tools and what each is for, as [`server`](Self::server)
    /// gives them, and `max_tokens`, by default its model's most, as
    /// `limits` says. Refused if its model does not take its cache TTL, or
    /// two tools have one name.
    pub async fn settings(&self, agent: &Agent, limits: &Limits) -> Result<Settings, String> {
        if let (Some(ttl), Some(cache)) = (&agent.cache_ttl, &limits.cache)
            && !cache.contains(ttl)
        {
            let (model, cache) = (&agent.model, cache.join(" or "));
            return Err(format!("{model} takes cache_ttl {cache}, not {ttl}"));
        }
        let mut settings = Settings {
            system: agent.system.clone(),
            max_tokens: agent.max_tokens.or(limits.max_output),
            effort: agent.effort.clone(),
            cache_ttl: agent.cache_ttl.clone(),
            ..Settings::default()
        };
        let mut servers = agent.mcp.clone();
        servers.sort();
        let mut listed = Vec::new();
        for name in servers {
            let (tools, about) = self.server(&name).await?;
            for tool in tools {
                settings.offer(tool)?;
            }
            listed.extend(about.map(|about| format!("- {name}: {}", about.trim())));
        }
        if !listed.is_empty() {
            settings.servers = format!("MCP servers:\n{}", listed.join("\n"));
        }
        Ok(settings)
    }

    /// MCP server `name`'s tools, as its settings say: those it `include`s,
    /// or all, but those it `exclude`s, each by its own name, and named for
    /// the model with its `prefix`. And what a model is told it is for: its
    /// `description`, or else what it said of itself. Refused if `include`
    /// or `exclude` names a tool it does not have.
    pub async fn server(&self, name: &str) -> Result<(Vec<Tool>, Option<String>), String> {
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
        let named = tools.map(|tool| match &server.prefix {
            Some(prefix) => Tool {
                name: format!("{prefix}{}", tool.name),
                original: Some(tool.name.clone()),
                ..tool
            },
            None => tool,
        });
        Ok((named.collect(), server.description.or(instructions)))
    }

    /// The tools that call `agent`'s subagents, as [`subagent_tools`]
    /// makes them, each described as `agent` says, or else as it says of
    /// itself. Refused if one is not an agent.
    pub async fn subagents(
        &self,
        agent: &Agent,
        tools: SubagentTools,
    ) -> Result<Vec<Tool>, String> {
        let mut described = Vec::new();
        for subagent in &agent.subagents {
            let own = self.agent(&subagent.agent).await?.description;
            described.push(Subagent {
                description: subagent.description.clone().or(own),
                ..subagent.clone()
            });
        }
        Ok(subagent_tools(&described, tools))
    }

    /// A call of `agent`'s model with `settings`, which it stores.
    /// `cache_key` is OpenAI's, such as the session.
    pub async fn model_call(
        &self,
        agent: &Agent,
        settings: &Settings,
        cache_key: &str,
    ) -> Result<ModelCall, String> {
        Ok(ModelCall {
            llm: agent.llm.clone(),
            model: agent.model.clone(),
            settings: self.store(settings).await?,
            cache_key: Some(cache_key.to_owned()),
        })
    }

    /// Stores `settings`, and gives their hash: equal settings have one.
    pub async fn store(&self, settings: &Settings) -> Result<String, String> {
        let stored = self.blobs.put(settings.bytes()).await.map_err(say)?;
        Ok(stored.hash)
    }

    /// The settings stored as `hash`.
    pub async fn load(&self, hash: &str) -> Result<Settings, String> {
        Settings::load(&*self.blobs, hash).await
    }

    /// The settings the model call `closed` was made with: the tools its
    /// answer may call, and how each runs.
    pub async fn offered(&self, closed: &Closed) -> Result<Settings, String> {
        let call: ModelCall = serde_json::from_value(closed.body.clone()).map_err(say)?;
        self.load(&call.settings).await
    }

    /// `message` with each file's size read from the blobs. A file
    /// `not_shown` gives text for is kept, not shown, and named by that
    /// text after it. A tool result's text is judged as a `text/plain`
    /// file, whether inline or kept in the blobs, and text not shown is
    /// kept there. Refused if a file is not stored.
    pub async fn attach(
        &self,
        message: Message,
        mut not_shown: impl FnMut(&File) -> Option<String> + Send,
    ) -> Result<Message, String> {
        let (blobs, tool) = (&*self.blobs, message.role == Role::Tool);
        let mut content = Vec::with_capacity(message.content.len());
        for part in message.content {
            let (part, named) = match part {
                Part::Blob {
                    hash, mime, name, ..
                } => file(blobs, hash, mime, name, &mut not_shown).await?,
                Part::Text { text, blob, .. } if tool && (!text.is_empty() || blob.is_some()) => {
                    output(blobs, text, blob, &mut not_shown).await?
                }
                part => (part, None),
            };
            content.push(part);
            content.extend(named);
        }
        Ok(Message { content, ..message })
    }
}
