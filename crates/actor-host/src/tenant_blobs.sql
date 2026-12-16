-- Each tenant's blobs are its own.
DROP TABLE blobs;
CREATE TABLE blobs (
    tenant TEXT NOT NULL,
    hash TEXT NOT NULL,
    bytes BLOB NOT NULL,
    PRIMARY KEY (tenant, hash)
);
