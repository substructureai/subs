-- People, teams, bots and groups. A bot belongs to the team or person
-- `of`, and a group to the bot `of` that keeps it, which knows it by
-- `key`.
CREATE TABLE accounts (
    id TEXT PRIMARY KEY,
    kind TEXT NOT NULL,
    name TEXT NOT NULL,
    of TEXT REFERENCES accounts (id) ON DELETE CASCADE,
    key TEXT,
    -- A group's: whether its members from outside the team that owns a
    -- workspace can open it other than through the bot.
    guests INTEGER NOT NULL DEFAULT FALSE,
    UNIQUE (of, key)
);

-- Who is in a team.
CREATE TABLE members (
    team TEXT NOT NULL REFERENCES accounts (id) ON DELETE CASCADE,
    person TEXT NOT NULL REFERENCES accounts (id) ON DELETE CASCADE,
    admin INTEGER NOT NULL,
    PRIMARY KEY (team, person)
);

CREATE INDEX teams_of ON members (person);

-- Who is in a group: a person's id, or a name some other system knows
-- them by.
CREATE TABLE group_members (
    grp TEXT NOT NULL REFERENCES accounts (id) ON DELETE CASCADE,
    member TEXT NOT NULL,
    PRIMARY KEY (grp, member)
);

CREATE INDEX groups_of ON group_members (member);

-- The names other systems know each person by.
CREATE TABLE links (
    name TEXT PRIMARY KEY,
    person TEXT NOT NULL REFERENCES accounts (id) ON DELETE CASCADE
);

CREATE INDEX links_of ON links (person);

-- `head` is its latest version. `metadata` is a JSON object of text.
CREATE TABLE workspaces (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    owner TEXT NOT NULL REFERENCES accounts (id),
    head INTEGER NOT NULL,
    forked_from TEXT,
    forked_at INTEGER,
    metadata TEXT NOT NULL,
    deleted INTEGER
);

CREATE INDEX workspaces_of ON workspaces (owner);

-- The tree after each change. A fork starts with copies of those before
-- it. `path` is what `op` changed. `agent` is the name of the connection
-- that made it, none if a person did it themselves, and `person` whom it
-- acted for.
-- `metadata`, a JSON object of text, is what the caller said of it.
CREATE TABLE versions (
    workspace TEXT NOT NULL REFERENCES workspaces (id) ON DELETE CASCADE,
    number INTEGER NOT NULL,
    root TEXT,
    at INTEGER NOT NULL,
    op TEXT NOT NULL,
    path TEXT NOT NULL,
    agent TEXT,
    person TEXT,
    metadata TEXT NOT NULL,
    PRIMARY KEY (workspace, number)
);

-- A way into `folder` of a workspace, `""` for all of it. Only its owner's
-- is made from no other. Cancelling one cancels those made from it.
CREATE TABLE views (
    id TEXT PRIMARY KEY,
    workspace TEXT NOT NULL REFERENCES workspaces (id) ON DELETE CASCADE,
    folder TEXT NOT NULL,
    can INTEGER NOT NULL,
    holder TEXT NOT NULL REFERENCES accounts (id) ON DELETE CASCADE,
    made_from TEXT REFERENCES views (id) ON DELETE CASCADE,
    made_by TEXT,
    expires INTEGER
);

CREATE INDEX views_of ON views (workspace, holder);
CREATE INDEX views_held ON views (holder);
CREATE INDEX views_from ON views (made_from);

-- An agent's credential. It has the access of `acts_as`, at most `can`,
-- and unless `everything`, only in the workspaces in `reaches`. A narrower
-- one made from it is cancelled with it.
CREATE TABLE connections (
    id TEXT PRIMARY KEY,
    secret TEXT NOT NULL UNIQUE,
    name TEXT NOT NULL,
    acts_as TEXT NOT NULL REFERENCES accounts (id) ON DELETE CASCADE,
    person TEXT,
    can INTEGER NOT NULL,
    everything INTEGER NOT NULL,
    made_from TEXT REFERENCES connections (id) ON DELETE CASCADE,
    expires INTEGER
);

CREATE INDEX connections_from ON connections (made_from);

CREATE TABLE reaches (
    connection TEXT NOT NULL REFERENCES connections (id) ON DELETE CASCADE,
    workspace TEXT NOT NULL REFERENCES workspaces (id) ON DELETE CASCADE,
    PRIMARY KEY (connection, workspace)
);

-- Each time an admin opened a workspace that was not shared with them.
CREATE TABLE admin_opens (
    workspace TEXT NOT NULL REFERENCES workspaces (id) ON DELETE CASCADE,
    person TEXT NOT NULL,
    at INTEGER NOT NULL
);

CREATE INDEX admin_opens_of ON admin_opens (workspace, at);

-- Each owner's blobs are its own.
CREATE TABLE blobs (
    owner TEXT NOT NULL,
    hash TEXT NOT NULL,
    bytes BLOB NOT NULL,
    PRIMARY KEY (owner, hash)
);
