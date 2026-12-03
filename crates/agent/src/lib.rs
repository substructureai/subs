//! Agent sessions on substructure.
//!
//! The engine stores and runs; a worker decides. A worker is an executor
//! for `decide` calls: it reads the decision's [`Turn`], and answers with
//! [`Actions`] through [`command`]. [`executors`] wires it beside the
//! model, MCP, file and timer executors, as the default worker; an agent
//! can name a [`RemoteWorker`] instead, and a kind of call a
//! [`RemoteExecutor`], each asked over HTTP. The default [`Worker`] is built only from the
//! parts below, and a custom worker can reuse or replace any of them:
//!
//! - [`Toolbox`]: an agent by name, its model's [`Profile`], the agent's
//!   [`Settings`] with its MCP tools, a [`ModelCall`] that stores them and
//!   names them by hash, [`Toolbox::offered`], the settings a model call
//!   was made with, [`Toolbox::subagents`], the tools that start an
//!   agent's [`Subagent`]s and `wait` for detached ones, and
//!   [`Toolbox::attach`], which decides which files a message shows.
//! - [`Turn`]: the request, the calls under it that closed since the
//!   last decision, each a [`Closed`] that gives the model's answer or a
//!   tool result, and the requests queued behind it. Calls made before a
//!   reset are left out.
//! - [`user`]: a request as a user message, a subagent's task or a
//!   detached subagent's answer included.
//! - [`Actions`]: append messages, ask the model, follow its answer, run
//!   tools, run subagents on branches of their own as a [`Lineage`] says,
//!   answer `wait`s, make other calls such as an `interrupt`, and finish
//!   or fail.
//! - [`Rules`] and [`read_attachment`]: the default worker's own choices,
//!   from its settings, `[agent.NAME.default]`.
//!
//! A tool names the kind of call that runs it: `mcp` for MCP tools,
//! `files` for file tools, `branch` for subagents, or a custom worker's
//! own kind and executor. An executor that returns parts can close with
//! [`close_with_parts`], which keeps big text in a blob.
//!
//! The default worker's turn, less its config requests and what it keeps
//! in the branch's state: the files shown, the branch's depth, whether it
//! was forked, and its detached subagents still working:
//!
//! ```ignore
//! struct Plain(Toolbox);
//!
//! #[async_trait]
//! impl Executor for Plain {
//!     async fn run(&self, run: Run) -> Command {
//!         command(&run, self.decide(&run).await)
//!     }
//! }
//!
//! impl Plain {
//!     async fn decide(&self, run: &Run) -> Result<Actions, String> {
//!         let turn = Turn::read(run)?;
//!         let agent = self.0.agent(&turn.branch.worker).await?;
//!         let mut rules = Rules::of(&self.0.profile(&agent).await?, &agent, 0)?;
//!         let mut settings = self.0.settings(&agent).await?;
//!         settings.offer(read_attachment())?;
//!         let mut lineage = Lineage {
//!             depth: turn.depth(),
//!             max_depth: rules.max_depth,
//!             ..Lineage::default()
//!         };
//!         if lineage.depth < rules.max_depth {
//!             for tool in self.0.subagents(&agent, rules.subagent_tools).await? {
//!                 settings.offer(tool)?;
//!             }
//!         }
//!         let session = Some(run.session.clone());
//!         let call = self.0.model_call(&agent, &settings, session).await?;
//!         let mut actions = Actions::new(&turn);
//!         let Some(request) = &turn.request else {
//!             return Ok(actions);
//!         };
//!         if !turn.model_asked() {
//!             for id in &turn.unanswered {
//!                 actions.append(&Message::failed(id, "The request ended before this call did."));
//!             }
//!             let message = self.0.attach(user(request)?, |file| rules.not_shown(file));
//!             actions.append(&rules.name_pdfs(message.await?));
//!             actions.ask_model(&call);
//!         }
//!         for closed in &turn.closed {
//!             match (closed.answer(), rules.tool_result(closed)) {
//!                 (Some(Ok(answer)), _) => {
//!                     actions.follow(&answer, &self.0.offered(closed).await?, &mut lineage)
//!                 }
//!                 (Some(Err(reason)), _) => actions.fail(reason),
//!                 (None, Some(result)) if closed.call.kind == FILES => actions.append(&result),
//!                 (None, Some(result)) => {
//!                     let result = self.0.attach(result, |file| rules.not_shown(file));
//!                     actions.append(&rules.name_pdfs(result.await?));
//!                 }
//!                 (None, None) => {}
//!             }
//!         }
//!         for result in actions.answer_waits(&turn.queued, &mut lineage) {
//!             let result = self.0.attach(result, |file| rules.not_shown(file));
//!             actions.append(&rules.name_pdfs(result.await?));
//!         }
//!         actions.ask_if_idle(&call);
//!         rules.clamp(&mut actions.list);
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
mod subagent;
mod toolbox;
mod turn;
mod units;
mod worker;

pub use attachment::{File, read_attachment};
pub use blob::{Contents, Kind};
pub use call::{ModelCall, Provider, Settings, Tool};
pub use catalog::{
    Agent, Base, Catalog, Headers, Llm, Manifest, McpServer, RemoteExecutor, RemoteWorker, Secret,
};
pub use config::Config;
pub use error::Error;
pub use executors::{AgentExecutors, TIMER, executors};
pub use files::{FILES, FilesExecutor};
pub use mcp::{MCP, McpExecutor};
pub use message::{Message, Part, Role};
pub use model::{MODEL, ModelExecutor};
pub use output::close_with_parts;
pub use profile::{Input, Profile, Profiles};
pub use render::render;
pub use reply::{Delta, Parser, Reply, Stop, Usage};
pub use rules::Rules;
pub use subagent::{Context, Lineage, Mode, Subagent, SubagentTools, WAIT, subagent_tools};
pub use toolbox::Toolbox;
pub use turn::{Actions, Closed, Turn, command, path, user};
pub use units::size;
pub use worker::Worker;
