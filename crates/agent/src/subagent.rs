use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use substructure::BRANCH;

use crate::Tool;

/// The kind of call that waits for a detached subagent's answer. No
/// executor runs it: the worker closes it.
pub const WAIT: &str = "wait";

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
    #[serde(default)]
    pub mode: Mode,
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

/// Whether the caller waits for a subagent's answer, carries on and hears
/// of it later, or lets its model choose with `detach`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    #[default]
    Blocking,
    Detached,
    Any,
}

/// What a branch starts subagents with. Its worker keeps it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Lineage {
    /// 0 for a branch asked from outside, else one below its caller's.
    pub depth: u64,
    /// A branch this deep starts none.
    pub max_depth: u64,
    /// The base64 bytes of the images and PDFs its path has shown, which a
    /// forked subagent's path holds too.
    pub shown: u64,
    /// The handles of the detached subagents it started whose answers it
    /// has not had.
    pub working: Vec<String>,
}

/// One tool per subagent, or one `subagent` tool for all of them.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubagentTools {
    #[default]
    PerAgent,
    Single,
}

impl Subagent {
    /// Whether a call of it with `arguments` is detached.
    pub fn detached(&self, arguments: &Value) -> bool {
        match self.mode {
            Mode::Blocking => false,
            Mode::Detached => true,
            Mode::Any => arguments["detach"] == true,
        }
    }
}

/// The tools that call `subagents`, each described: one each named after
/// its agent, or one `subagent` tool whose description lists them; and
/// `wait`, if any may be detached. Each is a `branch` call that holds the
/// subagents it may start.
pub fn subagent_tools(subagents: &[Subagent], tools: SubagentTools) -> Vec<Tool> {
    let tool = |name: &str, description: String, schema, subagents: &[Subagent]| Tool {
        name: name.into(),
        description,
        input_schema: schema,
        kind: BRANCH.into(),
        server: None,
        subagents: subagents.to_vec(),
    };
    let described = |subagent: &Subagent| subagent.description.clone().unwrap_or_default();
    let mut offered: Vec<Tool> = match tools {
        SubagentTools::PerAgent => subagents
            .iter()
            .map(|subagent| {
                let schema = schema(None, subagent.mode == Mode::Any);
                let one = std::slice::from_ref(subagent);
                tool(&subagent.agent, described(subagent), schema, one)
            })
            .collect(),
        SubagentTools::Single if subagents.is_empty() => Vec::new(),
        SubagentTools::Single => {
            let names: Vec<&str> = subagents.iter().map(|s| s.agent.as_str()).collect();
            let any = subagents.iter().any(|subagent| subagent.mode == Mode::Any);
            let mut description = "Give a task to another agent. The agents:".to_owned();
            for subagent in subagents {
                let mode = match subagent.mode {
                    Mode::Blocking => "",
                    Mode::Detached => " It runs detached.",
                    Mode::Any => " It may run detached.",
                };
                let (name, said) = (&subagent.agent, described(subagent));
                description.push_str(&format!("\n- {name}: {said}{mode}"));
            }
            vec![tool(
                "subagent",
                description,
                schema(Some(&names), any),
                subagents,
            )]
        }
    };
    if subagents
        .iter()
        .any(|subagent| subagent.mode != Mode::Blocking)
    {
        offered.push(wait());
    }
    offered
}

/// `{agent?, task, detach?}`: `agent` with the names a single tool takes,
/// `detach` if a subagent may run either way.
fn schema(agents: Option<&[&str]>, detach: bool) -> Value {
    let mut schema = json!({
        "type": "object",
        "properties": {"task": {"type": "string"}},
        "required": ["task"],
    });
    if let Some(agents) = agents {
        schema["properties"]["agent"] = json!({"type": "string", "enum": agents});
        schema["required"] = json!(["agent", "task"]);
    }
    if detach {
        let about = "Carry on, and hear of its answer later.";
        schema["properties"]["detach"] = json!({"type": "boolean", "description": about});
    }
    schema
}

/// The tool that waits for a detached subagent's answer.
fn wait() -> Tool {
    Tool {
        name: WAIT.into(),
        description: "Wait for a detached subagent's answer.".into(),
        input_schema: json!({
            "type": "object",
            "properties": {"handle": {"type": "string"}},
            "required": ["handle"],
        }),
        kind: WAIT.into(),
        server: None,
        subagents: Vec::new(),
    }
}
