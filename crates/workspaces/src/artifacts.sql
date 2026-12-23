-- The workspaces with a web address: each holds what was published of
-- `path` of `source`, and only publishing changes it. `address` can't be
-- guessed. With `link`, anyone who has it can open the page.
CREATE TABLE artifacts (
    workspace TEXT PRIMARY KEY REFERENCES workspaces (id) ON DELETE CASCADE,
    address TEXT NOT NULL UNIQUE,
    source TEXT NOT NULL,
    path TEXT NOT NULL,
    link INTEGER NOT NULL DEFAULT FALSE,
    UNIQUE (source, path)
);
