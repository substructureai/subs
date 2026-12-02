use std::sync::Arc;

use actor_host::{Blobs, Executor, Run};
use async_trait::async_trait;
use serde_json::{Value, json};
use substructure::{Action, Close, Command, Outcome};

use crate::blob::Kind;
use crate::error::say;
use crate::{Message, Part, Tool};

/// The tool that reads a file only named in a message.
pub const READ_ATTACHMENT: &str = "read_attachment";

/// The most lines one read returns.
const MAX_LINES: usize = 2000;

pub fn read_attachment() -> Tool {
    Tool {
        name: READ_ATTACHMENT.into(),
        description: "Read lines of an attached file that is named but not shown.".into(),
        input_schema: json!({
            "type": "object",
            "properties": {
                "blob": {"type": "string", "description": "The file's blob hash."},
                "start_line": {"type": "integer", "minimum": 1},
                "end_line": {"type": "integer", "minimum": 1},
            },
            "required": ["blob"],
        }),
    }
}

/// `message` with each blob that is a text over `max_inline` bytes, or of a
/// type no model is sent, named in a text part instead.
pub fn attach(mut message: Message, max_inline: Option<u64>) -> Message {
    for part in &mut message.content {
        let Part::Blob { blob, name } = part else {
            continue;
        };
        let kind = Kind::of(&blob.mime);
        let over = kind == Some(Kind::Text) && max_inline.is_some_and(|max| blob.size > max);
        if kind.is_some() && !over {
            continue;
        }
        let name = name.as_deref().unwrap_or(&blob.hash);
        let (mime, size, hash) = (&blob.mime, blob.size, &blob.hash);
        let mut text = format!("File {name} ({mime}, {size} bytes, blob {hash}) is not shown.");
        if over {
            text += &format!(" Read it with {READ_ATTACHMENT}.");
        }
        *part = Part::Text { text };
    }
    message
}

/// Runs `blob` calls: `read_attachment` on the blobs.
pub struct BlobExecutor(Arc<dyn Blobs>);

impl BlobExecutor {
    pub fn new(blobs: Arc<dyn Blobs>) -> Self {
        Self(blobs)
    }

    /// Lines count from 1, and `end_line` is read.
    async fn read(&self, arguments: &Value) -> Result<String, String> {
        let hash = arguments["blob"]
            .as_str()
            .ok_or("blob is the file's hash")?;
        let found = self.0.get(hash).await.map_err(say)?;
        let (bytes, _) = found.ok_or_else(|| format!("no file has blob {hash}"))?;
        let text = String::from_utf8_lossy(&bytes);
        let lines: Vec<&str> = text.lines().collect();
        let total = lines.len();
        let line = |key: &str| arguments[key].as_u64().map(|line| line as usize);
        let start = line("start_line").unwrap_or(1).max(1);
        if start > total.max(1) {
            return Err(format!("the file has {total} lines"));
        }
        let asked = line("end_line").unwrap_or(total).min(total);
        let end = asked.min(start + MAX_LINES - 1).max(start - 1);
        let mut read = lines[start - 1..end].join("\n");
        if end < asked {
            read += &format!(
                "\n[lines {start}-{end} of {total}; one read is at most {MAX_LINES} lines]"
            );
        } else if (start, end) != (1, total) {
            read += &format!("\n[lines {start}-{end} of {total}]");
        }
        Ok(read)
    }
}

#[async_trait]
impl Executor for BlobExecutor {
    async fn run(&self, run: Run) -> Command {
        let (outcome, text) = match self.read(&run.body["arguments"]).await {
            Ok(text) => (Outcome::Ok, text),
            Err(reason) => (Outcome::Error, reason),
        };
        Command::Act(Action::Close(Close {
            body: Some(json!(text)),
            ..Close::new(run.call.id, outcome)
        }))
    }
}
