CREATE TABLE npm_package_cache (
    repository_id TEXT NOT NULL REFERENCES repositories(id) ON DELETE CASCADE,
    package_name TEXT NOT NULL,
    metadata_json TEXT NOT NULL,
    etag TEXT,
    last_modified TEXT,
    expires_at TEXT NOT NULL,
    updated_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    PRIMARY KEY (repository_id, package_name)
);

CREATE TABLE npm_tarball_cache (
    repository_id TEXT NOT NULL REFERENCES repositories(id) ON DELETE CASCADE,
    package_name TEXT NOT NULL,
    filename TEXT NOT NULL,
    digest TEXT NOT NULL REFERENCES blobs(digest),
    upstream_url TEXT NOT NULL,
    content_type TEXT,
    PRIMARY KEY (repository_id, package_name, filename)
);
