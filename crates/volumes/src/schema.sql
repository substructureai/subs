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
    -- volume can open it other than through the bot.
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

-- `metadata` is a JSON object of text.
CREATE TABLE volumes (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    owner TEXT NOT NULL REFERENCES accounts (id),
    metadata TEXT NOT NULL,
    deleted INTEGER
);

CREATE INDEX volumes_of ON volumes (owner);

-- A volume's files at one moment, which never change: the tree `root`,
-- none if empty. `what` was done to `parent` to make it, and `merged` is
-- the other one it is made from, if two. `agent` is the name of the
-- connection that made it, none if a person did it themselves, and
-- `person` whom it acted for. `metadata`, a JSON object of text, is what
-- the caller said of it.
CREATE TABLE snapshots (
    number INTEGER PRIMARY KEY,
    volume TEXT NOT NULL REFERENCES volumes (id) ON DELETE CASCADE,
    id TEXT NOT NULL,
    parent TEXT,
    merged TEXT,
    root TEXT,
    at INTEGER NOT NULL,
    what TEXT NOT NULL,
    agent TEXT,
    person TEXT,
    metadata TEXT NOT NULL,
    UNIQUE (volume, id)
);

-- A name for a snapshot, which moves to later ones.
CREATE TABLE branches (
    volume TEXT NOT NULL REFERENCES volumes (id) ON DELETE CASCADE,
    name TEXT NOT NULL,
    snapshot TEXT NOT NULL,
    PRIMARY KEY (volume, name)
);

-- A way into `folder` of a volume, `""` for all of it. Only its owner's
-- is made from no other. Cancelling one cancels those made from it.
CREATE TABLE views (
    id TEXT PRIMARY KEY,
    volume TEXT NOT NULL REFERENCES volumes (id) ON DELETE CASCADE,
    folder TEXT NOT NULL,
    can INTEGER NOT NULL,
    holder TEXT NOT NULL REFERENCES accounts (id) ON DELETE CASCADE,
    made_from TEXT REFERENCES views (id) ON DELETE CASCADE,
    made_by TEXT,
    expires INTEGER
);

CREATE INDEX views_of ON views (volume, holder);
CREATE INDEX views_held ON views (holder);
CREATE INDEX views_from ON views (made_from);

-- An agent's credential. It has the access of `acts_as`, at most `can`,
-- and unless `everything`, only in the volumes in `reaches`. A narrower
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
    volume TEXT NOT NULL REFERENCES volumes (id) ON DELETE CASCADE,
    PRIMARY KEY (connection, volume)
);

-- Each time an admin opened a volume that was not shared with them.
CREATE TABLE admin_opens (
    volume TEXT NOT NULL REFERENCES volumes (id) ON DELETE CASCADE,
    person TEXT NOT NULL,
    at INTEGER NOT NULL
);

CREATE INDEX admin_opens_of ON admin_opens (volume, at);

-- Each owner's blobs are its own.
CREATE TABLE blobs (
    owner TEXT NOT NULL,
    hash TEXT NOT NULL,
    bytes BLOB NOT NULL,
    PRIMARY KEY (owner, hash)
);

-- The volumes with a web address: each holds what was published of
-- `path` of `source`, and only publishing changes it. `address` can't be
-- guessed. With `link`, anyone who has it can open the page.
CREATE TABLE artifacts (
    volume TEXT PRIMARY KEY REFERENCES volumes (id) ON DELETE CASCADE,
    address TEXT NOT NULL UNIQUE,
    source TEXT NOT NULL,
    path TEXT NOT NULL,
    link INTEGER NOT NULL DEFAULT FALSE,
    UNIQUE (source, path)
);
