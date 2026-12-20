-- Bytes kept apart from sessions, which refer to them by `hash`: their
-- SHA-256.
CREATE TABLE blobs (
    hash TEXT PRIMARY KEY,
    bytes BLOB NOT NULL
);
