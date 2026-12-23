//! Every text a model reads that the worker writes: its tools'
//! descriptions, and the results and messages it appends. An executor's
//! errors are its call's answer, and stay with it.

use substructure_files::Entry;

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

pub const FILE_LIST: &str = "List the files and directories in a directory. With glob, list \
    the files below it whose paths match.";
pub const FILE_LIST_PATH: &str = "The directory. The top one if left out.";
pub const FILE_LIST_GLOB: &str = "Which files, such as \"*.csv\" or \"**/*.md\": `*` matches \
    within a name, and `**` across directories.";
pub const FILE_READ: &str = "Read a text file, or some of its lines.";
pub const GREP: &str = "Search the text of files with a regular expression, as ripgrep does.";
pub const GREP_PATTERN: &str = "The regular expression to search for, in ripgrep's syntax.";
pub const GREP_PATH: &str = "The file or directory to search. Everything if left out.";
pub const GREP_GLOB: &str = "Which files, such as \"*.ts\", \"*.{js,tsx}\" or \"src/**\".";
pub const GREP_OUTPUT: &str = "content shows the lines that match, files_with_matches the paths \
    of the files, and count how many lines match in each. content if left out.";
pub const GREP_MULTILINE: &str = "Let a match span lines, where . matches line breaks too.";
pub const GREP_LIMIT: &str = "The most lines of output. 250 if left out, and 0 for no limit.";
pub const FILE_PATH: &str = "The file's path, such as attachments/orders.csv.";
pub const FILE_VERSION: &str = "As it was at this version, from file_history. Now if left out.";
pub const START_LINE: &str = "The first line to read, from 1.";
pub const END_LINE: &str = "The last line to read.";
pub const FILE_WRITE: &str =
    "Write a text file, in place of any file at the path. Its directories are made.";
pub const FILE_WRITE_TEXT: &str = "The file's whole text.";
pub const FILE_EDIT: &str = "Replace text in a text file. old_text must match the file exactly, \
    once, unless replace_all is set.";
pub const OLD_TEXT: &str = "The text to replace, exactly as it is in the file.";
pub const NEW_TEXT: &str = "The text to put in its place.";
pub const REPLACE_ALL: &str = "Replace every match of old_text.";

pub const FILE_COPY: &str = "Copy a file or directory, in place of what is there. With version, \
    it copies the old one: leave out to, and it is restored.";
pub const FILE_COPY_FROM: &str = "The file or directory to copy.";
pub const FILE_COPY_TO: &str = "Where the copy goes. The same path if left out.";
pub const FILE_DELETE: &str = "Delete a file or directory.";
pub const FILE_DELETE_PATH: &str = "The file or directory to delete.";
pub const FILE_HISTORY: &str = "List the changes made to a file or directory, latest first, each \
    with its version. Every change keeps the version before it.";
pub const FILE_HISTORY_PATH: &str = "The file or directory. Every file if left out.";
pub const FILE_SEND: &str = "Send a file to the person, attached to the conversation. They can't \
    open your files themselves.";

pub const COPY_WHERE: &str = "give to, version, or both";
pub const NO_TEXT: &str = "the text is missing";
pub const BACKWARDS: &str = "end_line is before start_line";
pub const EMPTY_FILE: &str = "[The file is empty.]";

/// A listing of `lines`, of `total` entries.
pub fn listed(lines: &[String], total: usize) -> String {
    match (lines.len(), total) {
        (0, _) => "No files.".into(),
        (shown, total) if shown < total => format!(
            "{}\n[The first {shown} of {total}. List a directory below, or use a glob.]",
            lines.join("\n")
        ),
        _ => lines.join("\n"),
    }
}

/// The text after a file in a message: where it is.
pub fn attached(path: &str) -> String {
    format!("The file above is {path}.")
}

/// The text in place of file `path`, not shown.
pub fn not_shown(path: &str, entry: &Entry) -> String {
    let described = entry.described(path);
    match (entry.size, entry.is_text()) {
        (0, _) => format!("{path} is empty."),
        (_, true) => format!("{described} is not shown. Read it with file_read."),
        (_, false) => format!("{described} is not shown."),
    }
}

pub fn not_text(path: &str, entry: &Entry) -> String {
    match &entry.mime {
        Some(mime) => format!("{path} is {mime}, not text"),
        None => format!("{path} is not text"),
    }
}

pub fn lines_read(from: u64, to: u64, total: u64) -> String {
    match to < total {
        true => format!(
            "[Lines {from}-{to} of {total}. Read on from start_line {}.]",
            to + 1
        ),
        false => format!("[Lines {from}-{to} of {total}.]"),
    }
}

/// What the log keeps of a search.
pub fn searched(pattern: &str, lines: usize) -> String {
    format!("Searched for {pattern:?}: {lines} lines.")
}

/// What the log keeps of a read.
pub fn read(path: &str, from: u64, to: u64, total: u64) -> String {
    format!("Read lines {from}-{to} of {total} of {path}.")
}

pub fn too_much_for_script(path: &str, max: u64) -> String {
    format!(
        "{path} is more than a script reads at once, {max} bytes. Read fewer lines with \
         start_line and end_line."
    )
}

pub fn wrote(described: &str) -> String {
    format!("Wrote {described}.")
}

fn at(version: Option<u64>) -> String {
    version.map_or(String::new(), |version| format!(" at version {version}"))
}

pub fn copied(from: &str, version: Option<u64>, to: &str) -> String {
    match from == to {
        true => format!("Restored {to} as it was{}.", at(version)),
        false => format!("Copied {from}{} to {to}.", at(version)),
    }
}

pub fn deleted(path: &str, kept: Option<u64>) -> String {
    match kept {
        Some(version) => format!("Deleted {path}. It is still in version {version}."),
        None => format!("Deleted {path}."),
    }
}

pub fn sent(described: &str) -> String {
    format!("Sent {described}.")
}

pub fn history(lines: &[String], more: bool) -> String {
    match (lines, more) {
        ([], _) => "No changes.".into(),
        (lines, false) => lines.join("\n"),
        (lines, true) => format!("{}\n[Older ones are left out.]", lines.join("\n")),
    }
}

pub fn edited(described: &str, n: usize) -> String {
    match n {
        1 => format!("Replaced 1 match. Now {described}."),
        n => format!("Replaced {n} matches. Now {described}."),
    }
}

pub fn no_match(path: &str) -> String {
    format!(
        "old_text is not in {path}. It must match the file exactly, spaces and line breaks \
         included."
    )
}

pub fn matches(path: &str, n: usize) -> String {
    format!("old_text is in {path} {n} times. Give more of the text around it, or set replace_all.")
}

/// The text after a summary: the files kept, `listed`.
pub fn files_kept(listed: &str) -> String {
    format!("The files so far:\n{listed}")
}

pub fn servers(about: &[String]) -> String {
    format!("MCP servers:\n{}", about.join("\n"))
}

/// What the folder of each mount holds.
pub fn mounts(mounts: &[(String, Option<String>)]) -> String {
    let lines = mounts.iter().map(|(name, about)| match about {
        Some(about) => format!("- {name}/: {}", about.trim()),
        None => format!("- {name}/"),
    });
    let lines: Vec<String> = lines.collect();
    format!("Read-only folders among your files:\n{}", lines.join("\n"))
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
- There is no network, timer or module, and nothing is kept between scripts but files.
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
