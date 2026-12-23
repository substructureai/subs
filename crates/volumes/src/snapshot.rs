use std::fmt;

use rusqlite::{OptionalExtension, Row, Transaction, params};
use substructure_files::{Entry, Files, clean};

use crate::access::{Acting, access, acting};
use crate::db::{Blobs, Db, now, random};
use crate::volume::files_of;
use crate::{Caller, Can, Error, Metadata, Volumes};

/// A volume's files at one moment, which never change, and who made it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Snapshot {
    /// Its name in its volume, and no other's.
    pub id: String,
    /// The snapshot it was made from.
    pub parent: Option<String>,
    /// When, in ms since the epoch.
    pub at: u64,
    /// What was done, such as `edit notes.md`.
    pub what: String,
    /// The agent that made it, none for a person who did it themselves.
    pub agent: Option<String>,
    /// The person who made it, or whom the agent acted for.
    pub person: Option<String>,
    pub metadata: Metadata,
}

/// `4f0b8d31, 2026-12-22 05:40 UTC, by claude: edit notes.md`
impl fmt::Display for Snapshot {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        let by = self.agent.as_deref().unwrap_or("a person");
        write!(f, "{}, {}, by {by}: {}", self.id, utc(self.at), self.what)
    }
}

/// A file as read, and the snapshot it was read in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Read {
    pub entry: Entry,
    pub bytes: Vec<u8>,
    pub snapshot: String,
}

/// A snapshot's tree, and whose blobs hold it.
#[derive(Clone)]
pub struct Tree {
    pub owner: String,
    pub id: String,
    pub root: Option<String>,
}

/// Each takes a `ref`: a snapshot's id, or the name of a branch, for the
/// one it is at.
impl Volumes {
    pub async fn snapshot(
        &self,
        caller: &Caller,
        volume: &str,
        at: &str,
    ) -> Result<Snapshot, Error> {
        let (caller, volume, at) = (caller.clone(), volume.to_owned(), at.to_owned());
        let work = move |db: &Transaction| {
            let access = access(db, &acting(db, &caller)?, &volume, "", Can::Read)?;
            let id = tree(db, &access.owner, &volume, &at)?.id;
            let one = format!("SELECT {SNAPSHOT} FROM snapshots WHERE volume = ?1 AND id = ?2");
            Ok(db.query_row(&one, [volume, id], snapshot)?)
        };
        self.db.run(work).await
    }

    /// The names of `volume`'s branches, for one who can read all of it.
    pub async fn branches(&self, caller: &Caller, volume: &str) -> Result<Vec<String>, Error> {
        let (caller, volume) = (caller.clone(), volume.to_owned());
        let work = move |db: &Transaction| {
            access(db, &acting(db, &caller)?, &volume, "", Can::Read)?;
            let mut query =
                db.prepare("SELECT name FROM branches WHERE volume = ?1 ORDER BY name")?;
            let names = query.query_map([volume], |row| row.get(0))?;
            Ok(names.collect::<Result<_, _>>()?)
        };
        self.db.run(work).await
    }

    /// The file at `path`.
    pub async fn read(
        &self,
        caller: &Caller,
        volume: &str,
        at: &str,
        path: &str,
    ) -> Result<Read, Error> {
        let tree = open(&self.db, caller, volume, at, path).await?;
        let files = files_of(&self.db, &tree.owner);
        let (entry, bytes) = files.read(tree.root.as_deref(), path).await?;
        Ok(Read {
            entry,
            bytes,
            snapshot: tree.id,
        })
    }

    /// What is in directory `path`, `""` for the top; or with `glob`,
    /// each file below it that matches, by its path below it.
    pub async fn files_in(
        &self,
        caller: &Caller,
        volume: &str,
        at: &str,
        path: &str,
        glob: Option<&str>,
    ) -> Result<Vec<(String, Entry)>, Error> {
        let tree = open(&self.db, caller, volume, at, path).await?;
        let (files, root) = (files_of(&self.db, &tree.owner), tree.root.as_deref());
        Ok(match glob {
            Some(glob) => files.glob(root, path, glob).await?,
            None => {
                let entries = files.list(root, path).await?.into_iter();
                entries.map(|entry| (entry.name.clone(), entry)).collect()
            }
        })
    }

