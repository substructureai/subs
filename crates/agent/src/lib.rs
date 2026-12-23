//! Agent sessions on substructure.
//!
//! The engine stores and runs; a worker decides. A worker is an executor
//! for `decide` calls: it reads the decision's [`Turn`], and answers with
//! [`Actions`] through [`command`]. [`executors`] wires it beside the
//! model, MCP, file and timer executors, as the default worker; a config
//! can name a [`RemoteWorker`] instead, and a kind of call a
//! [`RemoteExecutor`], each asked over HTTP.
//!
//! A path's [`Config`], everything its model calls are made with, is
//! [`fold`]ed from its config nodes, each a JSON Merge Patch. A request
//! names a preset, an [`Agent`], and a patch over it, which [`expand`]
//! makes one patch as the request enters.
//!
//! The default [`Worker`] is built only from public parts, [`Toolbox`],
//! [`Turn`], [`user`], [`Actions`] and [`Config`], and a custom worker can
//! reuse or replace any of them: [`Worker::turn`] is how they fit.
//!
//! A tool names the kind of call that runs it: `mcp` for MCP tools,
//! `files` for file tools on the path's files, `tool_search` for the
//! search of deferred tools and `call_tool` for a call by name, which the
//! worker answers itself,
//! `branch` for subagents, `client` for a client's own, which the client
//! closes, or a custom worker's own kind and executor.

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

mod anthropic;
mod attachment;
mod blob;
mod call;
mod catalog;
mod code;
mod compact;
mod config;
mod connections;
mod decide;
mod entry;
mod error;
mod executors;
mod files;
mod mcp;
mod message;
mod model;
mod mount;
mod openai;
mod output;
mod over;
mod profile;
mod prompts;
mod remote;
mod render;
mod reply;
mod rules;
mod search;
mod sign_in;
mod space;
mod subagent;
mod toolbox;
mod turn;
mod units;
mod worker;

pub use attachment::File;
pub use blob::{Contents, Kind};
pub use call::{ModelCall, Provider, Tool};
pub use catalog::{
    Agent, Catalog, Headers, HttpHeader, Llm, Manifest, McpServer, OAuthApp, RemoteExecutor,
    RemoteWorker, Secret, SecretSource,
};
pub use code::{CodeMode, RUN_CODE};
pub use compact::compacted;
pub use config::{CLIENT, Config, INTERRUPT, fold};
pub use connections::Connections;
pub use entry::{DEFAULT, enter, expand};
pub use error::Error;
pub use executors::{AgentExecutors, BUILT_IN, TIMER, executors};
pub use files::{
    Answer, FILE_COPY, FILE_DELETE, FILE_EDIT, FILE_HISTORY, FILE_LIST, FILE_READ, FILE_SEND,
    FILE_WRITE, FILES, GREP, Outbox, Reads, Shelf, answer, file_tools,
};
pub use mcp::{MCP, McpExecutor, TOOLS_LIST, mcp_tools};
pub use message::{Message, Part, Role};
pub use model::{CONTEXT_OVERFLOW, MODEL, ModelExecutor};
pub use mount::{Git, Mount, Mounts, Source};
pub use output::close_with_parts;
pub use over::ScriptFiles;
pub use profile::{Input, Price, Profile};
pub use prompts::SUMMARISE;
pub use render::{Target, render};
pub use reply::{Delta, Parser, Reply, Stop, Usage};
pub use search::{CALL_TOOL, TOOL_SEARCH, best, call_tool, search, tool_search};
pub use sign_in::SignIns;
pub use space::{At, Snapshot, Space, Spaces, person};
pub use subagent::{Subagent, subagent_tool};
pub use toolbox::{Toolbox, check};
pub use turn::{Actions, Closed, Turn, background, command, nodes, path, said, unanswered, user};
pub use units::size;
pub use worker::Worker;
