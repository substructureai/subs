use serde_json::Value;

use crate::ToolUse;

/// What the default worker asks a person before a tool runs. Asking is an
/// `interrupt` call that a client closes with the answer.
pub trait Gate: Send + Sync {
    /// Before a tool call runs: `Some(body)` asks a person first.
    fn ask(&self, agent: &str, tool: &ToolUse) -> Option<Value>;
    /// The person's answer: `Ok` runs the tool, `Err(text)` gives the model
    /// `text` as the tool's result, marked as an error.
    fn answer(&self, agent: &str, tool: &ToolUse, answer: &Value) -> Result<(), String>;
}
