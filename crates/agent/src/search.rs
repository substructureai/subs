use serde_json::{Value, json};

use crate::{Message, Settings, Tool};

/// The tool that searches deferred tools, and its kind. The worker answers
/// it itself.
pub const TOOL_SEARCH: &str = "tool_search";

/// The tool that calls another by name, and its kind, for a tool not sent
/// in `tools`, such as one a search found. The worker answers it with a
/// call of the tool it names.
pub const CALL_TOOL: &str = "call_tool";

/// The most tools one search finds.
const FOUND: usize = 5;

/// The tool that finds deferred tools.
pub fn tool_search() -> Tool {
    let description = "Search for more tools by words in their names and descriptions. \
        Call the tools found with call_tool.";
    let schema = json!({
        "type": "object",
        "properties": {"query": {"type": "string", "description": "Words to look for."}},
        "required": ["query"],
    });
    Tool::new(TOOL_SEARCH, description, schema, TOOL_SEARCH)
}

/// The tool that calls another by name.
pub fn call_tool() -> Tool {
    let description = "Call a tool that a search found, which is not offered as a tool.";
    let schema = json!({
        "type": "object",
        "properties": {
            "name": {"type": "string", "description": "The tool's name."},
            "arguments": {"type": "object", "description": "Its input, as its schema says."},
        },
        "required": ["name", "arguments"],
    });
    Tool::new(CALL_TOOL, description, schema, CALL_TOOL)
}

/// The result of `tool_search` call `id` with `arguments`: the best 5
/// tools `settings` defers for its query, those with the most of its words
/// in their name or description, ignoring case, and of those the first,
/// each as a model is sent it, to call with `call_tool`; or text that says
/// none matches.
pub fn search(id: &str, arguments: &Value, settings: &Settings) -> Message {
    let query = arguments["query"].as_str().unwrap_or_default();
    let words: Vec<String> = query.split_whitespace().map(str::to_lowercase).collect();
    let mut scored: Vec<(usize, &Tool)> = settings
        .deferred()
        .filter_map(|tool| {
            let text = format!("{} {}", tool.name, tool.description).to_lowercase();
            let score = words.iter().filter(|word| text.contains(*word)).count();
            (score > 0).then_some((score, tool))
        })
        .collect();
    scored.sort_by_key(|(score, _)| std::cmp::Reverse(*score));
    let found: Vec<&Tool> = scored
        .into_iter()
        .take(FOUND)
        .map(|(_, tool)| tool)
        .collect();
    if found.is_empty() {
        return Message::tool(id, "No tool matches.");
    }
    let lines: Vec<String> = found.iter().map(|tool| tool.seen().to_string()).collect();
    let found = format!(
        "Found tools, to call with {CALL_TOOL}:\n{}",
        lines.join("\n")
    );
    Message::tool(id, found)
}
