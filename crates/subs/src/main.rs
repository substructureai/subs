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
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use clap::Parser;
use subs::{Config, connect, serve};
use tokio::net::TcpListener;
use tokio::time::sleep;
use tracing_subscriber::EnvFilter;

/// How long requests have to finish once the process is asked to stop.
/// Calls still running are run again on the next start.
const GRACE: Duration = Duration::from_secs(5);

#[derive(Parser)]
#[command(version, about = "Serve agents")]
enum Cli {
    /// Serve the agents in the config file.
    Serve {
        #[arg(long, default_value = "subs.toml")]
        config: PathBuf,
    },
    /// Sign an owner in to an MCP server, in a browser on this machine.
    Connect {
        /// The server's name in the config file.
        name: String,
        /// The owner whose sessions use the sign-in.
        #[arg(long)]
        owner: String,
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
            let keys = config.keys(env)?;
            let listener = TcpListener::bind((config.host.as_str(), config.port)).await?;
            let served = serve(&config, Arc::new(manifest), keys, listener, stopped());
            tokio::select! {
                served = served => served,
                _ = async { stopped().await; sleep(GRACE).await } => {
                    tracing::warn!("stopped before every request finished");
                    Ok(())
                }
            }
        }
        Cli::Connect {
            name,
            owner,
            config,
        } => {
            let config = Config::read(&config)?;
            let env = |name: &str| std::env::var(name).ok();
            let (manifest, keys) = (config.manifest(env)?, config.keys(env)?);
            let show = |link: &str| {
                println!("Open this link to sign in to {name}:\n\n  {link}\n");
                open(link);
            };
            let connected = connect(&config, Arc::new(manifest), keys, &owner, &name, show);
            tokio::select! {
                connected = connected => println!("{}", connected?),
                _ = stopped() => {}
            }
            Ok(())
        }
    }
}

/// When the process is asked to stop: on Ctrl-C, or SIGTERM, as
/// containers are stopped.
async fn stopped() {
    let interrupted = async {
        if tokio::signal::ctrl_c().await.is_err() {
            std::future::pending::<()>().await;
        }
    };
    #[cfg(unix)]
    let terminated = async {
        use tokio::signal::unix::{SignalKind, signal};
        match signal(SignalKind::terminate()) {
            Ok(mut terminated) => {
                terminated.recv().await;
            }
            Err(_) => std::future::pending().await,
        }
    };
    #[cfg(not(unix))]
    let terminated = std::future::pending::<()>();
    tokio::select! {
        _ = interrupted => {}
        _ = terminated => {}
    }
}

/// Opens `link` in the browser, if it can.
fn open(link: &str) {
    let program = match std::env::consts::OS {
        "macos" => "open",
        "windows" => "explorer",
        _ => "xdg-open",
    };
    let mut open = std::process::Command::new(program);
    let open = open.arg(link).stdout(Stdio::null()).stderr(Stdio::null());
    if let Ok(mut opened) = open.spawn() {
        std::thread::spawn(move || opened.wait());
    }
}
