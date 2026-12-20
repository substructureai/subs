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

mod config;
mod connect;
mod serve;

pub use config::{Config, Keys};
pub use connect::connect;
pub use serve::{guard, serve};

/// The tenant every request is from.
const LOCAL: &str = "local";
