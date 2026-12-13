-- PyPI proxy cache. Project pages are stored as the upstream PEP 691 JSON
-- document; distribution files are blobs owned through `pypi_file_cache`.
CREATE TABLE pypi_project_cache (
    repository_id TEXT NOT NULL REFERENCES repositories(id) ON DELETE CASCADE,
    project TEXT NOT NULL,
    document_json TEXT NOT NULL,
    etag TEXT,
    last_modified TEXT,
    expires_at TEXT NOT NULL,
    updated_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    PRIMARY KEY (repository_id, project)
);

CREATE TABLE pypi_file_cache (
    repository_id TEXT NOT NULL REFERENCES repositories(id) ON DELETE CASCADE,
    project TEXT NOT NULL,
    filename TEXT NOT NULL,
    digest TEXT NOT NULL REFERENCES blobs(digest),
    upstream_url TEXT NOT NULL,
    content_type TEXT,
    PRIMARY KEY (repository_id, project, filename)
);

CREATE INDEX pypi_file_cache_digest ON pypi_file_cache(digest);
