use std::collections::BTreeSet;
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use serde_json::{Value, json};
use substructure_files::{Buffer, Error, Files, Kind, Store, as_text, replace, slice};
use substructure_host::Blobs;
use tokio::runtime::Handle;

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

/// A tenant's blobs, as a store of files.
#[derive(Clone)]
pub struct TenantBlobs {
    pub blobs: Arc<dyn Blobs>,
    pub tenant: String,
}

#[async_trait]
impl Store for TenantBlobs {
    async fn get(&self, hash: &str) -> Result<Option<Vec<u8>>, Error> {
        let got = self.blobs.get(&self.tenant, hash).await;
        got.map_err(|error| Error::Store(error.to_string()))
    }

    async fn put(&self, bytes: Vec<u8>) -> Result<(), Error> {
        let put = self.blobs.put(&self.tenant, bytes).await;
        put.map(drop)
            .map_err(|error| Error::Store(error.to_string()))
    }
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

/// What a file tool answered: its text, what the log keeps of it, and
/// the path it wrote, if it did.
pub struct Answer {
    pub text: String,
    pub logged: String,
    pub wrote: Option<String>,
}

/// What file tool `name` answers `arguments` with, on the files at
/// `root`, which a write moves.
pub async fn answer<S: Store>(
    files: &Files<S>,
    root: &mut Option<String>,
    name: &str,
    arguments: &Value,
    reads: Reads,
) -> Result<Answer, String> {
    let at = root.as_deref();
    let text = |key: &str| arguments[key].as_str();
    let path = text("path").unwrap_or_default();
    let said = |text: String| Answer {
        logged: text.clone(),
        text,
        wrote: None,
    };
    match name {
        FILE_LIST => {
            let listed = match text("glob") {
                Some(glob) => files.glob(at, path, glob).await,
                None => files.list(at, path).await.map(|entries| {
                    let named = entries.into_iter().map(|entry| (entry.name.clone(), entry));
                    named.collect()
                }),
            };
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
            let (entry, bytes) = files.read(at, path).await.map_err(|e| failed(path, e))?;
            let text = as_text(&bytes).ok_or_else(|| prompts::not_text(path, &entry))?;
            let line = |key: &str| arguments[key].as_u64();
            let (max_lines, max_bytes) = match reads {
                Reads::Model(bytes) => (Some(LINES), bytes),
                Reads::Script => (None, None),
            };
            let from = line("start_line").unwrap_or(1);
            let read = slice(text, from, line("end_line"), max_lines, max_bytes);
            let read = read.map_err(|error| failed(path, error))?;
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
            Ok(Answer {
                text,
                logged,
                wrote: None,
            })
        }
        FILE_WRITE => {
            let text = text("text").ok_or(prompts::NO_TEXT)?;
            let mime = files.find(at, path).await.ok().flatten();
            let mime = mime.and_then(|entry| entry.mime);
            let written = files.write(at, path, text.as_bytes().to_vec(), mime).await;
            let (new, entry) = written.map_err(|error| failed(path, error))?;
            *root = Some(new);
            Ok(Answer {
                wrote: Some(path.to_owned()),
                ..said(prompts::wrote(&prompts::described(path, &entry)))
            })
        }
        FILE_EDIT => {
            let (entry, bytes) = files.read(at, path).await.map_err(|e| failed(path, e))?;
            let text = as_text(&bytes).ok_or_else(|| prompts::not_text(path, &entry))?;
            let (old, new) = (
                arguments["old_text"].as_str(),
                arguments["new_text"].as_str(),
            );
            let (Some(old), Some(new)) = (old, new) else {
                return Err(prompts::NO_TEXT.into());
            };
            let all = arguments["replace_all"] == true;
            let (edited, n) = replace(text, old, new, all).map_err(|e| failed(path, e))?;
            let written = files.write(at, path, edited.into_bytes(), entry.mime).await;
            let (new, entry) = written.map_err(|error| failed(path, error))?;
            *root = Some(new);
            Ok(Answer {
                wrote: Some(path.to_owned()),
                ..said(prompts::edited(&prompts::described(path, &entry), n))
            })
        }
        name => Err(prompts::no_tool(name)),
    }
}

/// What the model is told of `error` on `path`.
fn failed(path: &str, error: Error) -> String {
    match error {
        Error::NoMatch => prompts::no_match(path),
        Error::Matches(n) => prompts::matches(path, n),
        Error::Backwards(..) => prompts::BACKWARDS.into(),
        error => error.to_string(),
    }
}

/// A script's files: those at the root when its model's answer came, with
/// what it wrote, held in memory until [`ScriptFiles::save`]. So each run
/// of the script reads what the run before did.
pub struct ScriptFiles {
    files: Files<Buffer<TenantBlobs>>,
    root: Mutex<Option<String>>,
    wrote: Mutex<BTreeSet<String>>,
    handle: Handle,
}

impl ScriptFiles {
    /// Must be made in a Tokio runtime, and answered off it.
    pub fn new(store: TenantBlobs, root: Option<String>) -> Self {
        Self {
            files: Files::new(Buffer::new(store)),
            root: Mutex::new(root),
            wrote: Mutex::default(),
            handle: Handle::current(),
        }
    }

    /// What file tool `name` answers. Blocks.
    pub fn answer(&self, name: &str, arguments: &Value) -> Result<Answer, String> {
        let mut root = self.root.lock().unwrap_or_else(PoisonError::into_inner);
        let answer = answer(&self.files, &mut root, name, arguments, Reads::Script);
        let answer = self.handle.block_on(answer)?;
        if let Some(path) = &answer.wrote {
            let mut wrote = self.wrote.lock().unwrap_or_else(PoisonError::into_inner);
            wrote.insert(path.clone());
        }
        Ok(answer)
    }

    /// Stores what it wrote, and sets each file it wrote in `root`, which
    /// may have moved since the script started.
    pub async fn save(
        &self,
        files: &Files<TenantBlobs>,
        root: &mut Option<String>,
    ) -> Result<(), String> {
        let ours = self
            .root
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let wrote = std::mem::take(&mut *self.wrote.lock().unwrap_or_else(PoisonError::into_inner));
        if wrote.is_empty() {
            return Ok(());
        }
        self.files
            .store()
            .flush()
            .await
            .map_err(|error| error.to_string())?;
        for path in wrote {
            let entry = self.files.find(ours.as_deref(), &path).await;
            let entry = entry.map_err(|error| error.to_string())?;
            let Some(entry) = entry.filter(|entry| entry.kind == Kind::File) else {
                continue;
            };
            let set = files.set(root.as_deref(), &path, entry).await;
            *root = Some(set.map_err(|error| failed(&path, error))?);
        }
        Ok(())
    }
}
