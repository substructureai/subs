use rusqlite::Transaction;
use substructure_files::{Entry, Files, Kind, as_text, clean, replace};

use crate::access::{Acting, access, acting};
use crate::artifact::is_artifact;
use crate::db::Blobs;
use crate::snapshot::{New, branch, keep, move_branch, open, tree};
use crate::volume::files_of;
use crate::{Caller, Can, Error, Metadata, Volumes};

/// The most changes a snapshot names in what it says was done.
const NAMED: usize = 3;

/// One change to a volume's files.
#[derive(Clone, Debug)]
pub enum Change {
    /// Makes file `path`, or replaces it. With no `mime`, a file keeps its
    /// own.
    Write {
        path: String,
        bytes: Vec<u8>,
        mime: Option<String>,
    },
    /// Replaces text in file `path`: all of `edits` in order.
    Edit { path: String, edits: Vec<Edit> },
    /// Copies the file or directory `from`, as it is in the snapshot
    /// changed, or else at `of`, to `to`, in place of what is there.
    Copy {
        from: String,
        of: Option<Of>,
        to: String,
    },
    /// Deletes the file or directory `path`.
    Delete { path: String },
}

/// Where a copy is from, and who reads it there.
#[derive(Clone, Debug)]
pub struct Of {
    pub caller: Caller,
    pub volume: String,
    /// A snapshot's id, or a branch.
    pub at: String,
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
    /// The snapshot it made, or the one it was made to if it changed
    /// nothing.
    pub snapshot: String,
    /// Each path changed, and what is there now; none once deleted, and
    /// for the top. No paths if it changed nothing.
    pub paths: Vec<(String, Option<Entry>)>,
}

impl Volumes {
    /// Makes all of `changes`, in order, or none if one fails, to `volume`
    /// at `at`, a snapshot's id or a branch. They make one snapshot, which
    /// keeps `metadata`, and move no branch.
    pub async fn change(
        &self,
        caller: &Caller,
        volume: &str,
        at: &str,
        changes: Vec<Change>,
        metadata: Metadata,
    ) -> Result<Changed, Error> {
        metadata.check()?;
        let (by, of, at) = (caller.clone(), volume.to_owned(), at.to_owned());
        let needs = changes.iter().map(Change::needs);
        let needs = needs.collect::<Result<Vec<_>, _>>()?;
        let first = needs.clone();
        let first = move |db: &Transaction| {
            let owner = permitted(db, &acting(db, &by)?, &of, &first)?;
            tree(db, &owner, &of, &at)
        };
        let base = self.db.run(first).await?;
        let files = files_of(&self.db, &base.owner);
        let mut root = base.root.clone();
        let mut paths = Vec::new();
        for change in &changes {
            let from = match change {
                Change::Copy { from, of, .. } => {
                    let from = clean(from)?;
                    self.copied(&from, of.as_ref(), &files, &root).await?
                }
                _ => None,
            };
            let (made, path) = self.apply(&files, root, from, change).await?;
            root = made;
            paths.retain(|had| *had != path);
            paths.push(path);
        }
        if root == base.root {
            return Ok(Changed {
                snapshot: base.id,
                paths: Vec::new(),
            });
        }
        let mut left = Vec::with_capacity(paths.len());
        for path in paths {
            let entry = match path.is_empty() {
                true => None,
                false => files.find(root.as_deref(), &path).await?,
            };
            left.push((path, entry));
        }
        let (by, of) = (caller.clone(), volume.to_owned());
        let new = New {
            parent: Some(base.id),
            root,
            what: said(&changes),
            metadata,
            ..New::default()
        };
        let save = move |db: &Transaction| {
            let acting = acting(db, &by)?;
            match permitted(db, &acting, &of, &needs)? == base.owner {
                true => keep(db, &acting, &of, new),
                false => Err(Error::NotFound(of)),
            }
        };
        Ok(Changed {
            snapshot: self.db.run(save).await?,
            paths: left,
        })
    }

    /// Moves branch `name`, made if there is none, to a snapshot of just
    /// `files`, by their paths, for one who can manage `volume`; or leaves
    /// it, if it is at one. The snapshot it is at, made from the one it
    /// was at by `what`.
    pub async fn import(
        &self,
        caller: &Caller,
        volume: &str,
        name: &str,
        files: Vec<(String, Vec<u8>)>,
        what: &str,
        metadata: Metadata,
    ) -> Result<String, Error> {
        metadata.check()?;
        for (path, bytes) in &files {
            self.fits(path, bytes)?;
        }
        let managed = |db: &Transaction, by: &Caller, of: &str| {
            let acting = acting(db, by)?;
            let owner = permitted(db, &acting, of, &[vec![(String::new(), Can::Manage)]])?;
            Ok::<_, Error>((acting, owner))
        };
        let (by, of) = (caller.clone(), volume.to_owned());
        let owner = self.db.run(move |db| Ok(managed(db, &by, &of)?.1)).await?;
        let root = files_of(&self.db, &owner).build(files).await?;
        let (by, of) = (caller.clone(), volume.to_owned());
        let (name, what) = (name.to_owned(), what.to_owned());
        let save = move |db: &Transaction| {
            let (acting, now) = managed(db, &by, &of)?;
            if now != owner {
                return Err(Error::NotFound(of));
            }
            let parent = branch(db, &of, &name)?;
            if let Some(parent) = &parent
                && tree(db, &owner, &of, parent)?.root == root
            {
                return Ok(parent.clone());
            }
            let new = New {
                parent,
                root,
                what,
                metadata,
                ..New::default()
            };
            let made = keep(db, &acting, &of, new)?;
            move_branch(db, &of, &name, &made)?;
            Ok(made)
        };
        self.db.run(save).await
    }

