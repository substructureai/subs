use std::error::Error;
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

/// Bytes by their hash, stored once. What they are is said where they are
/// used.
#[async_trait]
pub trait Blobs: Send + Sync {
    async fn put(&self, bytes: Vec<u8>) -> Result<Blob, BlobError>;
    async fn get(&self, hash: &str) -> Result<Option<Vec<u8>>, BlobError>;
}

/// A stored blob. `hash` is its bytes' SHA-256, in hex.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Blob {
    pub hash: String,
    pub size: u64,
}

impl Blob {
    pub fn new(bytes: &[u8]) -> Result<Self, BlobError> {
        if bytes.len() > MAX_BLOB {
            return Err(BlobError::TooBig);
        }
        Ok(Self {
            hash: format!("{:x}", Sha256::digest(bytes)),
            size: bytes.len() as u64,
        })
    }
}

#[derive(Debug, Error)]
pub enum BlobError {
    #[error("a blob is at most 32 MB")]
    TooBig,
    #[error(transparent)]
    Store(Box<dyn Error + Send + Sync>),
}

impl From<StoreError> for BlobError {
    fn from(error: StoreError) -> Self {
        Self::Store(error.into())
    }
}

/// Blobs in the sessions' database, on a connection of their own: the
/// executors that use them are made before the host whose connection they
/// would share. It needs tokio's multi-thread runtime.
pub struct SqliteBlobs(Mutex<Database>);

impl SqliteBlobs {
    pub fn open(path: impl AsRef<Path>) -> Result<Self, StoreError> {
        Ok(Self(Mutex::new(Database::open(path)?)))
    }
}

#[async_trait]
impl Blobs for SqliteBlobs {
    async fn put(&self, bytes: Vec<u8>) -> Result<Blob, BlobError> {
        let blob = Blob::new(&bytes)?;
        let db = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        block_in_place(|| db.put_blob(&blob.hash, &bytes))?;
        Ok(blob)
    }

    async fn get(&self, hash: &str) -> Result<Option<Vec<u8>>, BlobError> {
        let db = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        Ok(block_in_place(|| db.blob(hash))?)
    }
}
