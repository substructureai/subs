use serde_json::json;
use substructure_host::{Blob, Blobs};

use crate::blob::{essence, stored};
use crate::error::say;
use crate::{FILES, Part, Tool};

/// The tool that reads lines of a text file only named in a message, run
/// by the `files` executor. It reads `start_line` to `end_line`, from 1.
pub fn read_attachment() -> Tool {
    let description = "Read lines of an attached text file that is named but not shown.";
    let schema = json!({
        "type": "object",
        "properties": {
            "blob": {"type": "string", "description": "The file's blob hash."},
            "start_line": {"type": "integer", "minimum": 1},
            "end_line": {"type": "integer", "minimum": 1},
        },
        "required": ["blob"],
    });
    Tool::new("read_attachment", description, schema, FILES)
}

/// A file in a message, and its bytes as stored.
pub struct File<'a> {
    pub hash: &'a str,
    pub mime: &'a str,
    pub name: Option<&'a str>,
    pub bytes: &'a [u8],
}

impl File<'_> {
    /// Its bytes start as a file of its type does. Text always does.
    pub fn looks_right(&self) -> bool {
        let bytes = self.bytes;
        match essence(self.mime).as_str() {
            "image/png" => bytes.starts_with(b"\x89PNG\r\n\x1a\n"),
            "image/jpeg" => bytes.starts_with(b"\xff\xd8\xff"),
            "image/gif" => bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a"),
            "image/webp" => bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP"),
            "application/pdf" => bytes.starts_with(b"%PDF-"),
            _ => true,
        }
    }
}

/// File `hash` with its size as stored, shown unless `not_shown` names
/// it, and then the text that names it.
pub async fn file(
    blobs: &dyn Blobs,
    tenant: &str,
    hash: String,
    mime: String,
    name: Option<String>,
    not_shown: &mut impl FnMut(&File) -> Option<String>,
) -> Result<(Part, Option<Part>), String> {
    let bytes = stored(blobs, tenant, &hash).await?;
    let file = File {
        hash: &hash,
        mime: &mime,
        name: name.as_deref(),
        bytes: &bytes,
    };
    let named = not_shown(&file);
    let part = Part::Blob {
        size: bytes.len() as u64,
        shown: named.is_none(),
        hash,
        mime,
        name,
    };
    Ok((part, named.map(Part::text)))
}

/// A tool's output text, inline or kept in blob `kept`, judged as a
/// `text/plain` file: shown unless `not_shown` names it, and then kept in
/// `blobs` and followed by the text that names it.
pub async fn output(
    blobs: &dyn Blobs,
    tenant: &str,
    text: String,
    kept: Option<String>,
    not_shown: &mut impl FnMut(&File) -> Option<String>,
) -> Result<(Part, Option<Part>), String> {
    let read = match &kept {
        Some(hash) => Some(stored(blobs, tenant, hash).await?),
        None => None,
    };
    let bytes = read.as_deref().unwrap_or(text.as_bytes());
    let hash = kept.clone().unwrap_or_else(|| Blob::new(bytes).hash);
    let file = File {
        hash: &hash,
        mime: "text/plain",
        name: None,
        bytes,
    };
    let named = not_shown(&file);
    let size = bytes.len() as u64;
    if kept.is_none() {
        if named.is_none() {
            return Ok((Part::text(text), None));
        }
        blobs.put(tenant, text.into_bytes()).await.map_err(say)?;
    }
    let part = Part::Text {
        text: String::new(),
        blob: Some(hash),
        size,
        shown: named.is_none(),
    };
    Ok((part, named.map(Part::text)))
}
