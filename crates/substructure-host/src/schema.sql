CREATE TABLE events (
    session TEXT NOT NULL,
    position INTEGER NOT NULL,
    event TEXT NOT NULL,
    PRIMARY KEY (session, position)
);

-- Which events concern a branch.
CREATE TABLE event_branches (
    session TEXT NOT NULL,
    branch TEXT NOT NULL,
    position INTEGER NOT NULL,
    PRIMARY KEY (session, branch, position)
);

CREATE TABLE branches (
    session TEXT NOT NULL,
    name TEXT NOT NULL,
    branch TEXT NOT NULL,
    PRIMARY KEY (session, name)
);

-- A node is read from the event at `position` that appended it.
CREATE TABLE nodes (
    session TEXT NOT NULL,
    id TEXT NOT NULL,
    parent TEXT,
    position INTEGER NOT NULL,
    PRIMARY KEY (session, id)
);

-- Closed calls keep their row, so their ids stay taken. `position` is where
-- the call opened.
CREATE TABLE calls (
    session TEXT NOT NULL,
    id TEXT NOT NULL,
    position INTEGER NOT NULL,
    deadline INTEGER,
    attempts INTEGER NOT NULL,
    open INTEGER NOT NULL,
    PRIMARY KEY (session, id)
);

CREATE INDEX open_calls ON calls (deadline) WHERE open;
