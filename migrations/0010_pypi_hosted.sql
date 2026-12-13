-- Files uploaded to hosted PyPI repositories. `project` is the PEP 503
-- normalized name; a file name is unique within a repository, as on PyPI.
CREATE TABLE pypi_hosted_files (
    repository_id TEXT NOT NULL REFERENCES repositories(id) ON DELETE CASCADE,
    project TEXT NOT NULL,
    filename TEXT NOT NULL,
    version TEXT NOT NULL,
    digest TEXT NOT NULL REFERENCES blobs(digest),
    requires_python TEXT,
    uploaded_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    PRIMARY KEY (repository_id, filename)
);

CREATE INDEX pypi_hosted_files_project ON pypi_hosted_files(repository_id, project);
CREATE INDEX pypi_hosted_files_digest ON pypi_hosted_files(digest);
