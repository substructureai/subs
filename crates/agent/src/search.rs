use serde_json::{Value, json};

use crate::{Message, Part, Role, Settings, Tool};

/// The tool that searches deferred tools, and its kind. The worker answers
/// it itself.
pub const TOOL_SEARCH: &str = "tool_search";

/// The most tools one search finds.
const FOUND: usize = 5;

/// The tool that finds deferred tools.
pub fn tool_search() -> Tool {
    let description = "Search for more tools by words in their names and descriptions. \
        The tools found can be called from then on.";
    let schema = json!({
        "type": "object",
        "properties": {"query": {"type": "string", "description": "Words to look for."}},
        "required": ["query"],
    });
    Tool::new(TOOL_SEARCH, description, schema, TOOL_SEARCH)
}

/// The result of `tool_search` call `id` with `arguments`: a reference to
/// each of the best 5 tools `settings` defers for its query, those with the
/// most of its words in their name or description, ignoring case, and of
/// those the first; or text that says none matches.
pub fn search(id: &str, arguments: &Value, settings: &Settings) -> Message {
    let query = arguments["query"].as_str().unwrap_or_default();
    let words: Vec<String> = query.split_whitespace().map(str::to_lowercase).collect();
    let mut scored: Vec<(usize, &str)> = settings
        .tools
        .iter()
        .filter(|tool| tool.defer)
        .filter_map(|tool| {
            let text = format!("{} {}", tool.name, tool.description).to_lowercase();
            let score = words.iter().filter(|word| text.contains(*word)).count();
            (score > 0).then_some((score, tool.name.as_str()))
        })
        .collect();
    scored.sort_by_key(|(score, _)| std::cmp::Reverse(*score));
    let found = scored
        .into_iter()
        .take(FOUND)
        .map(|(_, name)| Part::ToolReference {
            name: name.to_owned(),
        });
    let mut content: Vec<Part> = found.collect();
    if content.is_empty() {
        content.push(Part::text("No tool matches."));
    }
    Message {
        role: Role::Tool,
        content,
        tool_call_id: Some(id.to_owned()),
        error: false,
    }
}
