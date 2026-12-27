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
mod log;
mod serve;
mod session;

pub use api::Api;
pub use config::{Config, Keys};
pub use connect::connect;
pub use log::Log;
pub use serve::{guard, serve};
pub use session::{Summary, events, sessions, watch};

/// The tenant every request is from.
const LOCAL: &str = "local";
