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

use std::io::{ErrorKind, Write};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, anyhow};
use chrono::{DateTime, FixedOffset, Local};
use clap::{Args, Parser, Subcommand, ValueEnum};
use subs::{Api, Config, Log, Summary, connect, events, serve, sessions, watch};
use substructure::{Position, Time};
use tokio::net::TcpListener;
use tokio::time::sleep;
use tracing_subscriber::EnvFilter;

/// How long requests have to finish once the process is asked to stop.
/// Calls still running are run again on the next start.
const GRACE: Duration = Duration::from_secs(5);

/// What is logged unless `RUST_LOG` says. rmcp logs each request at `info`.
const LOGGED: &str = "info,rmcp=warn";

#[derive(Parser)]
#[command(version, about = "Serve agents")]
enum Cli {
    /// Serve the agents in the config file.
    Serve {
        #[arg(long, default_value = "subs.toml")]
        config: PathBuf,
    },
    /// Sign an owner in to an MCP server, through the subs at the config's
    /// public_url.
    Connect {
        /// The server's name in the config file.
        name: String,
        /// The owner whose sessions use the sign-in.
        #[arg(long)]
        owner: String,
        #[arg(long, default_value = "subs.toml")]
        config: PathBuf,
    },
    /// Look at sessions, through the subs at the config's public_url, or on
    /// this machine if it has none.
    Session(Session),
}

#[derive(Args)]
struct Session {
    #[arg(long, default_value = "subs.toml", global = true)]
    config: PathBuf,
    #[command(subcommand)]
    look: Look,
}

#[derive(Subcommand)]
enum Look {
    /// The sessions last active, the latest first.
    List {
        /// Only this owner's.
        #[arg(long)]
        owner: Option<String>,
        /// Only those running, or whose last request closed so.
        #[arg(long)]
        status: Option<Status>,
        #[arg(long, default_value_t = 50)]
        limit: usize,
    },
    /// A session's requests, and the calls each made. What people and
    /// models said is left out unless asked for.
    Show {
        session: String,
        /// Also what was said.
        #[arg(long, conflicts_with_all = ["call", "json"])]
        text: bool,
        /// All of one call: the number its line starts with.
        #[arg(long, value_name = "NUMBER")]
        call: Option<Position>,
        /// The log's events, a line each.
        #[arg(long, conflicts_with = "call")]
        json: bool,
    },
    /// A session's last request, then what happens, as it happens.
    Watch {
        session: String,
        /// Also what is said.
        #[arg(long)]
        text: bool,
    },
}

#[derive(Clone, Copy, ValueEnum)]
#[value(rename_all = "snake_case")]
enum Status {
    Running,
    Ok,
    Error,
    Cancelled,
    TimedOut,
}

fn main() -> Result<()> {
    tokio::runtime::Runtime::new()?.block_on(run(Cli::parse()))
}

async fn run(cli: Cli) -> Result<()> {
    match cli {
        Cli::Serve { config } => {
            let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| LOGGED.into());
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
            let show = |link: &str| {
                println!("Open this link to sign in to {name}:\n\n  {link}\n");
                open(link);
            };
            let connected = connect(&config, env, &owner, &name, show);
            tokio::select! {
                connected = connected => println!("{}", connected?),
                _ = stopped() => {}
            }
            Ok(())
        }
        Cli::Session(Session { config, look }) => {
            let config = Config::read(&config)?;
            let api = Api::of(&config, |name| std::env::var(name).ok())?;
            tokio::select! {
                looked = self::look(look, api) => looked,
                _ = stopped() => Ok(()),
            }
        }
    }
}

async fn look(look: Look, api: Api) -> Result<()> {
    match look {
        Look::List {
            owner,
            status,
            limit,
        } => {
            let status = status.as_ref().and_then(ValueEnum::to_possible_value);
            let status = status.as_ref().map(|status| status.get_name());
            say(&table(
                &sessions(&api, owner.as_deref(), status, limit).await?,
            ))?;
        }
        Look::Show {
            session,
            json: true,
            ..
        } => {
            for event in events(&api, &session).await? {
                if !say(&format!("{}\n", serde_json::to_string(&event)?))? {
                    break;
                }
            }
        }
        Look::Show {
            session,
            text,
            call,
            ..
        } => {
            let mut log = Log::new(local, text);
            for event in events(&api, &session).await? {
                log.add(event, Time::now());
            }
            say(&match call {
                None => log.show(Time::now()),
                Some(call) => log
                    .call(call, Time::now())
                    .ok_or_else(|| anyhow!("no call of {session} opened at {call}"))?,
            })?;
        }
        Look::Watch { session, text } => {
            let mut log = Log::new(local, text);
            let before = events(&api, &session).await?;
            let since = before.len();
            let shown: Vec<_> = before
                .into_iter()
                .map(|event| log.add(event, Time::now()))
                .collect();
            for shown in shown.into_iter().skip(log.last()).flatten() {
                say(&shown)?;
            }
            let see = |event| {
                log.add(event, Time::now())
                    .map_or(Ok(true), |shown| say(&shown))
            };
            watch(&api, &session, since, see).await?;
        }
    }
    Ok(())
}

fn table(sessions: &[Summary]) -> String {
    let widest = |each: fn(&Summary) -> &str, name: &str| {
        let widths = sessions.iter().map(|session| each(session).chars().count());
        widths.max().unwrap_or(0).max(name.len())
    };
    let name = widest(|session| &session.session, "SESSION");
    let owner = widest(|session| &session.owner, "OWNER");
    let mut table = format!(
        "{:name$}  {:owner$}  {:9}  LAST\n",
        "SESSION", "OWNER", "STATUS"
    );
    for session in sessions {
        table += &format!(
            "{:name$}  {:owner$}  {:9}  {}\n",
            session.session,
            session.owner,
            session.status.as_deref().unwrap_or("-"),
            local(session.at).format("%Y-%m-%d %H:%M"),
        );
    }
    table
}

fn local(time: Time) -> DateTime<FixedOffset> {
    let time = i64::try_from(time.0)
        .ok()
        .and_then(DateTime::from_timestamp_millis);
    time.unwrap_or_default()
        .with_timezone(&Local)
        .fixed_offset()
}

/// Prints `text`, but for what a terminal would obey, as anyone may have
/// written it. False once nothing reads it, as after `| head`.
fn say(text: &str) -> Result<bool> {
    let hidden = |c: &char| c.is_control() && !matches!(c, '\n' | '\t');
    let text: String = text.chars().filter(|c| !hidden(c)).collect();
    let mut out = std::io::stdout().lock();
    match out.write_all(text.as_bytes()).and_then(|()| out.flush()) {
        Err(error) if error.kind() == ErrorKind::BrokenPipe => Ok(false),
        said => Ok(said.map(|()| true)?),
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
