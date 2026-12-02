use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use substructure_agent::{Api, Connection, Provider};

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub database: PathBuf,
    pub listen: String,
    pub agent: Agent,
    #[serde(default)]
    pub mcp: Vec<Mcp>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Agent {
    pub provider: Provider,
    pub model: String,
    pub effort: Option<String>,
    pub system: Option<String>,
    pub system_file: Option<PathBuf>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Mcp {
    pub name: String,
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

    pub fn parse(text: &str) -> Result<Self> {
        Ok(toml::from_str(text)?)
    }

    /// The agent's provider, with its key from `env`.
    pub fn api(&self, env: impl Fn(&str) -> Option<String>) -> Result<Api> {
        let (key, base_url, default) = match self.agent.provider {
            Provider::Anthropic => ("ANTHROPIC_API_KEY", None, "https://api.anthropic.com/v1"),
            Provider::Openai => (
                "OPENAI_API_KEY",
                env("OPENAI_BASE_URL"),
                "https://api.openai.com/v1",
            ),
        };
        let Some(key) = env(key) else {
            bail!("the agent's provider needs {key} set");
        };
        Ok(Api {
            base_url: base_url.unwrap_or_else(|| default.to_owned()),
            key,
        })
    }

    pub fn connections(&self) -> Vec<Connection> {
        let connections = self.mcp.iter().map(|mcp| Connection {
            name: mcp.name.clone(),
            url: mcp.url.clone(),
            headers: mcp.headers.clone().into_iter().collect(),
        });
        connections.collect()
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
