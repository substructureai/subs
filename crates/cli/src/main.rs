use std::path::PathBuf;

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
#[command(about = "Serve an agent, and chat with it")]
enum Cli {
    /// Serve the agent in the config file.
    Serve {
        #[arg(long, default_value = "subs.toml")]
        config: PathBuf,
    },
    /// Chat with a session, a new one unless given.
    Chat {
        #[arg(long)]
        session: Option<String>,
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
            let api = config.api(|name| std::env::var(name).ok())?;
            let listener = TcpListener::bind(&config.listen).await?;
            tokio::select! {
                served = serve(config, api, listener) => served,
                _ = tokio::signal::ctrl_c() => Ok(()),
            }
        }
        Cli::Chat { session, url } => {
            let session = session.unwrap_or_else(|| Uuid::new_v4().to_string());
            let lines = typed(DefaultEditor::new()?);
            chat(&url, &session, lines, std::io::stdout()).await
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