    /// The snapshots up to it that changed `path`, latest first, at most
    /// `most`. One that merges another is one change.
    pub async fn history(
        &self,
        caller: &Caller,
        volume: &str,
        at: &str,
        path: &str,
        most: usize,
    ) -> Result<Vec<Snapshot>, Error> {
        let tree = open(&self.db, caller, volume, at, path).await?;
        let owner = tree.owner.clone();
        let of = volume.to_owned();
        let work = move |db: &Transaction| {
            let mut query = db.prepare(&format!(
                "WITH RECURSIVE line (number) AS (
                     SELECT number FROM snapshots WHERE volume = ?1 AND id = ?2
                     UNION SELECT p.number
                     FROM line JOIN snapshots s ON s.number = line.number
                     JOIN snapshots p ON p.volume = ?1 AND p.id = s.parent
                 )
                 SELECT {SNAPSHOT}, root FROM snapshots
                 WHERE number IN (SELECT number FROM line) ORDER BY number DESC"
            ))?;
            let snapshots = query.query_map(params![of, tree.id], |row| {
                Ok((snapshot(row)?, row.get::<_, Option<String>>("root")?))
            })?;
            Ok(snapshots.collect::<Result<Vec<_>, _>>()?)
        };
        let snapshots = self.db.run(work).await?;
        let files = files_of(&self.db, &owner);
        let mut changed = Vec::new();
        let mut snapshots = snapshots.into_iter().peekable();
        while let Some((snapshot, root)) = snapshots.next() {
            if changed.len() == most {
                break;
            }
            let before = snapshots.peek().and_then(|(_, root)| root.clone());
            if root != before
                && hash_at(&files, root.as_deref(), path).await?
                    != hash_at(&files, before.as_deref(), path).await?
            {
                changed.push(snapshot);
            }
        }
        Ok(changed)
    }
}

/// The tree of `volume` at `at`, if the caller can read `path` of it.
pub async fn open(
    db: &Db,
    caller: &Caller,
    volume: &str,
    at: &str,
    path: &str,
) -> Result<Tree, Error> {
    let (caller, path) = (caller.clone(), path.to_owned());
    let (volume, at) = (volume.to_owned(), at.to_owned());
    let work = move |db: &Transaction| {
        let access = access(db, &acting(db, &caller)?, &volume, &path, Can::Read)?;
        tree(db, &access.owner, &volume, &at)
    };
    db.run(work).await
}

/// The hash of what is at `path`, if anything is.
async fn hash_at(
    files: &Files<Blobs>,
    root: Option<&str>,
    path: &str,
) -> Result<Option<String>, Error> {
    if clean(path)?.is_empty() {
        return Ok(root.map(str::to_owned));
    }
    match files.find(root, path).await {
        Ok(entry) => Ok(entry.map(|entry| entry.hash)),
        Err(substructure_files::Error::NotDir(_)) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

const SNAPSHOT: &str = "id, parent, at, what, agent, person, metadata";

fn snapshot(row: &Row) -> rusqlite::Result<Snapshot> {
    Ok(Snapshot {
        id: row.get(0)?,
        parent: row.get(1)?,
        at: row.get(2)?,
        what: row.get(3)?,
        agent: row.get(4)?,
        person: row.get(5)?,
        metadata: row.get(6)?,
    })
}

/// The tree of `volume` at `at`, a snapshot's id or a branch. Whoever asks
/// has checked it may be read.
pub fn tree(db: &Transaction, owner: &str, volume: &str, at: &str) -> Result<Tree, Error> {
    let found = db.query_row(
        "SELECT id, root FROM snapshots WHERE volume = ?1 AND (id = ?2 OR id = (
             SELECT snapshot FROM branches WHERE volume = ?1 AND name = ?2
         )) ORDER BY id != ?2 LIMIT 1",
        [volume, at],
        |row| {
            Ok(Tree {
                owner: owner.to_owned(),
                id: row.get(0)?,
                root: row.get(1)?,
            })
        },
    );
    found.optional()?.ok_or_else(|| Error::NoRef(at.to_owned()))
}

