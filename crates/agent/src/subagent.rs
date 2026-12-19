use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use substructure::BRANCH;

use crate::Tool;

/// A subagent a config's `subagent` tool may start: what its model is
/// told of it, and the request that starts it, a preset's name and a
/// patch over it. With neither, it is a fork: its branch starts at the
/// caller's answer and shares its path, and so its config.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Subagent {
    pub name: String,
    pub description: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config: Option<Value>,
}

impl Subagent {
    pub fn forks(&self) -> bool {
        self.agent.is_none() && self.config.is_none()
    }
}

/// The `subagent` tool, `{agent, task, background?}`, whose description
/// lists `subagents`, each described. A `branch` call. None for none.
pub fn subagent_tool(subagents: &[Subagent]) -> Option<Tool> {
    if subagents.is_empty() {
        return None;
    }
    let mut description = "Give a task to another agent. The agents:".to_owned();
    for subagent in subagents {
        let (name, said) = (&subagent.name, &subagent.description);
        description.push_str(&format!("\n- {name}: {said}"));
    }
    let names: Vec<&str> = subagents.iter().map(|s| s.name.as_str()).collect();
    let later = "Keep working, and hear its answer later.";
    let schema = json!({
        "type": "object",
        "properties": {
            "agent": {"type": "string", "enum": names},
            "task": {"type": "string"},
            "background": {"type": "boolean", "description": later},
        },
        "required": ["agent", "task"],
    });
    Some(Tool::new("subagent", description, schema, BRANCH))
}
