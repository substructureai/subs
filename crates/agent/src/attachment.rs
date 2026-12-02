use actor_host::Blobs;
use serde_json::json;

use crate::blob::looks_like;
use crate::error::say;
use crate::{FILES, Kind, Message, Part, Tool};

/// The tool that reads lines of a text file only named in a message, run
/// by the `files` executor. It reads `start_line` to `end_line`, from 1.
pub fn read_attachment() -> Tool {
    Tool {
        name: "read_attachment".into(),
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
        kind: FILES.into(),
        server: None,
    }
}

/// A file in a message, and its bytes as stored.
pub struct File<'a> {
    pub hash: &'a str,
    pub mime: &'a str,
    pub name: Option<&'a str>,
    pub bytes: &'a [u8],
}

impl File<'_> {
    pub fn kind(&self) -> Option<Kind> {
        Kind::of(self.mime)
    }

    /// Its bytes start as a file of its type does. Text always does.
    pub fn looks_right(&self) -> bool {
        looks_like(self.mime, self.bytes)
    }
}

/// `message` with each file's size read from `blobs`. A file `not_shown`
/// gives text for is kept, not shown, and named by that text after it.
/// Refused if a file is not stored.
pub async fn attach(
    blobs: &dyn Blobs,
    message: Message,
    not_shown: &(dyn Fn(&File) -> Option<String> + Sync),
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
            let file = File {
                hash,
                mime,
                name: name.as_deref(),
                bytes: &bytes,
            };
            named = not_shown(&file).map(|text| Part::Text { text });
            *shown = named.is_none();
        }
        content.push(part);
        content.extend(named);
    }
    Ok(Message { content, ..message })
}
