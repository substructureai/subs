use std::collections::{BTreeMap, HashMap};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::Provider;

/// Where settings are looked up by name, when they are used.
#[async_trait]
pub trait Catalog: Send + Sync {
    async fn agent(&self, name: &str) -> Result<Option<Agent>, CatalogError>;
    async fn llm(&self, name: &str) -> Result<Option<Llm>, CatalogError>;
    async fn mcp(&self, name: &str) -> Result<Option<McpServer>, CatalogError>;
}

#[derive(Debug, Error)]
#[error("{0}")]
pub struct CatalogError(pub String);

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Agent {
    /// The model block it runs on.
    pub llm: String,
    pub model: String,
    #[serde(default)]
    pub effort: Option<String>,
    #[serde(default)]
    pub system: String,
    /// The MCP servers whose tools it has.
    #[serde(default)]
    pub mcp: Vec<String>,
}

/// A model block: the provider its API speaks, its base URL, such as
/// `https://api.anthropic.com/v1`, and key.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Llm {
    pub provider: Provider,
    pub base_url: String,
    pub key: String,
}

/// An MCP server over streamable HTTP. `headers` go with every request,
/// such as `authorization`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct McpServer {
    pub url: String,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
}

/// Settings held as plain data.
#[derive(Clone, Debug, Default)]
pub struct Manifest {
    pub agents: HashMap<String, Agent>,
    pub llms: HashMap<String, Llm>,
    pub mcp: HashMap<String, McpServer>,
}

#[async_trait]
impl Catalog for Manifest {
    async fn agent(&self, name: &str) -> Result<Option<Agent>, CatalogError> {
        Ok(self.agents.get(name).cloned())
    }

    async fn llm(&self, name: &str) -> Result<Option<Llm>, CatalogError> {
        Ok(self.llms.get(name).cloned())
    }

    async fn mcp(&self, name: &str) -> Result<Option<McpServer>, CatalogError> {
        Ok(self.mcp.get(name).cloned())
    }
}
