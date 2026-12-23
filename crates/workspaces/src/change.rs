use rusqlite::Transaction;
use substructure_files::{Entry, Files, Kind, as_text, clean, replace};

use crate::access::{Acting, access, acting};
use crate::artifact::is_artifact;
use crate::db::Blobs;
use crate::workspace::{New, Tree, files_of, keep, tree};
use crate::{Caller, Can, Error, Metadata, Workspaces};

/// One change to a workspace's files. It makes one version, or none if it
/// changes nothing.
#[derive(Clone, Debug)]
pub enum Change {
    /// Makes file `path`, or replaces it if it is as it was at
    /// `if_version`. With no `mime`, a file keeps its own.
    Write {
        path: String,
        bytes: Vec<u8>,
        mime: Option<String>,
        if_version: Option<u64>,
    },
    /// Replaces text in file `path`: all of `edits` in order, or none.
    Edit { path: String, edits: Vec<Edit> },
    /// Adds a file to directory `dir`, under a free name if another file
    /// has `name`.
    Add {
        dir: String,
        name: String,
        bytes: Vec<u8>,
        mime: Option<String>,
    },
    /// Copies the file or directory `from`, as it was at `version`, or is,
    /// to `to`, in place of what is there.
    Copy {
        from: String,
        to: String,
        version: Option<u64>,
    },
    /// Deletes the file or directory `path`.
    Delete { path: String },
    /// Makes directory `to` hold `files`, by their paths below it, and
    /// nothing else.
    Import {
        to: String,
        files: Vec<(String, Vec<u8>)>,
    },
}

/// `old` for `new`, where `old` must match once, or with `all`, at every
/// match.
#[derive(Clone, Debug)]
pub struct Edit {
    pub old: String,
    pub new: String,
    pub all: bool,
}

/// What a change left.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Changed {
    /// The version it made, or the latest if it changed nothing.
    pub version: u64,
    pub path: String,
    /// What is at `path` now; none once deleted, and for the top.
    pub entry: Option<Entry>,
}

impl Workspaces {
    /// Makes `change` to the latest version. If another change comes
    /// first, it is made again to that one's, so neither is lost; but
    /// refused, as [`Error::Moved`], if the latest is not `latest`, when
    /// given. The version it makes keeps `metadata`.
    pub async fn change(
        &self,
        caller: &Caller,
        workspace: &str,
        change: Change,
        metadata: Metadata,
        latest: Option<u64>,
    ) -> Result<Changed, Error> {
        metadata.check()?;
        let (op, target) = (change.op(), change.target()?);
        let source = change.source().map(str::to_owned);
        loop {
            let (by, of) = (caller.clone(), workspace.to_owned());
            let (at, from) = (target.clone(), source.clone());
            let open = move |db: &Transaction| {
                let acting = acting(db, &by)?;
                permitted(db, &acting, &of, &at, from.as_deref())
            };
            let head = self.db.run(open).await?;
            if latest.is_some_and(|latest| latest != head.number) {
                return Err(Error::Moved(head.number));
            }
            let files = files_of(&self.db, &head.owner);
            let made = self.apply(&files, workspace, &head, &change).await;
            let (root, path) = made?;
            let entry = match path.is_empty() {
                true => None,
                false => files.find(root.as_deref(), &path).await?,
            };
            let changed = |version| Changed {
                version,
                path: path.clone(),
                entry,
            };
            if root == head.root {
                return Ok(changed(head.number));
            }
            let (by, of) = (caller.clone(), workspace.to_owned());
            let (at, from) = (target.clone(), source.clone());
            let (changed_path, metadata) = (path.clone(), metadata.clone());
            let save = move |db: &Transaction| {
                let acting = acting(db, &by)?;
                let now = permitted(db, &acting, &of, &at, from.as_deref())?;
                if now.number != head.number || now.owner != head.owner {
                    return Ok(None);
                }
                let new = New {
                    root: root.as_deref(),
                    op,
                    path: &changed_path,
                    metadata: &metadata,
                };
                Ok(Some(keep(db, &acting, &of, now.number, new)?))
            };
            if let Some(version) = self.db.run(save).await? {
                return Ok(changed(version));
            }
        }
    }

