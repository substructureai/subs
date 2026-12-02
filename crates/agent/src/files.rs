use std::sync::Arc;

use actor_host::{Blobs, Executor, Run};
use async_trait::async_trait;
use serde_json::{Value, json};
use substructure::{Action, Close, Command, Outcome};

use crate::error::say;
use crate::model::path;
use crate::{Kind, Part, READ_ATTACHMENT};

/// Runs file tools.
pub const FILES: &str = "files";

/// The most lines one read returns.
const MAX_LINES: usize = 2000;

/// Runs `files` calls, each on a file its path holds, by the tool's name:
/// `read_attachment`, lines of a text file.
pub struct FilesExecutor(Arc<dyn Blobs>);

impl FilesExecutor {
    pub fn new(blobs: Arc<dyn Blobs>) -> Self {
        Self(blobs)
    }

    async fn run_tool(&self, run: &Run) -> Result<String, String> {
        let name = run.body["name"].as_str().unwrap_or_default();
        let tool = match name {
            READ_ATTACHMENT => read_lines,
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

/// Lines count from 1, and `end_line` is read.
fn read_lines(arguments: &Value, mime: &str, bytes: &[u8]) -> Result<String, String> {
    if Kind::of(mime) != Some(Kind::Text) {
        return Err(format!("the file is {mime}, not text"));
    }
    let line = |key: &str| arguments[key].as_u64().map(|line| line as usize);
    let (start, asked) = (line("start_line").unwrap_or(1).max(1), line("end_line"));
    if asked.is_some_and(|end| start > end) {
        return Err("start_line is after end_line".into());
    }
    let text = String::from_utf8_lossy(bytes);
    let lines: Vec<&str> = text.lines().collect();
    let total = lines.len();
    if start > total.max(1) {
        return Err(format!("the file has {total} lines"));
    }
    let asked = asked.unwrap_or(total).min(total);
    let end = asked.min(start + MAX_LINES - 1);
    let mut read = lines[start - 1..end].join("\n");
    if end < asked {
        read +=
            &format!("\n[lines {start}-{end} of {total}; one read is at most {MAX_LINES} lines]");
    } else if (start, end) != (1, total) {
        read += &format!("\n[lines {start}-{end} of {total}]");
    }
    Ok(read)
}

#[async_trait]
impl Executor for FilesExecutor {
    async fn run(&self, run: Run) -> Command {
        let (outcome, text) = match self.run_tool(&run).await {
            Ok(text) => (Outcome::Ok, text),
            Err(reason) => (Outcome::Error, reason),
        };
        Command::Act(Action::Close(Close {
            body: Some(json!(text)),
            ..Close::new(run.call.id, outcome)
        }))
    }
}
