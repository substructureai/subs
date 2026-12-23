//! Volumes of versioned files, and the views that let people and agents
//! into them.
//!
//! A volume is a named set of files with one owner: a person or a team. A
//! snapshot is its files at one moment, a [tree](substructure_files) that
//! never changes. A change makes a new snapshot from the one it is made
//! to, and leaves that one as it is. A branch is a name for a snapshot,
//! which only a merge or an import moves; every volume has [`MAIN`].
//!
//! A view is a way into a folder of a volume, for a person, team, bot or
//! group. What a caller holds no view of does not exist for them. A view
//! is made only from another, is never stronger, and is cancelled with it.
//!
//! An agent calls through a connection, which has the access of a person,
//! bot or group, limited further. It is checked on every call, and a
//! change is checked again in the transaction that keeps it. A snapshot's
//! id only names it: it lets nobody in.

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

mod access;
mod accounts;
mod artifact;
mod change;
mod connection;
mod db;
mod merge;
mod metadata;
mod search;
mod snapshot;
mod view;
mod volume;

use std::path::Path;

pub use access::{Caller, Can};
pub use artifact::{Artifact, Audience, Page};
pub use change::{Change, Changed, Edit, Of};
pub use connection::{Connect, Reach, Secret};
pub use merge::Merged;
pub use metadata::Metadata;
pub use snapshot::{Read, Snapshot};
pub use view::View;
pub use volume::{AdminOpen, Volume};

use db::Db;
use search::Cache;

/// The branch every volume has.
pub const MAIN: &str = "main";

/// Every volume, account and view, in one SQLite file.
#[derive(Clone)]
pub struct Volumes {
    db: Db,
    max: u64,
    cache: Cache,
}

impl Volumes {
    /// Those in the SQLite file at `path`, where each file is at most
    /// `max` bytes.
    pub fn open(path: impl AsRef<Path>, max: u64) -> Result<Self, Error> {
        Ok(Self {
            db: Db::open(path.as_ref())?,
            max,
            cache: Cache::default(),
        })
    }
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// The connection is not one, or has expired or been cancelled.
    #[error("sign in again: this connection is not valid")]
    SignedOut,
    #[error("only a person who is signed in can do this")]
    NotAPerson,
    #[error("{0} does not exist")]
    NotFound(String),
    #[error("you can {has} this, not {needs} it")]
    Denied { has: Can, needs: Can },
    #[error("{0}")]
    Refused(&'static str),
    #[error("there is no snapshot or branch {0:?}")]
    NoRef(String),
    #[error("{0} and {1} have no snapshot in common, so they can't be merged")]
    Unrelated(String, String),
    #[error("{path} is {size} bytes. A file is at most {max}.")]
    TooBig { path: String, size: u64, max: u64 },
    /// An edit of file `0` failed.
    #[error("{0}: {1}")]
    Edit(String, substructure_files::Error),
    #[error(transparent)]
    Files(#[from] substructure_files::Error),
    #[error(transparent)]
    Sqlite(#[from] rusqlite::Error),
    #[error("{0}")]
    Stopped(String),
}
