-- What each owner's sign-in to each server gave, sealed.
CREATE TABLE tokens (
    tenant TEXT NOT NULL,
    owner TEXT NOT NULL,
    server TEXT NOT NULL,
    sealed BLOB NOT NULL,
    PRIMARY KEY (tenant, owner, server)
);
