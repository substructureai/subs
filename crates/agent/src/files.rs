use std::sync::Arc;

use serde_json::{Value, json};
use substructure_files::{
    Entry, Error as FileError, Found, Grep, Show, as_text, clean, replace, slice,
};
use substructure_host::Blobs;
use substructure_workspaces::{Error, Version};

use crate::error::say;
use crate::{Part, Tool, prompts};

/// The kind of the file tools' calls, which the worker answers itself.
pub const FILES: &str = "files";

pub const FILE_LIST: &str = "file_list";
pub const FILE_READ: &str = "file_read";
pub const GREP: &str = "Grep";
pub const FILE_WRITE: &str = "file_write";
pub const FILE_EDIT: &str = "file_edit";
pub const FILE_COPY: &str = "file_copy";
pub const FILE_DELETE: &str = "file_delete";
pub const FILE_HISTORY: &str = "file_history";
pub const FILE_SEND: &str = "file_send";

/// The most entries one `file_list` lists.
const LISTED: usize = 1000;

/// The most lines one `file_read` of the model's reads.
const LINES: u64 = 2000;

/// The most bytes one `file_read` of a script's reads.
const SCRIPT_READ: u64 = 1 << 20;

/// The most versions one `file_history` lists.
const VERSIONS: usize = 50;

/// Files the file tools work on. A `version` is one before now.
#[allow(async_fn_in_trait)]
pub trait Shelf {
    /// What is in directory `path`, or with `glob`, each file below it
    /// that matches, by its path below it.
    async fn list(
        &self,
        path: &str,
        glob: Option<&str>,
        version: Option<u64>,
    ) -> Result<Vec<(String, Entry)>, Error>;

    async fn read(&self, path: &str, version: Option<u64>) -> Result<(Entry, Vec<u8>), Error>;

    async fn grep(&self, grep: Grep, version: Option<u64>) -> Result<Found, Error>;

    /// The versions that changed `path`, latest first, at most `most`.
    async fn history(&self, path: &str, most: usize) -> Result<Vec<Version>, Error>;

    /// Writes what `make` makes of file `path`, if there is one, in its
    /// place. `make` is run again if the file changes first. The file,
    /// and what else `make` made.
    async fn update<T: Send>(
        &mut self,
        path: &str,
        make: impl Fn(Option<&(Entry, Vec<u8>)>) -> Result<(Vec<u8>, T), Error> + Send + Sync,
    ) -> Result<(Entry, T), Error>;

    /// Copies the file or directory `from`, as it was at `version`, or is,
    /// to `to`, in place of what is there.
    async fn copy(&mut self, from: &str, version: Option<u64>, to: &str) -> Result<(), Error>;

    /// Deletes a file or directory. The last version it is in, if any.
    async fn delete(&mut self, path: &str) -> Result<Option<u64>, Error>;
}

/// Where a file that is sent is kept: a tenant's blobs.
#[derive(Clone)]
pub struct Outbox {
    pub blobs: Arc<dyn Blobs>,
    pub tenant: String,
}

/// The tools on a path's files, with one to send them if `send`.
pub fn file_tools(send: bool) -> Vec<Tool> {
    let path = |about: &str| json!({"type": "string", "description": about});
    let line = |about: &str| json!({"type": "integer", "minimum": 1, "description": about});
    let text = |about: &str| json!({"type": "string", "description": about});
    let tool = |name, about, properties: Value, required: &[&str]| {
        let schema = json!({"type": "object", "properties": properties, "required": required});
        Tool::new(name, about, schema, FILES)
    };
    let version = |about: &str| json!({"type": "integer", "minimum": 0, "description": about});
    let mut tools = vec![
        tool(
            FILE_LIST,
            prompts::FILE_LIST,
            json!({
                "path": path(prompts::FILE_LIST_PATH),
                "glob": text(prompts::FILE_LIST_GLOB),
                "version": version(prompts::FILE_VERSION),
            }),
            &[],
        ),
        tool(
            FILE_READ,
            prompts::FILE_READ,
            json!({
                "path": path(prompts::FILE_PATH),
                "start_line": line(prompts::START_LINE),
                "end_line": line(prompts::END_LINE),
                "version": version(prompts::FILE_VERSION),
            }),
            &["path"],
        ),
        tool(
            GREP,
            prompts::GREP,
            json!({
                "pattern": text(prompts::GREP_PATTERN),
                "path": path(prompts::GREP_PATH),
                "glob": text(prompts::GREP_GLOB),
                "output_mode": {
                    "type": "string",
                    "enum": ["content", "files_with_matches", "count"],
                    "description": prompts::GREP_OUTPUT,
                },
                "-B": version("Lines to show before each match."),
                "-A": version("Lines to show after each match."),
                "-C": version("Lines to show before and after each match."),
                "-i": {"type": "boolean", "description": "Ignore case."},
                "multiline": {"type": "boolean", "description": prompts::GREP_MULTILINE},
                "head_limit": version(prompts::GREP_LIMIT),
                "offset": version("How many lines of output to leave out first."),
                "version": version(prompts::FILE_VERSION),
            }),
            &["pattern"],
        ),
        tool(
            FILE_WRITE,
            prompts::FILE_WRITE,
            json!({"path": path(prompts::FILE_PATH), "text": text(prompts::FILE_WRITE_TEXT)}),
            &["path", "text"],
        ),
        tool(
            FILE_EDIT,
            prompts::FILE_EDIT,
            json!({
                "path": path(prompts::FILE_PATH),
                "old_text": text(prompts::OLD_TEXT),
                "new_text": text(prompts::NEW_TEXT),
                "replace_all": {"type": "boolean", "description": prompts::REPLACE_ALL},
            }),
            &["path", "old_text", "new_text"],
        ),
        tool(
            FILE_COPY,
            prompts::FILE_COPY,
            json!({
                "from": path(prompts::FILE_COPY_FROM),
                "to": path(prompts::FILE_COPY_TO),
                "version": version(prompts::FILE_VERSION),
            }),
            &["from"],
        ),
        tool(
            FILE_DELETE,
            prompts::FILE_DELETE,
            json!({"path": path(prompts::FILE_DELETE_PATH)}),
            &["path"],
        ),
        tool(
            FILE_HISTORY,
            prompts::FILE_HISTORY,
            json!({"path": path(prompts::FILE_HISTORY_PATH)}),
            &[],
        ),
    ];
    if send {
        let schema = json!({"path": path(prompts::FILE_PATH)});
        tools.push(tool(FILE_SEND, prompts::FILE_SEND, schema, &["path"]));
    }
    tools
}

