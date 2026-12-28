use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, anyhow, bail};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use serde::de::Error as _;
use serde::{Deserialize, Deserializer};
use substructure_agent::{
    Agent, BUILT_IN, BUILT_IN_SERVERS, Config as AgentConfig, DEFAULT, Headers, HttpHeader, Llm,
    Manifest, McpServer, Provider, REF, RemoteExecutor, RemoteWorker, Secret, SecretSource,
    Toolset, Volume, size,
};
use url::Url;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub database: PathBuf,
    /// The address it serves on, `127.0.0.1` unless given.
    #[serde(default = "host")]
    pub host: String,
    pub port: u16,
    /// Every request is the tenant's: with a key, only one with
    /// `Authorization: Bearer KEY`, and any other is refused.
    pub api_key: Option<SecretSource>,
    /// Where browsers reach it, for owners to sign in to servers that use
    /// OAuth. Given with `token_key`.
    pub public_url: Option<Url>,
    /// Seals the tokens owners' sign-ins give: 32 bytes in base64.
    pub token_key: Option<SecretSource>,
    /// Where a person is sent once signed in, with `server`, and `error`
    /// if it failed.
    pub return_to: Option<Url>,
    /// Who logs in to toolsets, and how. Needs `api_key` and `public_url`.
    pub login: Option<LoginSettings>,
    /// The largest text part a tool's result keeps in the log, in bytes. A
    /// larger one is kept as a blob.
    #[serde(default = "max_text_part", deserialize_with = "size")]
    pub max_text_part: u64,
    /// The largest blob, in bytes.
    #[serde(default = "max_blob", deserialize_with = "size")]
    pub max_blob: u64,
    #[serde(default)]
    pub llm: BTreeMap<String, Llm>,
    #[serde(default)]
    pub agent: BTreeMap<String, AgentBlock>,
    #[serde(default)]
    pub mcp: BTreeMap<String, McpServer>,
    #[serde(default)]
    pub worker: BTreeMap<String, RemoteWorker>,
    /// Files agents share, copied from a URL.
    #[serde(default)]
    pub volume: BTreeMap<String, Volume>,
    /// Tools and volumes under one name, for agents and MCP clients.
    #[serde(default)]
    pub toolset: BTreeMap<String, Toolset>,
    /// Remote executors, by the kind of call they run.
    #[serde(default)]
    pub executor: BTreeMap<String, RemoteExecutor>,
    /// Where `system_file`s are read from: beside the config file.
    #[serde(skip)]
    pub dir: PathBuf,
}

/// How people log in to toolsets: subs is client `client_id` of the OpenID
/// provider `issuer`, which says who a person is.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LoginSettings {
    pub issuer: Url,
    pub client_id: String,
    pub client_secret: SecretSource,
    /// The emails of those who may log in.
    #[serde(deserialize_with = "emails")]
    pub allow: Vec<String>,
    /// Where clients not on the person's own machine take their codes.
    #[serde(default)]
    pub redirect_uris: Vec<Url>,
}

/// Emails, in lower case.
fn emails<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<String>, D::Error> {
    let emails = Vec::<String>::deserialize(deserializer)?;
    Ok(emails.iter().map(|email| email.to_lowercase()).collect())
}

/// Whether `url` is over HTTP on the machine that opens it.
pub fn loopback(url: &Url) -> bool {
    let host = url.host_str().unwrap_or_default();
    url.scheme() == "http" && ["localhost", "127.0.0.1", "[::1]"].contains(&host)
}

fn host() -> String {
    "127.0.0.1".into()
}

fn max_text_part() -> u64 {
    16 << 10
}

fn max_blob() -> u64 {
    32 << 20
}

/// The keys `serve` takes, as read.
pub struct Keys {
    pub api_key: Option<Secret>,
    pub token_key: Option<[u8; 32]>,
    /// The `client_secret` of `[login]`.
    pub client_secret: Option<Secret>,
}

/// A preset, whose system text may be in files, joined in order.
#[derive(Debug)]
pub struct AgentBlock {
    pub agent: Agent,
    pub system_files: Vec<PathBuf>,
}

impl<'de> Deserialize<'de> for AgentBlock {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let mut table = toml::Table::deserialize(deserializer)?;
        let system_files = match table.remove("system_file") {
            None => Vec::new(),
            Some(file @ toml::Value::String(_)) => vec![file.try_into().map_err(D::Error::custom)?],
            Some(files) => files.try_into().map_err(D::Error::custom)?,
        };
        let agent = toml::Value::Table(table)
            .try_into()
            .map_err(D::Error::custom)?;
        Ok(Self {
            agent,
            system_files,
        })
    }
}

