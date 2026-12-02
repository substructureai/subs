use std::sync::Arc;

use actor_host::Blobs;

use crate::attachment::{File, attach};
use crate::error::say;
use crate::{Agent, Catalog, Llm, McpExecutor, Message, ModelCall, Profile, Profiles, Settings};

/// What workers are built from: settings by name, models' profiles, MCP
/// servers' tools, and the blobs.
#[derive(Clone)]
pub struct Toolbox {
    catalog: Arc<dyn Catalog>,
    blobs: Arc<dyn Blobs>,
    mcp: Arc<McpExecutor>,
    profiles: Arc<Profiles>,
}

impl Toolbox {
    /// `mcp` lists servers' tools, and is best the executor that runs
    /// `mcp` calls, so they share connections; `profiles` is best the
    /// model executor's, so a model is looked up once.
    pub fn new(
        catalog: Arc<dyn Catalog>,
        blobs: Arc<dyn Blobs>,
        mcp: Arc<McpExecutor>,
        profiles: Arc<Profiles>,
    ) -> Self {
        Self {
            catalog,
            blobs,
            mcp,
            profiles,
        }
    }

    pub async fn agent(&self, name: &str) -> Result<Agent, String> {
        let agent = self.catalog.agent(name).await.map_err(say)?;
        agent.ok_or_else(|| format!("no agent is named {name}"))
    }

    pub async fn llm(&self, name: &str) -> Result<Llm, String> {
        let llm = self.catalog.llm(name).await.map_err(say)?;
        llm.ok_or_else(|| format!("no llm is named {name}"))
    }

    /// The profile of `agent`'s model.
    pub async fn profile(&self, agent: &Agent) -> Result<Profile, String> {
        self.profiles.profile(&agent.llm, &agent.model).await
    }

    /// `agent`'s settings: its prompt, effort, cache TTL, MCP servers'
    /// tools, and `max_tokens`, by default its model's most. Refused if
    /// its model does not take its cache TTL.
    pub async fn settings(&self, agent: &Agent) -> Result<Settings, String> {
        let profile = self.profile(agent).await?;
        if let (Some(ttl), Some(cache)) = (&agent.cache_ttl, &profile.cache)
            && !cache.contains(ttl)
        {
            let (model, cache) = (&agent.model, cache.join(" or "));
            return Err(format!("{model} takes cache_ttl {cache}, not {ttl}"));
        }
        let mut settings = Settings {
            system: agent.system.clone(),
            max_tokens: agent.max_tokens.or(profile.max_output),
            effort: agent.effort.clone(),
            cache_ttl: agent.cache_ttl.clone(),
            ..Settings::default()
        };
        let mut servers = agent.mcp.clone();
        servers.sort();
        for server in servers {
            for tool in self.mcp.tools(&server).await? {
                settings.offer(tool)?;
            }
        }
        Ok(settings)
    }

    /// A call of `agent`'s model with `settings`, which it stores: equal
    /// settings have one hash.
    pub async fn model_call(
        &self,
        agent: &Agent,
        settings: &Settings,
    ) -> Result<ModelCall, String> {
        let stored = self.blobs.put(settings.bytes()).await.map_err(say)?;
        Ok(ModelCall {
            llm: agent.llm.clone(),
            model: agent.model.clone(),
            settings: stored.hash,
            cache_key: None,
        })
    }

    /// `message` with each file's size read from the blobs. A file
    /// `not_shown` gives text for is kept, not shown, and named by that
    /// text after it. Refused if a file is not stored.
    pub async fn attach(
        &self,
        message: Message,
        not_shown: &(dyn Fn(&File) -> Option<String> + Sync),
    ) -> Result<Message, String> {
        attach(&*self.blobs, message, not_shown).await
    }
}
