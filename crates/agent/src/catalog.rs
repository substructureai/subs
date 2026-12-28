use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::path::PathBuf;
use std::time::Duration;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::code::{CodeMode, codemode};
use crate::profile::provider;
use crate::units::{duration, strict};
use crate::{Models, Profile, Provider, Subagent};

/// Where a tenant's settings are looked up by name, when they are used.
#[async_trait]
pub trait Catalog: Send + Sync {
    async fn agent(&self, tenant: &str, name: &str) -> Result<Option<Agent>, String>;
    async fn llm(&self, tenant: &str, name: &str) -> Result<Option<Llm>, String>;
    async fn mcp(&self, tenant: &str, name: &str) -> Result<Option<McpServer>, String>;
    /// The names of its MCP servers.
    async fn servers(&self, tenant: &str) -> Result<Vec<String>, String>;
    /// The profile of `model` on model block `llm`.
    async fn model(&self, tenant: &str, llm: &str, model: &str) -> Result<Profile, String>;
    async fn worker(&self, tenant: &str, name: &str) -> Result<Option<RemoteWorker>, String>;
    async fn volume(&self, tenant: &str, name: &str) -> Result<Option<Volume>, String>;
    async fn toolset(&self, tenant: &str, name: &str) -> Result<Option<Toolset>, String>;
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
    pub toolsets: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub defer: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attachments_dir: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub results_dir: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub volumes: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub send_files: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_attachment_in_context: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_result_in_context: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_depth: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_model_calls: Option<u64>,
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
    #[serde(
        default,
        deserialize_with = "codemode",
        skip_serializing_if = "Option::is_none"
    )]
    pub codemode: Option<CodeMode>,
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
    /// Where its token is read from, sent as `authorization: Bearer TOKEN`.
    #[serde(default)]
    pub bearer_token: Option<SecretSource>,
    #[serde(default)]
    pub http_headers: BTreeMap<String, HttpHeader>,
    /// What goes with every request, as read from `bearer_token` and
    /// `http_headers`. Never read with the settings;
    /// whoever holds them sets it.
    #[serde(skip)]
    pub headers: Headers,
    /// Profiles of its models, by id, over what models.dev says.
    #[serde(default, rename = "model", deserialize_with = "strict")]
    pub models: BTreeMap<String, Profile>,
    /// The provider's key, sent as it says, if the headers carry none.
    /// Never read with the settings; whoever holds the block sets it.
    #[serde(skip)]
    pub key: Option<Secret>,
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
            bearer_token: None,
            http_headers: BTreeMap::new(),
            headers: Headers::default(),
            models: BTreeMap::new(),
            key: None,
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
}

/// An MCP server over streamable HTTP.
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct McpServer {
    pub url: String,
    /// Where its token is read from, sent as `authorization: Bearer TOKEN`.
    #[serde(default)]
    pub bearer_token: Option<SecretSource>,
    #[serde(default)]
    pub http_headers: BTreeMap<String, HttpHeader>,
    /// What goes with every request, as read from `bearer_token` and
    /// `http_headers`. Never read with the settings; whoever holds them
    /// sets it.
    #[serde(skip)]
    pub headers: Headers,
    /// The longest connecting, or listing tools, may take.
    #[serde(default = "mcp_timeout", deserialize_with = "duration")]
    pub timeout: Duration,
    /// What a model is told it is for, if not what it says of itself.
    #[serde(default)]
    pub description: Option<String>,
    /// The app subs signs in as, for a server whose sign-in server takes
    /// no other.
    #[serde(default)]
    pub oauth: Option<OAuthApp>,
}

/// An app registered with a sign-in server.
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OAuthApp {
    pub client_id: String,
    /// Where its secret is read from, if it has one.
    #[serde(default)]
    pub client_secret: Option<SecretSource>,
    /// `client_secret` as read. Never read with the settings; whoever
    /// holds them sets it.
    #[serde(skip)]
    pub secret: Option<Secret>,
}

impl McpServer {
    /// A server at `url`, with the usual settings.
    pub fn new(url: &str) -> Self {
        Self {
            url: url.into(),
            bearer_token: None,
            http_headers: BTreeMap::new(),
            headers: Headers::default(),
            timeout: mcp_timeout(),
            description: None,
            oauth: None,
        }
    }

    /// Whether its settings give its `authorization`.
    pub fn keyed(&self) -> bool {
        let headers = self.headers.0.keys();
        headers
            .into_iter()
            .any(|header| header.eq_ignore_ascii_case("authorization"))
    }
}

fn mcp_timeout() -> Duration {
    Duration::from_secs(10)
}

/// Files a tenant's agents share, `[volume.NAME]`, copied from a URL.
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Volume {
    /// Where a gzipped tarball of its files is, with `{ref}` where a
    /// branch, tag or commit goes, such as
    /// `https://api.github.com/repos/OWNER/REPO/tarball/{ref}`.
    pub url: String,
    /// What a model is told it has.
    #[serde(default)]
    pub description: Option<String>,
    /// Where its token is read from, sent as `authorization: Bearer TOKEN`.
    #[serde(default)]
    pub bearer_token: Option<SecretSource>,
    #[serde(default)]
    pub http_headers: BTreeMap<String, HttpHeader>,
    /// What goes with every request, as read from `bearer_token` and
    /// `http_headers`. Never read with the settings; whoever holds them
    /// sets it.
    #[serde(skip)]
    pub headers: Headers,
}

impl Volume {
    /// The files at `url`, with nothing else set.
    pub fn new(url: &str) -> Self {
        Self {
            url: url.into(),
            description: None,
            bearer_token: None,
            http_headers: BTreeMap::new(),
            headers: Headers::default(),
        }
    }
}

