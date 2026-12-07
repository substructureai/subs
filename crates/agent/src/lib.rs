//! Agent sessions on substructure.
//!
//! The engine stores and runs; a worker decides. A worker is an executor
//! for `decide` calls: it reads the decision's [`Turn`], and answers with
//! [`Actions`] through [`command`]. [`executors`] wires it beside the
//! model, MCP, agent, file and timer executors, as the default worker; an agent
//! can name a [`RemoteWorker`] instead, and a kind of call a
//! [`RemoteExecutor`], each asked over HTTP.
//!
//! A path's [`Config`], everything its model calls are made with, is
//! [`fold`]ed from its config nodes; an `agent` call reads an agent as the
//! config a path starts with.
//!
//! The default [`Worker`] is built only from public parts, [`Toolbox`],
//! [`Turn`], [`user`], [`Actions`] and [`Config`], and a custom worker can
//! reuse or replace any of them: [`Worker::turn`] is how they fit.
//!
//! A tool names the kind of call that runs it: `mcp` for MCP tools,
//! `files` for file tools, `tool_search` for the search of deferred tools
//! and `call_tool` for a call by name, which the worker answers itself,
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

mod agent;
mod anthropic;
mod attachment;
mod blob;
mod call;
mod catalog;
mod compact;
mod config;
mod decide;
mod error;
mod executors;
mod files;
mod mcp;
mod message;
mod model;
mod openai;
mod output;
mod profile;
mod remote;
mod render;
mod reply;
mod rules;
mod search;
mod subagent;
mod toolbox;
mod turn;
mod units;
mod worker;

pub use agent::{AGENT, AgentExecutor};
pub use attachment::{File, read_attachment};
pub use blob::{Contents, Kind};
pub use call::{ModelCall, Provider, Tool};
pub use catalog::{
    Agent, Base, Catalog, Headers, Llm, Manifest, McpServer, RemoteExecutor, RemoteWorker, Secret,
};
pub use compact::{SUMMARISE, compacted, summarise};
pub use config::{CLIENT, Config, fold};
pub use error::Error;
pub use executors::{AgentExecutors, BUILT_IN, TIMER, executors};
pub use files::{FILES, FilesExecutor};
pub use mcp::{MCP, McpExecutor};
pub use message::{Message, Part, Role};
pub use model::{CONTEXT_OVERFLOW, MODEL, ModelExecutor};
pub use output::close_with_parts;
pub use profile::{Input, Price, Profile};
pub use render::{Target, render};
pub use reply::{Delta, Parser, Reply, Stop, Usage};
pub use search::{CALL_TOOL, TOOL_SEARCH, call_tool, search, tool_search};
pub use subagent::{Context, Subagent, subagent_tool};
pub use toolbox::{Toolbox, check};
pub use turn::{Actions, Closed, Turn, background, command, nodes, path, said, summarises, user};
pub use units::size;
pub use worker::Worker;
