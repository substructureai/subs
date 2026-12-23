use std::collections::HashMap;

use diffy::{ConflictStyle, DiffOptions, IncompleteHunkStyle, MergeOptions};
use rusqlite::{OptionalExtension, Transaction};
use substructure_files::{Difference, Entry, Files, Kind, as_text, clean};

use crate::access::acting;
use crate::change::permitted;
use crate::db::{Blobs, off};
use crate::snapshot::{New, Tree, branch, keep, move_branch, open, tree};
use crate::volume::files_of;
use crate::{Caller, Can, Error, Metadata, Volumes};

/// The most bytes of a text file whose lines are compared.
const COMPARED: u64 = 1 << 20;

/// What a merge left.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Merged {
    pub snapshot: String,
    /// The files both sides changed in ways that don't fit, each with what
    /// was done. A text file has both, between `<<<<<<<` and `>>>>>>>`.
    pub conflicts: Vec<String>,
    /// Whether it moved a branch to the snapshot. It moves none to one with
    /// conflicts.
    pub moved: bool,
}

/// What a merge starts from: both sides, the last snapshot they have in
/// common, and whether `into` is a branch.
struct Sides {
    base: Tree,
    into: Tree,
    from: Tree,
    is_branch: bool,
}

impl Volumes {
    /// How the files at `path`, `""` for all, differ from `from` to `to`,
    /// each a snapshot's id or a branch: a unified diff of each text file,
    /// by path.
    pub async fn diff(
        &self,
        caller: &Caller,
        volume: &str,
        from: &str,
        to: &str,
        path: &str,
    ) -> Result<Vec<(String, String)>, Error> {
        let under = clean(path)?;
        let from = open(&self.db, caller, volume, from, &under).await?;
        let to = open(&self.db, caller, volume, to, &under).await?;
        let files = files_of(&self.db, &from.owner);
        let changed = files.changed(from.root.as_deref(), to.root.as_deref());
        let mut found = Vec::new();
        for file in changed.await? {
            let below = file.path.strip_prefix(&under);
            if !below
                .is_some_and(|rest| under.is_empty() || rest.is_empty() || rest.starts_with('/'))
            {
                continue;
            }
            let said = compared(&files, &file).await?;
            found.push((file.path, said));
        }
        Ok(found)
    }

    /// Makes a snapshot of `into` with what changed in `from` since the
    /// last snapshot they have in common, and if `into` is a branch, moves
    /// it there, for one who can manage `volume`. If one goes on from the
    /// other, that is the later one, and no new snapshot.
    pub async fn merge(
        &self,
        caller: &Caller,
        volume: &str,
        from: &str,
        into: &str,
        metadata: Metadata,
    ) -> Result<Merged, Error> {
        metadata.check()?;
        loop {
            let (by, of) = (caller.clone(), volume.to_owned());
            let (other, target) = (from.to_owned(), into.to_owned());
            let sides = move |db: &Transaction| {
                let acting = acting(db, &by)?;
                let is_branch = branch(db, &of, &target)?.is_some();
                let needs = [vec![(String::new(), needed(is_branch))]];
                let owner = permitted(db, &acting, &of, &needs)?;
                let into = tree(db, &owner, &of, &target)?;
                let from = tree(db, &owner, &of, &other)?;
                let base = common(db, &of, &into.id, &from.id)?;
                let base = base.ok_or_else(|| Error::Unrelated(other, target))?;
                Ok(Sides {
                    base: tree(db, &owner, &of, &base)?,
                    into,
                    from,
                    is_branch,
                })
            };
            let sides = self.db.run(sides).await?;
            let Sides {
                base,
                into: ours,
                from: theirs,
                is_branch,
            } = &sides;
            let files = files_of(&self.db, &ours.owner);
            let (root, conflicts) = match [&ours.id, &theirs.id].contains(&&base.id) {
                true => (None, Vec::new()),
                false => {
                    let (root, conflicts) = combined(&files, &sides).await?;
                    (Some(root), conflicts)
                }
            };
            let new = root.map(|root| New {
                parent: Some(ours.id.clone()),
                merged: Some(theirs.id.clone()),
                root,
                what: format!("merge {}", theirs.id),
                metadata: metadata.clone(),
            });
            let last = match base.id == ours.id {
                true => theirs.id.clone(),
                false => ours.id.clone(),
            };
            let (by, of, target) = (caller.clone(), volume.to_owned(), into.to_owned());
            let (was, moves) = (ours.id.clone(), *is_branch && conflicts.is_empty());
            let is_branch = *is_branch;
            let save = move |db: &Transaction| {
                let acting = acting(db, &by)?;
                permitted(
                    db,
                    &acting,
                    &of,
                    &[vec![(String::new(), needed(is_branch))]],
                )?;
                if is_branch && branch(db, &of, &target)?.as_ref() != Some(&was) {
                    return Ok(None);
                }
                let made = match new {
                    Some(new) => keep(db, &acting, &of, new)?,
                    None => last,
                };
                if moves {
                    move_branch(db, &of, &target, &made)?;
                }
                Ok(Some(made))
            };
            if let Some(snapshot) = self.db.run(save).await? {
                return Ok(Merged {
                    snapshot,
                    conflicts,
                    moved: moves,
                });
            }
        }
    }
}

fn needed(moves_branch: bool) -> Can {
    match moves_branch {
        true => Can::Manage,
        false => Can::Edit,
    }
}

