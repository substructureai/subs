//! Agent sessions on substructure.
//!
//! The engine stores and runs; a worker decides. A worker is an executor
//! for `decide` calls: it reads the decision's [`Turn`], and answers with
//! [`Actions`] through [`command`]. The default [`Worker`] is built only
//! from the parts below, and a custom worker can reuse or replace any of
//! them:
//!
//! - [`Toolbox`]: an agent and its model block by name, its model's
//!   [`Profile`], the agent's [`Settings`] with its MCP tools, a
//!   [`ModelCall`] that stores them and names them by hash, and
//!   [`Toolbox::attach`], which decides which files a message shows.
//! - [`Turn`]: the request, and the calls under it that closed, each a
//!   [`Closed`] that gives the model's answer or a tool result.
//! - [`user`]: a request as a user message.
//! - [`Actions`]: append messages, ask the model, follow its answer, run
//!   tools, make other calls such as an `interrupt`, and finish or fail.
//! - [`Rules`] and [`read_attachment`]: the default worker's own choices,
//!   from its settings, `[agent.NAME.default]`.
//!
//! A tool names the kind of call that runs it: `mcp` for MCP tools,
//! `files` for file tools, or a custom worker's own kind and executor. An
//! executor that returns parts can close with [`close_with_parts`], which
//! keeps big text in a blob.
//!
//! ```ignore
//! struct Echo(Toolbox);
//!
//! #[async_trait]
//! impl Executor for Echo {
//!     async fn run(&self, run: Run) -> Command {
//!         command(&run, self.decide(&run).await)
//!     }
//! }
//!
//! impl Echo {
//!     async fn decide(&self, run: &Run) -> Result<Actions, String> {
//!         let turn = Turn::read(run)?;
//!         let agent = self.0.agent(&turn.branch.worker).await?;
//!         let settings = self.0.settings(&agent).await?;
//!         let call = self.0.model_call(&agent, &settings).await?;
//!         let mut actions = Actions::new(&turn);
//!         let Some(request) = &turn.request else {
//!             return Ok(actions);
//!         };
//!         if !turn.model_asked() {
//!             actions.append(&user(request)?);
//!             actions.ask_model(&call);
//!         }
//!         for closed in &turn.closed {
//!             match closed.answer() {
//!                 Some(Ok(answer)) => actions.follow(&answer, &settings),
//!                 Some(Err(reason)) => actions.fail(reason),
//!                 None => {
//!                     if let Some(result) = closed.tool_result() {
//!                         actions.append(&result);
//!                     }
//!                 }
//!             }
//!         }
//!         if actions.idle() && turn.model_asked() {
//!             actions.ask_model(&call);
//!         }
//!         Ok(actions)
//!     }
//! }
//! ```

mod anthropic;
mod attachment;
mod blob;
mod call;
mod catalog;
mod config;
mod error;
mod files;
mod mcp;
mod message;
mod model;
mod openai;
mod output;
mod profile;
mod render;
mod reply;
mod rules;
mod toolbox;
mod turn;
mod units;
mod worker;

pub use attachment::{File, read_attachment};
pub use blob::{Contents, Kind};
pub use call::{ModelCall, Provider, Settings, Tool};
pub use catalog::{Agent, Catalog, CatalogError, Llm, Manifest, McpServer};
pub use config::Config;
pub use error::Error;
pub use files::{FILES, FilesExecutor};
pub use mcp::{MCP, McpExecutor};
pub use message::{Message, Part, Role};
pub use model::{MODEL, ModelExecutor};
pub use output::close_with_parts;
pub use profile::{Input, Profile, Profiles};
pub use render::render;
pub use reply::{Delta, Parser, Reply, Stop, Usage};
pub use rules::Rules;
pub use toolbox::Toolbox;
pub use turn::{Actions, Closed, Turn, command, user};
pub use units::size;
pub use worker::Worker;
