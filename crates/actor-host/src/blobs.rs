use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;
use tokio::runtime::Handle;

use crate::store::blocking;
use crate::{Database, StoreError};

/// Bytes by their hash, stored once for each tenant, which reads only its
/// own. What they are is said where they are used.
#[async_trait]
pub trait Blobs: Send + Sync {
    async fn put(&self, tenant: &str, bytes: Vec<u8>) -> Result<Blob, BlobError>;
    async fn get(&self, tenant: &str, hash: &str) -> Result<Option<Vec<u8>>, BlobError>;
}

/// A stored blob. `hash` is its bytes' SHA-256, in hex.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Blob {
    pub hash: String,
    pub size: u64,
}

impl Blob {
    pub fn new(bytes: &[u8]) -> Self {
        Self {
            hash: format!("{:x}", Sha256::digest(bytes)),
            size: bytes.len() as u64,
        }
    }
}

#[derive(Debug, Error)]
pub enum BlobError {
    #[error("a blob is at most {0} bytes")]
    TooBig(u64),
    #[error(transparent)]
    Store(#[from] StoreError),
}

/// Blobs in the sessions' database, on a connection of their own: the
/// executors that use them are made before the host whose connection they
/// would share. Each is at most `max` bytes.
pub struct SqliteBlobs {
    db: Arc<Mutex<Database>>,
    max: u64,
}

impl SqliteBlobs {
    pub fn open(path: impl AsRef<Path>, max: u64) -> Result<Self, StoreError> {
        let db = Arc::new(Mutex::new(Database::open(path)?));
        Ok(Self { db, max })
    }
}

#[async_trait]
impl Blobs for SqliteBlobs {
    async fn put(&self, tenant: &str, bytes: Vec<u8>) -> Result<Blob, BlobError> {
        if bytes.len() as u64 > self.max {
            return Err(BlobError::TooBig(self.max));
        }
        let blob = Blob::new(&bytes);
        let db = self.db.clone();
        let (tenant, hash) = (tenant.to_owned(), blob.hash.clone());
        let runtime = Handle::try_current().map_err(StoreError::from)?;
        let put = move || lock(&db).put_blob(&tenant, &hash, &bytes);
        blocking(&runtime, put).await??;
        Ok(blob)
    }

    async fn get(&self, tenant: &str, hash: &str) -> Result<Option<Vec<u8>>, BlobError> {
        let db = self.db.clone();
        let (tenant, hash) = (tenant.to_owned(), hash.to_owned());
        let runtime = Handle::try_current().map_err(StoreError::from)?;
        Ok(blocking(&runtime, move || lock(&db).blob(&tenant, &hash)).await??)
    }
}

fn lock(db: &Mutex<Database>) -> MutexGuard<'_, Database> {
    db.lock().unwrap_or_else(PoisonError::into_inner)
}
