use std::fmt;

use rusqlite::types::{FromSql, FromSqlError, FromSqlResult, ToSql, ToSqlOutput, ValueRef};
use rusqlite::{OptionalExtension, Transaction, named_params};
use substructure_files::clean;

use crate::Error;
use crate::db::now;

/// What a view lets its holder do, weakest first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Can {
    /// List, read, compare and fork.
    Read,
    /// Also change files.
    Edit,
    /// Also make views for others, and delete the workspace.
    Manage,
}

impl fmt::Display for Can {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Can::Read => "read",
            Can::Edit => "edit",
            Can::Manage => "manage",
        })
    }
}

impl ToSql for Can {
    fn to_sql(&self) -> rusqlite::Result<ToSqlOutput<'_>> {
        Ok(ToSqlOutput::from(*self as i64 + 1))
    }
}

impl FromSql for Can {
    fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
        match value.as_i64()? {
            1 => Ok(Can::Read),
            2 => Ok(Can::Edit),
            3 => Ok(Can::Manage),
            other => Err(FromSqlError::OutOfRange(other)),
        }
    }
}

/// Who a call is from. Whoever makes one has checked it is them: a person
/// who has signed in, by their id, or an agent, by its connection's.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Caller {
    Person(String),
    Agent(String),
}

/// Whose access a call has, and what limits it.
pub struct Acting {
    /// The person, bot or group.
    pub as_: String,
    /// The agent's connection, and its name; none for a person.
    pub agent: Option<(String, String)>,
    /// Whom it acts for.
    pub person: Option<String>,
    pub most: Can,
    /// Whether it reaches all `as_` can, not only some workspaces.
    pub everything: bool,
}

/// What a call may do in a folder, and the view that lets it. An admin
/// needs none.
pub struct Access {
    pub can: Can,
    pub owner: String,
    pub view: Option<String>,
    pub expires: Option<u64>,
}

/// Holds for a view `v` of workspace `w` that `:who` holds, itself or as
/// one of a team or group, and that has not expired. A team's own view is
/// its admins' alone. A group's view of a team's workspace lets in those
/// of the group outside the team only if the group takes guests.
pub const HELD: &str = "(v.expires IS NULL OR v.expires > :now) AND (
    v.holder = :who
    OR (v.made_from IS NOT NULL AND v.holder IN (SELECT team FROM members WHERE person = :who))
    OR v.holder IN (
        SELECT g.id FROM accounts g JOIN group_members m ON m.grp = g.id
        WHERE (m.member = :who OR m.member IN (SELECT name FROM links WHERE person = :who))
        AND (
            g.guests
            OR EXISTS (SELECT 1 FROM accounts o WHERE o.id = w.owner AND o.kind != 'team')
            OR EXISTS (SELECT 1 FROM members t WHERE t.team = w.owner AND t.person = :who)
        )
    )
)";

/// Holds for a workspace `w` that connection `:connection` reaches, if
/// the call is through one.
pub const REACHED: &str = "(:everything OR EXISTS (
    SELECT 1 FROM reaches WHERE connection = :connection AND workspace = w.id
))";

/// Whose access `caller` has. Refused if they are not known, or a
/// connection was cancelled or has expired.
pub fn acting(db: &Transaction, caller: &Caller) -> Result<Acting, Error> {
    let found = match caller {
        Caller::Person(person) => db.query_row(
            "SELECT id FROM accounts WHERE id = ?1 AND kind = 'person'",
            [person],
            |row| {
                Ok(Acting {
                    as_: row.get(0)?,
                    agent: None,
                    person: row.get(0)?,
                    most: Can::Manage,
                    everything: true,
                })
            },
        ),
        Caller::Agent(connection) => db.query_row(
            "SELECT acts_as, id, name, person, can, everything FROM connections
             WHERE id = ?1 AND (expires IS NULL OR expires > ?2)",
            (connection, now()),
            |row| {
                Ok(Acting {
                    as_: row.get(0)?,
                    agent: Some((row.get(1)?, row.get(2)?)),
                    person: row.get(3)?,
                    most: row.get(4)?,
                    everything: row.get(5)?,
                })
            },
        ),
    };
    found.optional()?.ok_or(Error::SignedOut)
}

/// What `acting` may do at `path` of `workspace`, at least `needs`. What
/// they can't read does not exist. An admin who is signed in may do
/// anything in their team's, and each time no view would let them is
/// kept.
pub fn access(
    db: &Transaction,
    acting: &Acting,
    workspace: &str,
    path: &str,
    needs: Can,
) -> Result<Access, Error> {
    find(db, acting, workspace, path, needs, false)
}

/// [`access`] to a workspace that is in the trash, if `deleted`, or is
/// not.
pub fn find(
    db: &Transaction,
    acting: &Acting,
    workspace: &str,
    path: &str,
    needs: Can,
    deleted: bool,
) -> Result<Access, Error> {
    let path = clean(path)?;
    let held = db.query_row(
        &format!(
            "SELECT v.can, w.owner, v.id, v.expires
             FROM views v JOIN workspaces w ON w.id = v.workspace
             WHERE w.id = :workspace AND (w.deleted IS NOT NULL) = :deleted
             AND (v.folder = '' OR v.folder = :path
                 OR substr(:path, 1, length(v.folder) + 1) = v.folder || '/')
             AND {REACHED} AND {HELD}
             ORDER BY v.can DESC, v.made_from IS NOT NULL, v.expires IS NOT NULL, v.expires DESC
             LIMIT 1"
        ),
        named_params! {
            ":workspace": workspace,
            ":deleted": deleted,
            ":path": path,
            ":who": acting.as_,
            ":now": now(),
            ":everything": acting.everything,
            ":connection": acting.agent.as_ref().map(|(id, _)| id),
        },
        |row| {
            Ok(Access {
                can: row.get::<_, Can>(0)?.min(acting.most),
                owner: row.get(1)?,
                view: row.get(2)?,
                expires: row.get(3)?,
            })
        },
    );
    let has = match held.optional()? {
        Some(held) if held.can >= needs => return Ok(held),
        held => held.map(|held| held.can),
    };
    let owner = db.query_row(
        "SELECT owner FROM workspaces WHERE id = ?1 AND (deleted IS NOT NULL) = ?2",
        (workspace, deleted),
        |row| row.get::<_, String>(0),
    );
    if acting.agent.is_none()
        && let Some(owner) = owner.optional()?
        && is_admin(db, &owner, &acting.as_)?
    {
        db.execute(
            "INSERT INTO admin_opens (workspace, person, at) VALUES (?1, ?2, ?3)",
            (workspace, &acting.as_, now()),
        )?;
        return Ok(Access {
            can: Can::Manage,
            owner,
            view: None,
            expires: None,
        });
    }
    Err(match has {
        Some(has) => Error::Denied { has, needs },
        None => Error::NotFound(workspace.to_owned()),
    })
}

/// Whether `person` is an admin of team `team`.
pub fn is_admin(db: &Transaction, team: &str, person: &str) -> Result<bool, Error> {
    let admin = db.query_row(
        "SELECT admin FROM members WHERE team = ?1 AND person = ?2",
        [team, person],
        |row| row.get(0),
    );
    Ok(admin.optional()?.unwrap_or(false))
}

/// The person `caller` is, if they are one and signed in.
pub fn signed_in<'a>(db: &Transaction, caller: &'a Caller) -> Result<&'a str, Error> {
    acting(db, caller)?;
    match caller {
        Caller::Person(person) => Ok(person),
        Caller::Agent(_) => Err(Error::NotAPerson),
    }
}
