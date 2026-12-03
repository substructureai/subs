use actor_host::{Executor, Run};
use async_trait::async_trait;
use serde_json::{Value, json};
use substructure::{Action, Close, Command, Outcome};

use crate::{Part, Tool};

/// The kind of call, and the tool, that searches deferred tools.
pub const TOOL_SEARCH: &str = "tool_search";

/// The most tools one search finds.
const FOUND: usize = 5;

/// The tool that finds deferred tools, run by the `tool_search` executor.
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

/// The names of the best of `tools`, `{name, description}`, for `query`:
/// those with the most of its words in their name or description, ignoring
/// case, and of those the first.
pub fn search<'a>(query: &str, tools: &'a [Value]) -> Vec<&'a str> {
    let words: Vec<String> = query.split_whitespace().map(str::to_lowercase).collect();
    let mut scored: Vec<(usize, &str)> = tools
        .iter()
        .filter_map(|tool| {
            let name = tool["name"].as_str()?;
            let description = tool["description"].as_str().unwrap_or_default();
            let text = format!("{name} {description}").to_lowercase();
            let score = words.iter().filter(|word| text.contains(*word)).count();
            (score > 0).then_some((score, name))
        })
        .collect();
    scored.sort_by_key(|(score, _)| std::cmp::Reverse(*score));
    scored
        .into_iter()
        .take(FOUND)
        .map(|(_, name)| name)
        .collect()
}

/// Runs `tool_search` calls on the tools their body holds, `tools`, and
/// closes with a line that names those found and a reference to each.
pub struct SearchExecutor;

#[async_trait]
impl Executor for SearchExecutor {
    async fn run(&self, run: Run) -> Command {
        let query = run.body["arguments"]["query"].as_str().unwrap_or_default();
        let tools = run.body["tools"].as_array().map(Vec::as_slice);
        let found = search(query, tools.unwrap_or_default());
        let line = match found.as_slice() {
            [] => "No tool matches.".to_owned(),
            names => format!("Found: {}.", names.join(", ")),
        };
        let references = found.iter().map(|name| Part::ToolReference {
            name: (*name).to_owned(),
        });
        let parts: Vec<Part> = [Part::text(line)].into_iter().chain(references).collect();
        let close = Close {
            body: Some(json!(parts)),
            ..Close::new(run.call.id, Outcome::Ok)
        };
        Command::Act(Action::Close(close))
    }
}
