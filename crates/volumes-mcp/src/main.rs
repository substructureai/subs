//! Files with history for any agent that speaks MCP.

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

mod git;
mod local;
mod pages;
mod server;

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use clap::{Args, Parser};
use rmcp::ServiceExt;
use rmcp::transport::stdio;
use substructure_volumes::{Audience, MAIN, Metadata, Volumes};

use local::Local;
use server::Server;

/// The largest file kept, in bytes.
const MAX_FILE: u64 = 32 << 20;

#[derive(Parser)]
#[command(version, about = "Files with history, for any agent")]
enum Cli {
    /// Serve volumes over MCP, on standard input and output.
    Mcp {
        /// The agent's own volume, by name. It is made if there is none.
        #[arg(long, default_value = "files")]
        volume: String,
        #[command(flatten)]
        at: At,
    },
    /// Move a volume's main to the files of a git repository at a commit.
    Import {
        /// The repository.
        repo: PathBuf,
        /// The commit, or a branch or tag.
        #[arg(long, default_value = "HEAD")]
        commit: String,
        /// The volume, by name. The repository's own name if left out.
        #[arg(long)]
        volume: Option<String>,
        #[command(flatten)]
        at: At,
    },
    /// Show published pages to a browser on this computer.
    Pages {
        #[command(flatten)]
        at: At,
    },
    /// List the published pages.
    List {
        #[command(flatten)]
        at: At,
    },
    /// Let anyone who has a page's link open it, wherever pages are served to others.
    Share {
        /// The page's link, or its address.
        page: String,
        #[command(flatten)]
        at: At,
    },
    /// Make a page private again.
    Unshare {
        /// The page's link, or its address.
        page: String,
        #[command(flatten)]
        at: At,
    },
}

#[derive(Args)]
struct At {
    /// Where the files are kept. ~/.files/files.db if left out.
    #[arg(long, env = "FILES_DATA")]
    data: Option<PathBuf>,
    /// The port pages are at on this computer.
    #[arg(long, default_value_t = pages::PORT)]
    port: u16,
}

#[tokio::main]
async fn main() -> Result<()> {
    match Cli::parse() {
        Cli::Mcp { volume, at } => {
            let port = at.port;
            let server = Server::new(Local::new(at.open()?, volume, port));
            server.serve(stdio()).await?.waiting().await?;
        }
        Cli::Import {
            repo,
            commit,
            volume,
            at,
        } => import(&repo, &commit, volume, at).await?,
        Cli::Pages { at } => {
            let port = at.port;
            let all = at.open()?;
            let person = local::person(&all).await?;
            eprintln!("Pages are at http://<address>.localhost:{port}/");
            pages::serve(all, person, port).await?;
        }
        Cli::List { at } => {
            let port = at.port;
            let all = at.open()?;
            let pages = all.artifacts(&local::person(&all).await?).await?;
            for page in &pages {
                let (title, seen) = (&page.title, said(page.audience));
                println!("{}  {title} ({seen})", pages::url(page, port));
            }
        }
        Cli::Share { page, at } => set_audience(&page, at, Audience::Link).await?,
        Cli::Unshare { page, at } => set_audience(&page, at, Audience::Private).await?,
    }
    Ok(())
}

async fn import(repo: &Path, commit: &str, volume: Option<String>, at: At) -> Result<()> {
    let name = match volume {
        Some(name) => name,
        None => {
            let repo = repo.canonicalize();
            let repo = repo.context("opening the repository")?;
            let name = repo.file_name().context("give the volume a name")?;
            name.to_string_lossy().into_owned()
        }
    };
    let found = git::read(repo, commit, MAX_FILE)?;
    let all = at.open()?;
    let person = local::person(&all).await?;
    let none = Metadata::default();
    let volume = all.find_or_create(&person, &name, none).await?.id;
    let last = all.snapshot(&person, &volume, MAIN).await?;
    if last.parent.is_some() && last.metadata.get(git::COMMIT).is_none() {
        bail!("{name} has changes that are not from a repository, and this would replace them");
    }
    let (count, id) = (found.files.len(), found.id);
    let (what, from) = (
        format!("import commit {id}"),
        Metadata::from([(git::COMMIT, id.as_str())]),
    );
    let made = all
        .import(&person, &volume, MAIN, found.files, &what, from)
        .await?;
    for left_out in found.left_out {
        eprintln!("left out {left_out}");
    }
    println!("{name}: {count} files of commit {id}, at ref {made}");
    Ok(())
}

async fn set_audience(page: &str, at: At, audience: Audience) -> Result<()> {
    let host = page.split_once("://").map_or(page, |(_, rest)| rest);
    let address = host.split(['.', '/', ':']).next().unwrap_or(host);
    let all = at.open()?;
    let person = local::person(&all).await?;
    let page = all.set_audience(&person, address, audience).await?;
    println!("{}: {}", page.title, said(audience));
    Ok(())
}

fn said(audience: Audience) -> &'static str {
    match audience {
        Audience::Private => "private",
        Audience::Link => "anyone with the link",
    }
}

impl At {
    fn open(self) -> Result<Volumes> {
        let data = match self.data {
            Some(data) => data,
            None => {
                let home = std::env::home_dir().context("no home directory: give --data")?;
                home.join(".files/files.db")
            }
        };
        if let Some(dir) = data.parent() {
            std::fs::create_dir_all(dir).with_context(|| format!("making {}", dir.display()))?;
        }
        Volumes::open(&data, MAX_FILE).with_context(|| format!("opening {}", data.display()))
    }
}
