use std::sync::Arc;

use actor_host::{Blobs, Executor, Run};
use async_trait::async_trait;
use serde_json::{Value, json};
use substructure::{Action, Close, Command, Outcome};

use crate::error::say;
use crate::model::path;
use crate::{Kind, Part, close_with_parts};

/// Runs file tools.
pub const FILES: &str = "files";

/// Runs `files` calls, each on a file its path holds, by the tool's name:
/// so far only `read_attachment`. A result is the text read, put in
/// `blobs` if it is over `max_text_part` bytes, and which part of the file
/// it is as the close's attributes, for the worker to write as it likes.
pub struct FilesExecutor {
    blobs: Arc<dyn Blobs>,
    max_text_part: u64,
}

impl FilesExecutor {
    pub fn new(blobs: Arc<dyn Blobs>, max_text_part: u64) -> Self {
        Self {
            blobs,
            max_text_part,
        }
    }

    async fn run_tool(&self, run: &Run) -> Result<(String, Value), String> {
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
            Part::Blob { hash: h, mime, .. } if h == hash => Some(mime.as_str()),
            Part::Text { blob: Some(h), .. } if h == hash => Some("text/plain"),
            _ => None,
        });
        let mime = mime.ok_or_else(|| format!("no file here has blob {hash}"))?;
        let bytes = self.blobs.get(hash).await.map_err(say)?;
        let bytes = bytes.ok_or_else(|| format!("blob {hash} is not stored"))?;
        tool(arguments, mime, &bytes)
    }
}

/// Lines `start_line` to `end_line` of a text file, counted from 1, and
/// `{from, to, total}`. The end is the file's unless given.
fn read_lines(arguments: &Value, mime: &str, bytes: &[u8]) -> Result<(String, Value), String> {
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
    let range = json!({"from": from, "to": to, "total": total});
    Ok((read.join("\n"), range))
}

#[async_trait]
impl Executor for FilesExecutor {
    async fn run(&self, run: Run) -> Command {
        let (id, blobs) = (run.call.id.clone(), &*self.blobs);
        let close = match self.run_tool(&run).await {
            Ok((text, range)) => {
                let parts = vec![Part::text(text)];
                let close = close_with_parts(blobs, self.max_text_part, id, Outcome::Ok, parts);
                Close {
                    attributes: Some(range),
                    ..close.await
                }
            }
            Err(reason) => Close {
                body: Some(json!(reason)),
                ..Close::new(id, Outcome::Error)
            },
        };
        Command::Act(Action::Close(close))
    }
}