    /// The root `change` makes of `head`, and the path it changed.
    async fn apply(
        &self,
        files: &Files<Blobs>,
        workspace: &str,
        head: &Tree,
        change: &Change,
    ) -> Result<(Option<String>, String), Error> {
        let root = head.root.as_deref();
        match change {
            Change::Write {
                path,
                bytes,
                mime,
                if_version,
            } => {
                let path = clean(path)?;
                self.fits(&path, bytes)?;
                let there = files.find(root, &path).await?;
                let file = there.filter(|entry| entry.kind == Kind::File);
                match (if_version, &file) {
                    (None, Some(_)) => {
                        return Err(Error::NeedsVersion {
                            path,
                            now: head.number,
                        });
                    }
                    (Some(since), file) => {
                        let then = self.version(workspace, head, *since).await?;
                        let then = files.find(then.root.as_deref(), &path).await?;
                        if then.map(|entry| entry.hash) != file.as_ref().map(|e| e.hash.clone()) {
                            return Err(Error::Stale {
                                path,
                                since: *since,
                                now: head.number,
                            });
                        }
                    }
                    (None, None) => {}
                }
                let mime = mime.clone().or(file.and_then(|entry| entry.mime));
                let (root, _) = files.write(root, &path, bytes.clone(), mime).await?;
                Ok((Some(root), path))
            }
            Change::Edit { path, edits } => {
                let path = clean(path)?;
                let (entry, bytes) = files.read(root, &path).await?;
                let text = as_text(&bytes);
                let text = text.ok_or_else(|| substructure_files::Error::NotText(path.clone()))?;
                let mut text = text.to_owned();
                for edit in edits {
                    (text, _) = replace(&text, &edit.old, &edit.new, edit.all)?;
                }
                self.fits(&path, text.as_bytes())?;
                let written = files.write(root, &path, text.into_bytes(), entry.mime);
                Ok((Some(written.await?.0), path))
            }
            Change::Add {
                dir,
                name,
                bytes,
                mime,
            } => {
                let dir = clean(dir)?;
                self.fits(name, bytes)?;
                let added = files.add(root, &dir, name, bytes.clone(), mime.clone());
                let (root, path) = added.await?;
                Ok((Some(root), path))
            }
            Change::Copy { from, to, version } => {
                let (from, to) = (clean(from)?, clean(to)?);
                let then = match version {
                    Some(version) => self.version(workspace, head, *version).await?.root,
                    None => head.root.clone(),
                };
                if from.is_empty() && to.is_empty() {
                    return Ok((then, to));
                }
                let entry = match (from.as_str(), then) {
                    ("", Some(root)) => Some(Entry::dir("", root)),
                    ("", None) => None,
                    (from, then) => files.find(then.as_deref(), from).await?,
                };
                let entry = entry.ok_or(substructure_files::Error::NotFound(from))?;
                if to.is_empty() {
                    return match entry.kind {
                        Kind::Dir => Ok((Some(entry.hash), to)),
                        Kind::File => Err(substructure_files::Error::BadPath(to).into()),
                    };
                }
                Ok((Some(files.set(root, &to, entry).await?), to))
            }
            Change::Delete { path } => {
                let path = clean(path)?;
                Ok((files.remove(root, &path).await?, path))
            }
            Change::Import { to, files: new } => {
                let to = clean(to)?;
                for (path, bytes) in new {
                    self.fits(path, bytes)?;
                }
                let built = files.build(new.clone()).await?;
                if to.is_empty() {
                    return Ok((built, to));
                }
                let there = files.find(root, &to).await?;
                Ok(match (built, there) {
                    (_, Some(entry)) if entry.kind == Kind::File => {
                        return Err(substructure_files::Error::NotDir(to).into());
                    }
                    (Some(built), _) => {
                        let dir = Entry::dir("", built);
                        (Some(files.set(root, &to, dir).await?), to)
                    }
                    (None, Some(_)) => (files.remove(root, &to).await?, to),
                    (None, None) => (head.root.clone(), to),
                })
            }
        }
    }

    fn fits(&self, path: &str, bytes: &[u8]) -> Result<(), Error> {
        let size = bytes.len() as u64;
        match size <= self.max {
            true => Ok(()),
            false => Err(Error::TooBig {
                path: path.to_owned(),
                size,
                max: self.max,
            }),
        }
    }

    async fn version(&self, workspace: &str, head: &Tree, version: u64) -> Result<Tree, Error> {
        let (workspace, owner) = (workspace.to_owned(), head.owner.clone());
        let work = move |db: &Transaction| tree(db, &owner, &workspace, Some(version));
        self.db.run(work).await
    }
}

/// The latest tree, if `acting` can edit `target`, and read `source` if
/// there is one.
fn permitted(
    db: &Transaction,
    acting: &Acting,
    workspace: &str,
    target: &str,
    source: Option<&str>,
) -> Result<Tree, Error> {
    if let Some(source) = source {
        access(db, acting, workspace, source, Can::Read)?;
    }
    let access = access(db, acting, workspace, target, Can::Edit)?;
    if is_artifact(db, workspace)? {
        return Err(Error::Refused("only publishing changes a published page"));
    }
    tree(db, &access.owner, workspace, None)
}

impl Change {
    fn op(&self) -> &'static str {
        match self {
            Change::Write { .. } => "write",
            Change::Edit { .. } => "edit",
            Change::Add { .. } => "add",
            Change::Copy { .. } => "copy",
            Change::Delete { .. } => "delete",
            Change::Import { .. } => "import",
        }
    }

    /// The path it must be allowed to edit.
    fn target(&self) -> Result<String, Error> {
        Ok(clean(match self {
            Change::Write { path, .. } | Change::Edit { path, .. } | Change::Delete { path } => {
                path
            }
            Change::Add { dir, .. } => dir,
            Change::Copy { to, .. } | Change::Import { to, .. } => to,
        })?)
    }

    /// The path it must be allowed to read.
    fn source(&self) -> Option<&str> {
        match self {
            Change::Copy { from, .. } => Some(from),
            _ => None,
        }
    }
}