impl Config {
    pub fn read(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("could not read {}", path.display()))?;
        let config = Self::parse(&text);
        let mut config = config.with_context(|| format!("{} is not valid", path.display()))?;
        config.dir = path.parent().unwrap_or(Path::new("")).to_owned();
        Ok(config)
    }

    /// Refused if a preset names an llm, mcp server, volume, toolset, worker or
    /// agent it does not define, or a toolset an mcp server or volume, or gives two subagents one name, or a subagent
    /// neither an agent nor a config, or a config with a field a config
    /// does not have, or has both `system` and `system_file`; or it
    /// defines a remote executor of a built-in kind or a remote worker
    /// named `default`; or a secret names both or neither of `env` and
    /// `file`; or a block's `http_headers` set `authorization` and it has a
    /// `bearer_token`; or it defines an MCP server named `files`, or a
    /// volume whose `url` has no `{ref}`; or it has one of `public_url` and `token_key` and not
    /// the other, or `return_to` without them, or a URL not on HTTP, or a
    /// `[login]` without `api_key` and a `public_url` with no path, or one
    /// whose `issuer` or `redirect_uris` are not on HTTPS.
    pub fn parse(text: &str) -> Result<Self> {
        let config: Self = toml::from_str(text)?;
        for (name, block) in &config.agent {
            let AgentBlock {
                agent,
                system_files,
            } = block;
            if let Some(llm) = agent
                .llm
                .as_ref()
                .filter(|llm| !config.llm.contains_key(*llm))
            {
                bail!("agent {name} uses llm {llm}, which is not defined");
            }
            let mut mcp = agent.mcp.iter().flatten();
            if let Some(mcp) = mcp.find(|mcp| !config.mcp.contains_key(*mcp)) {
                bail!("agent {name} uses mcp {mcp}, which is not defined");
            }
            let mut volumes = agent.volumes.iter().flatten();
            if let Some(volume) = volumes.find(|name| !config.volume.contains_key(*name)) {
                bail!("agent {name} uses volume {volume}, which is not defined");
            }
            let mut toolsets = agent.toolsets.iter().flatten();
            if let Some(toolset) = toolsets.find(|name| !config.toolset.contains_key(*name)) {
                bail!("agent {name} uses toolset {toolset}, which is not defined");
            }
            let subagents = agent.subagents.as_deref().unwrap_or_default();
            for (at, subagent) in subagents.iter().enumerate() {
                let sub = &subagent.name;
                if subagents[..at].iter().any(|before| before.name == *sub) {
                    bail!("agent {name} has two subagents named {sub}");
                }
                if subagent.agent.is_none() && subagent.config.is_none() {
                    bail!("agent {name}'s subagent {sub} names no agent and no config");
                }
                if let Some(agent) = &subagent.agent
                    && !config.agent.contains_key(agent)
                {
                    bail!("agent {name} uses agent {agent}, which is not defined");
                }
                if let Some(patch) = &subagent.config {
                    if !patch.is_object() {
                        bail!("agent {name}'s subagent {sub} has a config that is not a table");
                    }
                    if let Some(field) = AgentConfig::unknown_field(patch) {
                        bail!("agent {name}'s subagent {sub} has a config with no field {field}");
                    }
                }
            }
            if let Some(compaction) = &agent.compaction {
                let compaction = serde_json::Value::Object(compaction.clone());
                if let Some(field) = AgentConfig::unknown_field(&compaction) {
                    bail!("agent {name}'s compaction has no field {field}");
                }
                if let Some(llm) = compaction["llm"].as_str()
                    && !config.llm.contains_key(llm)
                {
                    bail!("agent {name}'s compaction uses llm {llm}, which is not defined");
                }
            }
            if let Some(worker) = &agent.worker
                && worker != DEFAULT
                && !config.worker.contains_key(worker)
            {
                bail!("agent {name} uses worker {worker}, which is not defined");
            }
            if !system_files.is_empty() && agent.system.is_some() {
                bail!("agent {name} has both system and system_file");
            }
        }
        for (name, toolset) in &config.toolset {
            let mut mcp = toolset.mcp.iter();
            if let Some(mcp) = mcp.find(|mcp| !config.mcp.contains_key(*mcp)) {
                bail!("toolset {name} uses mcp {mcp}, which is not defined");
            }
            let mut volumes = toolset.volumes.iter();
            if let Some(volume) = volumes.find(|name| !config.volume.contains_key(*name)) {
                bail!("toolset {name} uses volume {volume}, which is not defined");
            }
        }
        if let Some(kind) = config
            .executor
            .keys()
            .find(|kind| BUILT_IN.contains(&kind.as_str()))
        {
            bail!("executor {kind} is built in, so it can't be remote");
        }
        if let Some(name) = BUILT_IN_SERVERS
            .iter()
            .find(|name| config.mcp.contains_key(**name))
        {
            bail!("mcp {name} is built in");
        }
        for (name, volume) in &config.volume {
            if !volume.url.contains(REF) {
                bail!("volume {name}'s url has no {REF}, where a branch, tag or commit goes");
            }
            let url = Url::parse(&volume.url.replace(REF, "main"));
            if !url.is_ok_and(|url| ["http", "https"].contains(&url.scheme())) {
                bail!("volume {name}'s url is not an http or https URL");
            }
        }
        if config.worker.contains_key(DEFAULT) {
            bail!("worker default is built in, so it can't be remote");
        }
        let llms = config.llm.iter().map(|(name, llm)| {
            let block = format!("llm {name}");
            (block, &llm.bearer_token, &llm.http_headers)
        });
        let keys = [
            ("api_key", &config.api_key),
            ("token_key", &config.token_key),
        ];
        for (field, key) in keys {
            if let Some(key) = key {
                secrets("the config", Some((field, key)), &BTreeMap::new(), &[])?;
            }
        }
        if config.public_url.is_some() != config.token_key.is_some() {
            bail!("public_url and token_key go together");
        }
        if config.return_to.is_some() && config.public_url.is_none() {
            bail!("return_to needs public_url and token_key");
        }
        let urls = [
            ("public_url", &config.public_url),
            ("return_to", &config.return_to),
        ];
        for (field, url) in urls {
            if let Some(url) = url
                && !["http", "https"].contains(&url.scheme())
            {
                bail!("the config's {field} is an http or https URL");
            }
        }
        if let Some(login) = &config.login {
            let secret = Some(("client_secret", &login.client_secret));
            secrets("login", secret, &BTreeMap::new(), &[])?;
            let public = config.public_url.as_ref();
            if config.api_key.is_none() || public.is_none_or(|url| url.path() != "/") {
                bail!("login needs api_key, and a public_url with no path");
            }
            if login.issuer.scheme() != "https" && !loopback(&login.issuer) {
                bail!("login's issuer is an https URL");
            }
            if let Some(uri) = login
                .redirect_uris
                .iter()
                .find(|uri| uri.scheme() != "https")
            {
                bail!("login's redirect_uris are https URLs, not {uri}");
            }
        }
        for (name, mcp) in &config.mcp {
            let secret = mcp
                .oauth
                .as_ref()
                .and_then(|app| app.client_secret.as_ref());
            if let Some(secret) = secret {
                let field = Some(("oauth client_secret", secret));
                secrets(&format!("mcp {name}"), field, &BTreeMap::new(), &[])?;
            }
        }
        let mcp = config.mcp.iter().map(|(name, mcp)| {
            let block = format!("mcp {name}");
            (block, &mcp.bearer_token, &mcp.http_headers)
        });
        let workers = config.worker.iter().map(|(name, worker)| {
            let block = format!("worker {name}");
            (block, &worker.bearer_token, &worker.http_headers)
        });
        let executors = config.executor.iter().map(|(kind, executor)| {
            let block = format!("executor {kind}");
            (block, &executor.bearer_token, &executor.http_headers)
        });
        let volumes = config.volume.iter().map(|(name, volume)| {
            let block = format!("volume {name}");
            (block, &volume.bearer_token, &volume.http_headers)
        });
        let blocks = llms.chain(mcp).chain(workers).chain(executors);
        let blocks = blocks.chain(volumes);
        for (block, token, http_headers) in blocks {
            let token = token.as_ref().map(|token| ("bearer_token", token));
            let taken: Vec<&str> = token.map(|_| "authorization").into_iter().collect();
            secrets(&block, token, http_headers, &taken)?;
        }
        Ok(config)
    }

    /// The settings, with system files read and each secret read from
    /// `env` or its file, and a model block's usual key, from its
    /// provider's variable, unless its headers send one. A model block, MCP server or volume whose secret
    /// can't be read stays defined, unusable, and says why; a remote worker or
    /// executor is refused.
    pub fn manifest(&self, env: impl Fn(&str) -> Option<String>) -> Result<Manifest> {
        let mut manifest = Manifest::default();
        for (name, llm) in &self.llm {
            let usual = match llm.provider {
                Provider::Anthropic => "ANTHROPIC_API_KEY",
                Provider::Openai => "OPENAI_API_KEY",
            };
            let usual = SecretSource {
                env: Some(usual.into()),
                file: None,
            };
            let token = llm.bearer_token.as_ref();
            let read = self
                .headers(&llm.http_headers, token, &env)
                .and_then(|headers| {
                    let keyed = |name: &String| {
                        ["authorization", "x-api-key"].contains(&name.to_lowercase().as_str())
                    };
                    let key = match headers.0.keys().any(keyed) {
                        true => None,
                        false => Some(self.secret(&usual, &env)?),
                    };
                    Ok((key, headers))
                });
            match read {
                Ok((key, headers)) => {
                    let llm = Llm {
                        key: key.map(Secret),
                        headers,
                        ..llm.clone()
                    };
                    manifest.llms.insert(name.clone(), llm);
                }
                Err(why) => {
                    let why = format!("the llm {name} {why}");
                    manifest.unusable.insert(format!("llm.{name}"), why);
                }
            }
        }
        for (name, mcp) in &self.mcp {
            let headers = self.headers(&mcp.http_headers, mcp.bearer_token.as_ref(), &env);
            let read = headers.and_then(|headers| {
                let mut mcp = McpServer {
                    headers,
                    ..mcp.clone()
                };
                if let Some(app) = &mut mcp.oauth
                    && let Some(source) = &app.client_secret
                {
                    app.secret = Some(Secret(self.secret(source, &env)?));
                }
                Ok(mcp)
            });
            match read {
                Ok(mcp) => {
                    manifest.mcp.insert(name.clone(), mcp);
                }
                Err(why) => {
                    let why = format!("the mcp server {name} {why}");
                    manifest.unusable.insert(format!("mcp.{name}"), why);
                }
            }
        }
        for (name, worker) in &self.worker {
            let token = worker.bearer_token.as_ref();
            let headers = self.headers(&worker.http_headers, token, &env);
            let headers = headers.map_err(|why| anyhow::anyhow!("the worker {name} {why}"))?;
            let worker = RemoteWorker {
                headers,
                ..worker.clone()
            };
            manifest.workers.insert(name.clone(), worker);
        }
        for (name, volume) in &self.volume {
            let token = volume.bearer_token.as_ref();
            match self.headers(&volume.http_headers, token, &env) {
                Ok(headers) => {
                    let volume = Volume {
                        headers,
                        ..volume.clone()
                    };
                    manifest.volumes.insert(name.clone(), volume);
                }
                Err(why) => {
                    let why = format!("the volume {name} {why}");
                    manifest.unusable.insert(format!("volume.{name}"), why);
                }
            }
        }
        for (kind, executor) in &self.executor {
            let token = executor.bearer_token.as_ref();
            let headers = self.headers(&executor.http_headers, token, &env);
            let headers = headers.map_err(|why| anyhow::anyhow!("the executor {kind} {why}"))?;
            let executor = RemoteExecutor {
                headers,
                ..executor.clone()
            };
            manifest.executors.insert(kind.clone(), executor);
        }
        for (name, toolset) in &self.toolset {
            manifest.toolsets.insert(name.clone(), toolset.clone());
        }
        for (name, block) in &self.agent {
            let mut agent = block.agent.clone();
            let mut texts = Vec::new();
            for file in &block.system_files {
                let path = self.dir.join(file);
                let text = std::fs::read_to_string(&path)
                    .with_context(|| format!("could not read {}", path.display()))?;
                texts.push(text.trim_end().to_owned());
            }
            if !texts.is_empty() {
                agent.system = Some(texts.join("\n\n"));
            }
            manifest.agents.insert(name.clone(), agent);
        }
        Ok(manifest)
    }

    /// `api_key`, `token_key` and `[login]`'s `client_secret`, read from `env`
    /// or their files; refused if one can't be, or `token_key` is not 32 bytes in base64.
    pub fn keys(&self, env: impl Fn(&str) -> Option<String>) -> Result<Keys> {
        let api_key = self.api_key(&env)?;
        let token_key = self.key("token_key", &self.token_key, &env)?;
        let token_key = token_key.map(|key| {
            let key = STANDARD
                .decode(key)
                .ok()
                .and_then(|key| key.try_into().ok());
            key.ok_or_else(|| {
                anyhow!(
                    "the token_key is 32 bytes in base64, such as `openssl rand -base64 32` makes"
                )
            })
        });
        let login = self.login.as_ref().map(|login| login.client_secret.clone());
        let client_secret = self.key("login's client_secret", &login, &env)?;
        Ok(Keys {
            api_key,
            client_secret: client_secret.map(Secret),
            token_key: token_key.transpose()?,
        })
    }

    /// `http_headers` as sent, each secret read, and with a
    /// `bearer_token`, `authorization: Bearer TOKEN`; or why not.
    fn headers(
        &self,
        http_headers: &BTreeMap<String, HttpHeader>,
        bearer_token: Option<&SecretSource>,
        env: impl Fn(&str) -> Option<String>,
    ) -> Result<Headers, String> {
        let mut headers = BTreeMap::new();
        for (name, value) in http_headers {
            let value = match value {
                HttpHeader::Text(text) => text.clone(),
                HttpHeader::Secret(source) => self.secret(source, &env)?,
            };
            headers.insert(name.clone(), value);
        }
        if let Some(token) = bearer_token {
            let token = self.secret(token, &env)?;
            headers.insert("authorization".into(), format!("Bearer {token}"));
        }
        Ok(Headers(headers))
    }

    /// `api_key`, read from `env` or its file; refused if it can't be.
    pub fn api_key(&self, env: impl Fn(&str) -> Option<String>) -> Result<Option<Secret>> {
        Ok(self.key("api_key", &self.api_key, env)?.map(Secret))
    }

    fn key(
        &self,
        field: &str,
        source: &Option<SecretSource>,
        env: impl Fn(&str) -> Option<String>,
    ) -> Result<Option<String>> {
        let key = source.as_ref().map(|source| self.secret(source, &env));
        key.transpose().map_err(|why| anyhow!("the {field} {why}"))
    }

    /// The secret `source` names, from `env` or its file, beside this one
    /// unless absolute, with no whitespace around it; or why there is none.
    fn secret(
        &self,
        source: &SecretSource,
        env: impl Fn(&str) -> Option<String>,
    ) -> Result<String, String> {
        let (secret, from) = match (&source.env, &source.file) {
            (Some(variable), _) => (env(variable).unwrap_or_default(), variable.clone()),
            (None, Some(file)) => {
                let path = self.dir.join(file);
                let read = std::fs::read_to_string(&path);
                let read =
                    read.map_err(|error| format!("can't read {}: {error}", path.display()))?;
                (read, path.display().to_string())
            }
            (None, None) => return Err("names no secret".into()),
        };
        match secret.trim() {
            "" if source.env.is_some() => Err(format!("needs {from} set")),
            "" => Err(format!("needs a secret in {from}")),
            secret => Ok(secret.to_owned()),
        }
    }
}

/// Refused unless `auth`, a field and its secret, and each secret of
/// `http_headers` name one of `env` and `file`, or if `http_headers` set
/// one of `taken`, the headers `auth` sends; `block` is what to call it.
fn secrets(
    block: &str,
    auth: Option<(&str, &SecretSource)>,
    http_headers: &BTreeMap<String, HttpHeader>,
    taken: &[&str],
) -> Result<()> {
    let headers = http_headers
        .iter()
        .filter_map(|(header, value)| match value {
            HttpHeader::Secret(source) => Some((format!("{header} header"), source)),
            HttpHeader::Text(_) => None,
        });
    let auth = auth.map(|(field, source)| (field.to_owned(), source));
    for (what, source) in auth.into_iter().chain(headers) {
        if source.env.is_some() == source.file.is_some() {
            bail!("{block}'s {what} is {{env = NAME}} or {{file = PATH}}");
        }
    }
    let taken = |header: &&String| taken.iter().any(|taken| header.eq_ignore_ascii_case(taken));
    if let Some(header) = http_headers.keys().find(taken) {
        bail!("{block}'s {header} header is sent with its key");
    }
    Ok(())
}
