use std::path::PathBuf;

use anyhow::Result;
use clap::Parser;
use subs_v2::{Config, serve};
use tokio::net::TcpListener;
use tracing_subscriber::EnvFilter;

#[derive(Parser)]
#[command(about = "Serve an agent, and chat with it")]
enum Cli {
    /// Serve the agent in the config file.
    Serve {
        #[arg(long, default_value = "subs.toml")]
        config: PathBuf,
    },
}

#[tokio::main]
async fn main() -> Result<()> {
    match Cli::parse() {
        Cli::Serve { config } => {
            let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into());
            let logs = tracing_subscriber::fmt().with_env_filter(filter);
            logs.with_writer(std::io::stderr).init();
            let config = Config::read(&config)?;
            let api = config.api(|name| std::env::var(name).ok())?;
            let listener = TcpListener::bind(&config.listen).await?;
            tokio::select! {
                served = serve(config, api, listener) => served,
                _ = tokio::signal::ctrl_c() => Ok(()),
            }
        }
    }
}
