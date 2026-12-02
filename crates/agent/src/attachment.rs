use std::sync::Arc;

use actor_host::{Blobs, Executor, Run};
use async_trait::async_trait;
use serde_json::json;
use substructure::{Action, Close, Command, Outcome};

use crate::blob::{Kind, looks_like};
use crate::error::say;
use crate::model::path;
use crate::{Message, Part, Tool};

/// The tool that reads a text file only named in a message.
pub const READ_ATTACHMENT: &str = "read_attachment";

/// The most lines one read returns.
const MAX_LINES: usize = 2000;

/// The largest files a model is sent whole, in bytes.
pub struct Limits {
    pub image: u64,
    pub pdf: u64,
    /// None sends any text whole.
    pub text: Option<u64>,
}

pub fn read_attachment() -> Tool {
    Tool {
        name: READ_ATTACHMENT.into(),
        description: "Read lines of an attached text file that is named but not shown.".into(),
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

/// `message` with each file's size read from `blobs`, and each file a model
/// is not sent whole kept, not shown, and named in a text part after it.
/// Refused if a file is not stored.
pub async fn attach(
    blobs: &dyn Blobs,
    message: Message,
    limits: &Limits,
) -> Result<Message, String> {
    let mut content = Vec::with_capacity(message.content.len());
    for mut part in message.content {
        let mut named = None;
        if let Part::Blob {
            hash,
            size,
            mime,
            name,
            shown,
        } = &mut part
        {
            let bytes = blobs.get(hash).await.map_err(say)?;
            let bytes = bytes.ok_or_else(|| format!("blob {hash} is not stored"))?;
            *size = bytes.len() as u64;
            *shown = match Kind::of(mime) {
                Some(Kind::Image) => *size <= limits.image && looks_like(mime, &bytes),
                Some(Kind::Pdf) => *size <= limits.pdf && looks_like(mime, &bytes),
                Some(Kind::Text) => limits.text.is_none_or(|max| *size <= max),
                None => false,
            };
            if !*shown {
                let name = name.as_deref().unwrap_or(hash);
                let mut text = format!("File {name} ({mime}, {size} bytes) is not shown.");
                if Kind::of(mime) == Some(Kind::Text) {
                    text += &format!(" Read it with {READ_ATTACHMENT}, blob {hash}.");
                }
                named = Some(Part::Text { text });
            }
        }
        content.push(part);
        content.extend(named);
    }
    Ok(Message { content, ..message })
}

/// Whether `path` holds blob `hash` as a text file.
fn names_text(path: &[Message], hash: &str) -> bool {
    let parts = path.iter().flat_map(|message| &message.content);
    parts.into_iter().any(|part| {
        matches!(part, Part::Blob { hash: h, mime, .. } if h == hash && Kind::of(mime) == Some(Kind::Text))
    })
}

/// Runs `blob` calls: `read_attachment` on a text file the path names.
pub struct BlobExecutor(Arc<dyn Blobs>);

impl BlobExecutor {
    pub fn new(blobs: Arc<dyn Blobs>) -> Self {
        Self(blobs)
    }

    /// Lines count from 1, and `end_line` is read.
    async fn read(&self, run: &Run) -> Result<String, String> {
        let arguments = &run.body["arguments"];
        let hash = arguments["blob"]
            .as_str()
            .ok_or("blob is the file's hash")?;
        if !names_text(&path(run)?, hash) {
            return Err(format!("no text file here has blob {hash}"));
        }
        let line = |key: &str| arguments[key].as_u64().map(|line| line as usize);
        let (start, asked) = (line("start_line").unwrap_or(1).max(1), line("end_line"));
        if asked.is_some_and(|end| start > end) {
            return Err("start_line is after end_line".into());
        }
        let bytes = self.0.get(hash).await.map_err(say)?;
        let bytes = bytes.ok_or_else(|| format!("blob {hash} is not stored"))?;
        let text = String::from_utf8_lossy(&bytes);
        let lines: Vec<&str> = text.lines().collect();
        let total = lines.len();
        if start > total.max(1) {
            return Err(format!("the file has {total} lines"));
        }
        let asked = asked.unwrap_or(total).min(total);
        let end = asked.min(start + MAX_LINES - 1);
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
        let (outcome, text) = match self.read(&run).await {
            Ok(text) => (Outcome::Ok, text),
            Err(reason) => (Outcome::Error, reason),
        };
        Command::Act(Action::Close(Close {
            body: Some(json!(text)),
            ..Close::new(run.call.id, outcome)
        }))
    }
}
