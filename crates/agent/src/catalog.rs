use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::time::Duration;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::profile;
use crate::units::{duration, strict};
use crate::{Profile, Provider, Subagent};

/// Where a tenant's settings are looked up by name, when they are used.
#[async_trait]
pub trait Catalog: Send + Sync {
    async fn agent(&self, tenant: &str, name: &str) -> Result<Option<Agent>, String>;
    async fn llm(&self, tenant: &str, name: &str) -> Result<Option<Llm>, String>;
    async fn mcp(&self, tenant: &str, name: &str) -> Result<Option<McpServer>, String>;
    /// The profile of `model` on model block `llm`.
    async fn model(&self, tenant: &str, llm: &str, model: &str) -> Result<Profile, String>;
    async fn worker(&self, tenant: &str, name: &str) -> Result<Option<RemoteWorker>, String>;
    /// The remote executor of calls of `kind`.
    async fn executor(&self, tenant: &str, kind: &str) -> Result<Option<RemoteExecutor>, String>;
}

/// A preset, `[agent.NAME]`: defaults for a config, which a request names
/// as its `agent`. Each field is a [`Config`](crate::Config)'s, and only
/// those given are set.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Agent {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub llm: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_ttl: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mcp: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub defer: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_inline: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_depth: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compact_at: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compaction: Option<Map<String, Value>>,
    #[serde(
        default,
        deserialize_with = "strict",
        skip_serializing_if = "Option::is_none"
    )]
    pub subagents: Option<Vec<Subagent>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker: Option<String>,
}

impl Agent {
    /// A preset of `model` on model block `llm`.
    pub fn new(llm: &str, model: &str) -> Self {
        Self {
            llm: Some(llm.into()),
            model: Some(model.into()),
            ..Self::default()
        }
    }
}

/// A model block.
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Llm {
    pub provider: Provider,
    /// The provider's own, such as `https://api.anthropic.com/v1`, unless
    /// given.
    #[serde(default)]
    pub base_url: Option<String>,
    /// Tries after the first, when the provider is busy, unreachable or
    /// cut off.
    #[serde(default = "retries")]
    pub retries: u32,
    /// The longest a provider may ask us to wait before trying again.
    #[serde(default = "max_retry_wait", deserialize_with = "duration")]
    pub max_retry_wait: Duration,
    /// How long a stream may go without a byte.
    #[serde(default = "stream_timeout", deserialize_with = "duration")]
    pub stream_timeout: Duration,
    /// The variable that holds its key, if not the provider's usual one.
    #[serde(default)]
    pub api_key_env: Option<String>,
    /// Profiles of its models, by id, over what is built in.
    #[serde(default, rename = "model", deserialize_with = "strict")]
    pub models: BTreeMap<String, Profile>,
    /// Never read with the settings; whoever holds the block sets it.
    #[serde(skip)]
    pub key: Secret,
}

fn retries() -> u32 {
    3
}

fn max_retry_wait() -> Duration {
    Duration::from_secs(60)
}

fn stream_timeout() -> Duration {
    Duration::from_secs(300)
}

impl Llm {
    /// A block with the usual settings, and no key.
    pub fn new(provider: Provider) -> Self {
        Self {
            provider,
            base_url: None,
            retries: retries(),
            max_retry_wait: max_retry_wait(),
            stream_timeout: stream_timeout(),
            api_key_env: None,
            models: BTreeMap::new(),
            key: Secret::default(),
        }
    }

    /// Its base URL, with no `/` at the end.
    pub fn url(&self) -> &str {
        let url = self.base_url.as_deref().unwrap_or(match self.provider {
            Provider::Anthropic => "https://api.anthropic.com/v1",
            Provider::Openai => "https://api.openai.com/v1",
        });
        url.trim_end_matches('/')
    }

    /// The profile of `model`: its own here, over what is built in.
    pub fn profile(&self, model: &str) -> Profile {
        let own = self.models.get(model).cloned().unwrap_or_default();
        profile::or(own, profile::built_in(self, model))
    }
}

