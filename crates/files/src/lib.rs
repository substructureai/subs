//! Files as content-addressed trees.
//!
//! A file is a blob: bytes named by their SHA-256. A directory is a blob
//! too, its entries as JSON lines sorted by name. So one hash, a root,
//! names a whole tree, and a change makes a new root that shares every
//! blob it did not change. Blobs live in any [`Store`]. A root of `None`
//! is the empty tree.

#![cfg_attr(
    not(test),
    deny(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        clippy::unreachable,
        clippy::todo,
        clippy::unimplemented
    )
)]

mod grep;
mod text;
mod tree;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub use grep::{Corpus, Doc, Found, Grep, Show};
pub use text::{Slice, as_text, count_lines, replace, slice};
pub use tree::{Difference, Files, Memory, clean, entries, glob};

/// Where blobs are kept, by their [`hash`].
#[async_trait]
pub trait Store: Send + Sync {
    async fn get(&self, hash: &str) -> Result<Option<Vec<u8>>, Error>;
    async fn put(&self, bytes: Vec<u8>) -> Result<(), Error>;

    async fn put_all(&self, blobs: Vec<Vec<u8>>) -> Result<(), Error> {
        for bytes in blobs {
            self.put(bytes).await?;
        }
        Ok(())
    }
}

/// The name of `bytes`: their SHA-256, in hex.
pub fn hash(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    File,
    Dir,
}

/// A line of a directory blob.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    pub name: String,
    pub kind: Kind,
    pub hash: String,
    /// A file's bytes.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub size: u64,
    /// A text file's lines: see [`count_lines`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lines: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mime: Option<String>,
}

impl Entry {
    /// File `bytes`, text if [`as_text`] says so.
    pub fn file(name: &str, bytes: &[u8], mime: Option<String>) -> Self {
        Self {
            name: name.to_owned(),
            kind: Kind::File,
            hash: hash(bytes),
            size: bytes.len() as u64,
            lines: as_text(bytes).map(count_lines),
            mime,
        }
    }

    pub fn dir(name: &str, hash: String) -> Self {
        Self {
            name: name.to_owned(),
            kind: Kind::Dir,
            hash,
            size: 0,
            lines: None,
            mime: None,
        }
    }

    pub fn is_text(&self) -> bool {
        self.lines.is_some()
    }

    /// It at `path`: `path (mime, size bytes, lines lines)`, or for a
    /// directory, `path/`.
    pub fn described(&self, path: &str) -> String {
        if self.kind == Kind::Dir {
            return format!("{path}/");
        }
        let mut about: Vec<String> = self.mime.iter().cloned().collect();
        about.push(format!("{} bytes", self.size));
        match self.lines {
            Some(1) => about.push("1 line".into()),
            Some(lines) => about.push(format!("{lines} lines")),
            None => {}
        }
        format!("{path} ({})", about.join(", "))
    }
}

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum Error {
    #[error("{0} does not exist")]
    NotFound(String),
    #[error("{0} is a directory")]
    IsDir(String),
    #[error("{0} is a file, not a directory")]
    NotDir(String),
    #[error("{0} is not text")]
    NotText(String),
    #[error("{0:?} is not a path in the tree")]
    BadPath(String),
    #[error("{0:?} is not a glob: {1}")]
    BadGlob(String, String),
    #[error("there are no text files at {0}")]
    NoText(String),
    #[error("the pattern is not valid: {0}")]
    BadPattern(String),
    #[error("the file has {0} lines")]
    PastEnd(u64),
    #[error("line {1} is before line {0}")]
    Backwards(u64, u64),
    #[error("the text to replace is empty")]
    EmptyOld,
    #[error("the text to replace is not in the file")]
    NoMatch,
    #[error("the text to replace is in the file {0} times")]
    Matches(usize),
    #[error("blob {0} is not stored")]
    Missing(String),
    #[error("blob {0} is not a directory: {1}")]
    Corrupt(String, String),
    #[error("{0}")]
    Store(String),
}

fn is_zero(value: &u64) -> bool {
    *value == 0
}