    /// What a copy of `from` is of, in `files`: at `of`, or in `root`. None
    /// for the top of an empty tree.
    async fn copied(
        &self,
        from: &str,
        of: Option<&Of>,
        files: &Files<Blobs>,
        root: &Option<String>,
    ) -> Result<Option<Entry>, Error> {
        let (source, root) = match of {
            Some(Of { caller, volume, at }) => {
                let tree = open(&self.db, caller, volume, at, from).await?;
                (files_of(&self.db, &tree.owner), tree.root)
            }
            None => (files_of(&self.db, &files.store().owner), root.clone()),
        };
        let entry = match from {
            "" => match root {
                Some(root) => Entry::dir("", root),
                None => return Ok(None),
            },
            from => {
                let entry = source.find(root.as_deref(), from).await?;
                entry.ok_or_else(|| substructure_files::Error::NotFound(from.to_owned()))?
            }
        };
        if source.store().owner != files.store().owner {
            source.give(&entry, files).await?;
        }
        Ok(Some(entry))
    }

    /// The root `change` makes of `root`, where a copy is of `copied`, and
    /// the path it changed.
    async fn apply(
        &self,
        files: &Files<Blobs>,
        root: Option<String>,
        copied: Option<Entry>,
        change: &Change,
    ) -> Result<(Option<String>, String), Error> {
        let root = root.as_deref();
        match change {
            Change::Write { path, bytes, mime } => {
                let path = clean(path)?;
                self.fits(&path, bytes)?;
                let there = files.find(root, &path).await?;
                let there = there.filter(|entry| entry.kind == Kind::File);
                let mime = mime.clone().or(there.and_then(|entry| entry.mime));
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
                    let replaced = replace(&text, &edit.old, &edit.new, edit.all);
                    (text, _) = replaced.map_err(|error| Error::Edit(path.clone(), error))?;
                }
                self.fits(&path, text.as_bytes())?;
                let written = files.write(root, &path, text.into_bytes(), entry.mime);
                Ok((Some(written.await?.0), path))
            }
            Change::Copy { from, to, .. } => {
                let to = clean(to)?;
                Ok(match (to.is_empty(), copied) {
                    (true, None) => (None, to),
                    (true, Some(entry)) if entry.kind == Kind::Dir => (Some(entry.hash), to),
                    (true, Some(_)) => Err(substructure_files::Error::BadPath(to))?,
                    (false, None) => Err(substructure_files::Error::NotFound(from.clone()))?,
                    (false, Some(entry)) => (Some(files.set(root, &to, entry).await?), to),
                })
            }
            Change::Delete { path } => {
                let path = clean(path)?;
                Ok((files.remove(root, &path).await?, path))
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
}

/// The owner of `volume`, if `acting` can do each of `needs` at its path,
/// and only publishing does not change it.
pub fn permitted(
    db: &Transaction,
    acting: &Acting,
    volume: &str,
    needs: &[Needs],
) -> Result<String, Error> {
    let mut owner = Err(Error::Refused("there is nothing to change"));
    for (path, can) in needs.iter().flatten() {
        owner = Ok(access(db, acting, volume, path, *can)?.owner);
    }
    let owner = owner?;
    match is_artifact(db, volume)? {
        true => Err(Error::Refused("only publishing changes a published page")),
        false => Ok(owner),
    }
}

/// The paths a change must be let into, and what to do there.
pub type Needs = Vec<(String, Can)>;

/// What `changes` do, such as `edit a.md, delete b.md`.
fn said(changes: &[Change]) -> String {
    let mut said: Vec<String> = Vec::new();
    for change in changes {
        let one = match change {
            Change::Write { path, .. } => format!("write {path}"),
            Change::Edit { path, .. } => format!("edit {path}"),
            Change::Copy { from, to, .. } if from == to => format!("restore {to}"),
            Change::Copy { from, to, .. } => format!("copy {from} to {to}"),
            Change::Delete { path } => format!("delete {path}"),
        };
        if !said.contains(&one) {
            said.push(one);
        }
    }
    let more = said.len().saturating_sub(NAMED);
    said.truncate(NAMED);
    let said = said.join(", ");
    match more {
        0 => said,
        more => format!("{said} and {more} more"),
    }
}

impl Change {
    fn needs(&self) -> Result<Needs, Error> {
        Ok(match self {
            Change::Write { path, .. } | Change::Edit { path, .. } | Change::Delete { path } => {
                vec![(clean(path)?, Can::Edit)]
            }
            Change::Copy { from, of: None, to } => {
                vec![(clean(from)?, Can::Read), (clean(to)?, Can::Edit)]
            }
            Change::Copy { to, .. } => vec![(clean(to)?, Can::Edit)],
        })
    }
}
