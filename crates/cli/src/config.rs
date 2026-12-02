use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use substructure_agent::{Agent, Llm, Manifest, McpServer, Profile, Provider, size};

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
    pub llm: BTreeMap<String, LlmBlock>,
    pub agent: BTreeMap<String, AgentBlock>,
    #[serde(default)]
    pub mcp: BTreeMap<String, McpServer>,
    /// Models' profiles over what is found, by model id.
    #[serde(default)]
    pub model: BTreeMap<String, Profile>,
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

/// A model block, and the variable that holds its key.
#[derive(Debug, Deserialize)]
pub struct LlmBlock {
    #[serde(flatten)]
    pub llm: Llm,
    pub api_key_env: Option<String>,
    /// Fields neither of the above has, which are refused.
    #[serde(flatten)]
    pub unknown: BTreeMap<String, toml::Value>,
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

    /// Refused if it names an llm or mcp server it does not define, or
    /// gives an agent both `system` and `system_file`.
    pub fn parse(text: &str) -> Result<Self> {
        let config: Self = toml::from_str(text)?;
        let llms = config.llm.iter();
        for (name, llm) in llms {
            if let Some(field) = llm.unknown.keys().next() {
                bail!("llm {name} has an unknown field {field}");
            }
        }
        for (name, block) in &config.agent {
            let workers = block.agent.workers.iter();
            if let Some((field, _)) = workers
                .into_iter()
                .find(|(_, settings)| !settings.is_object())
            {
                bail!("agent {name} has an unknown field {field}");
            }
        }
        for (
            name,
            AgentBlock {
                agent, system_file, ..
            },
        ) in &config.agent
        {
            if !config.llm.contains_key(&agent.llm) {
                bail!("agent {name} uses llm {}, which is not defined", agent.llm);
            }
            if let Some(mcp) = agent.mcp.iter().find(|mcp| !config.mcp.contains_key(*mcp)) {
                bail!("agent {name} uses mcp {mcp}, which is not defined");
            }
            if system_file.is_some() && !agent.system.is_empty() {
                bail!("agent {name} has both system and system_file");
            }
        }
        Ok(config)
    }

    /// The settings, with system files read and each model block's key
    /// from `env`. A block whose key is not set stays defined, unusable.
    pub fn manifest(&self, env: impl Fn(&str) -> Option<String>) -> Result<Manifest> {
        let mut manifest = Manifest {
            mcp: self.mcp.clone().into_iter().collect(),
            ..Manifest::default()
        };
        for (model, profile) in &self.model {
            let model = model.clone();
            let profile = profile.clone();
            manifest
                .models
                .insert(model.clone(), Profile { model, ..profile });
        }
        for (
            name,
            LlmBlock {
                llm, api_key_env, ..
            },
        ) in &self.llm
        {
            let variable = api_key_env.as_deref().unwrap_or(match llm.provider {
                Provider::Anthropic => "ANTHROPIC_API_KEY",
                Provider::Openai => "OPENAI_API_KEY",
            });
            if let Some(key) = env(variable) {
                let llm = Llm { key, ..llm.clone() };
                manifest.llms.insert(name.clone(), llm);
            } else {
                manifest.unkeyed.insert(name.clone(), variable.to_owned());
            }
        }
        for (
            name,
            AgentBlock {
                agent, system_file, ..
            },
        ) in &self.agent
        {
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
