//! Code mode: the model gets one tool, `run_code`, and reaches every other
//! tool from a JavaScript script. A script runs again from its start each
//! time one of its calls closes, given the results its calls have, so the
//! log is all it keeps.

mod run;
mod typescript;

use std::collections::HashSet;
use std::sync::Arc;

use serde::{Deserialize, Deserializer, Serialize, de::Error};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use substructure::{BRANCH, CallId, NodeId};

pub use run::{End, Ran, Script, run};

use crate::units::{bytes, millis};
use crate::{Actions, CALL_TOOL, Closed, Config, Message, TOOL_SEARCH, Tool, Turn, check};
use typescript::{Types, key};

/// The tool that runs a script, and the only tool a model in code mode is
/// sent.
pub const RUN_CODE: &str = "run_code";

/// The most bytes of declarations in `run_code`'s description, or in a
/// search's answer. Past it, tools are named.
const DECLARED: usize = 12 << 10;

/// The most tools one search finds.
const FOUND: usize = 5;

/// Code mode, and the limits of one script.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CodeMode {
    /// The most compute one run of a script takes, in ms.
    #[serde(default = "timeout", deserialize_with = "millis")]
    pub timeout: u64,
    /// The most bytes its heap holds.
    #[serde(default = "max_heap", deserialize_with = "bytes")]
    pub max_heap: u64,
    /// The most bytes it prints and returns.
    #[serde(default = "max_output", deserialize_with = "bytes")]
    pub max_output: u64,
    /// The most tool calls it makes.
    #[serde(default = "max_tool_calls")]
    pub max_tool_calls: u64,
}

impl Default for CodeMode {
    fn default() -> Self {
        Self {
            timeout: timeout(),
            max_heap: max_heap(),
            max_output: max_output(),
            max_tool_calls: max_tool_calls(),
        }
    }
}

fn timeout() -> u64 {
    10_000
}

fn max_heap() -> u64 {
    64 << 20
}

fn max_output() -> u64 {
    64 << 10
}

fn max_tool_calls() -> u64 {
    1000
}

/// Code mode as written: `true` for the usual limits, `false` or null for
/// none, or its limits.
pub fn codemode<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<CodeMode>, D::Error> {
    match Value::deserialize(deserializer)? {
        Value::Bool(true) => Ok(Some(CodeMode::default())),
        Value::Bool(false) | Value::Null => Ok(None),
        limits => CodeMode::deserialize(limits)
            .map(Some)
            .map_err(D::Error::custom),
    }
}

/// The tools a script of `config` calls: those sent and deferred, but
/// `tool_search` and `call_tool`, which a script has its own ways to do.
fn callable(config: &Config) -> Vec<&Tool> {
    let tools = config.tools.iter().chain(&config.deferred);
    let mut tools: Vec<&Tool> = tools
        .filter(|tool| tool.kind != TOOL_SEARCH && tool.kind != CALL_TOOL)
        .collect();
    tools.sort_by_key(|tool| path(tool));
    tools
}

/// Where a script finds `tool` under `tools`: by its server's name and
/// its own, or by its own.
fn path(tool: &Tool) -> Vec<String> {
    tool.server.iter().chain([&tool.name]).cloned().collect()
}

/// `path` as a script writes it, as `tools.github.get_issue`.
fn written(path: &[String]) -> String {
    let parts = path.iter().map(|part| match key(part) {
        quoted if quoted.starts_with('"') => format!("[{quoted}]"),
        part => format!(".{part}"),
    });
    format!("tools{}", parts.collect::<String>())
}

/// The `run_code` tool of `config`: its description says how to write a
/// script, and declares the tools sent, as many as fit.
pub fn tool(config: &Config) -> Tool {
    let sent = callable(config)
        .into_iter()
        .filter(|tool| config.tools.contains(tool));
    let (declared, rest) = declare(&sorted(sent.collect()), false);
    let mut description = INTRO.to_owned();
    description.push_str(&format!("\n\n```ts\n{declared}\n```"));
    if !rest.is_empty() {
        let named: Vec<String> = rest.iter().map(|tool| written(&path(tool))).collect();
        let named = named.join(", ");
        description.push_str(&format!("\n\nNot declared here, for room: {named}."));
    }
    let schema = json!({
        "type": "object",
        "properties": {"code": {"type": "string", "description": "JavaScript: the body of an async function."}},
        "required": ["code"],
    });
    Tool::new(RUN_CODE, description, schema, RUN_CODE)
}

