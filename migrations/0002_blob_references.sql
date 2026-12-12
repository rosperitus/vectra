-- Logical owners keep blobs alive independently of protocol-specific artifact rows.
CREATE TABLE blob_references (
    digest TEXT NOT NULL REFERENCES blobs(digest) ON DELETE CASCADE,
    owner_type TEXT NOT NULL,
    owner_id TEXT NOT NULL,
    created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    PRIMARY KEY (digest, owner_type, owner_id)
);

CREATE INDEX idx_blob_references_owner ON blob_references(owner_type, owner_id);
