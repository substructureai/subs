use std::fmt;

use rusqlite::{OptionalExtension, Row, Transaction, named_params, params};
use substructure_files::{Entry, Files};

use crate::access::{Acting, HELD, REACHED, access, acting, find, is_admin};
use crate::accounts::{account, belongs_to};
use crate::connection::reach_created;
use crate::db::{Blobs, Db, id, now};
use crate::git::COMMIT;
use crate::view::put;
use crate::{Caller, Can, Error, Metadata, View, Workspaces};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Workspace {
    pub id: String,
    pub name: String,
    /// The person or team it belongs to.
    pub owner: String,
    /// Its latest version. A new one is at 0, with no files.
    pub version: u64,
    /// The workspace it is a fork of, and the version it started at.
    pub forked_from: Option<(String, u64)>,
    pub metadata: Metadata,
}

/// A change, and who made it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Version {
    pub number: u64,
    /// When, in ms since the epoch.
    pub at: u64,
    /// What was done, such as `edit`, and to what path.
    pub op: String,
    pub path: String,
    /// The agent that made it, none for a person who did it themselves.
    pub agent: Option<String>,
    /// The person who made it, or whom the agent acted for.
    pub person: Option<String>,
    pub metadata: Metadata,
}

/// `version 3, 2026-12-22 05:40 UTC, by claude: edit notes.md`, or for an
/// import, `version 3, 2026-12-22 05:40 UTC: commit b88813a85d6f`
impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        let by = self.agent.as_deref().unwrap_or("a person");
        let (number, at, op) = (self.number, utc(self.at), &self.op);
        if let Some(commit) = self.metadata.get(COMMIT) {
            let commit = commit.get(..12).unwrap_or(commit);
            return write!(f, "version {number}, {at}: commit {commit}");
        }
        let path = match self.path.as_str() {
            "" => "/",
            path => path,
        };
        write!(f, "version {number}, {at}, by {by}: {op} {path}")
    }
}

/// A file as read, and the version it was read at.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Read {
    pub entry: Entry,
    pub bytes: Vec<u8>,
    pub version: u64,
}

/// A time an admin opened a workspace no view let them into.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AdminOpen {
    pub person: String,
    pub at: u64,
}

/// A version's tree, and whose blobs hold it.
pub struct Tree {
    pub owner: String,
    pub number: u64,
    pub root: Option<String>,
}

impl Workspaces {
    /// Makes an empty workspace. It is `owner`'s: a team the caller is
    /// in, or if none, the caller's own, or for a bot, its team's or
    /// person's. Whoever makes it can manage it, but a group only edits
    /// what its bot makes for it.
    pub async fn create(
        &self,
        caller: &Caller,
        name: &str,
        owner: Option<&str>,
        metadata: Metadata,
    ) -> Result<Workspace, Error> {
        let (caller, name) = (caller.clone(), name.to_owned());
        let owner = owner.map(str::to_owned);
        let work = move |db: &Transaction| {
            let acting = acting(db, &caller)?;
            let own = belongs_to(db, &acting.as_)?.unwrap_or_else(|| acting.as_.clone());
            let owner = owner.unwrap_or_else(|| own.clone());
            let member = "SELECT EXISTS (SELECT 1 FROM members WHERE team = ?1 AND person = ?2)";
            if owner != own && !db.query_row(member, [&owner, &acting.as_], |row| row.get(0))? {
                return Err(Error::NotFound(owner));
            }
            make(db, &acting, &name, &owner, None, metadata)
        };
        self.db.run(work).await
    }

    /// Makes a workspace that goes on from `workspace` as it was at
    /// `version`, or is, with the versions up to it, by the same numbers.
    /// It has the same owner, none of the views or the metadata, and
    /// shares every file.
    pub async fn fork(
        &self,
        caller: &Caller,
        workspace: &str,
        version: Option<u64>,
        name: &str,
        metadata: Metadata,
    ) -> Result<Workspace, Error> {
        let (caller, name) = (caller.clone(), name.to_owned());
        let workspace = workspace.to_owned();
        let work = move |db: &Transaction| {
            let acting = acting(db, &caller)?;
            let access = access(db, &acting, &workspace, "", Can::Read)?;
            let from = tree(db, &access.owner, &workspace, version)?;
            let from = Some((workspace.as_str(), from));
            make(db, &acting, &name, &access.owner, from, metadata)
        };
        self.db.run(work).await
    }

