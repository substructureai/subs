CREATE TABLE IF NOT EXISTS events (
    session TEXT NOT NULL,
    position INTEGER NOT NULL,
    event TEXT NOT NULL,
    PRIMARY KEY (session, position)
);

-- Which events concern a branch.
CREATE TABLE IF NOT EXISTS event_branches (
    session TEXT NOT NULL,
    branch TEXT NOT NULL,
    position INTEGER NOT NULL,
    PRIMARY KEY (session, branch, position)
);

CREATE TABLE IF NOT EXISTS branches (
    session TEXT NOT NULL,
    name TEXT NOT NULL,
    branch TEXT NOT NULL,
    PRIMARY KEY (session, name)
);

CREATE TABLE IF NOT EXISTS nodes (
    session TEXT NOT NULL,
    id TEXT NOT NULL,
    node TEXT NOT NULL,
    PRIMARY KEY (session, id)
);

-- Closed calls keep their row, so their ids stay taken. `position` is where
-- the call opened.
CREATE TABLE IF NOT EXISTS calls (
    session TEXT NOT NULL,
    id TEXT NOT NULL,
    kind TEXT NOT NULL,
    position INTEGER NOT NULL,
    deadline INTEGER,
    attempts INTEGER NOT NULL,
    open INTEGER NOT NULL,
    PRIMARY KEY (session, id)
);

CREATE INDEX IF NOT EXISTS open_calls ON calls (deadline) WHERE open;
