//! Tools for volumes of versioned files, as MCP has tools. A host says
//! what volumes there are by [`Host`], and serves [`tools`] with [`call`],
//! over MCP or in its own process.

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

mod pdf;
mod read;
mod tool;
mod write;

use async_trait::async_trait;
use rmcp::model::{CallToolResult, JsonObject, Tool};
use substructure_volumes::{Caller, Metadata, Volumes};

pub use read::{Diff, Grep, History, List, Read};
pub use tool::{Asked, Failed, answered, tool};
pub use write::{Copy, Delete, Edit, Merge, Write, saved};

/// What a model is told of the tools.
pub const ABOUT: &str = "Files with history, kept in volumes. A ref names the files of a volume \
    at one moment: a snapshot's id, such as 4f0b8d31, or a branch, such as main. An edit changes \
    neither: it makes a new snapshot, and its result gives the new ref. Use that ref from then \
    on, to read, search or edit what you changed.";

/// The most lines and bytes of text a model is given at once.
pub const LINES: u64 = 2000;
pub const BYTES: u64 = 50_000;

/// Where the volumes a call names are.
#[async_trait]
pub trait Host: Send + Sync {
    /// The volume named `name`, or the caller's own, with what it has at
    /// each of `refs`; or why it can't be used.
    async fn open(&self, name: Option<&str>, refs: &[&str]) -> Result<Opened, String>;
}

/// A volume a call works on.
pub struct Opened {
    pub all: Volumes,
    pub caller: Caller,
    /// Its id.
    pub volume: String,
    /// What each snapshot the call makes keeps.
    pub metadata: Metadata,
    /// The most lines and bytes of text a result gives. With no limit on
    /// lines a script is asking, and text it would not get whole is an
    /// error, as it would not see a note that says so.
    pub lines: Option<u64>,
    pub bytes: u64,
}

/// The tools, each on the volumes of a [`Host`].
pub fn tools<H: Host>() -> Vec<Tool> {
    vec![
        tool::<H, List>(),
        tool::<H, Read>(),
        tool::<H, Grep>(),
        tool::<H, History>(),
        tool::<H, Diff>(),
        tool::<H, Write>(),
        tool::<H, Edit>(),
        tool::<H, Copy>(),
        tool::<H, Delete>(),
        tool::<H, Merge>(),
    ]
}

/// What tool `name` of [`tools`] answers `arguments` with, on the volumes
/// of `host`. None if there is no such tool.
pub async fn call<H: Host>(host: &H, name: &str, arguments: JsonObject) -> Option<CallToolResult> {
    Some(match name {
        <List as Asked<H>>::NAME => answered::<H, List>(host, arguments).await,
        <Read as Asked<H>>::NAME => answered::<H, Read>(host, arguments).await,
        <Grep as Asked<H>>::NAME => answered::<H, Grep>(host, arguments).await,
        <History as Asked<H>>::NAME => answered::<H, History>(host, arguments).await,
        <Diff as Asked<H>>::NAME => answered::<H, Diff>(host, arguments).await,
        <Write as Asked<H>>::NAME => answered::<H, Write>(host, arguments).await,
        <Edit as Asked<H>>::NAME => answered::<H, Edit>(host, arguments).await,
        <Copy as Asked<H>>::NAME => answered::<H, Copy>(host, arguments).await,
        <Delete as Asked<H>>::NAME => answered::<H, Delete>(host, arguments).await,
        <Merge as Asked<H>>::NAME => answered::<H, Merge>(host, arguments).await,
        _ => return None,
    })
}
