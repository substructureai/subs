use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use substructure::BRANCH;

use crate::{Config, Tool, prompts};

/// A subagent a config's `subagent` tool may start: what its model is
/// told of it, and the config it starts empty with, a preset's name, a
/// patch over it, or both.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Subagent {
    pub name: String,
    pub description: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config: Option<Value>,
}

/// The `subagent` tool, `{agent?, task, background?}`, whose description
/// lists `subagents`, each described. With no `agent`, a copy of the
/// caller does the task. A `branch` call. None for none.
pub fn subagent_tool(subagents: &[Subagent]) -> Option<Tool> {
    if subagents.is_empty() {
        return None;
    }
    let names: Vec<&str> = subagents.iter().map(|s| s.name.as_str()).collect();
    let schema = json!({
        "type": "object",
        "properties": {
            "agent": {"type": "string", "enum": names},
            "task": {"type": "string"},
            "background": {"type": "boolean", "description": prompts::SUBAGENT_BACKGROUND},
        },
        "required": ["task"],
    });
    let description = prompts::subagent(subagents);
    Some(Tool::new("subagent", description, schema, BRANCH))
}

impl Config {
    /// The subagent the `subagent` tool's `arguments.agent` names, or none
    /// for a copy of the caller. Refused if none has that name, or at
    /// `max_depth`.
    pub fn subagent(&self, arguments: &Value) -> Result<Option<&Subagent>, String> {
        let subagent = match arguments.get("agent").and_then(Value::as_str) {
            Some(name) => match self.subagents.iter().find(|sub| sub.name == name) {
                Some(subagent) => Some(subagent),
                None => return Err(prompts::no_subagent(name)),
            },
            None => None,
        };
        let name = subagent.map_or(prompts::A_COPY, |subagent| &subagent.name);
        if self.depth >= self.max_depth {
            return Err(prompts::too_deep(name, self.max_depth));
        }
        Ok(subagent)
    }
}
