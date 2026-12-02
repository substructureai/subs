use std::path::Path;
use std::sync::{Mutex, PoisonError};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;
use tokio::task::block_in_place;

use crate::{Database, StoreError};

/// The largest blob, in bytes.
pub const MAX_BLOB: usize = 32 * 1024 * 1024;

/// Content by its hash. Equal bytes are stored once.
#[async_trait]
pub trait Blobs: Send + Sync {
    async fn put(&self, bytes: Vec<u8>, mime: &str) -> Result<Blob, BlobError>;
    async fn get(&self, hash: &str) -> Result<Option<(Vec<u8>, String)>, BlobError>;
}

/// A stored blob. `hash` is its bytes' SHA-256, in hex.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Blob {
    pub hash: String,
    pub mime: String,
    pub size: u64,
}

impl Blob {
    pub fn new(bytes: &[u8], mime: &str) -> Result<Self, BlobError> {
        if bytes.len() > MAX_BLOB {
            return Err(BlobError::TooBig);
        }
        Ok(Self {
            hash: format!("{:x}", Sha256::digest(bytes)),
            mime: mime.to_owned(),
            size: bytes.len() as u64,
        })
    }
}

#[derive(Debug, Error)]
pub enum BlobError {
    #[error("a blob is at most 32 MB")]
    TooBig,
    #[error("{0}")]
    Store(String),
}

impl From<StoreError> for BlobError {
    fn from(error: StoreError) -> Self {
        Self::Store(error.to_string())
    }
}

/// Blobs in the sessions' database. It needs tokio's multi-thread runtime.
pub struct SqliteBlobs(Mutex<Database>);

impl SqliteBlobs {
    pub fn open(path: impl AsRef<Path>) -> Result<Self, StoreError> {
        Ok(Self(Mutex::new(Database::open(path)?)))
    }
}

#[async_trait]
impl Blobs for SqliteBlobs {
    /// A blob already stored keeps its first type.
    async fn put(&self, bytes: Vec<u8>, mime: &str) -> Result<Blob, BlobError> {
        let blob = Blob::new(&bytes, mime)?;
        let db = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        block_in_place(|| db.put_blob(&blob, &bytes))?;
        Ok(blob)
    }

    async fn get(&self, hash: &str) -> Result<Option<(Vec<u8>, String)>, BlobError> {
        let db = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        Ok(block_in_place(|| db.blob(hash))?)
    }
}
