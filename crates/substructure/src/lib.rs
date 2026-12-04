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

mod actor;
mod branch;
mod call;
mod command;
mod event;
mod history;
mod ids;
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::unreachable
)]
mod kit;
mod rules;
mod store;
mod work;

pub use actor::Actor;
pub use branch::Branch;
pub use call::{BRANCH, Call, DECIDE, Outcome};
pub use command::{Action, Close, Command, Decision, Error, Fork, NewCall, Refused, Reset};
pub use event::Event;
pub use history::Node;
pub use ids::{BranchName, CallId, Id, NodeId, Position, Time};
pub use kit::check_store;
pub use store::{Commit, Fenced, MemoryStore, Store};
