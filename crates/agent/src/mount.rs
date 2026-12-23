use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde::Deserialize;
use serde_json::json;
use substructure_workspaces::git::{self, COMMIT};
use substructure_workspaces::{Caller, Change, Metadata, Workspaces};
use tokio::sync::Mutex;
use tokio::time::Instant;

use crate::Catalog;
use crate::error::say;
use crate::space::At;

/// How long after a source was last looked at it is looked at again.
const EVERY: Duration = Duration::from_secs(60);

/// The largest file read from a source, in bytes.
const MAX_FILE: u64 = 8 << 20;

/// The metadata that says which mount a workspace holds.
const MOUNT: &str = "subs.mount";

/// Files from outside that sessions read as the folder `NAME/`,
/// `[mount.NAME]`.
#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct Mount {
    /// What it is, which the model is told.
    #[serde(default)]
    pub description: Option<String>,
    /// Refuses the fields of neither.
    #[serde(flatten)]
    pub source: Source,
}

/// Where a mount's files are from: its `type`, and that type's settings.
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Source {
    Git(Git),
}

/// The files of a commit of a git repository on this machine. Something
/// else fetches it.
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Git {
    pub path: PathBuf,
    /// The commit read, or the branch or tag.
    #[serde(default = "head")]
    pub commit: String,
}

fn head() -> String {
    "HEAD".into()
}

/// What a source has now.
struct Read {
    files: Vec<(String, Vec<u8>)>,
    /// Names this state of it, to tell when it changes. None to read it
    /// again whatever it is.
    state: Option<String>,
    /// What the version that keeps it says of it.
    about: Metadata,
    /// What was left out, and why.
    left_out: Vec<String>,
}

impl Mount {
    /// With a path it names taken from `dir`.
    pub fn beside(mut self, dir: &Path) -> Self {
        match &mut self.source {
            Source::Git(git) => git.path = dir.join(&git.path),
        }
        self
    }
}

impl Source {
    /// What it has now, or none if that is still `last`.
    async fn read(&self, last: Option<String>) -> Result<Option<Read>, String> {
        match self {
            Source::Git(git) => git.read(last).await,
        }
    }
}

impl Git {
    async fn read(&self, last: Option<String>) -> Result<Option<Read>, String> {
        let from = self.clone();
        let read = tokio::task::spawn_blocking(move || {
            let id = git::commit(&from.path, &from.commit)?;
            match last.as_ref() == Some(&id) {
                true => Ok(None),
                false => git::read(&from.path, &id, MAX_FILE).map(Some),
            }
        });
        let read = read.await.map_err(say)?.map_err(say)?;
        Ok(read.map(|read| Read {
            files: read.files,
            about: Metadata::from([(COMMIT, read.id.as_str())]),
            state: (!read.partial).then_some(read.id),
            left_out: read.left_out,
        }))
    }
}

/// Each tenant's mounts, each kept in a workspace with a version for each
/// change read.
#[derive(Clone)]
pub struct Mounts {
    all: Workspaces,
    catalog: Arc<dyn Catalog>,
    known: Arc<Mutex<HashMap<(String, String), Known>>>,
}

#[derive(Clone)]
struct Known {
    at: At,
    /// See [`Read::state`].
    state: Option<String>,
    mount: Mount,
    looked: Instant,
}

impl Mounts {
    pub fn new(all: Workspaces, catalog: Arc<dyn Catalog>) -> Self {
        Self {
            all,
            catalog,
            known: Arc::default(),
        }
    }

    /// Mount `name` in the catalog.
    pub async fn mount(&self, tenant: &str, name: &str) -> Result<Mount, String> {
        let mount = self.catalog.mount(tenant, name).await?;
        mount.ok_or_else(|| format!("no mount is named {name}"))
    }

    /// The workspace of `tenant`'s mount `name`, as its source has it now. If
    /// it can't be read, that is the last one read, if there is one.
    pub async fn at(&self, tenant: &str, name: &str) -> Result<At, String> {
        let mount = self.mount(tenant, name).await?;
        let mut known = self.known.lock().await;
        let key = (tenant.to_owned(), name.to_owned());
        let had = known
            .get(&key)
            .filter(|known| known.mount == mount)
            .cloned();
        if let Some(had) = had.as_ref().filter(|had| had.looked.elapsed() < EVERY) {
            return Ok(had.at.clone());
        }
        let now = match self.read(tenant, name, &mount, had.as_ref()).await {
            Ok(now) => now,
            Err(error) => {
                tracing::warn!(error, tenant, name, "could not read a mount");
                let mut last = had.ok_or(error)?;
                last.looked = Instant::now();
                last
            }
        };
        let at = now.at.clone();
        known.insert(key, now);
        Ok(at)
    }

    async fn read(
        &self,
        tenant: &str,
        name: &str,
        mount: &Mount,
        had: Option<&Known>,
    ) -> Result<Known, String> {
        let last = had.and_then(|had| had.state.clone());
        let read = mount.source.read(last).await?;
        let (Some(read), looked) = (read, Instant::now()) else {
            let had = had.cloned().ok_or("the mount was not read")?;
            return Ok(Known {
                looked: Instant::now(),
                ..had
            });
        };
        for left_out in &read.left_out {
            tracing::info!(tenant, name, "left out {left_out}");
        }
        let owner = self.owner(tenant).await?;
        let mark = Metadata::from([(MOUNT, name)]);
        let kept = self.all.list(&owner, mark.clone()).await.map_err(say)?;
        let kept = match kept.into_iter().next() {
            Some(kept) => kept,
            None => {
                let made = self.all.create(&owner, name, None, mark).await;
                made.map_err(say)?
            }
        };
        let import = Change::Import {
            to: String::new(),
            files: read.files,
        };
        let changed = self
            .all
            .change(&owner, &kept.id, import, read.about, None)
            .await;
        Ok(Known {
            at: At {
                id: kept.id,
                version: changed.map_err(say)?.version,
            },
            state: read.state,
            mount: mount.clone(),
            looked,
        })
    }

    async fn owner(&self, tenant: &str) -> Result<Caller, String> {
        let person = self.all.person(&owner(tenant)).await;
        Ok(Caller::Person(person.map_err(say)?))
    }
}

/// The name workspaces know the owner of `tenant`'s mounts by, no
/// session's owner's.
pub fn owner(tenant: &str) -> String {
    json!(["subs.mounts", tenant]).to_string()
}
