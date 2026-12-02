use std::collections::HashSet;
use std::sync::{Arc, Mutex};

use actor_host::{Blob, Blobs};

use crate::attachment::{File, attach};
use crate::error::say;
use crate::{Agent, Catalog, Llm, McpExecutor, Message, ModelCall, Settings};

/// What workers are built from: settings by name, MCP servers' tools, and
/// the blobs.
#[derive(Clone)]
pub struct Toolbox {
    catalog: Arc<dyn Catalog>,
    blobs: Arc<dyn Blobs>,
    mcp: Arc<McpExecutor>,
    /// The hashes of the settings it has stored.
    stored: Arc<Mutex<HashSet<String>>>,
}

impl Toolbox {
    /// `mcp` lists servers' tools, and is best the executor that runs
    /// `mcp` calls, so they share connections.
    pub fn new(catalog: Arc<dyn Catalog>, blobs: Arc<dyn Blobs>, mcp: Arc<McpExecutor>) -> Self {
        Self {
            catalog,
            blobs,
            mcp,
            stored: Arc::default(),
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

    /// `agent`'s settings: its prompt, effort, and MCP servers' tools.
    pub async fn settings(&self, agent: &Agent) -> Result<Settings, String> {
        let mut settings = Settings {
            system: agent.system.clone(),
            effort: agent.effort.clone(),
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

    /// A call of `agent`'s model with `settings`, which it stores unless it
    /// has already: equal settings have one hash.
    pub async fn model_call(
        &self,
        agent: &Agent,
        settings: &Settings,
    ) -> Result<ModelCall, String> {
        let bytes = settings.bytes();
        let hash = Blob::new(&bytes).map_err(say)?.hash;
        if !self.stored.lock().unwrap().contains(&hash) {
            self.blobs.put(bytes).await.map_err(say)?;
            self.stored.lock().unwrap().insert(hash.clone());
        }
        Ok(ModelCall {
            llm: agent.llm.clone(),
            model: agent.model.clone(),
            settings: hash,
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