/// The last snapshot both `one` and `other` go on from, or are.
fn common(db: &Transaction, volume: &str, one: &str, other: &str) -> Result<Option<String>, Error> {
    let found = db.query_row(
        "WITH RECURSIVE
         a (id) AS (
             SELECT ?2 UNION
             SELECT p.value FROM a JOIN snapshots s ON s.volume = ?1 AND s.id = a.id
             JOIN json_each(json_array(s.parent, s.merged)) p WHERE p.value IS NOT NULL
         ),
         b (id) AS (
             SELECT ?3 UNION
             SELECT p.value FROM b JOIN snapshots s ON s.volume = ?1 AND s.id = b.id
             JOIN json_each(json_array(s.parent, s.merged)) p WHERE p.value IS NOT NULL
         )
         SELECT id FROM snapshots
         WHERE volume = ?1 AND id IN (SELECT id FROM a) AND id IN (SELECT id FROM b)
         ORDER BY number DESC LIMIT 1",
        [volume, one, other],
        |row| row.get(0),
    );
    Ok(found.optional()?)
}

/// The root of `into` with what changed in `from` since `base`, and the
/// conflicts.
async fn combined(
    files: &Files<Blobs>,
    sides: &Sides,
) -> Result<(Option<String>, Vec<String>), Error> {
    let Sides {
        base, into, from, ..
    } = sides;
    let base = base.root.as_deref();
    let ours = files.changed(base, into.root.as_deref()).await?;
    let mut theirs = files.changed(base, from.root.as_deref()).await?;
    let ours: HashMap<&str, &Difference> =
        ours.iter().map(|file| (file.path.as_str(), file)).collect();
    let mut root = into.root.clone();
    let mut conflicts = Vec::new();
    // What is gone first, as a directory may take a file's place.
    theirs.sort_by_key(|file| file.to.is_some());
    for file in theirs {
        let path = &file.path;
        let mine = ours.get(path.as_str());
        let Some(mine) = mine.filter(|mine| mine.to != file.to) else {
            root = put(files, root, path, file.to).await?;
            continue;
        };
        root = match (&file.from, &mine.to, &file.to) {
            (_, Some(ours), Some(theirs)) => {
                let (Some(was), Some(one), Some(other)) = (
                    text(files, file.from.as_ref()).await?,
                    text(files, Some(ours)).await?,
                    text(files, Some(theirs)).await?,
                ) else {
                    conflicts.push(format!("{path}: both changed it, and it has only into's"));
                    continue;
                };
                let merged = off(move || {
                    MergeOptions::new()
                        .set_conflict_style(ConflictStyle::Merge)
                        .set_incomplete_hunk_style(IncompleteHunkStyle::Git)
                        .merge(&was, &one, &other)
                });
                let merged = merged.await?.unwrap_or_else(|both| {
                    conflicts.push(format!(
                        "{path}: both changed the same lines. It has both, into's first, \
                         between <<<<<<< and >>>>>>>"
                    ));
                    both
                });
                let mime = ours.mime.clone();
                let written = files.write(root.as_deref(), path, merged.into_bytes(), mime);
                Some(written.await?.0)
            }
            (_, None, _) => {
                conflicts.push(format!(
                    "{path}: into deleted it, and from changed it. It is kept"
                ));
                put(files, root, path, file.to).await?
            }
            (_, Some(_), None) => {
                conflicts.push(format!(
                    "{path}: from deleted it, and into changed it. It is kept"
                ));
                root
            }
        };
    }
    Ok((root, conflicts))
}

/// The root with `entry` at `path`, or nothing.
async fn put(
    files: &Files<Blobs>,
    root: Option<String>,
    path: &str,
    entry: Option<Entry>,
) -> Result<Option<String>, Error> {
    let root = root.as_deref();
    Ok(match entry {
        Some(entry) => Some(files.set(root, path, entry).await?),
        None => match files.find(root, path).await? {
            Some(there) if there.kind == Kind::File => files.remove(root, path).await?,
            _ => root.map(str::to_owned),
        },
    })
}

/// The text of `entry`, `""` for no file, or none if its lines are not
/// compared.
async fn text(files: &Files<Blobs>, entry: Option<&Entry>) -> Result<Option<String>, Error> {
    let Some(entry) = entry else {
        return Ok(Some(String::new()));
    };
    if !entry.is_text() || entry.size > COMPARED {
        return Ok(None);
    }
    let bytes = files.bytes(&entry.hash).await?;
    Ok(as_text(&bytes).map(str::to_owned))
}

/// A unified diff of `file`, or if its lines are not compared, that it
/// differs.
async fn compared(files: &Files<Blobs>, file: &Difference) -> Result<String, Error> {
    let (from, to) = (file.from.as_ref(), file.to.as_ref());
    let name = |side: Option<&Entry>, prefix: &str| match side {
        Some(_) => format!("{prefix}/{}", file.path),
        None => "/dev/null".to_owned(),
    };
    let (before, after) = (name(from, "a"), name(to, "b"));
    let (Some(one), Some(other)) = (text(files, from).await?, text(files, to).await?) else {
        let text = [from, to].into_iter().flatten().all(Entry::is_text);
        let why = if text {
            "too long to compare"
        } else {
            "not text"
        };
        return Ok(format!("{before} and {after} differ: {why}\n"));
    };
    off(move || {
        DiffOptions::new()
            .set_original_filename(before)
            .set_modified_filename(after)
            .create_patch(&one, &other)
            .to_string()
    })
    .await
}
