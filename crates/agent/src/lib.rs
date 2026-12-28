//! Agent sessions on substructure.
//!
//! The engine stores and runs; a worker decides. A worker is an executor
//! for `decide` calls: it reads the decision's [`Turn`], and answers with
//! [`Actions`] through [`command`]. [`executors`] wires it beside the
//! model, MCP and timer executors, as the default worker; a config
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
//! those of the built-in server [`FILES`] among them, `tool_search` for the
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
mod log;
mod mcp;
mod message;
mod model;
mod openai;
mod output;
mod profile;
mod prompts;
mod remote;
mod render;
mod reply;
mod rules;
mod search;
mod session;
mod sign_in;
mod source;
mod subagent;
mod toolbox;
mod toolset;
mod turn;
mod units;
mod worker;

pub use attachment::File;
pub use blob::{Contents, Kind};
pub use call::{ModelCall, Provider, Tool};
pub use catalog::{
    Agent, Catalog, Headers, HttpHeader, Llm, Manifest, McpServer, OAuthApp, RemoteExecutor,
    RemoteWorker, Secret, SecretSource, Toolset, Volume,
};
pub use code::{CodeMode, RUN_CODE};
pub use compact::compacted;
pub use config::{CLIENT, Config, INTERRUPT, fold};
pub use connections::Connections;
pub use entry::{DEFAULT, enter, expand};
pub use error::Error;
pub use executors::{AgentExecutors, BUILT_IN, TIMER, executors};
pub use files::{FILE_SAVE, FILE_SEND, FILES, Files, person};
pub use log::Log;
pub use mcp::{BUILT_IN_SERVERS, MCP, McpExecutor, TOOLS_LIST, mcp_tools};
pub use message::{Message, Part, Role};
pub use model::{CONTEXT_OVERFLOW, MODEL, ModelExecutor, OUTPUT_LIMIT, over_limit};
pub use output::close_with_parts;
pub use profile::{Input, Models, Price, Profile};
pub use prompts::SUMMARISE;
pub use render::{Target, render};
pub use reply::{Delta, Parser, Reply, Stop, Usage};
pub use search::{CALL_TOOL, TOOL_SEARCH, best, call_tool, search, tool_search};
pub use session::{SESSION_READ, SESSIONS};
pub use sign_in::SignIns;
pub use source::REF;
pub use subagent::{Subagent, subagent_tool};
pub use toolbox::{Toolbox, check};
pub use toolset::{Reach, Toolsets};
pub use turn::{Actions, Closed, Turn, background, command, nodes, path, said, unanswered, user};
pub use units::size;
pub use worker::Worker;
