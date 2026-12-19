use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, bail};
use serde::de::Error as _;
use serde::{Deserialize, Deserializer};
use substructure_agent::{
    Agent, BUILT_IN, Config as AgentConfig, DEFAULT, Llm, Manifest, McpServer, Provider,
    RemoteExecutor, RemoteWorker, Secret, size,
};

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub database: PathBuf,
    pub listen: String,
    /// The largest text part a tool's result keeps in the log, in bytes. A
    /// larger one is kept as a blob.
    #[serde(default = "max_text_part", deserialize_with = "size")]
    pub max_text_part: u64,
    /// The largest blob, in bytes.
    #[serde(default = "max_blob", deserialize_with = "size")]
    pub max_blob: u64,
    #[serde(default)]
    pub llm: BTreeMap<String, Llm>,
    pub agent: BTreeMap<String, AgentBlock>,
    #[serde(default)]
    pub mcp: BTreeMap<String, McpServer>,
    #[serde(default)]
    pub worker: BTreeMap<String, RemoteWorker>,
    /// Remote executors, by the kind of call they run.
    #[serde(default)]
    pub executor: BTreeMap<String, RemoteExecutor>,
    /// Where `system_file`s are read from: beside the config file.
    #[serde(skip)]
    pub dir: PathBuf,
}

fn max_text_part() -> u64 {
    16 << 10
}

fn max_blob() -> u64 {
    32 << 20
}

/// A preset, whose system text may be in a file.
#[derive(Debug)]
pub struct AgentBlock {
    pub agent: Agent,
    pub system_file: Option<PathBuf>,
}

impl<'de> Deserialize<'de> for AgentBlock {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let mut table = toml::Table::deserialize(deserializer)?;
        let system_file = table.remove("system_file").map(toml::Value::try_into);
        let system_file = system_file.transpose().map_err(D::Error::custom)?;
        let agent = toml::Value::Table(table)
            .try_into()
            .map_err(D::Error::custom)?;
        Ok(Self { agent, system_file })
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

    /// Refused if a preset names an llm, mcp server, worker or agent it
    /// does not define, or gives two subagents one name, or a subagent
    /// neither an agent nor a config, or a config with a field a config
    /// does not have, or has both `system`
    /// and `system_file`; or it defines a remote executor of a built-in
    /// kind or a remote worker named `default`.
    pub fn parse(text: &str) -> Result<Self> {
        let config: Self = toml::from_str(text)?;
        for (name, AgentBlock { agent, system_file }) in &config.agent {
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
            if system_file.is_some() && agent.system.is_some() {
                bail!("agent {name} has both system and system_file");
            }
        }
        if let Some(kind) = config
            .executor
            .keys()
            .find(|kind| BUILT_IN.contains(&kind.as_str()))
        {
            bail!("executor {kind} is built in, so it can't be remote");
        }
        if config.worker.contains_key(DEFAULT) {
            bail!("worker default is built in, so it can't be remote");
        }
        Ok(config)
    }

    /// The settings, with system files read and each model block's key
    /// from `env`. A block whose key is not set stays defined, unusable.
    pub fn manifest(&self, env: impl Fn(&str) -> Option<String>) -> Result<Manifest> {
        let mut manifest = Manifest {
            mcp: self.mcp.clone().into_iter().collect(),
            workers: self.worker.clone().into_iter().collect(),
            executors: self.executor.clone().into_iter().collect(),
            ..Manifest::default()
        };
        for (name, llm) in &self.llm {
            let variable = llm.api_key_env.as_deref().unwrap_or(match llm.provider {
                Provider::Anthropic => "ANTHROPIC_API_KEY",
                Provider::Openai => "OPENAI_API_KEY",
            });
            if let Some(key) = env(variable) {
                let llm = Llm {
                    key: Secret(key),
                    ..llm.clone()
                };
                manifest.llms.insert(name.clone(), llm);
            } else {
                manifest.unkeyed.insert(name.clone(), variable.to_owned());
            }
        }
        for (name, AgentBlock { agent, system_file }) in &self.agent {
            let mut agent = agent.clone();
            if let Some(file) = system_file {
                let path = self.dir.join(file);
                let system = std::fs::read_to_string(&path)
                    .with_context(|| format!("could not read {}", path.display()))?;
                agent.system = Some(system);
            }
            manifest.agents.insert(name.clone(), agent);
        }
        Ok(manifest)
    }
}
