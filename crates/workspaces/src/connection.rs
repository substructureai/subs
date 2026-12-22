use rusqlite::{OptionalExtension, Transaction, params};

use crate::access::{Acting, acting, is_admin};
use crate::accounts::{account, belongs_to};
use crate::db::{id, now, random};
use crate::{Caller, Can, Error, Workspaces};

/// What an agent's new connection may do.
#[derive(Clone, Debug)]
pub struct Connect {
    /// The agent, as history names it.
    pub name: String,
    /// The person, bot or group whose access it has.
    pub acts_as: String,
    /// Whom it acts for, if that is not `acts_as`, as history names them.
    pub person: Option<String>,
    pub can: Can,
    pub reach: Reach,
    /// When it ends, in ms since the epoch.
    pub expires: Option<u64>,
}

/// Which workspaces a connection reaches, of those `acts_as` can open. It
/// always reaches those it creates.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Reach {
    Everything,
    Only(Vec<String>),
}

/// A connection's credential. Only its hash is stored, so this is the one
/// time it is known. `secret` is never logged.
pub struct Secret {
    pub connection: String,
    pub secret: String,
}

impl Workspaces {
    /// Makes a connection. A person makes one that acts as them, or as a
    /// bot of theirs or of a team they are an admin of. An agent makes
    /// one no stronger than its own, which acts as the same account, or
    /// for a bot, as a group it keeps; it is cancelled with the agent's.
    pub async fn connect(&self, caller: &Caller, connect: Connect) -> Result<Secret, Error> {
        let caller = caller.clone();
        let secret = random::<32>()?;
        let hash = substructure_files::hash(secret.as_bytes());
        let work = move |db: &Transaction| {
            let by = acting(db, &caller)?;
            let to = &connect.acts_as;
            let kind = account(db, to)?.kind;
            let allowed = to == &by.as_
                || match by.agent {
                    None => kind == "bot" && administers(db, &by.as_, to)?,
                    Some(_) => {
                        kind == "group" && account(db, to)?.of.as_deref() == Some(by.as_.as_str())
                    }
                };
            if !allowed {
                return Err(Error::NotFound(to.clone()));
            }
            within(db, &by, &connect)?;
            let made_from = by.agent.as_ref().map(|(id, _)| id);
            let until = "SELECT expires FROM connections WHERE id = ?1";
            let until = db.query_row(until, [made_from], |row| row.get(0));
            let until: Option<u64> = until.optional()?.flatten();
            let expires = [connect.expires, until].into_iter().flatten().min();
            let person = match kind.as_str() {
                "person" => Some(to.clone()),
                _ => connect.person,
            };
            db.execute("DELETE FROM connections WHERE expires <= ?1", [now()])?;
            let id = id("conn")?;
            db.execute(
                "INSERT INTO connections
                 (id, secret, name, acts_as, person, can, everything, made_from, expires)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                params![
                    id,
                    hash,
                    connect.name,
                    to,
                    person,
                    connect.can,
                    connect.reach == Reach::Everything,
                    made_from,
                    expires
                ],
            )?;
            if let Reach::Only(workspaces) = &connect.reach {
                for workspace in workspaces {
                    reach(db, &id, workspace)?;
                }
            }
            Ok(id)
        };
        let connection = self.db.run(work).await?;
        Ok(Secret { connection, secret })
    }

    /// The agent whose connection has `secret`.
    pub async fn agent(&self, secret: &str) -> Result<Caller, Error> {
        let hash = substructure_files::hash(secret.as_bytes());
        let work = move |db: &Transaction| {
            let found = "SELECT id FROM connections WHERE secret = ?1";
            let found = db.query_row(found, [hash], |row| row.get(0));
            let agent = Caller::Agent(found.optional()?.ok_or(Error::SignedOut)?);
            acting(db, &agent)?;
            Ok(agent)
        };
        self.db.run(work).await
    }

    /// Cancels a connection, and each made from it: one the caller could
    /// have made.
    pub async fn disconnect(&self, caller: &Caller, connection: &str) -> Result<(), Error> {
        let (caller, connection) = (caller.clone(), connection.to_owned());
        let work = move |db: &Transaction| {
            let by = acting(db, &caller)?;
            let found = db.query_row(
                "SELECT acts_as, made_from FROM connections WHERE id = ?1",
                [&connection],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?)),
            );
            let not_found = || Error::NotFound(connection.clone());
            let (acts_as, made_from) = found.optional()?.ok_or_else(not_found)?;
            let allowed = match &by.agent {
                None => acts_as == by.as_ || administers(db, &by.as_, &acts_as)?,
                Some((id, _)) => made_from.as_ref() == Some(id),
            };
            if !allowed {
                return Err(not_found());
            }
            db.execute("DELETE FROM connections WHERE id = ?1", [&connection])?;
            Ok(())
        };
        self.db.run(work).await
    }
}

/// Lets `connection` reach `workspace`, if there is one.
fn reach(db: &Transaction, connection: &str, workspace: &str) -> Result<(), Error> {
    db.execute(
        "INSERT OR IGNORE INTO reaches (connection, workspace)
         SELECT ?1, id FROM workspaces WHERE id = ?2",
        [connection, workspace],
    )?;
    Ok(())
}

/// Lets the connection `acting` is through reach `workspace`, which it
/// created, and so each it was made from.
pub fn reach_created(db: &Transaction, acting: &Acting, workspace: &str) -> Result<(), Error> {
    let Some((connection, _)) = &acting.agent else {
        return Ok(());
    };
    db.execute(
        "WITH RECURSIVE up (id) AS (
             SELECT ?1
             UNION SELECT c.made_from FROM connections c JOIN up ON c.id = up.id
             WHERE c.made_from IS NOT NULL
         )
         INSERT OR IGNORE INTO reaches (connection, workspace) SELECT id, ?2 FROM up",
        [connection, workspace],
    )?;
    Ok(())
}

/// Refused if `connect` is stronger than `by`, or reaches further.
fn within(db: &Transaction, by: &Acting, connect: &Connect) -> Result<(), Error> {
    if connect.can > by.most {
        return Err(Error::Denied {
            has: by.most,
            needs: connect.can,
        });
    }
    let Some((id, _)) = by.agent.as_ref().filter(|_| !by.everything) else {
        return Ok(());
    };
    let Reach::Only(workspaces) = &connect.reach else {
        return Err(Error::Refused(
            "this connection reaches only some workspaces",
        ));
    };
    for workspace in workspaces {
        let reached = "SELECT EXISTS (
            SELECT 1 FROM reaches WHERE connection = ?1 AND workspace = ?2
        )";
        if !db.query_row(reached, [id, workspace], |row| row.get(0))? {
            return Err(Error::NotFound(workspace.clone()));
        }
    }
    Ok(())
}

/// Whether the bot, or the group a bot keeps, is `person`'s or a team's
/// they are an admin of.
fn administers(db: &Transaction, person: &str, account: &str) -> Result<bool, Error> {
    match belongs_to(db, account)? {
        Some(of) => Ok(of == person || is_admin(db, &of, person)?),
        None => Ok(false),
    }
}