    /// The workspaces a view lets the caller into whose metadata has all
    /// of `with`, by name.
    pub async fn list(&self, caller: &Caller, with: Metadata) -> Result<Vec<Workspace>, Error> {
        let caller = caller.clone();
        let work = move |db: &Transaction| {
            let acting = acting(db, &caller)?;
            let mut query = db.prepare(&format!(
                "SELECT {WORKSPACE} FROM workspaces w
                 WHERE w.deleted IS NULL AND {REACHED}
                 AND EXISTS (SELECT 1 FROM views v WHERE v.workspace = w.id AND {HELD})
                 AND NOT EXISTS (
                     SELECT key, value FROM json_each(:with)
                     EXCEPT SELECT key, value FROM json_each(w.metadata)
                 )
                 ORDER BY w.name, w.id"
            ))?;
            let found = query.query_map(
                named_params! {
                    ":who": acting.as_,
                    ":now": now(),
                    ":everything": acting.everything,
                    ":connection": acting.agent.as_ref().map(|(id, _)| id),
                    ":with": with,
                },
                workspace,
            )?;
            Ok(found.collect::<Result<_, _>>()?)
        };
        self.db.run(work).await
    }

    /// Every workspace of `team`, for a signed-in admin of it.
    pub async fn list_team(&self, caller: &Caller, team: &str) -> Result<Vec<Workspace>, Error> {
        let (caller, team) = (caller.clone(), team.to_owned());
        let work = move |db: &Transaction| {
            let acting = acting(db, &caller)?;
            if acting.agent.is_some() || !is_admin(db, &team, &acting.as_)? {
                return Err(Error::NotFound(team));
            }
            let mut query = db.prepare(&format!(
                "SELECT {WORKSPACE} FROM workspaces w
                 WHERE w.deleted IS NULL AND w.owner = ?1 ORDER BY w.name, w.id"
            ))?;
            let found = query.query_map([team], workspace)?;
            Ok(found.collect::<Result<_, _>>()?)
        };
        self.db.run(work).await
    }

    /// Replaces the metadata of a workspace the caller can manage.
    pub async fn set_metadata(
        &self,
        caller: &Caller,
        workspace: &str,
        metadata: Metadata,
    ) -> Result<(), Error> {
        let (caller, workspace) = (caller.clone(), workspace.to_owned());
        let work = move |db: &Transaction| {
            metadata.check()?;
            access(db, &acting(db, &caller)?, &workspace, "", Can::Manage)?;
            db.execute(
                "UPDATE workspaces SET metadata = ?2 WHERE id = ?1",
                params![workspace, metadata],
            )?;
            Ok(())
        };
        self.db.run(work).await
    }

    /// Puts a workspace in the trash, or takes it out.
    pub async fn set_deleted(
        &self,
        caller: &Caller,
        workspace: &str,
        deleted: bool,
    ) -> Result<(), Error> {
        let (caller, workspace) = (caller.clone(), workspace.to_owned());
        let work = move |db: &Transaction| {
            let acting = acting(db, &caller)?;
            find(db, &acting, &workspace, "", Can::Manage, !deleted)?;
            db.execute(
                "UPDATE workspaces SET deleted = ?2 WHERE id = ?1",
                params![workspace, deleted.then(now)],
            )?;
            Ok(())
        };
        self.db.run(work).await
    }

    /// The file at `path`, as it was at `version`, or is.
    pub async fn read(
        &self,
        caller: &Caller,
        workspace: &str,
        path: &str,
        version: Option<u64>,
    ) -> Result<Read, Error> {
        let tree = self.open_at(caller, workspace, path, version).await?;
        let files = files_of(&self.db, &tree.owner);
        let (entry, bytes) = files.read(tree.root.as_deref(), path).await?;
        Ok(Read {
            entry,
            bytes,
            version: tree.number,
        })
    }

    /// What is in directory `path`, `""` for the top; or with `glob`,
    /// each file below it that matches, by its path below it.
    pub async fn files_in(
        &self,
        caller: &Caller,
        workspace: &str,
        path: &str,
        glob: Option<&str>,
        version: Option<u64>,
    ) -> Result<Vec<(String, Entry)>, Error> {
        let tree = self.open_at(caller, workspace, path, version).await?;
        let (files, root) = (files_of(&self.db, &tree.owner), tree.root.as_deref());
        Ok(match glob {
            Some(glob) => files.glob(root, path, glob).await?,
            None => {
                let entries = files.list(root, path).await?.into_iter();
                entries.map(|entry| (entry.name.clone(), entry)).collect()
            }
        })
    }

