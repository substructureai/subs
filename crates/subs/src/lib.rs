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

mod api;
mod config;
mod connect;
mod login;
mod page;
mod serve;
mod session;

pub use api::Api;
pub use config::{Config, Keys, LoginSettings};
pub use connect::connect;
pub use serve::{guard, serve};
pub use session::{Summary, events, sessions, watch};
pub use substructure_agent::Log;

/// The tenant every request is from.
const LOCAL: &str = "local";
