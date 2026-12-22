use rusqlite::{OptionalExtension, Transaction, params};

use crate::access::{acting, is_admin, signed_in};
use crate::db::id;
use crate::{Caller, Can, Error, Workspaces};

/// An account, but a person: its kind, and what it belongs to.
pub struct Account {
    pub kind: String,
    pub of: Option<String>,
}

impl Workspaces {
    /// Adds a person. Whoever calls this has checked they are new.
    pub async fn add_person(&self, name: &str) -> Result<String, Error> {
        let name = name.to_owned();
        self.db
            .run(move |db| add(db, "person", &name, None, None))
            .await
    }

    /// The person another system knows as `name`, added if there is none.
    /// Whoever calls this has checked it.
    pub async fn person(&self, name: &str) -> Result<String, Error> {
        let name = name.to_owned();
        let work = move |db: &Transaction| {
            let known = "SELECT person FROM links WHERE name = ?1";
            if let Some(known) = db.query_row(known, [&name], |row| row.get(0)).optional()? {
                return Ok(known);
            }
            let person = add(db, "person", &name, None, None)?;
            let link = "INSERT INTO links (name, person) VALUES (?1, ?2)";
            db.execute(link, [&name, &person])?;
            Ok(person)
        };
        self.db.run(work).await
    }

    /// Says that `person` is who another system knows as `name`, such as
    /// `slack:T1/U2`. Whoever calls this has checked it.
    pub async fn link(&self, person: &str, name: &str) -> Result<(), Error> {
        let (person, name) = (person.to_owned(), name.to_owned());
        let link = "INSERT OR REPLACE INTO links (name, person) VALUES (?1, ?2)";
        self.db
            .run(move |db| Ok(db.execute(link, [name, person]).map(drop)?))
            .await
    }

    /// Adds a team, with `caller` its admin.
    pub async fn add_team(&self, caller: &Caller, name: &str) -> Result<String, Error> {
        let (caller, name) = (caller.clone(), name.to_owned());
        let work = move |db: &Transaction| {
            let admin = signed_in(db, &caller)?;
            let team = add(db, "team", &name, None, None)?;
            db.execute(
                "INSERT INTO members (team, person, admin) VALUES (?1, ?2, TRUE)",
                [&team, admin],
            )?;
            Ok(team)
        };
        self.db.run(work).await
    }

    /// Puts `person` in `team`, an admin or not, or takes them out if
    /// `admin` is none. That cancels each view of its workspaces they
    /// hold themselves. An admin does this, or a person who leaves.
    pub async fn set_member(
        &self,
        caller: &Caller,
        team: &str,
        person: &str,
        admin: Option<bool>,
    ) -> Result<(), Error> {
        let caller = caller.clone();
        let (team, person) = (team.to_owned(), person.to_owned());
        let work = move |db: &Transaction| {
            let by = signed_in(db, &caller)?;
            if !is_admin(db, &team, by)? && (by != person || admin.is_some()) {
                return Err(Error::NotFound(team));
            }
            match admin {
                Some(admin) => {
                    if account(db, &person)?.kind != "person" {
                        return Err(Error::Refused("only a person can be in a team"));
                    }
                    db.execute(
                        "INSERT OR REPLACE INTO members (team, person, admin) VALUES (?1, ?2, ?3)",
                        params![team, person, admin],
                    )?;
                }
                None => {
                    db.execute(
                        "DELETE FROM members WHERE team = ?1 AND person = ?2",
                        [&team, &person],
                    )?;
                    db.execute(
                        "DELETE FROM views WHERE holder = ?2
                         AND workspace IN (SELECT id FROM workspaces WHERE owner = ?1)",
                        [&team, &person],
                    )?;
                }
            }
            let admins = "SELECT EXISTS (SELECT 1 FROM members WHERE team = ?1 AND admin)";
            match db.query_row(admins, [&team], |row| row.get(0))? {
                true => Ok(()),
                false => Err(Error::Refused("a team needs an admin")),
            }
        };
        self.db.run(work).await
    }

