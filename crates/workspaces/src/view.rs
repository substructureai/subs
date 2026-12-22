use rusqlite::{OptionalExtension, Row, Transaction, params};
use substructure_files::clean;

use crate::access::{access, acting, is_admin, signed_in};
use crate::accounts::{account, belongs_to};
use crate::db::id;
use crate::{Caller, Can, Error, Workspaces};

/// Who may do what in `folder` of a workspace, `""` for all of it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct View {
    pub id: String,
    pub folder: String,
    pub can: Can,
    pub holder: String,
    /// The view it was made from; none for the owner's own.
    pub made_from: Option<String>,
    /// The person who made it.
    pub made_by: Option<String>,
    /// When it ends, in ms since the epoch.
    pub expires: Option<u64>,
}

impl Workspaces {
    /// Lets `holder` do what `can` says in `folder` of `workspace`. A
    /// person who can manage the folder does this. It lasts no longer
    /// than the view that lets them, but a team's share is made from the
    /// team's own, so it outlasts whoever made it. Only an admin shares a
    /// team's with anyone outside the team.
    pub async fn share(
        &self,
        caller: &Caller,
        workspace: &str,
        folder: &str,
        holder: &str,
        can: Can,
        expires: Option<u64>,
    ) -> Result<String, Error> {
        let (caller, workspace) = (caller.clone(), workspace.to_owned());
        let (folder, holder) = (clean(folder)?, holder.to_owned());
        let work = move |db: &Transaction| {
            let by = signed_in(db, &caller)?;
            let access = access(db, &acting(db, &caller)?, &workspace, &folder, Can::Manage)?;
            let team = account(db, &access.owner)?.kind == "team";
            if team && !is_in(db, &access.owner, &holder)? && !is_admin(db, &access.owner, by)? {
                return Err(Error::Refused(
                    "only an admin can share this outside the team",
                ));
            }
            let made_from = match access.view {
                Some(view) if !team => view,
                _ => db.query_row(
                    "SELECT id FROM views WHERE workspace = ?1 AND made_from IS NULL",
                    [&workspace],
                    |row| row.get(0),
                )?,
            };
            let expires = [expires, access.expires].into_iter().flatten().min();
            let view = View {
                id: id("view")?,
                folder,
                can,
                holder,
                made_from: Some(made_from),
                made_by: Some(by.to_owned()),
                expires,
            };
            put(db, &workspace, &view)?;
            Ok(view.id)
        };
        self.db.run(work).await
    }

    /// Cancels `view`, and each made from it. A person who can manage its
    /// folder does this, or who holds it. The owner's own stays.
    pub async fn cancel(&self, caller: &Caller, view: &str) -> Result<(), Error> {
        let (caller, view) = (caller.clone(), view.to_owned());
        let work = move |db: &Transaction| {
            let by = signed_in(db, &caller)?;
            let found = db.query_row(
                "SELECT id, folder, can, holder, made_from, made_by, expires, workspace
                 FROM views WHERE id = ?1",
                [&view],
                |row| Ok((read(row)?, row.get::<_, String>(7)?)),
            );
            let not_found = || Error::NotFound(view.clone());
            let (found, workspace) = found.optional()?.ok_or_else(not_found)?;
            if found.holder != by {
                let acting = acting(db, &caller)?;
                let manages = access(db, &acting, &workspace, &found.folder, Can::Manage);
                manages.map_err(|error| match error {
                    Error::NotFound(_) => not_found(),
                    error => error,
                })?;
            }
            if found.made_from.is_none() {
                return Err(Error::Refused("the owner's own view can't be cancelled"));
            }
            db.execute("DELETE FROM views WHERE id = ?1", [&view])?;
            Ok(())
        };
        self.db.run(work).await
    }

    /// Who can open `workspace`, for one who can manage it.
    pub async fn views(&self, caller: &Caller, workspace: &str) -> Result<Vec<View>, Error> {
        let (caller, workspace) = (caller.clone(), workspace.to_owned());
        let work = move |db: &Transaction| {
            access(db, &acting(db, &caller)?, &workspace, "", Can::Manage)?;
            let mut query = db.prepare(
                "SELECT id, folder, can, holder, made_from, made_by, expires
                 FROM views WHERE workspace = ?1 ORDER BY rowid",
            )?;
            let views = query.query_map([&workspace], read)?;
            Ok(views.collect::<Result<_, _>>()?)
        };
        self.db.run(work).await
    }
}

pub fn put(db: &Transaction, workspace: &str, view: &View) -> Result<(), Error> {
    db.execute(
        "INSERT INTO views (id, workspace, folder, can, holder, made_from, made_by, expires)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![
            view.id,
            workspace,
            view.folder,
            view.can,
            view.holder,
            view.made_from,
            view.made_by,
            view.expires
        ],
    )?;
    Ok(())
}

fn read(row: &Row) -> rusqlite::Result<View> {
    Ok(View {
        id: row.get(0)?,
        folder: row.get(1)?,
        can: row.get(2)?,
        holder: row.get(3)?,
        made_from: row.get(4)?,
        made_by: row.get(5)?,
        expires: row.get(6)?,
    })
}

/// Whether `holder` is `team`, or in it: a member, or its bot, or a group
/// its bot keeps.
fn is_in(db: &Transaction, team: &str, holder: &str) -> Result<bool, Error> {
    if account(db, holder)?.kind != "person" {
        return Ok(holder == team || belongs_to(db, holder)?.as_deref() == Some(team));
    }
    let member = "SELECT EXISTS (SELECT 1 FROM members WHERE team = ?1 AND person = ?2)";
    Ok(db.query_row(member, [team, holder], |row| row.get(0))?)
}
