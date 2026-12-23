use rusqlite::{OptionalExtension, Row, Transaction, named_params, params};
use substructure_files::{Entry, Error as Files, Kind, clean};

use crate::access::{HELD, REACHED, access, acting, is_admin, signed_in};
use crate::accounts::account;
use crate::db::{now, random};
use crate::workspace::{New, Tree, files_of, keep, make, tree};
use crate::{Caller, Can, Error, Metadata, Workspaces};

/// The file a folder opens as.
const INDEX: &str = "index.html";

/// Who can open an artifact.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Audience {
    /// Those a view lets into its workspace.
    Private,
    /// And anyone who has its address.
    Link,
}

/// A page, or folder of them, with a web address. It is a workspace of its
/// own, which holds a copy of what was published.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Artifact {
    pub workspace: String,
    pub address: String,
    pub title: String,
    pub version: u64,
    pub audience: Audience,
}

/// What is at a path of an artifact.
#[derive(Debug, PartialEq, Eq)]
pub enum Page {
    File {
        entry: Entry,
        bytes: Vec<u8>,
        /// Whether the path is a folder, which opens as this file.
        of_folder: bool,
    },
    /// A folder with no page to open as: what is in it.
    Folder(Vec<Entry>),
}

impl Workspaces {
    /// Publishes the file or folder `path` of `workspace` as it is now, for
    /// one who can edit it. The first time makes an artifact named `title`,
    /// for its maker and owner alone; after that, the same one gets a new
    /// version. If it is open to more than them, `audience` must say so,
    /// so nothing is shown to people the caller does not know of.
    pub async fn publish(
        &self,
        caller: &Caller,
        workspace: &str,
        path: &str,
        title: Option<&str>,
        audience: Audience,
    ) -> Result<Artifact, Error> {
        let path = clean(path)?;
        let (by, of, at) = (caller.clone(), workspace.to_owned(), path.clone());
        let open = move |db: &Transaction| {
            let access = access(db, &acting(db, &by)?, &of, &at, Can::Edit)?;
            tree(db, &access.owner, &of, None)
        };
        let from = self.db.run(open).await?;
        let root = self.page_root(&from, &path).await?;
        let (by, of) = (caller.clone(), workspace.to_owned());
        let title = title.map(str::to_owned);
        let address = random::<16>()?;
        let save = move |db: &Transaction| {
            let acting = acting(db, &by)?;
            let access = access(db, &acting, &of, &path, Can::Edit)?;
            if access.owner != from.owner {
                return Err(Error::NotFound(of));
            }
            let named = path.rsplit('/').next().filter(|name| !name.is_empty());
            let found = db.query_row(
                &format!("{ARTIFACT} WHERE a.source = ?1 AND a.path = ?2"),
                [&of, &path],
                |row| Ok((artifact(row)?, row.get::<_, bool>("deleted")?)),
            );
            let mut artifact = match found.optional()? {
                Some((_, true)) => {
                    return Err(Error::Refused("a person took this page down"));
                }
                Some((artifact, false)) => artifact,
                None => {
                    let title = title.as_deref().or(named).unwrap_or("Untitled");
                    let none = Metadata::default();
                    let made = make(db, &acting, title, &access.owner, None, none)?;
                    db.execute(
                        "INSERT INTO artifacts (workspace, address, source, path)
                         VALUES (?1, ?2, ?3, ?4)",
                        params![made.id, address, of, path],
                    )?;
                    Artifact {
                        workspace: made.id,
                        address,
                        title: made.name,
                        version: 0,
                        audience: Audience::Private,
                    }
                }
            };
            if artifact.audience != audience {
                return Err(Error::Refused(match artifact.audience {
                    Audience::Link => {
                        "anyone with the link can open this page. To update it, say that is \
                         its audience"
                    }
                    Audience::Private => "only a signed-in person can open a page to more people",
                }));
            }
            if let Some(title) = title.filter(|title| *title != artifact.title) {
                db.execute(
                    "UPDATE workspaces SET name = ?2 WHERE id = ?1",
                    [&artifact.workspace, &title],
                )?;
                artifact.title = title;
            }
            let last = tree(db, &access.owner, &artifact.workspace, None)?;
            if last.root.as_ref() != Some(&root) {
                let new = New {
                    root: Some(&root),
                    op: "publish",
                    path: &path,
                    metadata: &Metadata::default(),
                };
                artifact.version = keep(db, &acting, &artifact.workspace, last.number, new)?;
            }
            Ok(artifact)
        };
        self.db.run(save).await
    }

    /// The tree an artifact of `path` of `from` has: the folder's, or one
    /// with only the file.
    async fn page_root(&self, from: &Tree, path: &str) -> Result<String, Error> {
        let files = files_of(&self.db, &from.owner);
        let missing = || Error::Files(Files::NotFound(path.to_owned()));
        let root = from.root.as_deref();
        if path.is_empty() {
            return root.map(str::to_owned).ok_or_else(missing);
        }
        let entry = files.find(root, path).await?.ok_or_else(missing)?;
        match entry.kind {
            Kind::Dir => Ok(entry.hash),
            Kind::File => {
                let name = entry.name.clone();
                Ok(files.set(None, &name, entry).await?)
            }
        }
    }