/// An MCP server over streamable HTTP. `headers` go with every request,
/// such as `authorization`.
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct McpServer {
    pub url: String,
    #[serde(default)]
    pub headers: Headers,
    /// The longest connecting, or listing tools, may take.
    #[serde(default = "mcp_timeout", deserialize_with = "duration")]
    pub timeout: Duration,
    /// What a model is told it is for, if not what it says of itself.
    #[serde(default)]
    pub description: Option<String>,
}

impl McpServer {
    /// A server at `url`, with the usual settings.
    pub fn new(url: &str) -> Self {
        Self {
            url: url.into(),
            headers: Headers::default(),
            timeout: mcp_timeout(),
            description: None,
        }
    }
}

fn mcp_timeout() -> Duration {
    Duration::from_secs(10)
}

/// A worker in another service, asked over HTTP. `headers` go with every
/// request.
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemoteWorker {
    pub url: String,
    #[serde(default)]
    pub headers: Headers,
    /// The longest one decision may take, retries included.
    #[serde(default = "worker_timeout", deserialize_with = "duration")]
    pub timeout: Duration,
}

fn worker_timeout() -> Duration {
    Duration::from_secs(60)
}

/// An executor in another service, asked over HTTP. `headers` go with
/// every request.
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemoteExecutor {
    pub url: String,
    #[serde(default)]
    pub headers: Headers,
    /// The longest one call may take, retries included, unless its
    /// deadline is sooner.
    #[serde(default = "executor_timeout", deserialize_with = "duration")]
    pub timeout: Duration,
}

fn executor_timeout() -> Duration {
    Duration::from_secs(600)
}

/// Text whose `Debug` hides it, such as a key.
#[derive(Clone, Default, PartialEq)]
pub struct Secret(pub String);

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("\"***\"")
    }
}

/// Headers by name, whose `Debug` hides their values.
#[derive(Clone, Default, PartialEq, Deserialize)]
#[serde(transparent)]
pub struct Headers(pub BTreeMap<String, String>);

impl fmt::Debug for Headers {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        let hidden = self.0.keys().map(|name| (name, Secret::default()));
        f.debug_map().entries(hidden).finish()
    }
}

/// Settings held as plain data, the same for every tenant.
#[derive(Clone, Debug, Default)]
pub struct Manifest {
    pub agents: HashMap<String, Agent>,
    pub llms: HashMap<String, Llm>,
    pub mcp: HashMap<String, McpServer>,
    pub workers: HashMap<String, RemoteWorker>,
    /// Remote executors, by the kind of call they run.
    pub executors: HashMap<String, RemoteExecutor>,
    /// Model blocks that have no key, and the variable that would hold it.
    pub unkeyed: HashMap<String, String>,
}

#[async_trait]
impl Catalog for Manifest {
    async fn agent(&self, _: &str, name: &str) -> Result<Option<Agent>, String> {
        Ok(self.agents.get(name).cloned())
    }

    async fn llm(&self, _: &str, name: &str) -> Result<Option<Llm>, String> {
        if let Some(variable) = self.unkeyed.get(name) {
            return Err(format!("the llm {name} needs {variable} set"));
        }
        Ok(self.llms.get(name).cloned())
    }

    async fn mcp(&self, _: &str, name: &str) -> Result<Option<McpServer>, String> {
        Ok(self.mcp.get(name).cloned())
    }

    async fn model(&self, tenant: &str, llm: &str, model: &str) -> Result<Profile, String> {
        let block = self.llm(tenant, llm).await?;
        let block = block.ok_or_else(|| format!("no llm is named {llm}"))?;
        Ok(block.profile(model))
    }

    async fn worker(&self, _: &str, name: &str) -> Result<Option<RemoteWorker>, String> {
        Ok(self.workers.get(name).cloned())
    }

    async fn executor(&self, _: &str, kind: &str) -> Result<Option<RemoteExecutor>, String> {
        Ok(self.executors.get(kind).cloned())
    }
}
