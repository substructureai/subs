use serde_json::{Value, json};
use substructure_files::Entry;
use substructure_host::Blobs;

use crate::blob::{essence, stored};
use crate::error::say;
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

/// `message` as the model gets it once its files, kept in `tenant`'s
/// `blobs`, are saved at `at`, and what to save, as `file_save` takes it: a
/// user's in `config`'s `attachments_dir`, and any other's in its
/// `results_dir`, each by its name, or else as `called`. Each is followed
/// by the text that says where it is; one `config` does not show is kept,
/// not shown, and that text says what it is. A result's text that `config`
/// does not send whole is kept the same way, as `called.txt`. A file
/// already not shown is the person's, and stays as it is. Refused if a file
/// is not stored.
pub async fn attach(
    (blobs, tenant): (&dyn Blobs, &str),
    message: Message,
    config: &Config,
    called: &str,
    at: &str,
) -> Result<(Message, Vec<Value>), String> {
    let users = message.role == Role::User && message.call_id.is_none();
    let (dir, limit) = match users {
        true => (&config.attachments_dir, config.attachment_limit()),
        false => (&config.results_dir, config.result_limit()),
    };
    let mut files = Files {
        dir,
        names: Vec::new(),
        saved: Vec::new(),
    };
    let mut content = Vec::with_capacity(message.content.len());
    for part in message.content {
        match part {
            Part::Blob {
                hash,
                mime,
                name,
                shown: true,
                ..
            } => {
                let bytes = stored(blobs, tenant, &hash).await?;
                let file = File {
                    hash: &hash,
                    mime: &mime,
                    name: name.as_deref(),
                    bytes: &bytes,
                };
                let shown = config.shows(&file, limit);
                let why = config.refuses(&file);
                let named = file_name(name.as_deref(), &mime, called);
                let entry = Entry::file(&named, &bytes, Some(mime.clone()));
                let path = files.save(&named, &hash, &mime);
                content.push(Part::Blob {
                    size: entry.size,
                    shown,
                    hash,
                    mime,
                    name,
                });
                content.push(Part::text(match shown {
                    true => prompts::attached(&path, at),
                    false => prompts::not_shown(&path, &entry, at, why.as_deref()),
                }));
            }
            Part::Text {
                text,
                blob,
                shown: true,
                ..
            } if !users && (!text.is_empty() || blob.is_some()) => {
                let bytes = match &blob {
                    Some(hash) => stored(blobs, tenant, hash).await?,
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
                let named = format!("{}.txt", safe(called));
                let mime = "text/plain";
                let entry = Entry::file(&named, &bytes, Some(mime.to_owned()));
                let hash = match blob {
                    Some(hash) => hash,
                    None => blobs.put(tenant, bytes).await.map_err(say)?.hash,
                };
                let path = files.save(&named, &hash, mime);
                content.push(Part::Text {
                    text: String::new(),
                    blob: Some(hash),
                    size,
                    shown: false,
                });
                content.push(Part::text(prompts::not_shown(&path, &entry, at, None)));
            }
            part => content.push(part),
        }
    }
    Ok((Message { content, ..message }, files.saved))
}

/// The files of one message to save in `dir`.
struct Files<'a> {
    dir: &'a str,
    names: Vec<String>,
    saved: Vec<Value>,
}

impl Files<'_> {
    /// Adds a file, as `name` or, if one before has it, as `name-2`. Its
    /// path.
    fn save(&mut self, name: &str, blob: &str, mime: &str) -> String {
        let (stem, extension) = match name.rfind('.').filter(|at| *at > 0) {
            Some(at) => name.split_at(at),
            None => (name, ""),
        };
        let mut free = name.to_owned();
        let mut n = 2;
        while self.names.contains(&free) {
            free = format!("{stem}-{n}{extension}");
            n += 1;
        }
        let path = match self.dir.trim_matches('/') {
            "" => free.clone(),
            dir => format!("{dir}/{free}"),
        };
        self.names.push(free);
        self.saved
            .push(json!({ "path": path, "blob": blob, "mime": mime }));
        path
    }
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
