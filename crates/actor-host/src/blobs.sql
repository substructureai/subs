-- Content kept apart from sessions, which refer to it by `hash`: its SHA-256.
CREATE TABLE blobs (
    hash TEXT PRIMARY KEY,
    mime TEXT NOT NULL,
    bytes BLOB NOT NULL
);
