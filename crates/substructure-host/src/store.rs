use std::path::Path;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use rusqlite::{
    Connection, OpenFlags, OptionalExtension, Params, Transaction, TransactionBehavior, params,
};
use serde::de::DeserializeOwned;
use substructure::{
    Branch, BranchName, CallId, Commit, Event, Fenced, Id, Node, NodeId, Position, Store, Time,
};
use thiserror::Error;
use tokio::runtime::{Handle, TryCurrentError};
use tokio::task::JoinError;

use crate::{Owner, Summary};

/// One SQLite file that holds every session.
pub struct Database(Connection);

#[derive(Debug, Error)]
pub enum StoreError {
    #[error(transparent)]
    Sqlite(#[from] rusqlite::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Fenced(#[from] Fenced),
    #[error(transparent)]
    Blocking(#[from] JoinError),
    #[error(transparent)]
    NoRuntime(#[from] TryCurrentError),
    #[error("session {0} is no one's")]
    Unowned(String),
    #[error("tokens were sealed with another key, or are damaged")]
    Sealed,
}

pub fn lock(db: &Mutex<Database>) -> MutexGuard<'_, Database> {
    db.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Runs `work` on `runtime`'s blocking pool. A task waiting for it stops
/// at the await if its runtime shuts down; the work runs to the end.
pub async fn blocking<T: Send + 'static>(
    runtime: &Handle,
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, StoreError> {
    Ok(runtime.spawn_blocking(work).await?)
}

/// The schema's versions, oldest first. `PRAGMA user_version` counts those
/// applied.
const VERSIONS: [&str; 6] = [
    include_str!("schema.sql"),
    include_str!("blobs.sql"),
    include_str!("owners.sql"),
    include_str!("tenant_blobs.sql"),
    include_str!("tokens.sql"),
    include_str!("logins.sql"),
];

/// How long a connection waits for another's lock.
const BUSY: Duration = Duration::from_secs(5);

impl Database {
    /// Opens the file at `path`, or creates it, and brings its schema up to
    /// date.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, StoreError> {
        let mut db = Connection::open(path)?;
        db.busy_timeout(BUSY)?;
        db.pragma_update_and_check(None, "journal_mode", "WAL", |_| Ok(()))?;
        let version: usize = db.pragma_query_value(None, "user_version", |row| row.get(0))?;
        for (script, version) in VERSIONS.iter().zip(1_usize..).skip(version) {
            let update = db.transaction()?;
            update.execute_batch(script)?;
            update.pragma_update(None, "user_version", version)?;
            update.commit()?;
        }
        Ok(Self(db))
    }

    /// Opens the file at `path` to read, while another connection writes.
    pub fn open_read_only(path: impl AsRef<Path>) -> Result<Self, StoreError> {
        let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let db = Connection::open_with_flags(path, flags)?;
        db.busy_timeout(BUSY)?;
        Ok(Self(db))
    }

    pub fn session(&self, id: &str) -> SessionStore<'_> {
        SessionStore {
            db: &self.0,
            id: id.to_owned(),
        }
    }

    /// Every open call, as its session and the event that opened it.
    pub fn open_calls(&self) -> Result<Vec<(String, Event)>, StoreError> {
        self.calls("open", [])
    }

    /// The open calls whose deadline has passed at `now`.
    pub fn overdue_calls(&self, now: Time) -> Result<Vec<(String, Event)>, StoreError> {
        self.calls("open AND deadline <= ?1", [sql_integer(now.0)])
    }

    pub fn owner(&self, session: &str) -> Result<Option<Owner>, StoreError> {
        let found = self.0.query_row(
            "SELECT tenant, owner FROM owners WHERE session = ?1",
            [session],
            |row| {
                Ok(Owner {
                    tenant: row.get(0)?,
                    id: row.get(1)?,
                })
            },
        );
        Ok(found.optional()?)
    }

    /// The `limit` sessions of `tenant` last active, the latest first: of
    /// `owner` and with `status`, if given.
    pub fn sessions(
        &self,
        tenant: &str,
        owner: Option<&str>,
        status: Option<&str>,
        limit: usize,
    ) -> Result<Vec<Summary>, StoreError> {
        let mut query = self.0.prepare(include_str!("sessions.sql"))?;
        let limit = sql_integer(limit);
        let rows = query.query_map(params![tenant, owner, status, limit], |row| {
            Ok(Summary {
                session: row.get(0)?,
                owner: row.get(1)?,
                at: Time(row.get(2)?),
                status: row.get(3)?,
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Makes `session` `owner`'s, unless it is someone's already.
    pub fn own(&self, session: &str, owner: &Owner) -> Result<(), StoreError> {
        self.0.execute(
            "INSERT OR IGNORE INTO owners (session, tenant, owner) VALUES (?1, ?2, ?3)",
            params![session, owner.tenant, owner.id],
        )?;
        Ok(())
    }

    pub fn put_blob(&self, tenant: &str, hash: &str, bytes: &[u8]) -> Result<(), StoreError> {
        self.0.execute(
            "INSERT OR IGNORE INTO blobs (tenant, hash, bytes) VALUES (?1, ?2, ?3)",
            params![tenant, hash, bytes],
        )?;
        Ok(())
    }

    pub fn blob(&self, tenant: &str, hash: &str) -> Result<Option<Vec<u8>>, StoreError> {
        let found = self.0.query_row(
            "SELECT bytes FROM blobs WHERE tenant = ?1 AND hash = ?2",
            [tenant, hash],
            |row| row.get(0),
        );
        Ok(found.optional()?)
    }

    pub fn sealed_tokens(
        &self,
        owner: &Owner,
        server: &str,
    ) -> Result<Option<Vec<u8>>, StoreError> {
        let found = self.0.query_row(
            "SELECT sealed FROM tokens WHERE tenant = ?1 AND owner = ?2 AND server = ?3",
            [&owner.tenant, &owner.id, server],
            |row| row.get(0),
        );
        Ok(found.optional()?)
    }

    pub fn put_sealed_tokens(
        &self,
        owner: &Owner,
        server: &str,
        sealed: &[u8],
    ) -> Result<(), StoreError> {
        self.0.execute(
            "INSERT OR REPLACE INTO tokens (tenant, owner, server, sealed) VALUES (?1, ?2, ?3, ?4)",
            params![owner.tenant, owner.id, server, sealed],
        )?;
        Ok(())
    }

    /// The turn of login `id`, and since when.
    pub fn login(&self, id: &str) -> Result<Option<(u64, Time)>, StoreError> {
        let found = self
            .0
            .query_row("SELECT turn, at FROM logins WHERE id = ?1", [id], |row| {
                Ok((row.get(0)?, Time(row.get(1)?)))
            });
        Ok(found.optional()?)
    }

    pub fn put_login(&self, id: &str, turn: u64, at: Time) -> Result<(), StoreError> {
        self.0.execute(
            "INSERT OR REPLACE INTO logins (id, turn, at) VALUES (?1, ?2, ?3)",
            params![id, turn, at.0],
        )?;
        Ok(())
    }

    pub fn delete_login(&self, id: &str) -> Result<(), StoreError> {
        self.0.execute("DELETE FROM logins WHERE id = ?1", [id])?;
        Ok(())
    }

    /// Deletes the logins last used before `at`.
    pub fn delete_logins(&self, at: Time) -> Result<(), StoreError> {
        self.0.execute("DELETE FROM logins WHERE at < ?1", [at.0])?;
        Ok(())
    }

    pub fn delete_tokens(&self, owner: &Owner, server: &str) -> Result<(), StoreError> {
        self.0.execute(
            "DELETE FROM tokens WHERE tenant = ?1 AND owner = ?2 AND server = ?3",
            [&owner.tenant, &owner.id, server],
        )?;
        Ok(())
    }

    fn calls(&self, which: &str, params: impl Params) -> Result<Vec<(String, Event)>, StoreError> {
        let mut query = self.0.prepare(&format!(
            "SELECT session, event FROM calls JOIN events USING (session, position) WHERE {which}"
        ))?;
        let rows = query.query_map(params, |row| Ok((row.get(0)?, row.get(1)?)))?;
        rows.map(|row| {
            let (session, event): (String, String) = row?;
            Ok((session, serde_json::from_str(&event)?))
        })
        .collect()
    }
}

pub struct SessionStore<'a> {
    db: &'a Connection,
    id: String,
}

impl SessionStore<'_> {
    /// How many times `call` has been dispatched.
    pub fn attempts(&self, call: &CallId) -> Result<u32, StoreError> {
        let attempts = self.db.query_row(
            "SELECT attempts FROM calls WHERE session = ?1 AND id = ?2",
            params![self.id, call.0],
            |row| row.get(0),
        )?;
        Ok(attempts)
    }

    pub fn is_open(&self, call: &CallId) -> Result<bool, StoreError> {
        let open = self.db.query_row(
            "SELECT open FROM calls WHERE session = ?1 AND id = ?2",
            params![self.id, call.0],
            |row| row.get(0),
        );
        Ok(open.optional()?.unwrap_or(false))
    }

    /// Its branches, by name.
    pub fn branches(&self) -> Result<Vec<Branch>, StoreError> {
        self.read(
            "SELECT branch FROM branches WHERE session = ?1 ORDER BY name",
            params![self.id],
        )
    }

    /// The event that opened `call`, and its position.
    pub fn opened(&self, call: &CallId) -> Result<Option<(Position, Event)>, StoreError> {
        let found = self.db.query_row(
            "SELECT position, event FROM calls JOIN events USING (session, position)
             WHERE session = ?1 AND id = ?2",
            params![self.id, call.0],
            |row| Ok((row.get(0)?, row.get::<_, String>(1)?)),
        );
        let found = found.optional()?;
        found
            .map(|(position, event)| Ok((position, serde_json::from_str(&event)?)))
            .transpose()
    }

    /// Reads a query's one column of JSON.
    fn read<T: DeserializeOwned>(
        &self,
        sql: &str,
        params: impl Params,
    ) -> Result<Vec<T>, StoreError> {
        let mut query = self.db.prepare(sql)?;
        let rows = query.query_map(params, |row| row.get::<_, String>(0))?;
        rows.map(|json| Ok(serde_json::from_str(&json?)?)).collect()
    }

    fn write_event(&self, position: Position, event: &Event) -> Result<(), StoreError> {
        let json = serde_json::to_string(event)?;
        // serde_json can write JSON that is too deep for it to read back.
        serde_json::from_str::<Event>(&json)?;
        self.db.execute(
            "INSERT INTO events (session, position, event) VALUES (?1, ?2, ?3)",
            params![self.id, position, json],
        )?;
        for branch in event.branches() {
            self.db.execute(
                "INSERT INTO event_branches (session, branch, position) VALUES (?1, ?2, ?3)",
                params![self.id, branch.0, position],
            )?;
        }
        match event {
            Event::CallOpened { call, .. } => {
                let deadline = call.deadline.map(|deadline| sql_integer(deadline.0));
                self.db.execute(
                    "INSERT INTO calls (session, id, position, deadline, attempts, open)
                     VALUES (?1, ?2, ?3, ?4, 0, TRUE)",
                    params![self.id, call.id.0, position, deadline],
                )?;
            }
            Event::CallDispatched { call, attempt, .. } => {
                self.db.execute(
                    "UPDATE calls SET attempts = ?3 WHERE session = ?1 AND id = ?2",
                    params![self.id, call.id.0, attempt],
                )?;
            }
            Event::CallClosed { call, .. } => {
                self.db.execute(
                    "UPDATE calls SET open = FALSE WHERE session = ?1 AND id = ?2",
                    params![self.id, call.id.0],
                )?;
            }
            Event::NodeAppended { node, .. } => {
                let parent = node.parent.as_ref().map(|parent| &parent.0);
                self.db.execute(
                    "INSERT INTO nodes (session, id, parent, position) VALUES (?1, ?2, ?3, ?4)",
                    params![self.id, node.id.0, parent, position],
                )?;
            }
            _ => {}
        }
        Ok(())
    }
}

impl Store for SessionStore<'_> {
    type Error = StoreError;

    fn head(&self) -> Result<Position, StoreError> {
        let head = self.db.query_row(
            "SELECT COALESCE(MAX(position) + 1, 0) FROM events WHERE session = ?1",
            [&self.id],
            |row| row.get(0),
        )?;
        Ok(head)
    }

    fn branch(&self, name: &BranchName) -> Result<Option<Branch>, StoreError> {
        let mut found = self.read(
            "SELECT branch FROM branches WHERE session = ?1 AND name = ?2",
            params![self.id, name.0],
        )?;
        Ok(found.pop())
    }

    fn node(&self, id: &NodeId) -> Result<Option<Node>, StoreError> {
        let found = self.read(
            "SELECT event FROM nodes JOIN events USING (session, position)
             WHERE session = ?1 AND id = ?2",
            params![self.id, id.0],
        )?;
        Ok(found.into_iter().find_map(appended))
    }

    fn path(&self, tip: &NodeId) -> Result<Vec<Node>, StoreError> {
        let found = self.read(
            "WITH RECURSIVE path (parent, position) AS (
                 SELECT parent, position FROM nodes WHERE session = ?1 AND id = ?2
                 UNION ALL
                 SELECT nodes.parent, nodes.position FROM nodes JOIN path
                 ON nodes.session = ?1 AND nodes.id = path.parent
             )
             SELECT event FROM path JOIN events
             ON events.session = ?1 AND events.position = path.position
             ORDER BY path.position",
            params![self.id, tip.0],
        )?;
        Ok(found.into_iter().filter_map(appended).collect())
    }

    fn existing(&self, ids: &[Id]) -> Result<Vec<Id>, StoreError> {
        let mut query = self.db.prepare(
            "SELECT ids.value FROM json_each(?2) AS ids
             WHERE EXISTS (SELECT 1 FROM calls WHERE session = ?1 AND id = ids.value)
             OR EXISTS (SELECT 1 FROM nodes WHERE session = ?1 AND id = ids.value)",
        )?;
        let ids = serde_json::to_string(ids)?;
        let rows = query.query_map(params![self.id, ids], |row| row.get(0))?;
        let existing = rows.map(|id| Ok(Id(id?)));
        existing.collect()
    }

    fn events(
        &self,
        since: Position,
        until: Position,
        branch: Option<&BranchName>,
    ) -> Result<Vec<Event>, StoreError> {
        let since = sql_integer(since);
        let until = sql_integer(until);
        match branch {
            None => self.read(
                "SELECT event FROM events
                 WHERE session = ?1 AND position >= ?2 AND position < ?3
                 ORDER BY position",
                params![self.id, since, until],
            ),
            Some(branch) => self.read(
                "SELECT event FROM event_branches JOIN events USING (session, position)
                 WHERE session = ?1 AND position >= ?2 AND position < ?3 AND branch = ?4
                 ORDER BY position",
                params![self.id, since, until, branch.0],
            ),
        }
    }

    fn commit(&mut self, commit: &Commit) -> Result<(), StoreError> {
        // Immediate, so the busy timeout covers taking the write lock. Rolls
        // back if dropped before its commit.
        let transaction = Transaction::new_unchecked(self.db, TransactionBehavior::Immediate)?;
        let at = commit.at;
        let head = self.head()?;
        if at != head {
            return Err(Fenced { at, head }.into());
        }
        for (position, event) in (at..).zip(&commit.events) {
            self.write_event(position, event)?;
        }
        for branch in &commit.branches {
            self.db.execute(
                "INSERT OR REPLACE INTO branches (session, name, branch) VALUES (?1, ?2, ?3)",
                params![self.id, branch.name.0, serde_json::to_string(branch)?],
            )?;
        }
        transaction.commit()?;
        Ok(())
    }
}

fn appended(event: Event) -> Option<Node> {
    match event {
        Event::NodeAppended { node, .. } => Some(node),
        _ => None,
    }
}

/// SQLite's integers are signed, so a larger number becomes the largest.
fn sql_integer(number: impl TryInto<i64>) -> i64 {
    number.try_into().unwrap_or(i64::MAX)
}
