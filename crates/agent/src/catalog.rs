use std::collections::{BTreeMap, HashMap};
use std::fmt;

use async_trait::async_trait;
use serde::Deserialize;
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

#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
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
    /// Read only by the default worker.
    #[serde(default)]
    pub default: DefaultSettings,
}

/// The default worker's settings.
#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DefaultSettings {
    /// The largest text file, in bytes, sent whole; a larger one is named,
    /// and read with `read_attachment`.
    #[serde(default)]
    pub max_inline: Option<u64>,
}

/// A model block.
#[derive(Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Llm {
    pub provider: Provider,
    /// The provider's own, such as `https://api.anthropic.com/v1`, unless
    /// given.
    #[serde(default)]
    pub base_url: Option<String>,
    /// The largest image sent whole, in bytes.
    #[serde(default)]
    pub max_image: Option<u64>,
    /// The largest PDF sent whole, in bytes.
    #[serde(default)]
    pub max_pdf: Option<u64>,
    /// Never read with the settings; whoever holds the block sets it.
    #[serde(skip)]
    pub key: String,
}

impl Llm {
    /// The largest image and PDF sent whole, by default what the provider
    /// takes.
    pub fn limits(&self) -> (u64, u64) {
        const MB: u64 = 1024 * 1024;
        let (image, pdf) = match self.provider {
            Provider::Anthropic => (5 * MB, 20 * MB),
            Provider::Openai => (5 * MB, 20 * MB),
        };
        (self.max_image.unwrap_or(image), self.max_pdf.unwrap_or(pdf))
    }
}

impl fmt::Debug for Llm {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        let mut llm = f.debug_struct("Llm");
        llm.field("provider", &self.provider);
        llm.field("base_url", &self.base_url);
        llm.field("max_image", &self.max_image);
        llm.field("max_pdf", &self.max_pdf);
        llm.field("key", &"***").finish()
    }
}

/// An MCP server over streamable HTTP. `headers` go with every request,
/// such as `authorization`.
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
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
    /// Model blocks that have no key, and the variable that would hold it.
    pub unkeyed: HashMap<String, String>,
}

#[async_trait]
impl Catalog for Manifest {
    async fn agent(&self, name: &str) -> Result<Option<Agent>, CatalogError> {
        Ok(self.agents.get(name).cloned())
    }

    async fn llm(&self, name: &str) -> Result<Option<Llm>, CatalogError> {
        if let Some(variable) = self.unkeyed.get(name) {
            let reason = format!("the llm {name} needs {variable} set");
            return Err(CatalogError(reason));
        }
        Ok(self.llms.get(name).cloned())
    }

    async fn mcp(&self, name: &str) -> Result<Option<McpServer>, CatalogError> {
        Ok(self.mcp.get(name).cloned())
    }
}