/// How much one `file_read` reads, and who for.
#[derive(Clone, Copy)]
pub enum Reads {
    /// The model: at most 2000 lines and this many bytes, and a note
    /// saying which lines when not all.
    Model(Option<u64>),
    /// A script: up to 1 MB, and refused past it.
    Script,
}

/// What a file tool answered: its text, and what the log keeps of it.
pub struct Answer {
    pub text: String,
    pub logged: Vec<Part>,
}

/// What file tool `name` answers `arguments` with, on the files of
/// `shelf`. A file sent is kept in `outbox`, and the log says so.
pub async fn answer(
    shelf: &mut impl Shelf,
    outbox: &Outbox,
    name: &str,
    arguments: &Value,
    reads: Reads,
) -> Result<Answer, String> {
    let text = |key: &str| arguments[key].as_str();
    let path = text("path").unwrap_or_default();
    let said = |text: String| Answer {
        logged: vec![Part::text(&text)],
        text,
    };
    let version = arguments["version"].as_u64();
    match name {
        FILE_LIST => {
            let listed = shelf.list(path, text("glob"), version).await;
            let listed = listed.map_err(|error| failed(path, error))?;
            Ok(said(listing(path, &listed)))
        }
        FILE_READ => {
            let read = shelf.read(path, version).await;
            let (entry, bytes) = read.map_err(|e| failed(path, e))?;
            let text = as_text(&bytes).ok_or_else(|| prompts::not_text(path, &entry))?;
            let line = |key: &str| arguments[key].as_u64();
            let (max_lines, max_bytes) = match reads {
                Reads::Model(bytes) => (Some(LINES), bytes),
                Reads::Script => (None, None),
            };
            let from = line("start_line").unwrap_or(1);
            let read = slice(text, from, line("end_line"), max_lines, max_bytes);
            let read = read.map_err(|error| failed(path, error.into()))?;
            let logged = prompts::read(path, read.from, read.to, read.total);
            let logged = vec![Part::text(logged)];
            let text = match reads {
                Reads::Script if read.text.len() as u64 > SCRIPT_READ => {
                    return Err(prompts::too_much_for_script(path, SCRIPT_READ));
                }
                Reads::Script => read.text.to_owned(),
                Reads::Model(_) if read.total == 0 => prompts::EMPTY_FILE.to_owned(),
                Reads::Model(_) if read.is_whole() => read.text.to_owned(),
                Reads::Model(_) => {
                    let note = prompts::lines_read(read.from, read.to, read.total);
                    format!("{}\n{note}", read.text.trim_end_matches('\n'))
                }
            };
            Ok(Answer { text, logged })
        }
        GREP => {
            let number = |key: &str| arguments[key].as_u64();
            let around = number("-C").unwrap_or(0);
            let grep = Grep {
                pattern: text("pattern").unwrap_or_default().to_owned(),
                path: path.to_owned(),
                glob: text("glob").map(str::to_owned),
                ignore_case: arguments["-i"] == true,
                multiline: arguments["multiline"] == true,
                show: match text("output_mode") {
                    Some("files_with_matches") => Show::Files,
                    Some("count") => Show::Counts,
                    _ => Show::Lines {
                        before: number("-B").unwrap_or(around),
                        after: number("-A").unwrap_or(around),
                    },
                },
                skip: number("offset").unwrap_or(0) as usize,
                most: Grep::most(number("head_limit").map(|limit| limit as usize)),
            };
            let found = shelf.grep(grep.clone(), version).await;
            let found = found.map_err(|error| failed(path, error))?;
            let bytes = match reads {
                Reads::Model(bytes) => bytes.unwrap_or(SCRIPT_READ),
                Reads::Script => SCRIPT_READ,
            };
            let text = found.said(&grep, bytes as usize);
            let logged = prompts::searched(&grep.pattern, found.lines.len());
            Ok(Answer {
                text,
                logged: vec![Part::text(logged)],
            })
        }
        FILE_WRITE => {
            let text = text("text").ok_or(prompts::NO_TEXT)?;
            let write = |_: Option<&_>| Ok((text.as_bytes().to_vec(), ()));
            let written = shelf.update(path, write).await;
            let (entry, ()) = written.map_err(|error| failed(path, error))?;
            Ok(said(prompts::wrote(&entry.described(path))))
        }
        FILE_EDIT => {
            let (Some(old), Some(new)) = (text("old_text"), text("new_text")) else {
                return Err(prompts::NO_TEXT.into());
            };
            let all = arguments["replace_all"] == true;
            let edit = |there: Option<&(Entry, Vec<u8>)>| {
                let (entry, bytes) = there.ok_or_else(|| FileError::NotFound(path.to_owned()))?;
                let Some(text) = as_text(bytes) else {
                    return Ok((bytes.clone(), Err(prompts::not_text(path, entry))));
                };
                let (edited, n) = replace(text, old, new, all)?;
                Ok((edited.into_bytes(), Ok(n)))
            };
            let edited = shelf.update(path, edit).await;
            let (entry, n) = edited.map_err(|error| failed(path, error))?;
            Ok(said(prompts::edited(&entry.described(path), n?)))
        }
        FILE_COPY => {
            let from = text("from").unwrap_or_default();
            let to = text("to").unwrap_or(from);
            let same = clean(from).ok() == clean(to).ok();
            if same && version.is_none() {
                return Err(prompts::COPY_WHERE.into());
            }
            let copied = shelf.copy(from, version, to).await;
            copied.map_err(|error| failed(from, error))?;
            Ok(said(prompts::copied(from, version, to)))
        }
        FILE_DELETE => {
            let deleted = shelf.delete(path).await;
            let kept = deleted.map_err(|error| failed(path, error))?;
            Ok(said(prompts::deleted(path, kept)))
        }
        FILE_HISTORY => {
            let versions = shelf.history(path, VERSIONS + 1).await;
            let versions = versions.map_err(|error| failed(path, error))?;
            let more = versions.len() > VERSIONS;
            let lines: Vec<String> = versions
                .iter()
                .take(VERSIONS)
                .map(Version::to_string)
                .collect();
            Ok(said(prompts::history(&lines, more)))
        }
        FILE_SEND => {
            let (entry, bytes) = shelf
                .read(path, version)
                .await
                .map_err(|e| failed(path, e))?;
            let blob = outbox.blobs.put(&outbox.tenant, bytes).await.map_err(say)?;
            let text = prompts::sent(&entry.described(path));
            let binary = || match entry.is_text() {
                true => "text/plain".to_owned(),
                false => "application/octet-stream".to_owned(),
            };
            let file = Part::Blob {
                hash: blob.hash,
                size: blob.size,
                mime: entry.mime.clone().unwrap_or_else(binary),
                name: Some(entry.name),
                shown: false,
            };
            Ok(Answer {
                logged: vec![Part::text(&text), file],
                text,
            })
        }
        name => Err(prompts::no_tool(name)),
    }
}

/// What `file_list` answers: a line for each of `listed`, below `path`.
pub fn listing(path: &str, listed: &[(String, Entry)]) -> String {
    let under = |name: &str| match path.trim_matches('/') {
        "" | "." => name.to_owned(),
        dir => format!("{dir}/{name}"),
    };
    let lines: Vec<String> = listed
        .iter()
        .take(LISTED)
        .map(|(name, entry)| entry.described(&under(name)))
        .collect();
    prompts::listed(&lines, listed.len())
}

/// What the model is told of `error` on `path`.
pub fn failed(path: &str, error: Error) -> String {
    match error {
        Error::Files(FileError::NoMatch) => prompts::no_match(path),
        Error::Files(FileError::Matches(n)) => prompts::matches(path, n),
        Error::Files(FileError::Backwards(..)) => prompts::BACKWARDS.into(),
        error => error.to_string(),
    }
}