    /// Adds a bot, which belongs to `of`: a team `caller` is an admin of,
    /// or `caller`.
    pub async fn add_bot(&self, caller: &Caller, name: &str, of: &str) -> Result<String, Error> {
        let (caller, name, of) = (caller.clone(), name.to_owned(), of.to_owned());
        let work = move |db: &Transaction| {
            let by = signed_in(db, &caller)?;
            match by == of || is_admin(db, &of, by)? {
                true => add(db, "bot", &name, Some(&of), None),
                false => Err(Error::NotFound(of)),
            }
        };
        self.db.run(work).await
    }

    /// Makes the group that `caller`, a bot, knows by `key` have just
    /// `members`: people by id, or by names as [`Workspaces::link`]ed.
    pub async fn set_group(
        &self,
        caller: &Caller,
        key: &str,
        name: &str,
        members: &[&str],
    ) -> Result<String, Error> {
        let (caller, key, name) = (caller.clone(), key.to_owned(), name.to_owned());
        let members: Vec<String> = members.iter().map(ToString::to_string).collect();
        let work = move |db: &Transaction| {
            let acting = acting(db, &caller)?;
            let bot = acting.as_;
            if account(db, &bot)?.kind != "bot" {
                return Err(Error::Refused("only a bot keeps groups"));
            }
            if acting.most < Can::Manage {
                return Err(Error::Denied {
                    has: acting.most,
                    needs: Can::Manage,
                });
            }
            let kept = db.query_row(
                "SELECT id FROM accounts WHERE of = ?1 AND key = ?2",
                [&bot, &key],
                |row| row.get(0),
            );
            let group: String = match kept.optional()? {
                Some(group) => group,
                None => add(db, "group", &name, Some(&bot), Some(&key))?,
            };
            db.execute(
                "UPDATE accounts SET name = ?2 WHERE id = ?1",
                [&group, &name],
            )?;
            db.execute("DELETE FROM group_members WHERE grp = ?1", [&group])?;
            for member in members {
                db.execute(
                    "INSERT OR IGNORE INTO group_members (grp, member) VALUES (?1, ?2)",
                    [&group, &member],
                )?;
            }
            Ok(group)
        };
        self.db.run(work).await
    }

    /// Whether those in `group` from outside its bot's team can open that
    /// team's workspaces themselves. An admin of the team decides.
    pub async fn allow_guests(
        &self,
        caller: &Caller,
        group: &str,
        allowed: bool,
    ) -> Result<(), Error> {
        let (caller, group) = (caller.clone(), group.to_owned());
        let work = move |db: &Transaction| {
            let by = signed_in(db, &caller)?;
            match belongs_to(db, &group)? {
                Some(team) if is_admin(db, &team, by)? => {}
                _ => return Err(Error::NotFound(group)),
            }
            db.execute(
                "UPDATE accounts SET guests = ?2 WHERE id = ?1 AND kind = 'group'",
                params![group, allowed],
            )?;
            Ok(())
        };
        self.db.run(work).await
    }
}

fn add(
    db: &Transaction,
    kind: &str,
    name: &str,
    of: Option<&str>,
    key: Option<&str>,
) -> Result<String, Error> {
    let id = id(kind)?;
    db.execute(
        "INSERT INTO accounts (id, kind, name, of, key) VALUES (?1, ?2, ?3, ?4, ?5)",
        params![id, kind, name, of, key],
    )?;
    Ok(id)
}

pub fn account(db: &Transaction, id: &str) -> Result<Account, Error> {
    let found = db.query_row("SELECT kind, of FROM accounts WHERE id = ?1", [id], |row| {
        Ok(Account {
            kind: row.get(0)?,
            of: row.get(1)?,
        })
    });
    found
        .optional()?
        .ok_or_else(|| Error::NotFound(id.to_owned()))
}

/// The team or person a bot belongs to, or a group's bot does. None for a
/// person or a team.
pub fn belongs_to(db: &Transaction, id: &str) -> Result<Option<String>, Error> {
    let of = account(db, id)?.of;
    match of {
        Some(bot) if account(db, &bot)?.kind == "bot" => Ok(account(db, &bot)?.of),
        of => Ok(of),
    }
}
