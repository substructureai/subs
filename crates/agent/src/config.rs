use serde::Serialize;
use serde_json::{Map, Value};

use crate::Agent;

/// The settings a session may change.
const SETTINGS: [&str; 4] = ["llm", "model", "effort", "system"];

/// A session's changes to its agent's settings, kept in the default
/// worker's state.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
#[serde(transparent)]
pub struct Config(pub Map<String, Value>);

impl Config {
    /// The config in a worker's state.
    pub fn of(state: Option<&Value>) -> Self {
        let config = state.and_then(|state| state["config"].as_object());
        Self(config.cloned().unwrap_or_default())
    }

    /// This with `change` merged in. `null` drops the session's change, so
    /// the setting is the agent's again.
    pub fn merge(&self, change: &Value) -> Result<Self, String> {
        let Some(change) = change.as_object() else {
            return Err("a config is an object".into());
        };
        let mut merged = self.0.clone();
        for (key, value) in change {
            if !SETTINGS.contains(&key.as_str()) {
                return Err(format!("{key} is not a setting"));
            }
            match value {
                Value::Null => merged.remove(key),
                Value::String(_) => merged.insert(key.clone(), value.clone()),
                _ => return Err(format!("{key} is text or null")),
            };
        }
        Ok(Self(merged))
    }

    /// `agent` as this changes it.
    pub fn apply(&self, agent: Agent) -> Agent {
        let set = |key: &str| self.0.get(key).and_then(Value::as_str).map(str::to_owned);
        Agent {
            llm: set("llm").unwrap_or(agent.llm),
            model: set("model").unwrap_or(agent.model),
            effort: set("effort").or(agent.effort),
            system: set("system").unwrap_or(agent.system),
            ..agent
        }
    }
}