    /// The artifacts the caller can open, by title.
    pub async fn artifacts(&self, caller: &Caller) -> Result<Vec<Artifact>, Error> {
        let caller = caller.clone();
        let work = move |db: &Transaction| {
            let acting = acting(db, &caller)?;
            let mut query = db.prepare(&format!(
                "{ARTIFACT} WHERE w.deleted IS NULL AND {REACHED}
                 AND EXISTS (SELECT 1 FROM views v WHERE v.workspace = w.id AND {HELD})
                 ORDER BY w.name, w.id"
            ))?;
            let found = query.query_map(
                named_params! {
                    ":who": acting.as_,
                    ":now": now(),
                    ":everything": acting.everything,
                    ":connection": acting.agent.as_ref().map(|(id, _)| id),
                },
                artifact,
            )?;
            Ok(found.collect::<Result<_, _>>()?)
        };
        self.db.run(work).await
    }

    /// Sets who can open the artifact at `address`. A person who is signed
    /// in and can manage it does this, and only an admin opens a team's to
    /// anyone with the link.
    pub async fn set_audience(
        &self,
        caller: &Caller,
        address: &str,
        audience: Audience,
    ) -> Result<Artifact, Error> {
        let (caller, address) = (caller.clone(), address.to_owned());
        let work = move |db: &Transaction| {
            let by = signed_in(db, &caller)?;
            let found = at(db, &address)?;
            let access = access(db, &acting(db, &caller)?, &found.workspace, "", Can::Manage);
            let access = access.map_err(|error| match error {
                Error::NotFound(_) => Error::NotFound(address.clone()),
                error => error,
            })?;
            let team = account(db, &access.owner)?.kind == "team";
            if audience == Audience::Link && team && !is_admin(db, &access.owner, by)? {
                return Err(Error::Refused(
                    "only an admin can share this outside the team",
                ));
            }
            db.execute(
                "UPDATE artifacts SET link = ?2 WHERE address = ?1",
                params![address, audience == Audience::Link],
            )?;
            Ok(Artifact { audience, ..found })
        };
        self.db.run(work).await
    }

    /// What is at `path` of the artifact at `address`, for `caller`, or for
    /// anyone who has the address. A folder opens as its index.html, and an
    /// artifact of one file as that file.
    pub async fn page(
        &self,
        caller: Option<&Caller>,
        address: &str,
        path: &str,
    ) -> Result<Page, Error> {
        let (caller, address) = (caller.cloned(), address.to_owned());
        let path = clean(path)?;
        let open = move |db: &Transaction| {
            let found = at(db, &address)?;
            if found.audience != Audience::Link {
                let caller = caller.ok_or_else(|| Error::NotFound(address.clone()))?;
                let acting = acting(db, &caller)?;
                let access = access(db, &acting, &found.workspace, "", Can::Read);
                access.map_err(|_| Error::NotFound(address))?;
            }
            let owner = "SELECT owner FROM workspaces WHERE id = ?1";
            let owner: String = db.query_row(owner, [&found.workspace], |row| row.get(0))?;
            tree(db, &owner, &found.workspace, None)
        };
        let tree = self.db.run(open).await?;
        let files = files_of(&self.db, &tree.owner);
        let root = tree.root.as_deref();
        let mut of_folder = false;
        let read = match files.read(root, &path).await {
            Err(Files::IsDir(_) | Files::BadPath(_)) => {
                let entries = files.list(root, &path).await?;
                let index = entries.iter().find(|entry| entry.name == INDEX);
                let only = match entries.as_slice() {
                    [only] if path.is_empty() => Some(only),
                    _ => None,
                };
                let opens = index.or(only).filter(|entry| entry.kind == Kind::File);
                let Some(opens) = opens else {
                    return Ok(Page::Folder(entries));
                };
                let path = match path.as_str() {
                    "" => opens.name.clone(),
                    dir => format!("{dir}/{}", opens.name),
                };
                of_folder = true;
                files.read(root, &path).await
            }
            read => read,
        };
        let (entry, bytes) = read?;
        Ok(Page::File {
            entry,
            bytes,
            of_folder,
        })
    }
}

/// Whether `workspace` is an artifact, which only publishing changes.
pub fn is_artifact(db: &Transaction, workspace: &str) -> Result<bool, Error> {
    let found = "SELECT EXISTS (SELECT 1 FROM artifacts WHERE workspace = ?1)";
    Ok(db.query_row(found, [workspace], |row| row.get(0))?)
}

const ARTIFACT: &str = "SELECT a.workspace, a.address, w.name, w.head, a.link,
    w.deleted IS NOT NULL AS deleted
    FROM artifacts a JOIN workspaces w ON w.id = a.workspace";

/// The artifact at `address`, unless it is in the trash.
fn at(db: &Transaction, address: &str) -> Result<Artifact, Error> {
    let found = db.query_row(
        &format!("{ARTIFACT} WHERE a.address = ?1 AND w.deleted IS NULL"),
        [address],
        artifact,
    );
    let missing = || Error::NotFound(address.to_owned());
    found.optional()?.ok_or_else(missing)
}

fn artifact(row: &Row) -> rusqlite::Result<Artifact> {
    Ok(Artifact {
        workspace: row.get(0)?,
        address: row.get(1)?,
        title: row.get(2)?,
        version: row.get(3)?,
        audience: match row.get(4)? {
            true => Audience::Link,
            false => Audience::Private,
        },
    })
}
