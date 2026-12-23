use rusqlite::{OptionalExtension, Row, Transaction, named_params, params};
use substructure_files::{Entry, Error as Files, Kind, clean};

use crate::access::{HELD, REACHED, access, acting, is_admin, signed_in};
use crate::accounts::account;
use crate::db::{now, random};
use crate::snapshot::{New, Tree, keep, move_branch, open, tree};
use crate::volume::{files_of, make};
use crate::{Caller, Can, Error, MAIN, Metadata, Volumes};

/// The file a folder opens as.
const INDEX: &str = "index.html";

/// Who can open an artifact.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Audience {
    /// Those a view lets into its volume.
    Private,
    /// And anyone who has its address.
    Link,
}

/// A page, or folder of them, with a web address. It is a volume of its
/// own, which holds a copy of what was published.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Artifact {
    pub volume: String,
    pub address: String,
    pub title: String,
    /// The snapshot of the volume it shows.
    pub snapshot: String,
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

impl Volumes {
    /// Publishes the file or folder `path` of `volume` at `at`, for one who
    /// can edit it. The first time makes an artifact named `title`,
    /// for its maker and owner alone; after that, the same one gets a new
    /// snapshot. If it is open to more than them, `audience` must say so,
    /// so nothing is shown to people the caller does not know of.
    pub async fn publish(
        &self,
        caller: &Caller,
        volume: &str,
        at: &str,
        path: &str,
        title: Option<&str>,
        audience: Audience,
    ) -> Result<Artifact, Error> {
        let path = clean(path)?;
        let from = open(&self.db, caller, volume, at, &path).await?;
        let root = self.page_root(&from, &path).await?;
        let (by, of) = (caller.clone(), volume.to_owned());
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
                    let made = make(db, &acting, title, &access.owner, none)?;
                    db.execute(
                        "INSERT INTO artifacts (volume, address, source, path)
                         VALUES (?1, ?2, ?3, ?4)",
                        params![made.id, address, of, path],
                    )?;
                    at_address(db, &address)?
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
                    "UPDATE volumes SET name = ?2 WHERE id = ?1",
                    [&artifact.volume, &title],
                )?;
                artifact.title = title;
            }
            let last = tree(db, &access.owner, &artifact.volume, MAIN)?;
            if last.root.as_ref() != Some(&root) {
                let new = New {
                    parent: Some(last.id),
                    root: Some(root),
                    what: format!("publish {path}"),
                    ..New::default()
                };
                artifact.snapshot = keep(db, &acting, &artifact.volume, new)?;
                move_branch(db, &artifact.volume, MAIN, &artifact.snapshot)?;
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
                 AND EXISTS (SELECT 1 FROM views v WHERE v.volume = w.id AND {HELD})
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
            let found = at_address(db, &address)?;
            let access = access(db, &acting(db, &caller)?, &found.volume, "", Can::Manage);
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
        let opened = move |db: &Transaction| {
            let found = at_address(db, &address)?;
            if found.audience != Audience::Link {
                let caller = caller.ok_or_else(|| Error::NotFound(address.clone()))?;
                let acting = acting(db, &caller)?;
                let access = access(db, &acting, &found.volume, "", Can::Read);
                access.map_err(|_| Error::NotFound(address))?;
            }
            let owner = "SELECT owner FROM volumes WHERE id = ?1";
            let owner: String = db.query_row(owner, [&found.volume], |row| row.get(0))?;
            tree(db, &owner, &found.volume, MAIN)
        };
        let tree = self.db.run(opened).await?;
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

/// Whether `volume` is an artifact, which only publishing changes.
pub fn is_artifact(db: &Transaction, volume: &str) -> Result<bool, Error> {
    let found = "SELECT EXISTS (SELECT 1 FROM artifacts WHERE volume = ?1)";
    Ok(db.query_row(found, [volume], |row| row.get(0))?)
}

const ARTIFACT: &str = "SELECT a.volume, a.address, w.name, b.snapshot, a.link,
    w.deleted IS NOT NULL AS deleted
    FROM artifacts a JOIN volumes w ON w.id = a.volume
    JOIN branches b ON b.volume = w.id AND b.name = 'main'";

/// The artifact at `address`, unless it is in the trash.
fn at_address(db: &Transaction, address: &str) -> Result<Artifact, Error> {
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
        volume: row.get(0)?,
        address: row.get(1)?,
        title: row.get(2)?,
        snapshot: row.get(3)?,
        audience: match row.get(4)? {
            true => Audience::Link,
            false => Audience::Private,
        },
    })
}
