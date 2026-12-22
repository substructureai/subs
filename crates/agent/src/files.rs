use std::collections::BTreeMap;

use serde_json::{Value, json};
use substructure_files::{Entry, Error as FileError, Files, Memory, as_text, replace, slice};
use substructure_workspaces::Error;
use tokio::runtime::Handle;
use tokio::sync::Mutex;

use crate::space::{Snapshot, Space};
use crate::{Tool, prompts};

/// The kind of the file tools' calls, which the worker answers itself.
pub const FILES: &str = "files";

pub const FILE_LIST: &str = "file_list";
pub const FILE_READ: &str = "file_read";
pub const FILE_WRITE: &str = "file_write";
pub const FILE_EDIT: &str = "file_edit";

/// The most entries one `file_list` lists.
const LISTED: usize = 1000;

/// The most lines one `file_read` of the model's reads.
const LINES: u64 = 2000;

/// The most bytes one `file_read` of a script's reads.
const SCRIPT_READ: u64 = 1 << 20;

/// Files the file tools work on.
#[allow(async_fn_in_trait)]
pub trait Shelf {
    /// What is in directory `path`, or with `glob`, each file below it
    /// that matches, by its path below it.
    async fn list(&self, path: &str, glob: Option<&str>) -> Result<Vec<(String, Entry)>, Error>;

    async fn read(&self, path: &str) -> Result<(Entry, Vec<u8>), Error>;

    /// Writes what `make` makes of file `path`, if there is one, in its
    /// place. `make` is run again if the file changes first. The file,
    /// and what else `make` made.
    async fn update<T: Send>(
        &mut self,
        path: &str,
        make: impl Fn(Option<&(Entry, Vec<u8>)>) -> Result<(Vec<u8>, T), Error> + Send + Sync,
    ) -> Result<(Entry, T), Error>;
}

