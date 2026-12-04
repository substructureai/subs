use serde::{Deserialize, Serialize};
use serde_json::json;
use substructure::BRANCH;

use crate::Tool;

/// An agent another may call, as the caller's settings name it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Subagent {
    pub agent: String,
    /// What the caller's model is told of it, if not the agent's own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default)]
    pub context: Context,
}

/// Where a subagent's branch starts: an empty root, or the caller's path
/// up to its model's answer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Context {
    #[default]
    Fresh,
    Fork,
}

/// The `subagent` tool, `{agent, task, background?}`, whose description
/// lists `subagents`, each described. A `branch` call. None for none.
pub fn subagent_tool(subagents: &[Subagent]) -> Option<Tool> {
    if subagents.is_empty() {
        return None;
    }
    let mut description = "Give a task to another agent. The agents:".to_owned();
    for subagent in subagents {
        description.push_str(&format!("\n- {}", subagent.agent));
        if let Some(said) = &subagent.description {
            description.push_str(&format!(": {said}"));
        }
    }
    let names: Vec<&str> = subagents.iter().map(|s| s.agent.as_str()).collect();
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
