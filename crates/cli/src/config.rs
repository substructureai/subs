use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, bail};
use serde::Deserialize;
use substructure::DECIDE;
use substructure_agent::{
    AGENT, Agent, Context, FILES, Llm, MCP, MODEL, Manifest, McpServer, Provider, RemoteExecutor,
    RemoteWorker, Secret, Subagent, TIMER, size,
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
    /// Read only to say where it moved.
    #[serde(default, rename = "model")]
    old_model: Option<toml::Value>,
    /// Where `system_file`s are read from: beside the config file.
    #[serde(skip)]
    pub dir: PathBuf,
}

/// The kinds of call that always run here.
const BUILT_IN: [&str; 6] = [MODEL, MCP, AGENT, FILES, DECIDE, TIMER];

fn max_text_part() -> u64 {
    16 << 10
}

fn max_blob() -> u64 {
    32 << 20
}

/// An agent, whose system text may be in a file. A table it has that is
/// not one of its fields is a worker's settings.
#[derive(Debug, Deserialize)]
pub struct AgentBlock {
    #[serde(flatten)]
    pub agent: Agent,
    pub system_file: Option<PathBuf>,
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

    /// Refused if it has a top-level `[model]`, or names an llm, mcp
    /// server, worker or subagent it does not define, or gives an agent a
    /// forked subagent that is another agent, or defines a remote executor
    /// of a built-in kind or a remote worker named `default`, or gives an
    /// agent both `system` and `system_file`, or a field that is not a
    /// table of a worker's settings.
    pub fn parse(text: &str) -> Result<Self> {
        let config: Self = toml::from_str(text)?;
        if config.old_model.is_some() {
            bail!(r#"[model."id"] is now [llm.NAME.model."id"]"#);
        }
        for (name, AgentBlock { agent, system_file }) in &config.agent {
            let mut workers = agent.workers.iter();
            if let Some((field, _)) = workers.find(|(_, settings)| !settings.is_object()) {
                bail!("agent {name} has an unknown field {field}");
            }
            if !config.llm.contains_key(&agent.llm) {
                bail!("agent {name} uses llm {}, which is not defined", agent.llm);
            }
            if let Some(mcp) = agent.mcp.iter().find(|mcp| !config.mcp.contains_key(*mcp)) {
                bail!("agent {name} uses mcp {mcp}, which is not defined");
            }
            let mut subagents = agent.subagents.iter();
            if let Some(subagent) = subagents.find(|sub| !config.agent.contains_key(&sub.agent)) {
                bail!(
                    "agent {name} uses subagent {}, which is not defined",
                    subagent.agent
                );
            }
            let forks = |sub: &&Subagent| sub.context == Context::Fork && sub.agent != *name;
            if let Some(fork) = agent.subagents.iter().find(forks) {
                bail!(
                    "agent {name} forks {}: a fork keeps {name}'s config",
                    fork.agent
                );
            }
            if agent.worker != "default" && !config.worker.contains_key(&agent.worker) {
                bail!(
                    "agent {name} uses worker {}, which is not defined",
                    agent.worker
                );
            }
            if system_file.is_some() && !agent.system.is_empty() {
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
        if config.worker.contains_key("default") {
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
                agent.system = std::fs::read_to_string(&path)
                    .with_context(|| format!("could not read {}", path.display()))?;
            }
            manifest.agents.insert(name.clone(), agent);
        }
        Ok(manifest)
    }
}
