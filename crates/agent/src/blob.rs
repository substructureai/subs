use std::borrow::Cow;
use std::collections::HashMap;

use actor_host::Blobs;
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use serde_json::Value;

use crate::error::say;
use crate::{Error, Part, Provider};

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

/// A part as a renderer sends it, with the bytes of text and files.
pub enum Sent<'a> {
    Text(Cow<'a, str>),
    Image {
        mime: String,
        base64: String,
    },
    Pdf {
        name: Option<&'a str>,
        base64: String,
    },
    /// A text file.
    Document {
        name: Option<&'a str>,
        text: Cow<'a, str>,
    },
    ToolCall {
        id: &'a str,
        name: &'a str,
        arguments: &'a str,
    },
    Reasoning {
        provider: Provider,
        block: &'a Value,
        binding: Option<&'a str>,
    },
    ToolReference(&'a str),
}

/// The parts of `content` a model is shown, with their bytes from
/// `contents`.
pub fn sent<'a>(content: &'a [Part], contents: &'a Contents) -> Result<Vec<Sent<'a>>, Error> {
    let bytes = |hash: &str| {
        let unstored = || Error::Failed(format!("blob {hash} is not stored"));
        contents.get(hash).ok_or_else(unstored)
    };
    let parts = content.iter().filter(|part| shown(part));
    parts
        .map(|part| match part {
            Part::Text {
                text, blob: None, ..
            } => Ok(Sent::Text(Cow::Borrowed(text))),
            Part::Text {
                blob: Some(hash), ..
            } => Ok(Sent::Text(String::from_utf8_lossy(bytes(hash)?))),
            Part::Blob {
                hash, mime, name, ..
            } => file(bytes(hash)?, mime, name.as_deref()),
            Part::ToolCall {
                id,
                name,
                arguments,
            } => Ok(Sent::ToolCall {
                id,
                name,
                arguments,
            }),
            Part::Reasoning {
                provider,
                block,
                binding,
            } => Ok(Sent::Reasoning {
                provider: *provider,
                block,
                binding: binding.as_deref(),
            }),
            Part::ToolReference { name } => Ok(Sent::ToolReference(name)),
        })
        .collect()
}

fn file<'a>(bytes: &'a [u8], mime: &str, name: Option<&'a str>) -> Result<Sent<'a>, Error> {
    let unsendable = |what: &str| Error::Failed(format!("a model can't be sent {what}"));
    Ok(match Kind::of(mime).ok_or_else(|| unsendable(mime))? {
        Kind::Image => Sent::Image {
            mime: essence(mime),
            base64: STANDARD.encode(bytes),
        },
        Kind::Pdf => Sent::Pdf {
            name,
            base64: STANDARD.encode(bytes),
        },
        Kind::Text if bytes.is_empty() => return Err(unsendable("an empty file")),
        Kind::Text => Sent::Document {
            name,
            text: String::from_utf8_lossy(bytes),
        },
    })
}

/// The text a tool reference is sent as where it can't be one.
pub fn found(name: &str) -> String {
    format!("Found tool {name}.")
}

/// Sent to the model: any part but text or a file not shown.
pub fn shown(part: &Part) -> bool {
    !matches!(
        part,
        Part::Text { shown: false, .. } | Part::Blob { shown: false, .. }
    )
}

/// `image/png` of `Image/PNG; x=y`.
pub fn essence(mime: &str) -> String {
    let essence = mime.split(';').next().unwrap_or_default();
    essence.trim().to_ascii_lowercase()
}

/// Blob `hash`'s bytes, or why there are none.
pub async fn stored(blobs: &dyn Blobs, hash: &str) -> Result<Vec<u8>, String> {
    let bytes = blobs.get(hash).await.map_err(say)?;
    bytes.ok_or_else(|| format!("blob {hash} is not stored"))
}
