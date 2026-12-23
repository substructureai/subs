//! Workspaces of versioned files, and the views that let people and
//! agents into them.
//!
//! A workspace is a [tree](substructure_files) with a version for each
//! change and one owner: a person or a team. A view is a way into a
//! folder of one, for a person, team, bot or group. What a caller holds
//! no view of does not exist for them. A view is made only from another,
//! is never stronger, and is cancelled with it.
//!
//! An agent calls through a connection, which has the access of a person,
//! bot or group, limited further. It is checked on every call, and a
//! change is checked again in the transaction that keeps it.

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
pub mod git;
mod metadata;
mod search;
mod view;
mod workspace;

use std::path::Path;

pub use access::{Caller, Can};
pub use artifact::{Artifact, Audience, Page};
pub use change::{Change, Changed, Edit};
pub use connection::{Connect, Reach, Secret};
pub use metadata::Metadata;
pub use view::View;
pub use workspace::{AdminOpen, Read, Version, Workspace};

use db::Db;
use search::Cache;

/// Every workspace, account and view, in one SQLite file.
#[derive(Clone)]
pub struct Workspaces {
    db: Db,
    max: u64,
    cache: Cache,
}

impl Workspaces {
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
    #[error("version {0} does not exist")]
    NoVersion(u64),
    #[error("{path} exists. Read it, then give if_version, the version you read. It is now {now}.")]
    NeedsVersion { path: String, now: u64 },
    #[error("{path} has changed since version {since}. Read it again. It is now {now}.")]
    Stale { path: String, since: u64, now: u64 },
    /// A change was only to be made to an older version.
    #[error("the workspace has changed. It is now at version {0}.")]
    Moved(u64),
    #[error("{path} is {size} bytes. A file is at most {max}.")]
    TooBig { path: String, size: u64, max: u64 },
    #[error(transparent)]
    Files(#[from] substructure_files::Error),
    #[error(transparent)]
    Sqlite(#[from] rusqlite::Error),
    #[error("git: {0}")]
    Git(String),
    #[error("{0}")]
    Stopped(String),
}