/// The snapshot branch `name` is at, if there is one.
pub fn branch(db: &Transaction, volume: &str, name: &str) -> Result<Option<String>, Error> {
    let at = "SELECT snapshot FROM branches WHERE volume = ?1 AND name = ?2";
    let at = db.query_row(at, [volume, name], |row| row.get(0));
    Ok(at.optional()?)
}

/// Puts branch `name` at `snapshot`, made if there is none.
pub fn move_branch(
    db: &Transaction,
    volume: &str,
    name: &str,
    snapshot: &str,
) -> Result<(), Error> {
    db.execute(
        "INSERT INTO branches (volume, name, snapshot) VALUES (?1, ?2, ?3)
         ON CONFLICT (volume, name) DO UPDATE SET snapshot = excluded.snapshot",
        [volume, name, snapshot],
    )?;
    Ok(())
}

/// A snapshot to keep: the tree `what` made of `parent`, and of `merged`.
#[derive(Default)]
pub struct New {
    pub parent: Option<String>,
    pub merged: Option<String>,
    pub root: Option<String>,
    pub what: String,
    pub metadata: Metadata,
}

/// Keeps `new`. Its id.
pub fn keep(db: &Transaction, acting: &Acting, volume: &str, new: New) -> Result<String, Error> {
    let agent = acting.agent.as_ref().map(|(_, name)| name);
    loop {
        let id = random::<4>()?;
        let kept = db.execute(
            "INSERT OR IGNORE INTO snapshots
             (volume, id, parent, merged, root, at, what, agent, person, metadata)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![
                volume,
                id,
                new.parent,
                new.merged,
                new.root,
                now(),
                new.what,
                agent,
                acting.person,
                new.metadata
            ],
        )?;
        if kept == 1 {
            return Ok(id);
        }
    }
}

/// `at`, in ms since the epoch, as `2026-12-22 05:40 UTC`.
fn utc(at: u64) -> String {
    let minutes = at / 60_000;
    let (days, minute) = (minutes / 1440, minutes % 1440);
    // Days since 0000-03-01, in 400-year eras of 146,097 days.
    let days = days + 719_468;
    let (era, day) = (days / 146_097, days % 146_097);
    let year = (day - day / 1460 + day / 36_524 - day / 146_096) / 365;
    let day = day - (365 * year + year / 4 - year / 100);
    let month = (5 * day + 2) / 153;
    let date = day - (153 * month + 2) / 5 + 1;
    let (month, next) = match month {
        0..=9 => (month + 3, 0),
        _ => (month - 9, 1),
    };
    let year = year + era * 400 + next;
    let (hour, minute) = (minute / 60, minute % 60);
    format!("{year:04}-{month:02}-{date:02} {hour:02}:{minute:02} UTC")
}

#[cfg(test)]
mod tests {
    use super::utc;

    #[test]
    fn a_time_reads_as_its_date() {
        let dates = [
            (0, "1970-01-01 00:00 UTC"),
            (951_782_340_000, "2000-02-28 23:59 UTC"),
            (951_782_400_000, "2000-02-29 00:00 UTC"),
            (1_797_917_591_675, "2026-12-22 05:33 UTC"),
            (4_107_542_400_000, "2100-03-01 00:00 UTC"),
        ];
        for (at, date) in dates {
            assert_eq!(utc(at), date);
        }
    }
}
