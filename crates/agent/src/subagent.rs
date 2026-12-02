use serde::{Deserialize, Serialize};
use serde_json::json;
use substructure::BRANCH;

use crate::{Agent, Tool};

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

impl Subagent {
    /// The tool that calls it, named after `agent`, its agent: a `branch`
    /// call with `{task}`.
    pub fn tool(&self, agent: &Agent) -> Tool {
        let description = self.description.as_ref().or(agent.description.as_ref());
        Tool {
            name: self.agent.clone(),
            description: description.cloned().unwrap_or_default(),
            input_schema: json!({
                "type": "object",
                "properties": {"task": {"type": "string"}},
                "required": ["task"],
            }),
            kind: BRANCH.into(),
            server: None,
            context: Some(self.context),
        }
    }
}
