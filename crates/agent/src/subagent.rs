use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use substructure::BRANCH;

use crate::Tool;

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
    let mut description =
        "Give a task to another agent, which sees only the task. The agents:".to_owned();
    for subagent in subagents {
        let (name, said) = (&subagent.name, &subagent.description);
        description.push_str(&format!("\n- {name}: {said}"));
    }
    description
        .push_str("\nOr leave agent out, and a copy of you that knows this conversation does it.");
    let names: Vec<&str> = subagents.iter().map(|s| s.name.as_str()).collect();
    let later = "Keep working, and hear its answer later.";
    let schema = json!({
        "type": "object",
        "properties": {
            "agent": {"type": "string", "enum": names},
            "task": {"type": "string"},
            "background": {"type": "boolean", "description": later},
        },
        "required": ["task"],
    });
    Some(Tool::new("subagent", description, schema, BRANCH))
}
