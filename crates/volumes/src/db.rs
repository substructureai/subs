use std::fs::File;
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use substructure_files::Store;

use crate::Error;

/// The schema's versions, oldest first. `PRAGMA user_version` counts those
/// applied.
const VERSIONS: [&str; 1] = [include_str!("schema.sql")];

/// How long a connection waits for another's lock.
const BUSY: Duration = Duration::from_secs(5);

#[derive(Clone)]
pub struct Db(Arc<Mutex<Connection>>);

impl Db {
    /// Programs take turns to open one, by a lock on the file beside it
    /// named `-lock`: SQLite does not wait for another that is setting the
    /// journal mode.
    pub fn open(path: &Path) -> Result<Self, Error> {
        let stopped = |error: std::io::Error| Error::Stopped(error.to_string());
        let mut beside = path.as_os_str().to_owned();
        beside.push("-lock");
        let turn = File::create(beside).map_err(stopped)?;
        turn.lock().map_err(stopped)?;
        let mut db = Connection::open(path)?;
        db.busy_timeout(BUSY)?;
        db.pragma_update_and_check(None, "journal_mode", "WAL", |_| Ok(()))?;
        db.pragma_update(None, "foreign_keys", true)?;
        let update = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let version: usize = update.pragma_query_value(None, "user_version", |row| row.get(0))?;
        if version > VERSIONS.len() {
            return Err(Error::Stopped(
                "another version of this program made it".into(),
            ));
        }
        for (script, version) in VERSIONS.iter().zip(1_usize..).skip(version) {
            update.execute_batch(script)?;
            update.pragma_update(None, "user_version", version)?;
        }
        update.commit()?;
        Ok(Self(Arc::new(Mutex::new(db))))
    }

    /// Does `work` in one transaction, off the async threads: all of it
    /// is kept, or none if it fails.
    pub async fn run<T: Send + 'static>(
        &self,
        work: impl FnOnce(&Transaction) -> Result<T, Error> + Send + 'static,
    ) -> Result<T, Error> {
        let db = self.0.clone();
        off(move || {
            let mut db = db.lock().unwrap_or_else(PoisonError::into_inner);
            let transaction = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let done = work(&transaction)?;
            transaction.commit()?;
            Ok(done)
        })
        .await?
    }
}

/// Does `work`, which takes long, off the async threads.
pub async fn off<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> Result<T, Error> {
    let done = tokio::task::spawn_blocking(work).await;
    done.map_err(|error| Error::Stopped(error.to_string()))
}

/// `owner`'s blobs.
pub struct Blobs {
    pub db: Db,
    pub owner: String,
}

#[async_trait]
impl Store for Blobs {
    async fn get(&self, hash: &str) -> Result<Option<Vec<u8>>, substructure_files::Error> {
        let (owner, hash) = (self.owner.clone(), hash.to_owned());
        let get = self.db.run(move |db| {
            let found = db.query_row(
                "SELECT bytes FROM blobs WHERE owner = ?1 AND hash = ?2",
                [owner, hash],
                |row| row.get(0),
            );
            Ok(found.optional()?)
        });
        get.await.map_err(stored)
    }

    async fn put(&self, bytes: Vec<u8>) -> Result<(), substructure_files::Error> {
        self.put_all(vec![bytes]).await
    }

    async fn put_all(&self, blobs: Vec<Vec<u8>>) -> Result<(), substructure_files::Error> {
        let owner = self.owner.clone();
        let named = blobs.into_iter();
        let named = named.map(|bytes| (substructure_files::hash(&bytes), bytes));
        let named: Vec<_> = named.collect();
        let put = self.db.run(move |db| {
            let insert = "INSERT OR IGNORE INTO blobs (owner, hash, bytes) VALUES (?1, ?2, ?3)";
            let mut insert = db.prepare(insert)?;
            for (hash, bytes) in named {
                insert.execute(params![owner, hash, bytes])?;
            }
            Ok(())
        });
        put.await.map_err(stored)
    }
}

fn stored(error: Error) -> substructure_files::Error {
    substructure_files::Error::Store(error.to_string())
}

/// The time now, in ms since the epoch.
pub fn now() -> u64 {
    let since = SystemTime::now().duration_since(UNIX_EPOCH);
    since.map_or(0, |since| since.as_millis() as u64)
}

/// A new id, which starts with what it is of.
pub fn id(of: &str) -> Result<String, Error> {
    Ok(format!("{of}_{}", random::<16>()?))
}

/// `N` random bytes, in hex.
pub fn random<const N: usize>() -> Result<String, Error> {
    let mut bytes = [0; N];
    getrandom::fill(&mut bytes).map_err(|error| Error::Stopped(error.to_string()))?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}