/// Tools and volumes under one name, `[toolset.NAME]`, for agents and MCP
/// clients.
#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Toolset {
    /// What an MCP client is told of it first.
    pub description: Option<String>,
    /// The MCP servers whose tools it has, by name.
    #[serde(default)]
    pub mcp: Vec<String>,
    /// The volumes it can read, by name.
    #[serde(default)]
    pub volumes: Vec<String>,
    /// The owners whose sessions it can read, given a session's id.
    #[serde(default)]
    pub sessions: Vec<String>,
    /// It has its servers' destructive tools too.
    #[serde(default)]
    pub allow_destructive: bool,
}

/// A worker in another service, asked over HTTP.
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemoteWorker {
    pub url: String,
    /// Where its token is read from, sent as `authorization: Bearer TOKEN`.
    #[serde(default)]
    pub bearer_token: Option<SecretSource>,
    #[serde(default)]
    pub http_headers: BTreeMap<String, HttpHeader>,
    /// What goes with every request, as read from `bearer_token` and
    /// `http_headers`. Never read with the settings; whoever holds them
    /// sets it.
    #[serde(skip)]
    pub headers: Headers,
    /// The longest one decision may take, retries included.
    #[serde(default = "worker_timeout", deserialize_with = "duration")]
    pub timeout: Duration,
}

fn worker_timeout() -> Duration {
    Duration::from_secs(60)
}

/// An executor in another service, asked over HTTP.
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemoteExecutor {
    pub url: String,
    /// Where its token is read from, sent as `authorization: Bearer TOKEN`.
    #[serde(default)]
    pub bearer_token: Option<SecretSource>,
    #[serde(default)]
    pub http_headers: BTreeMap<String, HttpHeader>,
    /// What goes with every request, as read from `bearer_token` and
    /// `http_headers`. Never read with the settings; whoever holds them
    /// sets it.
    #[serde(skip)]
    pub headers: Headers,
    /// The longest one call may take, retries included, unless its
    /// deadline is sooner.
    #[serde(default = "executor_timeout", deserialize_with = "duration")]
    pub timeout: Duration,
}

fn executor_timeout() -> Duration {
    Duration::from_secs(600)
}

/// Where a secret is read from, whole, by whoever holds the settings:
/// `{env = "NAME"}`, a variable, or `{file = "PATH"}`.
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SecretSource {
    #[serde(default)]
    pub env: Option<String>,
    #[serde(default)]
    pub file: Option<PathBuf>,
}

/// An HTTP header's value: text, or a secret read from its source.
/// `Debug` hides text, in case it is a secret.
#[derive(Clone, PartialEq, Deserialize)]
#[serde(untagged)]
pub enum HttpHeader {
    Text(String),
    Secret(SecretSource),
}

impl fmt::Debug for HttpHeader {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            HttpHeader::Text(_) => Secret::default().fmt(f),
            HttpHeader::Secret(source) => source.fmt(f),
        }
    }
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
    pub models: Models,
    pub agents: HashMap<String, Agent>,
    pub llms: HashMap<String, Llm>,
    pub mcp: HashMap<String, McpServer>,
    pub workers: HashMap<String, RemoteWorker>,
    pub volumes: HashMap<String, Volume>,
    pub toolsets: HashMap<String, Toolset>,
    /// Remote executors, by the kind of call they run.
    pub executors: HashMap<String, RemoteExecutor>,
    /// Why each model block, MCP server or volume whose secret can't be
    /// read can't be used, by `llm.NAME`, `mcp.NAME` or `volume.NAME`.
    pub unusable: HashMap<String, String>,
}

#[async_trait]
impl Catalog for Manifest {
    async fn agent(&self, _: &str, name: &str) -> Result<Option<Agent>, String> {
        Ok(self.agents.get(name).cloned())
    }

    async fn llm(&self, _: &str, name: &str) -> Result<Option<Llm>, String> {
        if let Some(why) = self.unusable.get(&format!("llm.{name}")) {
            return Err(why.clone());
        }
        Ok(self.llms.get(name).cloned())
    }

    async fn mcp(&self, _: &str, name: &str) -> Result<Option<McpServer>, String> {
        if let Some(why) = self.unusable.get(&format!("mcp.{name}")) {
            return Err(why.clone());
        }
        Ok(self.mcp.get(name).cloned())
    }

    async fn servers(&self, _: &str) -> Result<Vec<String>, String> {
        let mut servers: Vec<String> = self.mcp.keys().cloned().collect();
        servers.sort();
        Ok(servers)
    }

    async fn model(&self, tenant: &str, llm: &str, model: &str) -> Result<Profile, String> {
        let block = self.llm(tenant, llm).await?;
        let block = block.ok_or_else(|| format!("no llm is named {llm}"))?;
        if provider(block.url()).is_some() {
            self.models.refresh().await;
        }
        Ok(self.models.profile(&block, model))
    }

    async fn worker(&self, _: &str, name: &str) -> Result<Option<RemoteWorker>, String> {
        Ok(self.workers.get(name).cloned())
    }

    async fn volume(&self, _: &str, name: &str) -> Result<Option<Volume>, String> {
        if let Some(why) = self.unusable.get(&format!("volume.{name}")) {
            return Err(why.clone());
        }
        Ok(self.volumes.get(name).cloned())
    }

    async fn toolset(&self, _: &str, name: &str) -> Result<Option<Toolset>, String> {
        Ok(self.toolsets.get(name).cloned())
    }

    async fn executor(&self, _: &str, kind: &str) -> Result<Option<RemoteExecutor>, String> {
        Ok(self.executors.get(kind).cloned())
    }
}
