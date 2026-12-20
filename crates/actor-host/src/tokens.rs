use std::path::Path;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use chacha20poly1305::aead::{Aead, AeadCore, KeyInit, OsRng, Payload};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};
use serde_json::Value;
use tokio::runtime::Handle;

use crate::store::{blocking, lock};
use crate::{Database, Owner, StoreError};

/// What each owner's sign-in to each server gave. What that holds is said
/// where it is used.
#[async_trait]
pub trait Tokens: Send + Sync {
    async fn get(&self, owner: &Owner, server: &str) -> Result<Option<Value>, StoreError>;
    async fn put(&self, owner: &Owner, server: &str, tokens: &Value) -> Result<(), StoreError>;
    async fn delete(&self, owner: &Owner, server: &str) -> Result<(), StoreError>;
}

/// Tokens in the sessions' database, on a connection of their own, sealed
/// with XChaCha20-Poly1305 under a key, each to its owner and server.
pub struct SqliteTokens {
    db: Arc<Mutex<Database>>,
    cipher: XChaCha20Poly1305,
}

impl SqliteTokens {
    pub fn open(path: impl AsRef<Path>, key: &[u8; 32]) -> Result<Self, StoreError> {
        Ok(Self {
            db: Arc::new(Mutex::new(Database::open(path)?)),
            cipher: XChaCha20Poly1305::new(key.into()),
        })
    }

    /// The nonce, then `tokens` sealed to `owner` and `server`.
    fn seal(&self, owner: &Owner, server: &str, tokens: &Value) -> Result<Vec<u8>, StoreError> {
        let nonce = XChaCha20Poly1305::generate_nonce(&mut OsRng);
        let msg = &serde_json::to_vec(tokens)?;
        let aad = &bound(owner, server)?;
        let sealed = self.cipher.encrypt(&nonce, Payload { msg, aad });
        let sealed = sealed.map_err(|_| StoreError::Sealed)?;
        Ok([nonce.as_slice(), &sealed].concat())
    }

    fn open_sealed(&self, owner: &Owner, server: &str, sealed: &[u8]) -> Result<Value, StoreError> {
        let Some((nonce, msg)) = sealed.split_at_checked(24) else {
            return Err(StoreError::Sealed);
        };
        let aad = &bound(owner, server)?;
        let payload = Payload { msg, aad };
        let opened = self.cipher.decrypt(XNonce::from_slice(nonce), payload);
        let opened = opened.map_err(|_| StoreError::Sealed)?;
        Ok(serde_json::from_slice(&opened)?)
    }

    async fn with_db<T: Send + 'static>(
        &self,
        work: impl FnOnce(&Database) -> Result<T, StoreError> + Send + 'static,
    ) -> Result<T, StoreError> {
        let db = self.db.clone();
        let runtime = Handle::try_current()?;
        blocking(&runtime, move || work(&lock(&db))).await?
    }
}

#[async_trait]
impl Tokens for SqliteTokens {
    async fn get(&self, owner: &Owner, server: &str) -> Result<Option<Value>, StoreError> {
        let (whose, which) = (owner.clone(), server.to_owned());
        let sealed = self
            .with_db(move |db| db.sealed_tokens(&whose, &which))
            .await?;
        let opened = sealed.map(|sealed| self.open_sealed(owner, server, &sealed));
        opened.transpose()
    }

    async fn put(&self, owner: &Owner, server: &str, tokens: &Value) -> Result<(), StoreError> {
        let sealed = self.seal(owner, server, tokens)?;
        let (owner, server) = (owner.clone(), server.to_owned());
        self.with_db(move |db| db.put_sealed_tokens(&owner, &server, &sealed))
            .await
    }

    async fn delete(&self, owner: &Owner, server: &str) -> Result<(), StoreError> {
        let (owner, server) = (owner.clone(), server.to_owned());
        self.with_db(move |db| db.delete_tokens(&owner, &server))
            .await
    }
}

/// What a seal is bound to: whose, and for which server.
fn bound(owner: &Owner, server: &str) -> Result<Vec<u8>, StoreError> {
    Ok(serde_json::to_vec(&[&owner.tenant, &owner.id, server])?)
}
