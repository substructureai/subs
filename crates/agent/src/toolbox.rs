use std::sync::Arc;

use actor_host::Blobs;

use crate::attachment::{File, attach};
use crate::error::say;
use crate::{Agent, Catalog, Llm, McpExecutor, Message, ModelCall};

/// What workers are built from: settings by name, MCP servers' tools, and
/// the blobs. Its MCP executor is the one that runs `mcp` calls.
#[derive(Clone)]
pub struct Toolbox {
    pub catalog: Arc<dyn Catalog>,
    pub mcp: Arc<McpExecutor>,
    pub blobs: Arc<dyn Blobs>,
}

impl Toolbox {
    pub fn new(catalog: Arc<dyn Catalog>, blobs: Arc<dyn Blobs>) -> Self {
        Self {
            mcp: Arc::new(McpExecutor::new(catalog.clone(), blobs.clone())),
            catalog,
            blobs,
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

    /// The model call `agent` makes, with its MCP servers' tools in the same
    /// order every time.
    pub async fn model_call(&self, agent: &Agent) -> Result<ModelCall, String> {
        let mut call = ModelCall {
            llm: agent.llm.clone(),
            model: agent.model.clone(),
            effort: agent.effort.clone(),
            system: agent.system.clone(),
            tools: Vec::new(),
            max_tokens: None,
            cache_key: None,
            cache_ttl: None,
        };
        let mut servers = agent.mcp.clone();
        servers.sort();
        for server in servers {
            for tool in self.mcp.tools(&server).await? {
                call.offer(tool)?;
            }
        }
        Ok(call)
    }

    /// `message` with each file's size read from the blobs. A file `name`
    /// gives text for is kept, not shown, and named by that text after it.
    /// Refused if a file is not stored.
    pub async fn attach(
        &self,
        message: Message,
        name: &(dyn Fn(&File) -> Option<String> + Sync),
    ) -> Result<Message, String> {
        attach(&*self.blobs, message, name).await
    }
}
