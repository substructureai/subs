use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Result;
use clap::Parser;
use futures_util::{Stream, stream};
use rustyline::DefaultEditor;
use rustyline::error::ReadlineError;
use subs_v2::{Config, chat, serve};
use tokio::net::TcpListener;
use tracing_subscriber::EnvFilter;
use uuid::Uuid;

#[derive(Parser)]
#[command(about = "Serve agents, and chat with them")]
enum Cli {
    /// Serve the agents in the config file.
    Serve {
        #[arg(long, default_value = "subs.toml")]
        config: PathBuf,
    },
    /// Chat with a session, a new one unless given. A new session runs the
    /// config file's default agent unless given another.
    Chat {
        #[arg(long)]
        session: Option<String>,
        #[arg(long)]
        agent: Option<String>,
        #[arg(long, default_value = "subs.toml")]
        config: PathBuf,
        #[arg(long, default_value = "http://127.0.0.1:7420")]
        url: String,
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
            let manifest = config.manifest(|name| std::env::var(name).ok())?;
            let listener = TcpListener::bind(&config.listen).await?;
            tokio::select! {
                served = serve(&config.database, Arc::new(manifest), listener) => served,
                _ = tokio::signal::ctrl_c() => Ok(()),
            }
        }
        Cli::Chat {
            session,
            agent,
            config,
            url,
        } => {
            let agent = match agent {
                Some(agent) => agent,
                None => Config::read(&config)?.default_agent,
            };
            let session = session.unwrap_or_else(|| Uuid::new_v4().to_string());
            let lines = typed(DefaultEditor::new()?);
            chat(&url, &session, &agent, lines, std::io::stdout()).await
        }
    }
}

/// Lines typed at a prompt, each read when it is asked for. Ctrl-C clears
/// the line, and Ctrl-D ends them.
fn typed(editor: DefaultEditor) -> impl Stream<Item = String> + Unpin {
    Box::pin(stream::unfold(editor, |mut editor| async move {
        let read = move || (editor.readline("> "), editor);
        let (line, editor) = tokio::task::spawn_blocking(read).await.ok()?;
        match line {
            Ok(line) => Some((line, editor)),
            Err(ReadlineError::Interrupted) => Some((String::new(), editor)),
            Err(_) => None,
        }
    }))
}
