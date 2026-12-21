//! Every text a model reads that the worker writes: its tools'
//! descriptions, and the results and messages it appends. An executor's
//! errors are its call's answer, and stay with it.

use crate::Subagent;

pub const TOOL_SEARCH: &str = "Search for more tools by words in their names, servers and \
    descriptions. \
    Call the tools found with call_tool.";
pub const TOOL_SEARCH_QUERY: &str = "Words to look for.";
pub const NO_TOOL_MATCHES: &str = "No tool matches.";

pub fn found_tools(tools: &[String]) -> String {
    format!("Found tools:\n{}", tools.join("\n"))
}

pub const CALL_TOOL: &str = "Call a tool that a search found, which is not offered as a tool.";
pub const CALL_TOOL_NAME: &str = "The tool's name.";
pub const CALL_TOOL_ARGUMENTS: &str = "Its input, as its schema says.";

pub fn not_an_object(name: &str) -> String {
    format!("call_tool takes {name}'s arguments as an object")
}

pub fn call_directly(name: &str) -> String {
    format!("call {name} directly, not with call_tool")
}

pub fn no_tool(name: &str) -> String {
    format!("no tool is named {name}")
}

pub fn wrong_arguments(tool: &str, wrong: &[String]) -> String {
    format!("{tool}'s arguments are wrong: {}", wrong.join("; "))
}

pub const REQUEST_ENDED: &str = "The request ended before this call did.";

pub const READ_ATTACHMENT: &str =
    "Read lines of an attached text file that is named but not shown.";
pub const READ_ATTACHMENT_BLOB: &str = "The file's blob hash.";

/// The text that names a file not shown: `hash` to read it with, if it is
/// text and `read_attachment` is offered.
pub fn not_shown(name: Option<&str>, mime: &str, size: usize, hash: Option<&str>) -> String {
    let name = name.map_or("A file".into(), |name| format!("File {name}"));
    match (size, hash) {
        (0, _) => format!("{name} ({mime}) is empty."),
        (_, Some(hash)) => format!(
            "{name} ({mime}, {size} bytes) is not shown. Read it with read_attachment, blob {hash}."
        ),
        (_, None) => format!("{name} ({mime}, {size} bytes) is not shown."),
    }
}

pub fn lines_read(from: u64, to: u64, total: u64) -> String {
    format!("[lines {from}-{to} of {total}]")
}

pub fn servers(about: &[String]) -> String {
    format!("MCP servers:\n{}", about.join("\n"))
}

pub fn subagent(subagents: &[Subagent]) -> String {
    let mut description =
        "Give a task to another agent, which sees only the task. The agents:".to_owned();
    for subagent in subagents {
        let (name, said) = (&subagent.name, &subagent.description);
        description.push_str(&format!("\n- {name}: {said}"));
    }
    description
        .push_str("\nOr leave agent out, and a copy of you that knows this conversation does it.");
    description
}

pub const SUBAGENT_BACKGROUND: &str = "Keep working, and hear its answer later.";
pub const A_COPY: &str = "A copy of you";

pub fn no_subagent(name: &str) -> String {
    format!("no subagent is named {name}")
}

pub fn too_deep(name: &str, max_depth: u64) -> String {
    format!("{name} can't start: the depth limit, {max_depth}, is reached")
}

pub fn working_as(name: &str, handle: &str) -> String {
    format!("{name} is working as {handle}.")
}

pub fn answered(handle: &str, text: &str) -> String {
    format!("{handle} answered: {text}")
}

pub fn failed(handle: &str, reason: &str) -> String {
    format!("{handle} failed: {reason}")
}

pub const SUMMARISE: &str = "Summarise this conversation so far, so that the work can go on \
    from your summary alone. Give the current goal, the decisions made, the state of the work, \
    the files and attachments that matter by name, and what comes next. Write only the summary.";

/// The message a compacted branch starts from; `cut`, if the summary
/// stops before the last steps.
pub fn summary(summary: &str, cut: bool) -> String {
    let summary = format!("The conversation so far, in summary:\n\n{summary}");
    match cut {
        true => format!(
            "{summary}\n\nIt leaves out the last steps, which made the conversation too long \
             for the model."
        ),
        false => summary,
    }
}

/// `run_code`'s description: how to write a script, the tools `declared`,
/// and the paths of those not, for room.
pub fn run_code(declared: &str, undeclared: &[String]) -> String {
    let mut description = format!("{RUN_CODE_INTRO}\n\n```ts\n{declared}\n```");
    if !undeclared.is_empty() {
        let named = undeclared.join(", ");
        description.push_str(&format!("\n\nNot declared here, for room: {named}."));
    }
    description
}

const RUN_CODE_INTRO: &str = "Run JavaScript that calls tools: chain calls, run them at once, and \
pick out what you need from large results before you read them.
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

pub const RUN_CODE_CODE: &str = "JavaScript: the body of an async function.";

/// The comment over `tools.tool_search` in a declaration.
pub const SCRIPT_SEARCH: &str =
    "// Finds tools by words in their names, servers and descriptions, or by exact names.";

/// A script search's answer: the tools `declared`, and the names of those
/// found but not declared, for room.
pub fn script_search(declared: &str, undeclared: &[String]) -> String {
    let mut answer = format!("```ts\n{declared}\n```");
    if !undeclared.is_empty() {
        answer.push_str(&format!(
            "\nSearch for these by name: {}",
            undeclared.join(", ")
        ));
    }
    answer
}

pub const NO_SCRIPT_MATCHES: &str = "No tool matches. Try other words.";

pub fn call_from_script(name: &str, written: &str) -> String {
    format!("Call {name} from run_code: `await {written}(input)`.")
}

pub const NO_CODE: &str = "run_code takes code, a string";

pub fn no_script_tool(written: &str) -> String {
    format!("There is no tool {written}. Find tools with tools.tool_search.")
}

pub const NO_BACKGROUND: &str = "A script starts no background subagent.";

pub fn too_many_calls(max: u64) -> String {
    format!(
        "A script makes at most {max} tool calls. Make fewer, or split the work over several \
         scripts."
    )
}

pub fn changed_call(n: usize) -> String {
    format!(
        "Script failed.\nIts call {n} is not the call it made before. A script makes the same \
         calls each time it runs."
    )
}

pub fn stopped(stopped: &str) -> String {
    format!("Script failed.\nThe interpreter stopped: {stopped}")
}

/// What a script that ended says: what it `printed`, then the value it
/// `returned`, or why it `failed`; and if its output was cut at `max`.
pub fn script_ended(
    printed: &[String],
    ended: Result<Option<String>, String>,
    cut: Option<u64>,
) -> String {
    let printed = printed.join("\n");
    let printed = match printed.is_empty() {
        true => String::new(),
        false => format!("\nPrinted:\n{printed}"),
    };
    let cut = match cut {
        Some(max) => format!("\n[Cut at {max} bytes. Print and return less.]"),
        None => String::new(),
    };
    match ended {
        Ok(None) if printed.is_empty() => {
            format!("Script finished. It printed and returned nothing.{cut}")
        }
        Ok(None) => format!("Script finished.{printed}{cut}"),
        Ok(Some(returned)) => format!("Script finished.{printed}\nReturned:\n{returned}{cut}"),
        Err(message) => format!("Script failed.\n{message}{printed}{cut}"),
    }
}
