use actor_host::Blobs;
use serde_json::json;

use crate::blob::looks_like;
use crate::error::say;
use crate::{FILES, Kind, Message, Part, Tool};

/// The tool that reads a text file only named in a message.
pub const READ_ATTACHMENT: &str = "read_attachment";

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

/// `message` with each file's size read from `blobs`. A file `name` gives
/// text for is kept, not shown, and named by that text after it. Refused
/// if a file is not stored.
pub async fn attach(
    blobs: &dyn Blobs,
    message: Message,
    name: &(dyn Fn(&File) -> Option<String> + Sync),
) -> Result<Message, String> {
    let mut content = Vec::with_capacity(message.content.len());
    for mut part in message.content {
        let mut named = None;
        if let Part::Blob {
            hash,
            size,
            mime,
            name: file_name,
            shown,
        } = &mut part
        {
            let bytes = blobs.get(hash).await.map_err(say)?;
            let bytes = bytes.ok_or_else(|| format!("blob {hash} is not stored"))?;
            *size = bytes.len() as u64;
            let file = File {
                hash,
                mime,
                name: file_name.as_deref(),
                bytes: &bytes,
            };
            named = name(&file).map(|text| Part::Text { text });
            *shown = named.is_none();
        }
        content.push(part);
        content.extend(named);
    }
    Ok(Message { content, ..message })
}

/// The largest files the default worker sends whole, in bytes.
pub struct Rules {
    pub image: u64,
    pub pdf: u64,
    /// None sends any text whole.
    pub text: Option<u64>,
}

impl Rules {
    /// None to show `file` whole; otherwise the text that names it.
    pub fn name(&self, file: &File) -> Option<String> {
        let size = file.bytes.len() as u64;
        let shown = match file.kind() {
            Some(Kind::Image) => size <= self.image && file.looks_right(),
            Some(Kind::Pdf) => size <= self.pdf && file.looks_right(),
            Some(Kind::Text) => self.text.is_none_or(|max| size <= max),
            None => false,
        };
        if shown {
            return None;
        }
        let (name, mime, hash) = (file.name.unwrap_or(file.hash), file.mime, file.hash);
        let mut text = format!("File {name} ({mime}, {size} bytes) is not shown.");
        if file.kind() == Some(Kind::Text) {
            text += &format!(" Read it with {READ_ATTACHMENT}, blob {hash}.");
        }
        Some(text)
    }
}
