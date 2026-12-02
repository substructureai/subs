use std::borrow::Cow;
use std::collections::HashMap;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;

use crate::Error;

/// Blobs' bytes, by hash.
pub type Contents = HashMap<String, Vec<u8>>;

/// What a file is to a model.
#[derive(Clone, Copy, Debug, PartialEq)]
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

/// Whether `bytes` start as a file of type `mime` does. Text always does.
pub fn looks_like(mime: &str, bytes: &[u8]) -> bool {
    match essence(mime).as_str() {
        "image/png" => bytes.starts_with(b"\x89PNG\r\n\x1a\n"),
        "image/jpeg" => bytes.starts_with(b"\xff\xd8\xff"),
        "image/gif" => bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a"),
        "image/webp" => bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP"),
        "application/pdf" => bytes.starts_with(b"%PDF-"),
        _ => true,
    }
}

/// A file as a renderer sends it.
pub enum Inline {
    Image { mime: String, base64: String },
    Pdf { name: String, base64: String },
    Text { name: Option<String>, text: String },
}

/// Blob `hash`, as `mime`, with its bytes from `contents`.
pub fn inline(
    hash: &str,
    mime: &str,
    name: Option<&str>,
    contents: &Contents,
) -> Result<Inline, Error> {
    let kind = Kind::of(mime);
    let kind = kind.ok_or_else(|| Error::Unsendable(format!("a model can't be sent {mime}")))?;
    let bytes = contents.get(hash);
    let bytes = bytes.ok_or_else(|| unstored(hash))?;
    Ok(match kind {
        Kind::Image => Inline::Image {
            mime: essence(mime),
            base64: STANDARD.encode(bytes),
        },
        Kind::Pdf => Inline::Pdf {
            name: name.unwrap_or(hash).to_owned(),
            base64: STANDARD.encode(bytes),
        },
        Kind::Text if bytes.is_empty() => {
            return Err(Error::Unsendable(
                "a model can't be sent an empty file".into(),
            ));
        }
        Kind::Text => Inline::Text {
            name: name.map(str::to_owned),
            text: String::from_utf8_lossy(bytes).into_owned(),
        },
    })
}

/// A text part's text: `text`, or the text kept in blob `hash`.
pub fn text<'a>(
    text: &'a str,
    hash: Option<&str>,
    contents: &'a Contents,
) -> Result<Cow<'a, str>, Error> {
    let Some(hash) = hash else {
        return Ok(Cow::Borrowed(text));
    };
    let bytes = contents.get(hash);
    let bytes = bytes.ok_or_else(|| unstored(hash))?;
    Ok(String::from_utf8_lossy(bytes))
}

/// `image/png` of `Image/PNG; x=y`.
fn essence(mime: &str) -> String {
    let essence = mime.split(';').next().unwrap_or_default();
    essence.trim().to_ascii_lowercase()
}

pub fn unstored(hash: &str) -> Error {
    Error::Unsendable(format!("blob {hash} is not stored"))
}
