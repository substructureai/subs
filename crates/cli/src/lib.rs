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

mod chat;
mod config;
mod serve;

pub use chat::chat;
pub use config::{AgentBlock, Config};
pub use serve::serve;
