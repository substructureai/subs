-- The turn each login's refresh token is at, and since when.
CREATE TABLE logins (
    id TEXT PRIMARY KEY,
    turn INTEGER NOT NULL,
    at INTEGER NOT NULL
);
