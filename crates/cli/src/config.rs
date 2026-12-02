use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use substructure_agent::{Connection, ModelCall, Provider};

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

    /// The model blocks some agent uses, with their keys from `env`.
    pub fn llms(
        &self,
        env: impl Fn(&str) -> Option<String>,
    ) -> Result<HashMap<String, substructure_agent::Llm>> {
        let mut llms = HashMap::new();
        for agent in self.agent.values() {
            let llm = &self.llm[&agent.llm];
            let (key, base_url) = match llm.provider {
                Provider::Anthropic => ("ANTHROPIC_API_KEY", "https://api.anthropic.com/v1"),
                Provider::Openai => ("OPENAI_API_KEY", "https://api.openai.com/v1"),
            };
            let key = llm.api_key_env.as_deref().unwrap_or(key);
            let Some(key) = env(key) else {
                bail!("llm {} needs {key} set", agent.llm);
            };
            let llm = substructure_agent::Llm {
                provider: llm.provider,
                base_url: llm.base_url.clone().unwrap_or_else(|| base_url.into()),
                key,
            };
            llms.insert(agent.llm.clone(), llm);
        }
        Ok(llms)
    }

    pub fn connections(&self) -> Vec<Connection> {
        let connections = self.mcp.iter().map(|(name, mcp)| Connection {
            name: name.clone(),
            url: mcp.url.clone(),
            headers: mcp.headers.clone().into_iter().collect(),
        });
        connections.collect()
    }

    /// The model call agent `name` makes, before its tools.
    pub fn template(&self, name: &str) -> Result<ModelCall> {
        let agent = &self.agent[name];
        Ok(ModelCall {
            llm: agent.llm.clone(),
            provider: self.llm[&agent.llm].provider,
            model: agent.model.clone(),
            system: agent.system()?,
            tools: Vec::new(),
            max_tokens: None,
            effort: agent.effort.clone(),
            cache_key: None,
            cache_ttl: None,
        })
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
