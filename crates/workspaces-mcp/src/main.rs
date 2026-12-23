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

mod local;
mod pages;
mod tools;

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use clap::{Args, Parser};
use rmcp::ServiceExt;
use rmcp::transport::stdio;
use substructure_workspaces::{Audience, Change, Metadata, Workspaces, git};

use local::Local;
use tools::Tools;

/// The largest file kept, in bytes.
const MAX_FILE: u64 = 32 << 20;

#[derive(Parser)]
#[command(version, about = "Files with history, for any agent")]
enum Cli {
    /// Serve a workspace over MCP, on standard input and output.
    Mcp {
        /// The workspace to open, by name. It is made if there is none.
        #[arg(long, default_value = "main")]
        workspace: String,
        #[command(flatten)]
        at: At,
    },
    /// Make a workspace hold the files of a git repository at a commit.
    Import {
        /// The repository.
        repo: PathBuf,
        /// The commit, or a branch or tag.
        #[arg(long, default_value = "HEAD")]
        commit: String,
        /// The workspace, by name. The repository's own name if left out.
        #[arg(long)]
        workspace: Option<String>,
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
        Cli::Mcp { workspace, at } => {
            let port = at.port;
            let server = Tools::new(Local::new(at.open()?, workspace), port);
            server.serve(stdio()).await?.waiting().await?;
        }
        Cli::Import {
            repo,
            commit,
            workspace,
            at,
        } => import(&repo, &commit, workspace, at).await?,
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

async fn import(repo: &Path, commit: &str, workspace: Option<String>, at: At) -> Result<()> {
    let name = match workspace {
        Some(name) => name,
        None => {
            let repo = repo.canonicalize();
            let repo = repo.context("opening the repository")?;
            let name = repo.file_name().context("give the workspace a name")?;
            name.to_string_lossy().into_owned()
        }
    };
    let found = git::read(repo, commit, MAX_FILE)?;
    let all = at.open()?;
    let person = local::person(&all).await?;
    let local = Local::new(all, name.clone());
    let workspace = local.workspace(&person).await?;
    let last = local.all.history(&person, &workspace, "", None, 1).await?;
    let last = last.first();
    if last.is_some_and(|last| last.op != "import") {
        bail!("{name} has changes that are not from a repository, and this would replace them");
    }
    let count = found.files.len();
    let files = Change::Import {
        to: String::new(),
        files: found.files,
    };
    let from = Metadata::from([(git::COMMIT, found.id.as_str())]);
    let latest = Some(last.map_or(0, |last| last.number));
    let made = local.all.change(&person, &workspace, files, from, latest);
    let version = made.await?.version;
    for left_out in found.left_out {
        eprintln!("left out {left_out}");
    }
    println!(
        "{name}: {count} files of commit {}, version {version}",
        found.id
    );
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
    fn open(self) -> Result<Workspaces> {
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
        Workspaces::open(&data, MAX_FILE).with_context(|| format!("opening {}", data.display()))
    }
}
