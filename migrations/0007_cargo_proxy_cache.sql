-- Cargo sparse registry proxy cache. `document_json` holds the upstream index
-- file as is: one JSON object per line, one line per published version.
CREATE TABLE cargo_index_cache (
    repository_id TEXT NOT NULL REFERENCES repositories(id) ON DELETE CASCADE,
    name TEXT NOT NULL,
    document_json TEXT NOT NULL,
    etag TEXT,
    last_modified TEXT,
    expires_at TEXT NOT NULL,
    updated_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    PRIMARY KEY (repository_id, name)
);

CREATE TABLE cargo_crate_cache (
    repository_id TEXT NOT NULL REFERENCES repositories(id) ON DELETE CASCADE,
    name TEXT NOT NULL,
    version TEXT NOT NULL,
    digest TEXT NOT NULL REFERENCES blobs(digest),
    upstream_url TEXT NOT NULL,
    PRIMARY KEY (repository_id, name, version)
);

CREATE INDEX cargo_crate_cache_digest ON cargo_crate_cache(digest);