/// The tools on a path's files: list, read, write and edit.
pub fn file_tools() -> Vec<Tool> {
    let path = |about: &str| json!({"type": "string", "description": about});
    let line = |about: &str| json!({"type": "integer", "minimum": 1, "description": about});
    let text = |about: &str| json!({"type": "string", "description": about});
    let tool = |name, about, properties: Value, required: &[&str]| {
        let schema = json!({"type": "object", "properties": properties, "required": required});
        Tool::new(name, about, schema, FILES)
    };
    vec![
        tool(
            FILE_LIST,
            prompts::FILE_LIST,
            json!({"path": path(prompts::FILE_LIST_PATH), "glob": text(prompts::FILE_LIST_GLOB)}),
            &[],
        ),
        tool(
            FILE_READ,
            prompts::FILE_READ,
            json!({
                "path": path(prompts::FILE_PATH),
                "start_line": line(prompts::START_LINE),
                "end_line": line(prompts::END_LINE),
            }),
            &["path"],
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
    ]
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
    pub logged: String,
}

/// What file tool `name` answers `arguments` with, on the files of
/// `shelf`.
pub async fn answer(
    shelf: &mut impl Shelf,
    name: &str,
    arguments: &Value,
    reads: Reads,
) -> Result<Answer, String> {
    let text = |key: &str| arguments[key].as_str();
    let path = text("path").unwrap_or_default();
    let said = |text: String| Answer {
        logged: text.clone(),
        text,
    };
    match name {
        FILE_LIST => {
            let listed = shelf.list(path, text("glob")).await;
            let listed = listed.map_err(|error| failed(path, error))?;
            let under = |name: &str| match path.trim_matches('/') {
                "" | "." => name.to_owned(),
                dir => format!("{dir}/{name}"),
            };
            let lines: Vec<String> = listed
                .iter()
                .take(LISTED)
                .map(|(name, entry)| prompts::described(&under(name), entry))
                .collect();
            Ok(said(prompts::listed(&lines, listed.len())))
        }
        FILE_READ => {
            let (entry, bytes) = shelf.read(path).await.map_err(|e| failed(path, e))?;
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
        FILE_WRITE => {
            let text = text("text").ok_or(prompts::NO_TEXT)?;
            let write = |_: Option<&_>| Ok((text.as_bytes().to_vec(), ()));
            let written = shelf.update(path, write).await;
            let (entry, ()) = written.map_err(|error| failed(path, error))?;
            Ok(said(prompts::wrote(&prompts::described(path, &entry))))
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
            Ok(said(prompts::edited(&prompts::described(path, &entry), n?)))
        }
        name => Err(prompts::no_tool(name)),
    }
}

/// What the model is told of `error` on `path`.
fn failed(path: &str, error: Error) -> String {
    match error {
        Error::Files(FileError::NoMatch) => prompts::no_match(path),
        Error::Files(FileError::Matches(n)) => prompts::matches(path, n),
        Error::Files(FileError::Backwards(..)) => prompts::BACKWARDS.into(),
        error => error.to_string(),
    }
}

/// A script's files: those when its model's answer came, with what it
/// wrote over them, held in memory until [`ScriptFiles::save`]. So each
/// run of the script reads what the run before did.
pub struct ScriptFiles {
    shelf: Mutex<Over>,
    handle: Handle,
}

/// Files written over a snapshot.
struct Over {
    under: Snapshot,
    files: Files<Memory>,
    root: Option<String>,
}

impl ScriptFiles {
    /// Must be made in a Tokio runtime, and answered off it.
    pub fn new(under: Snapshot) -> Self {
        let shelf = Mutex::new(Over {
            under,
            files: Files::new(Memory::default()),
            root: None,
        });
        Self {
            shelf,
            handle: Handle::current(),
        }
    }

    /// What file tool `name` answers. Blocks.
    pub fn answer(&self, name: &str, arguments: &Value) -> Result<Answer, String> {
        self.handle.block_on(async {
            let mut shelf = self.shelf.lock().await;
            answer(&mut *shelf, name, arguments, Reads::Script).await
        })
    }

    /// Puts each file it wrote in `space`, which may have moved since the
    /// script started.
    pub async fn save(&self, space: &mut Space) -> Result<(), String> {
        let shelf = self.shelf.lock().await;
        let root = shelf.root.as_deref();
        let wrote = shelf.files.glob(root, "", "**").await;
        for (path, _) in wrote.map_err(|error| error.to_string())? {
            let read = shelf.files.read(root, &path).await;
            let (_, bytes) = read.map_err(|error| error.to_string())?;
            let saved = space.update(&path, |_| Ok((bytes.clone(), ()))).await;
            saved.map_err(|error| failed(&path, error))?;
        }
        Ok(())
    }
}

impl Shelf for Over {
    async fn list(&self, path: &str, glob: Option<&str>) -> Result<Vec<(String, Entry)>, Error> {
        let root = self.root.as_deref();
        let over = match glob {
            Some(glob) => self.files.glob(root, path, glob).await,
            None => self.files.list(root, path).await.map(|entries| {
                let named = entries.into_iter().map(|entry| (entry.name.clone(), entry));
                named.collect()
            }),
        };
        match (self.under.list(path, glob).await, over) {
            (Err(Error::Files(FileError::NotFound(_))), over) => Ok(over?),
            (under, Err(FileError::NotFound(_))) => under,
            (under, over) => {
                let all: BTreeMap<_, _> = under?.into_iter().chain(over?).collect();
                Ok(all.into_iter().collect())
            }
        }
    }

    async fn read(&self, path: &str) -> Result<(Entry, Vec<u8>), Error> {
        match self.files.read(self.root.as_deref(), path).await {
            Err(FileError::NotFound(_)) => self.under.read(path).await,
            read => Ok(read?),
        }
    }

    async fn update<T: Send>(
        &mut self,
        path: &str,
        make: impl Fn(Option<&(Entry, Vec<u8>)>) -> Result<(Vec<u8>, T), Error> + Send + Sync,
    ) -> Result<(Entry, T), Error> {
        let there = match self.read(path).await {
            Err(Error::Files(FileError::NotFound(_))) => None,
            there => Some(there?),
        };
        let (bytes, made) = make(there.as_ref())?;
        let mime = there.and_then(|(entry, _)| entry.mime);
        let written = self.files.write(self.root.as_deref(), path, bytes, mime);
        let (root, entry) = written.await?;
        self.root = Some(root);
        Ok((entry, made))
    }
}