    /// The versions after `version`, oldest first, for one who can read
    /// all of `workspace`.
    pub async fn since(
        &self,
        caller: &Caller,
        workspace: &str,
        version: u64,
    ) -> Result<Vec<Version>, Error> {
        let (caller, workspace) = (caller.clone(), workspace.to_owned());
        let work = move |db: &Transaction| {
            access(db, &acting(db, &caller)?, &workspace, "", Can::Read)?;
            let mut query = db.prepare(&format!(
                "SELECT {VERSION} FROM versions
                 WHERE workspace = ?1 AND number > ?2 ORDER BY number"
            ))?;
            let versions = query.query_map(params![workspace, version], self::version)?;
            Ok(versions.collect::<Result<_, _>>()?)
        };
        self.db.run(work).await
    }

    /// The versions that changed `path`, up to `version` if given, latest
    /// first, at most `most`.
    pub async fn history(
        &self,
        caller: &Caller,
        workspace: &str,
        path: &str,
        version: Option<u64>,
        most: usize,
    ) -> Result<Vec<Version>, Error> {
        let tree = self.open_at(caller, workspace, path, version).await?;
        let owner = tree.owner.clone();
        let whole = substructure_files::clean(path)?.is_empty();
        let of = workspace.to_owned();
        let work = move |db: &Transaction| {
            let mut query = db.prepare(&format!(
                "SELECT {VERSION}, root FROM versions
                 WHERE workspace = ?1 AND number <= ?2 ORDER BY number DESC"
            ))?;
            let versions = query.query_map(params![of, tree.number], |row| {
                Ok((self::version(row)?, row.get::<_, Option<String>>("root")?))
            })?;
            Ok(versions.collect::<Result<Vec<_>, _>>()?)
        };
        let versions = self.db.run(work).await?;
        let files = files_of(&self.db, &owner);
        let mut changed = Vec::new();
        let mut versions = versions.into_iter().peekable();
        while let Some((version, root)) = versions.next() {
            if changed.len() == most {
                break;
            }
            let before = versions.peek().and_then(|(_, root)| root.clone());
            if whole
                || hash_at(&files, root.as_deref(), path).await?
                    != hash_at(&files, before.as_deref(), path).await?
            {
                changed.push(version);
            }
        }
        Ok(changed)
    }

    /// Each time an admin opened `workspace` with no view of it, latest
    /// first, for anyone who can read it.
    pub async fn admin_opens(
        &self,
        caller: &Caller,
        workspace: &str,
    ) -> Result<Vec<AdminOpen>, Error> {
        let (caller, workspace) = (caller.clone(), workspace.to_owned());
        let work = move |db: &Transaction| {
            access(db, &acting(db, &caller)?, &workspace, "", Can::Read)?;
            let mut query = db.prepare(
                "SELECT person, at FROM admin_opens WHERE workspace = ?1 ORDER BY rowid DESC",
            )?;
            let opens = query.query_map([workspace], |row| {
                Ok(AdminOpen {
                    person: row.get(0)?,
                    at: row.get(1)?,
                })
            })?;
            Ok(opens.collect::<Result<_, _>>()?)
        };
        self.db.run(work).await
    }

    /// The tree at `version`, or now, if the caller can read `path`.
    async fn open_at(
        &self,
        caller: &Caller,
        workspace: &str,
        path: &str,
        version: Option<u64>,
    ) -> Result<Tree, Error> {
        let (caller, path) = (caller.clone(), path.to_owned());
        let workspace = workspace.to_owned();
        let work = move |db: &Transaction| {
            let access = access(db, &acting(db, &caller)?, &workspace, &path, Can::Read)?;
            tree(db, &access.owner, &workspace, version)
        };
        self.db.run(work).await
    }
}

