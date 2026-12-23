use rusqlite::{Row, Transaction, named_params, params};
use substructure_files::Files;

use crate::access::{Acting, HELD, REACHED, access, acting, find, is_admin};
use crate::accounts::{account, belongs_to};
use crate::connection::reach_created;
use crate::db::{Blobs, Db, id, now};
use crate::snapshot::{New, keep, move_branch};
use crate::view::put;
use crate::{Caller, Can, Error, MAIN, Metadata, View, Volumes};

/// A named set of files: snapshots of them, and branches.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Volume {
    pub id: String,
    pub name: String,
    /// The person or team it belongs to.
    pub owner: String,
    pub metadata: Metadata,
}

/// A time an admin opened a volume no view let them into.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AdminOpen {
    pub person: String,
    pub at: u64,
}

impl Volumes {
    /// Makes a volume whose one branch, [`MAIN`], is at a snapshot with no
    /// files. It is `owner`'s: a team the caller is in, or if none, the
    /// caller's own, or for a bot, its team's or person's. Whoever makes it
    /// can manage it, but a group only edits what its bot makes for it.
    pub async fn create(
        &self,
        caller: &Caller,
        name: &str,
        owner: Option<&str>,
        metadata: Metadata,
    ) -> Result<Volume, Error> {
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
            make(db, &acting, &name, &owner, metadata)
        };
        self.db.run(work).await
    }

    /// The first volume the caller can open that is named `name` and whose
    /// metadata has all of `metadata`, or one made so.
    pub async fn find_or_create(
        &self,
        caller: &Caller,
        name: &str,
        metadata: Metadata,
    ) -> Result<Volume, Error> {
        let (caller, name) = (caller.clone(), name.to_owned());
        let work = move |db: &Transaction| {
            let acting = acting(db, &caller)?;
            let found = listed(db, &acting, &metadata)?.into_iter();
            if let Some(found) = found.into_iter().find(|volume| volume.name == name) {
                return Ok(found);
            }
            let own = belongs_to(db, &acting.as_)?.unwrap_or_else(|| acting.as_.clone());
            make(db, &acting, &name, &own, metadata)
        };
        self.db.run(work).await
    }

    /// The volumes a view lets the caller into whose metadata has all of
    /// `with`, by name.
    pub async fn list(&self, caller: &Caller, with: Metadata) -> Result<Vec<Volume>, Error> {
        let caller = caller.clone();
        let work = move |db: &Transaction| listed(db, &acting(db, &caller)?, &with);
        self.db.run(work).await
    }

    /// Every volume of `team`, for a signed-in admin of it.
    pub async fn list_team(&self, caller: &Caller, team: &str) -> Result<Vec<Volume>, Error> {
        let (caller, team) = (caller.clone(), team.to_owned());
        let work = move |db: &Transaction| {
            let acting = acting(db, &caller)?;
            if acting.agent.is_some() || !is_admin(db, &team, &acting.as_)? {
                return Err(Error::NotFound(team));
            }
            let mut query = db.prepare(&format!(
                "SELECT {VOLUME} FROM volumes w
                 WHERE w.deleted IS NULL AND w.owner = ?1 ORDER BY w.name, w.id"
            ))?;
            let found = query.query_map([team], volume)?;
            Ok(found.collect::<Result<_, _>>()?)
        };
        self.db.run(work).await
    }

    /// Replaces the metadata of a volume the caller can manage.
    pub async fn set_metadata(
        &self,
        caller: &Caller,
        volume: &str,
        metadata: Metadata,
    ) -> Result<(), Error> {
        let (caller, volume) = (caller.clone(), volume.to_owned());
        let work = move |db: &Transaction| {
            metadata.check()?;
            access(db, &acting(db, &caller)?, &volume, "", Can::Manage)?;
            db.execute(
                "UPDATE volumes SET metadata = ?2 WHERE id = ?1",
                params![volume, metadata],
            )?;
            Ok(())
        };
        self.db.run(work).await
    }

    /// Puts a volume in the trash, or takes it out.
    pub async fn set_deleted(
        &self,
        caller: &Caller,
        volume: &str,
        deleted: bool,
    ) -> Result<(), Error> {
        let (caller, volume) = (caller.clone(), volume.to_owned());
        let work = move |db: &Transaction| {
            let acting = acting(db, &caller)?;
            find(db, &acting, &volume, "", Can::Manage, !deleted)?;
            db.execute(
                "UPDATE volumes SET deleted = ?2 WHERE id = ?1",
                params![volume, deleted.then(now)],
            )?;
            Ok(())
        };
        self.db.run(work).await
    }

    /// Each time an admin opened `volume` with no view of it, latest
    /// first, for anyone who can read it.
    pub async fn admin_opens(
        &self,
        caller: &Caller,
        volume: &str,
    ) -> Result<Vec<AdminOpen>, Error> {
        let (caller, volume) = (caller.clone(), volume.to_owned());
        let work = move |db: &Transaction| {
            access(db, &acting(db, &caller)?, &volume, "", Can::Read)?;
            let mut query = db.prepare(
                "SELECT person, at FROM admin_opens WHERE volume = ?1 ORDER BY rowid DESC",
            )?;
            let opens = query.query_map([volume], |row| {
                Ok(AdminOpen {
                    person: row.get(0)?,
                    at: row.get(1)?,
                })
            })?;
            Ok(opens.collect::<Result<_, _>>()?)
        };
        self.db.run(work).await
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

const VOLUME: &str = "w.id, w.name, w.owner, w.metadata";

fn volume(row: &Row) -> rusqlite::Result<Volume> {
    Ok(Volume {
        id: row.get(0)?,
        name: row.get(1)?,
        owner: row.get(2)?,
        metadata: row.get(3)?,
    })
}

fn listed(db: &Transaction, acting: &Acting, with: &Metadata) -> Result<Vec<Volume>, Error> {
    let mut query = db.prepare(&format!(
        "SELECT {VOLUME} FROM volumes w
         WHERE w.deleted IS NULL AND {REACHED}
         AND EXISTS (SELECT 1 FROM views v WHERE v.volume = w.id AND {HELD})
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
        volume,
    )?;
    Ok(found.collect::<Result<_, _>>()?)
}

/// Makes a volume of `owner`'s, for `acting` to manage, or if it is a
/// group, for its bot to manage and it to edit.
pub fn make(
    db: &Transaction,
    acting: &Acting,
    name: &str,
    owner: &str,
    metadata: Metadata,
) -> Result<Volume, Error> {
    metadata.check()?;
    if acting.most < Can::Edit {
        return Err(Error::Denied {
            has: acting.most,
            needs: Can::Edit,
        });
    }
    let made = Volume {
        id: id("vol")?,
        name: name.to_owned(),
        owner: owner.to_owned(),
        metadata,
    };
    db.execute(
        "INSERT INTO volumes (id, name, owner, metadata) VALUES (?1, ?2, ?3, ?4)",
        params![made.id, made.name, made.owner, made.metadata],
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
    let first = keep(db, acting, &made.id, New::default())?;
    move_branch(db, &made.id, MAIN, &first)?;
    Ok(made)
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
