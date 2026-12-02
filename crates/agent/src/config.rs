use serde_json::{Map, Value};
use substructure::{DECIDE, Event};

use crate::ModelCall;

/// The settings a session may change.
const SETTINGS: [&str; 5] = ["llm", "provider", "model", "effort", "system"];

/// A session's changes to its agent's settings.
pub type Config = Map<String, Value>;

/// The config the last decision in `new` passed on.
pub fn passed_on(new: &[Event]) -> Config {
    let state = new.iter().rev().find_map(|event| match event {
        Event::CallClosed { call, body, .. } if call.kind == DECIDE => body.as_ref(),
        _ => None,
    });
    let config = state.and_then(|state| state["config"].as_object());
    config.cloned().unwrap_or_default()
}

/// `template` as `config` changes it. `null` clears a setting.
pub fn apply(template: &ModelCall, config: &Config) -> Value {
    let mut call = serde_json::to_value(template).expect("plain data");
    let fields = call.as_object_mut().expect("an object");
    for (key, value) in config {
        match value {
            Value::Null => fields.remove(key),
            value => fields.insert(key.clone(), value.clone()),
        };
    }
    call
}

/// `config` with `change` merged in, refused unless it still makes a model
/// call from `template`.
pub fn merge(template: &ModelCall, config: &Config, change: &Value) -> Result<Config, String> {
    let Some(change) = change.as_object() else {
        return Err("a config is an object".into());
    };
    if let Some(key) = change.keys().find(|key| !SETTINGS.contains(&key.as_str())) {
        return Err(format!("{key} is not a setting"));
    }
    let mut merged = config.clone();
    merged.extend(change.clone());
    let call = serde_json::from_value::<ModelCall>(apply(template, &merged));
    call.map_err(|error| error.to_string())?;
    Ok(merged)
}