/// The hash of what is at `path`, if anything is.
async fn hash_at(
    files: &Files<Blobs>,
    root: Option<&str>,
    path: &str,
) -> Result<Option<String>, Error> {
    match files.find(root, path).await {
        Ok(entry) => Ok(entry.map(|entry| entry.hash)),
        Err(substructure_files::Error::NotDir(_)) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

/// `owner`'s blobs in `db`, as files. Whoever reads one has checked it may
/// be read.
pub fn files_of(db: &Db, owner: &str) -> Files<Blobs> {
    Files::new(Blobs {
        db: db.clone(),
        owner: owner.to_owned(),
    })
}

const WORKSPACE: &str = "w.id, w.name, w.owner, w.head, w.forked_from, w.forked_at, w.metadata";

const VERSION: &str = "number, at, op, path, agent, person, metadata";

fn version(row: &Row) -> rusqlite::Result<Version> {
    Ok(Version {
        number: row.get(0)?,
        at: row.get(1)?,
        op: row.get(2)?,
        path: row.get(3)?,
        agent: row.get(4)?,
        person: row.get(5)?,
        metadata: row.get(6)?,
    })
}

fn workspace(row: &Row) -> rusqlite::Result<Workspace> {
    let from: Option<String> = row.get(4)?;
    let at: Option<u64> = row.get(5)?;
    Ok(Workspace {
        id: row.get(0)?,
        name: row.get(1)?,
        owner: row.get(2)?,
        version: row.get(3)?,
        forked_from: from.zip(at),
        metadata: row.get(6)?,
    })
}

/// `workspace`'s tree at `version`, or its latest. Whoever asks has
/// checked it may be read.
pub fn tree(
    db: &Transaction,
    owner: &str,
    workspace: &str,
    version: Option<u64>,
) -> Result<Tree, Error> {
    let head = "SELECT head FROM workspaces WHERE id = ?1";
    let head = db.query_row(head, [workspace], |row| row.get(0))?;
    let number = version.unwrap_or(head);
    let root = db.query_row(
        "SELECT root FROM versions WHERE workspace = ?1 AND number = ?2",
        params![workspace, number],
        |row| row.get(0),
    );
    let root = match root.optional()? {
        Some(root) => root,
        None if number == 0 => None,
        None => return Err(Error::NoVersion(number)),
    };
    Ok(Tree {
        owner: owner.to_owned(),
        number,
        root,
    })
}

/// Makes a workspace of `owner`'s, for `acting` to manage, or if it is a
/// group, for its bot to manage and it to edit.
pub fn make(
    db: &Transaction,
    acting: &Acting,
    name: &str,
    owner: &str,
    from: Option<(&str, Tree)>,
    metadata: Metadata,
) -> Result<Workspace, Error> {
    metadata.check()?;
    if acting.most < Can::Edit {
        return Err(Error::Denied {
            has: acting.most,
            needs: Can::Edit,
        });
    }
    let made = Workspace {
        id: id("ws")?,
        name: name.to_owned(),
        owner: owner.to_owned(),
        version: from.as_ref().map_or(0, |(_, tree)| tree.number),
        forked_from: from
            .as_ref()
            .map(|(from, tree)| (from.to_string(), tree.number)),
        metadata,
    };
    let (source, at) = made.forked_from.clone().unzip();
    db.execute(
        "INSERT INTO workspaces (id, name, owner, head, forked_from, forked_at, metadata)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            made.id,
            made.name,
            made.owner,
            made.version,
            source,
            at,
            made.metadata
        ],
    )?;
    let own = view(owner, Can::Manage, None)?;
    put(db, &made.id, &own)?;
    let account = account(db, &acting.as_)?;
    let let_in = match (account.kind.as_str(), &account.of) {
        ("group", Some(bot)) => vec![
            (bot.as_str(), Can::Manage),
            (acting.as_.as_str(), Can::Edit),
        ],
        _ if acting.as_ == owner => Vec::new(),
        _ => vec![(acting.as_.as_str(), Can::Manage)],
    };
    for (holder, can) in let_in {
        put(db, &made.id, &view(holder, can, Some(&own.id))?)?;
    }
    reach_created(db, acting, &made.id)?;
    if let Some((from, tree)) = from {
        db.execute(
            &format!(
                "INSERT INTO versions (workspace, root, {VERSION})
                 SELECT ?1, root, {VERSION} FROM versions
                 WHERE workspace = ?2 AND number <= ?3"
            ),
            params![made.id, from, tree.number],
        )?;
    }
    Ok(made)
}

/// A version to keep: the tree `op` on `path` made.
pub struct New<'a> {
    pub root: Option<&'a str>,
    pub op: &'a str,
    pub path: &'a str,
    pub metadata: &'a Metadata,
}

/// Keeps `new` as the version after `head`.
pub fn keep(
    db: &Transaction,
    acting: &Acting,
    workspace: &str,
    head: u64,
    new: New,
) -> Result<u64, Error> {
    let number = head + 1;
    let agent = acting.agent.as_ref().map(|(_, name)| name);
    db.execute(
        "INSERT INTO versions (workspace, number, root, at, op, path, agent, person, metadata)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        params![
            workspace,
            number,
            new.root,
            now(),
            new.op,
            new.path,
            agent,
            acting.person,
            new.metadata
        ],
    )?;
    db.execute(
        "UPDATE workspaces SET head = ?2 WHERE id = ?1",
        params![workspace, number],
    )?;
    Ok(number)
}

fn view(holder: &str, can: Can, made_from: Option<&str>) -> Result<View, Error> {
    Ok(View {
        id: id("view")?,
        folder: String::new(),
        can,
        holder: holder.to_owned(),
        made_from: made_from.map(str::to_owned),
        made_by: None,
        expires: None,
    })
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
