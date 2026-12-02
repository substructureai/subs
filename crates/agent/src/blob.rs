use std::collections::HashMap;

use actor_host::Blob;
use base64::Engine;
use base64::engine::general_purpose::STANDARD;

use crate::Error;

/// Blobs' bytes, by hash.
pub type Contents = HashMap<String, Vec<u8>>;

/// What a blob is to a model.
#[derive(PartialEq)]
pub enum Kind {
    Image,
    Pdf,
    Text,
}

impl Kind {
    /// None for a type no model is sent.
    pub fn of(mime: &str) -> Option<Self> {
        match essence(mime).as_str() {
            "image/png" | "image/jpeg" | "image/gif" | "image/webp" => Some(Self::Image),
            "application/pdf" => Some(Self::Pdf),
            "application/json" | "application/xml" | "application/yaml" | "application/x-yaml" => {
                Some(Self::Text)
            }
            mime if mime.starts_with("text/") => Some(Self::Text),
            _ => None,
        }
    }
}

/// A blob as a renderer sends it.
pub enum Inline {
    Image { mime: String, base64: String },
    Pdf { name: String, base64: String },
    Text(String),
}

/// `blob` with its bytes from `contents`.
pub fn inline(blob: &Blob, name: Option<&str>, contents: &Contents) -> Result<Inline, Error> {
    let kind = Kind::of(&blob.mime).ok_or_else(|| Error::Unsendable(blob.mime.clone()))?;
    let bytes = contents.get(&blob.hash);
    let bytes = bytes.ok_or_else(|| Error::Unstored(blob.hash.clone()))?;
    let name = name.unwrap_or(&blob.hash);
    Ok(match kind {
        Kind::Image => Inline::Image {
            mime: essence(&blob.mime),
            base64: STANDARD.encode(bytes),
        },
        Kind::Pdf => Inline::Pdf {
            name: name.to_owned(),
            base64: STANDARD.encode(bytes),
        },
        Kind::Text => Inline::Text(format!("File {name}:\n{}", String::from_utf8_lossy(bytes))),
    })
}

/// `image/png` of `Image/PNG; x=y`.
fn essence(mime: &str) -> String {
    let essence = mime.split(';').next().unwrap_or_default();
    essence.trim().to_ascii_lowercase()
}
