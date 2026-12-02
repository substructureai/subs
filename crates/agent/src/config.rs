use serde_json::{Map, Value};

use crate::{Agent, ModelCall};

/// The settings a session may change.
const SETTINGS: [&str; 4] = ["llm", "model", "effort", "system"];

/// A session's changes to its agent's settings.
pub type Config = Map<String, Value>;

/// The config in a worker's state.
pub fn of(state: Option<&Value>) -> Config {
    let config = state.and_then(|state| state["config"].as_object());
    config.cloned().unwrap_or_default()
}

/// `config` with `change` merged in. `null` drops the session's change, so
/// the setting is the agent's again.
pub fn merge(config: &Config, change: &Value) -> Result<Config, String> {
    let Some(change) = change.as_object() else {
        return Err("a config is an object".into());
    };
    let mut merged = config.clone();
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
    Ok(merged)
}

/// The model call `agent` makes, as `config` changes it, without tools.
pub fn apply(agent: Agent, config: &Config) -> ModelCall {
    let set = |key: &str| config.get(key).and_then(Value::as_str).map(str::to_owned);
    ModelCall {
        llm: set("llm").unwrap_or(agent.llm),
        model: set("model").unwrap_or(agent.model),
        effort: set("effort").or(agent.effort),
        system: set("system").unwrap_or(agent.system),
        tools: Vec::new(),
        max_tokens: None,
        cache_key: None,
        cache_ttl: None,
    }
}