const INTRO: &str = "Run JavaScript that calls tools: chain calls, run them at once, and pick \
out what you need from large results before you read them.
- `code` is the body of an async function. The tools are on the global `tools`: \
`await tools.NAME(input)`, and an MCP server's `await tools.SERVER.NAME(input)`. Write \
`tools[\"NAME\"]` for a name that is not an identifier. A call returns the tool's result, parsed \
when it is JSON. A call that fails throws an `Error` with the tool's message.
- One call: `const issue = await tools.get_issue({ id: 7 }); return issue.title;`
- Calls at once: `const [a, b] = await Promise.all([tools.get_issue({ id: 1 }), \
tools.get_issue({ id: 2 })]);`. Use `Promise.allSettled` so that one failure does not lose the \
rest.
- You see only what the script prints with `console.log` and returns: text as it is, anything \
else as JSON.
- A script runs again from its start each time a call finishes, and gets the results it has \
without calling again. So it must make the same calls each time: `Date` and `Math.random` stay \
the same for the whole script. Work before a call is done again on each run.
- There is no network, file system, timer or module, and nothing is kept between scripts.
- Find tools not declared here with `console.log(await tools.tool_search({ query: \"…\" }))`, \
which answers with their declarations, to call in your next script. A query of exact names, as \
`\"github.get_issue, local_time\"`, gives just those.";

/// `tools` in the order they are declared: the agent's own, then each
/// server's.
fn sorted(mut tools: Vec<&Tool>) -> Vec<&Tool> {
    tools.sort_by_key(|tool| (tool.server.is_some(), path(tool)));
    tools
}

/// The declaration of `tools`, as many as fit in [`DECLARED`] and at least
/// one, and those that do not fit. Each has its description's first line
/// over it, or with `whole`, its description.
fn declare<'a>(tools: &[&'a Tool], whole: bool) -> (String, Vec<&'a Tool>) {
    let mut taken = HashSet::new();
    let mut types = Vec::new();
    let mut top = vec![
        "// Finds tools by words in their names and descriptions, or by exact names.".to_owned(),
        format!("{TOOL_SEARCH}(input: {{ query: string }}): Promise<string>;"),
    ];
    let mut servers: Vec<(String, Vec<String>)> = Vec::new();
    let mut used = 0;
    for (at, tool) in tools.iter().enumerate() {
        let mut named = Types::new(&tool.input_schema, &tool.name, &mut taken);
        let input = named.of(&tool.input_schema);
        let new = named.types;
        let said = match whole {
            true => tool.description.trim(),
            false => tool.description.lines().next().unwrap_or_default().trim(),
        };
        let mut lines: Vec<String> = said
            .lines()
            .map(|line| format!("// {}", line.trim()))
            .collect();
        lines.push(format!(
            "{}(input: {input}): Promise<unknown>;",
            key(&tool.name)
        ));
        let size: usize = lines.iter().chain(&new).map(|line| line.len() + 1).sum();
        if at > 0 && used + size > DECLARED {
            return (assemble(types, top, servers), tools[at..].to_vec());
        }
        used += size;
        types.extend(new);
        match &tool.server {
            None => top.extend(lines),
            Some(server) => match servers.last_mut() {
                Some((last, members)) if last == server => members.extend(lines),
                _ => servers.push((server.clone(), lines)),
            },
        }
    }
    (assemble(types, top, servers), Vec::new())
}

/// `declare const tools`, with `top`'s lines and each server's object,
/// after `types`.
fn assemble(types: Vec<String>, top: Vec<String>, servers: Vec<(String, Vec<String>)>) -> String {
    let indent = |lines: &[String], by: &str| {
        let lines = lines
            .iter()
            .map(|line| format!("{by}{}", line.replace('\n', &format!("\n{by}"))));
        lines.collect::<Vec<_>>().join("\n")
    };
    let mut members = vec![indent(&top, "  ")];
    for (server, lines) in &servers {
        members.push(format!(
            "  {}: {{\n{}\n  }};",
            key(server),
            indent(lines, "    ")
        ));
    }
    let mut text = types.join("\n");
    if !text.is_empty() {
        text.push('\n');
    }
    text.push_str(&format!(
        "declare const tools: {{\n{}\n}};",
        members.join("\n")
    ));
    text
}

/// What `tools.tool_search` answers `query` with: the declarations of the
/// tools it names exactly, as `github.get_issue, local_time`, or else of
/// the 5 that have the most of its words in their names and descriptions,
/// each with its whole description.
fn search(query: &str, tools: &[Tool]) -> String {
    let dotted = |tool: &Tool| path(tool).join(".");
    let names: Vec<&str> = query.split(',').map(|name| name.trim()).collect();
    let names: Vec<&str> = names
        .iter()
        .map(|name| name.strip_prefix("tools.").unwrap_or(name))
        .collect();
    let exact: Vec<&Tool> = names
        .iter()
        .filter_map(|name| tools.iter().find(|tool| dotted(tool) == *name))
        .collect();
    let found = match exact.len() == names.len() {
        true => exact,
        false => crate::search::best(query, tools.iter(), FOUND),
    };
    if found.is_empty() {
        return "No tool matches. Try other words.".into();
    }
    let (declared, rest) = declare(&sorted(found), true);
    let mut answer = format!("```ts\n{declared}\n```");
    if !rest.is_empty() {
        let named: Vec<String> = rest.iter().map(|tool| dotted(tool)).collect();
        answer.push_str(&format!("\nSearch for these by name: {}", named.join(", ")));
    }
    answer
}

