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

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Result;
use clap::Parser;
use subs_v2::{Config, serve};
use tokio::net::TcpListener;
use tracing_subscriber::EnvFilter;

#[derive(Parser)]
#[command(about = "Serve agents")]
enum Cli {
    /// Serve the agents in the config file.
    Serve {
        #[arg(long, default_value = "subs.toml")]
        config: PathBuf,
    },
}

fn main() -> Result<()> {
    tokio::runtime::Runtime::new()?.block_on(run(Cli::parse()))
}

async fn run(cli: Cli) -> Result<()> {
    match cli {
        Cli::Serve { config } => {
            let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into());
            let logs = tracing_subscriber::fmt().with_env_filter(filter);
            logs.with_writer(std::io::stderr).init();
            let config = Config::read(&config)?;
            let env = |name: &str| std::env::var(name).ok();
            let manifest = config.manifest(env)?;
            let key = config.api_key(env)?;
            let listener = TcpListener::bind((config.host.as_str(), config.port)).await?;
            tokio::select! {
                served = serve(&config, Arc::new(manifest), key, listener) => served,
                _ = tokio::signal::ctrl_c() => Ok(()),
            }
        }
    }
}
