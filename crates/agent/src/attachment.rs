use substructure_files::{Entry, Files, Store};

use crate::blob::essence;
use crate::files::TenantBlobs;
use crate::{Config, Message, Part, Role, prompts};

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

/// `message` with each of its files added to the files at `root`: a
/// user's to `config`'s `attachments_dir`, and any other's to its
/// `results_dir`, by its name, or else as `called`. Each is followed by the
/// text that says where it is; one `config` does not show is kept, not
/// shown, and that text says what it is. A result's text that `config`
/// does not send whole is kept the same way, as `called.txt`. Refused if
/// a file is not stored.
pub async fn attach(
    files: &Files<TenantBlobs>,
    root: &mut Option<String>,
    message: Message,
    config: &Config,
    called: &str,
) -> Result<Message, String> {
    let users = message.role == Role::User && message.call_id.is_none();
    let (dir, limit) = match users {
        true => (&config.attachments_dir, config.attachment_limit()),
        false => (&config.results_dir, config.result_limit()),
    };
    let mut add = async |bytes: Vec<u8>, mime: &str, name: &str| {
        let entry = Entry::file(name, &bytes, Some(mime.to_owned()));
        let added = files.add(root.as_deref(), dir, name, bytes, entry.mime.clone());
        let (new, path) = added.await.map_err(|error| error.to_string())?;
        *root = Some(new);
        Ok::<_, String>((path, entry))
    };
    let mut content = Vec::with_capacity(message.content.len());
    for part in message.content {
        match part {
            Part::Blob {
                hash, mime, name, ..
            } => {
                let bytes = stored(files, &hash).await?;
                let file = File {
                    hash: &hash,
                    mime: &mime,
                    name: name.as_deref(),
                    bytes: &bytes,
                };
                let shown = config.shows(&file, limit);
                let named = file_name(name.as_deref(), &mime, called);
                let (path, entry) = add(bytes, &mime, &named).await?;
                let note = match shown {
                    true => prompts::attached(&path),
                    false => prompts::not_shown(&path, &entry),
                };
                content.push(Part::Blob {
                    size: entry.size,
                    shown,
                    hash,
                    mime,
                    name,
                });
                content.push(Part::text(note));
            }
            Part::Text { text, blob, .. } if !users && (!text.is_empty() || blob.is_some()) => {
                let bytes = match &blob {
                    Some(hash) => stored(files, hash).await?,
                    None => text.clone().into_bytes(),
                };
                let size = bytes.len() as u64;
                if limit.is_none_or(|max| size <= max) {
                    content.push(match blob {
                        Some(hash) => Part::Text {
                            text,
                            blob: Some(hash),
                            size,
                            shown: true,
                        },
                        None => Part::text(text),
                    });
                    continue;
                }
                let hash = substructure_files::hash(&bytes);
                let named = format!("{}.txt", safe(called));
                let (path, entry) = add(bytes, "text/plain", &named).await?;
                content.push(Part::Text {
                    text: String::new(),
                    blob: Some(hash),
                    size,
                    shown: false,
                });
                content.push(Part::text(prompts::not_shown(&path, &entry)));
            }
            part => content.push(part),
        }
    }
    Ok(Message { content, ..message })
}

async fn stored(files: &Files<TenantBlobs>, hash: &str) -> Result<Vec<u8>, String> {
    let bytes = files
        .store()
        .get(hash)
        .await
        .map_err(|error| error.to_string())?;
    bytes.ok_or_else(|| format!("blob {hash} is not stored"))
}

/// A file's name in a directory: its own, but its directories, or else
/// `called` with its type's extension.
fn file_name(name: Option<&str>, mime: &str, called: &str) -> String {
    let own = name.and_then(|name| name.rsplit(['/', '\\']).next());
    let own = own.filter(|name| !matches!(*name, "" | "." | ".."));
    own.map(str::to_owned)
        .unwrap_or_else(|| format!("{}{}", safe(called), extension(mime)))
}

/// `name` with no path separators.
fn safe(name: &str) -> String {
    let name = name.replace(['/', '\\'], "_");
    match name.as_str() {
        "" | "." | ".." => "file".into(),
        _ => name,
    }
}

fn extension(mime: &str) -> &'static str {
    match essence(mime).as_str() {
        "image/png" => ".png",
        "image/jpeg" => ".jpg",
        "image/gif" => ".gif",
        "image/webp" => ".webp",
        "application/pdf" => ".pdf",
        "application/json" => ".json",
        "text/csv" => ".csv",
        "text/markdown" => ".md",
        "text/html" => ".html",
        "text/plain" => ".txt",
        _ => "",
    }
}
