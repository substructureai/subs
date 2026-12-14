-- Whose each session is, set once before it starts.
CREATE TABLE owners (
    session TEXT PRIMARY KEY,
    tenant TEXT NOT NULL,
    owner TEXT NOT NULL
);