/// The script of `run_code` call `id` under request `request`, with
/// `code`, at `now`, and the results its calls have: its `Date` reads
/// `now`, and its `Math.random` is seeded from both ids. A call is
/// checked as a direct one is, and a script starts no background
/// subagent.
pub fn script(
    config: &Config,
    request: &CallId,
    id: &str,
    code: &str,
    now: u64,
    results: Vec<(usize, Result<Value, String>)>,
) -> Script {
    let tools: Vec<Tool> = callable(config).into_iter().cloned().collect();
    let paths = tools.iter().map(path).collect();
    let checked = config.clone();
    let called = tools.clone();
    let check = move |at: &[String], input: &Value| {
        let Some(tool) = called.iter().find(|tool| path(tool) == at) else {
            return Err(format!("There is no tool {}.", written(at)));
        };
        check(tool, input)?;
        if tool.kind == BRANCH {
            if input["background"] == true {
                return Err("A script starts no background subagent.".into());
            }
            checked.subagent(input)?;
        }
        Ok(())
    };
    let hash = Sha256::digest(format!("{}/{id}", request.0));
    let seed = hash[..8]
        .iter()
        .fold(0u64, |seed, byte| seed << 8 | u64::from(*byte));
    Script {
        code: code.to_owned(),
        now: now as f64,
        seed,
        limits: config.codemode.clone().unwrap_or_default(),
        results,
        check: Arc::new(check),
        paths,
        search: Arc::new(move |query| search(query, &tools)),
    }
}

/// The call a script's `n`th call is, for `run_code` call `id` under
/// `request`; and the tool call id it answers, `ID/N`.
fn call(request: &CallId, id: &str, n: usize) -> (CallId, String) {
    (
        CallId(format!("{}/{id}/{n}", request.0)),
        format!("{id}/{n}"),
    )
}

/// The results of the calls of `run_code` call `id`'s script in `turn`,
/// by their place among its calls, each call's first, in the order they
/// came.
pub fn results<'a>(turn: &'a Turn, id: &str) -> Vec<(usize, &'a Closed)> {
    let under = format!("{id}/");
    let mut seen = HashSet::new();
    let answers = turn.finished.iter().filter_map(|closed| {
        let n = closed
            .answers()?
            .strip_prefix(&under)?
            .parse::<usize>()
            .ok()?;
        seen.insert(n).then_some((n, closed))
    });
    answers.collect()
}

/// Makes each call `ran` asked for that `turn` has not, for `run_code`
/// call `id`, from node `from`, a copy of the caller forking at `at`; and
/// the result, once the script ends. A script that asks for a call other
/// than the one it made before fails.
pub fn act(
    actions: &mut Actions,
    config: &Config,
    turn: &Turn,
    id: &str,
    nodes: (Option<NodeId>, Option<NodeId>),
    answered: &[usize],
    ran: Ran,
) -> Result<Option<Message>, String> {
    let (from, at) = nodes;
    let tools = callable(config);
    let mut end = ran.end;
    for asked in ran.asked {
        let (call, answers) = call(turn.id(), id, asked.n);
        let Some(tool) = tools.iter().find(|tool| path(tool) == asked.path) else {
            continue;
        };
        if answered.contains(&asked.n) {
            continue;
        }
        if let Some((made, body)) = turn.calls().iter().find(|(made, _)| made.id == call) {
            let same = match tool.kind == BRANCH {
                true => body["content"] == asked.input["task"],
                false => body["name"] == tool.name.as_str() && body["arguments"] == asked.input,
            };
            if made.kind != tool.kind || !same {
                let n = asked.n;
                end = End::Failed(format!(
                    "Script failed.\nIts call {n} is not the call it made before. A script makes \
                     the same calls each time it runs."
                ));
                break;
            }
            continue;
        }
        match tool.kind.as_str() {
            BRANCH => actions.subagent_as(
                call,
                &answers,
                &asked.input,
                at.clone(),
                from.clone(),
                config,
            )?,
            _ => actions.run_tool_as(call, tool, &answers, &asked.input, from.clone()),
        }
    }
    Ok(match end {
        End::Finished(text) => Some(Message::tool(id, text)),
        End::Failed(text) => Some(Message::failed(id, text)),
        End::Waits => None,
    })
}

/// What a model told to call `name` directly in code mode is answered.
pub fn direct(name: &str, config: &Config) -> String {
    match callable(config).into_iter().find(|tool| tool.name == name) {
        Some(tool) => {
            let written = written(&path(tool));
            format!("Call {name} from {RUN_CODE}: `await {written}(input)`.")
        }
        None => format!("no tool is named {name}"),
    }
}
