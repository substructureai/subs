use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use substructure_agent::{Manifest, McpServer, Provider};

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub database: PathBuf,
    pub listen: String,
    pub default_agent: String,
    #[serde(default)]
    pub llm: BTreeMap<String, Llm>,
    pub agent: BTreeMap<String, Agent>,
    #[serde(default)]
    pub mcp: BTreeMap<String, Mcp>,
}

/// A model block.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Llm {
    pub provider: Provider,
    /// The variable that holds the key.
    pub api_key_env: Option<String>,
    pub base_url: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Agent {
    pub llm: String,
    pub model: String,
    pub effort: Option<String>,
    pub system: Option<String>,
    pub system_file: Option<PathBuf>,
    #[serde(default)]
    pub mcp: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Mcp {
    pub url: String,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
}

impl Config {
    pub fn read(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("could not read {}", path.display()))?;
        Self::parse(&text).with_context(|| format!("{} is not valid", path.display()))
    }

    /// Refused if it names an agent, llm or mcp server it does not define.
    pub fn parse(text: &str) -> Result<Self> {
        let config: Self = toml::from_str(text)?;
        if !config.agent.contains_key(&config.default_agent) {
            bail!("default_agent {} is not defined", config.default_agent);
        }
        for (name, agent) in &config.agent {
            if !config.llm.contains_key(&agent.llm) {
                bail!("agent {name} uses llm {}, which is not defined", agent.llm);
            }
            if let Some(mcp) = agent.mcp.iter().find(|mcp| !config.mcp.contains_key(*mcp)) {
                bail!("agent {name} uses mcp {mcp}, which is not defined");
            }
        }
        Ok(config)
    }

    /// The settings, with system files read and the keys of the model
    /// blocks some agent uses from `env`.
    pub fn manifest(&self, env: impl Fn(&str) -> Option<String>) -> Result<Manifest> {
        let mut manifest = Manifest::default();
        for (name, agent) in &self.agent {
            let llm = &self.llm[&agent.llm];
            let (key, base_url) = match llm.provider {
                Provider::Anthropic => ("ANTHROPIC_API_KEY", "https://api.anthropic.com/v1"),
                Provider::Openai => ("OPENAI_API_KEY", "https://api.openai.com/v1"),
            };
            let key = llm.api_key_env.as_deref().unwrap_or(key);
            let Some(key) = env(key) else {
                bail!("llm {} needs {key} set", agent.llm);
            };
            let block = substructure_agent::Llm {
                provider: llm.provider,
                base_url: llm.base_url.clone().unwrap_or_else(|| base_url.into()),
                key,
            };
            manifest.llms.insert(agent.llm.clone(), block);
            let settings = substructure_agent::Agent {
                llm: agent.llm.clone(),
                model: agent.model.clone(),
                effort: agent.effort.clone(),
                system: agent.system()?,
                mcp: agent.mcp.clone(),
            };
            manifest.agents.insert(name.clone(), settings);
        }
        for (name, mcp) in &self.mcp {
            let server = McpServer {
                url: mcp.url.clone(),
                headers: mcp.headers.clone(),
            };
            manifest.mcp.insert(name.clone(), server);
        }
        Ok(manifest)
    }
}

impl Agent {
    pub fn system(&self) -> Result<String> {
        let Some(path) = &self.system_file else {
            return Ok(self.system.clone().unwrap_or_default());
        };
        std::fs::read_to_string(path).with_context(|| format!("could not read {}", path.display()))
    }
}
