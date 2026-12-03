use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::error::say;
use crate::{Agent, Tool};

/// The kind of a tool a client offers. No executor runs it: the client
/// closes its calls.
pub const CLIENT: &str = "client";

/// The settings a session may change.
const SETTINGS: [&str; 5] = ["llm", "model", "effort", "system", "tools"];

/// A session's changes to its agent's settings, kept in the default
/// worker's state, and the tools its client offers.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Config(pub Map<String, Value>);

/// A tool as a client offers it.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Offered {
    name: String,
    #[serde(default)]
    description: String,
    input_schema: Value,
}

impl Config {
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
            let fits = match key.as_str() {
                "tools" => value.is_array(),
                _ => value.is_string(),
            };
            match value {
                Value::Null => merged.remove(key),
                _ if fits => merged.insert(key.clone(), value.clone()),
                _ if key == "tools" => return Err("tools is a list or null".into()),
                _ => return Err(format!("{key} is text or null")),
            };
        }
        let merged = Self(merged);
        merged.tools()?;
        Ok(merged)
    }

    /// `agent` as this changes it.
    pub fn apply(&self, agent: Agent) -> Result<Agent, String> {
        let mut agent = serde_json::to_value(agent).map_err(say)?;
        let changed = self.0.iter().filter(|(key, _)| *key != "tools");
        if let Some(fields) = agent.as_object_mut() {
            fields.extend(changed.map(|(key, value)| (key.clone(), value.clone())));
        }
        serde_json::from_value(agent).map_err(say)
    }

    /// The tools the client offers, of kind `client`: each
    /// `{name, description?, input_schema}`.
    pub fn tools(&self) -> Result<Vec<Tool>, String> {
        let Some(tools) = self.0.get("tools") else {
            return Ok(Vec::new());
        };
        let offered = Vec::<Offered>::deserialize(tools);
        let offered = offered.map_err(|error| format!("tools: {}", say(error)))?;
        let tools = offered
            .into_iter()
            .map(|tool| Tool::new(&tool.name, tool.description, tool.input_schema, CLIENT));
        Ok(tools.collect())
    }
}
