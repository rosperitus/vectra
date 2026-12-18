-- Go module proxy cache. `path` is the escaped request path below `/go/`,
-- for example `github.com/!burnt!sushi/toml/@v/list`.
--
-- Mutable answers (`@v/list`, `@latest`, `.info` for a branch or query) live
-- in `go_index_cache` with a TTL; `document_json` holds the upstream body.
CREATE TABLE go_index_cache (
    repository_id TEXT NOT NULL REFERENCES repositories(id) ON DELETE CASCADE,
    path TEXT NOT NULL,
    document_json TEXT NOT NULL,
    etag TEXT,
    last_modified TEXT,
    expires_at TEXT NOT NULL,
    updated_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    PRIMARY KEY (repository_id, path)
);

-- `.info`, `.mod` and `.zip` of a canonical version never change and are blobs.
CREATE TABLE go_file_cache (
    repository_id TEXT NOT NULL REFERENCES repositories(id) ON DELETE CASCADE,
    path TEXT NOT NULL,
    digest TEXT NOT NULL REFERENCES blobs(digest),
    upstream_url TEXT NOT NULL,
    PRIMARY KEY (repository_id, path)
);

CREATE INDEX go_file_cache_digest ON go_file_cache(digest);
