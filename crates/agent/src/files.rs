use std::sync::Arc;

use actor_host::{Blobs, Executor, Run};
use async_trait::async_trait;
use serde_json::{Value, json};
use substructure::{Action, Close, Command, Outcome};

use crate::error::say;
use crate::model::path;
use crate::{Kind, Part};

/// Runs file tools.
pub const FILES: &str = "files";

/// Runs `files` calls, each on a file its path holds, by the tool's name:
/// so far only `read_attachment`. A result is data, for the worker to
/// write as it likes.
pub struct FilesExecutor(Arc<dyn Blobs>);

impl FilesExecutor {
    pub fn new(blobs: Arc<dyn Blobs>) -> Self {
        Self(blobs)
    }

    async fn run_tool(&self, run: &Run) -> Result<Value, String> {
        let name = run.body["name"].as_str().unwrap_or_default();
        let tool = match name {
            "read_attachment" => read_lines,
            _ => return Err(format!("no file tool is named {name}")),
        };
        let arguments = &run.body["arguments"];
        let hash = arguments["blob"]
            .as_str()
            .ok_or("blob is the file's hash")?;
        let path = path(run)?;
        let parts = path.iter().flat_map(|message| &message.content);
        let mime = parts.into_iter().find_map(|part| match part {
            Part::Blob { hash: h, mime, .. } if h == hash => Some(mime),
            _ => None,
        });
        let mime = mime.ok_or_else(|| format!("no file here has blob {hash}"))?;
        let bytes = self.0.get(hash).await.map_err(say)?;
        let bytes = bytes.ok_or_else(|| format!("blob {hash} is not stored"))?;
        tool(arguments, mime, &bytes)
    }
}

/// Lines `start_line` to `end_line` of a text file, counted from 1, as
/// `{lines, from, to, total}`. The end is the file's unless given.
fn read_lines(arguments: &Value, mime: &str, bytes: &[u8]) -> Result<Value, String> {
    if Kind::of(mime) != Some(Kind::Text) {
        return Err(format!("the file is {mime}, not text"));
    }
    let text = String::from_utf8_lossy(bytes);
    let lines: Vec<&str> = text.lines().collect();
    let total = lines.len();
    let line = |key: &str| arguments[key].as_u64().map(|line| line as usize);
    let from = line("start_line").unwrap_or(1).max(1);
    let to = line("end_line").unwrap_or(total).min(total);
    if from > total.max(1) {
        return Err(format!("the file has {total} lines"));
    }
    if from > to.max(1) {
        return Err("start_line is after end_line".into());
    }
    let read = lines.get(from - 1..to).unwrap_or_default();
    Ok(json!({"lines": read, "from": from, "to": to, "total": total}))
}

#[async_trait]
impl Executor for FilesExecutor {
    async fn run(&self, run: Run) -> Command {
        let (outcome, body) = match self.run_tool(&run).await {
            Ok(read) => (Outcome::Ok, read),
            Err(reason) => (Outcome::Error, json!(reason)),
        };
        Command::Act(Action::Close(Close {
            body: Some(body),
            ..Close::new(run.call.id, outcome)
        }))
    }
}
