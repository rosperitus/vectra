-- Hosted npm packages: one row per published version and one per dist-tag.
-- The tarball is stored as a blob; the manifest is the version object from the
-- publish request with its `dist` rewritten to this registry.

CREATE TABLE npm_hosted_versions (
    repository_id TEXT NOT NULL REFERENCES repositories(id) ON DELETE CASCADE,
    package_name TEXT NOT NULL,
    version TEXT NOT NULL,
    manifest_json TEXT NOT NULL,
    digest TEXT NOT NULL REFERENCES blobs(digest),
    filename TEXT NOT NULL,
    published_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    PRIMARY KEY (repository_id, package_name, version)
);

CREATE INDEX npm_hosted_versions_digest ON npm_hosted_versions(digest);
CREATE INDEX npm_hosted_versions_package ON npm_hosted_versions(repository_id, package_name);

CREATE TABLE npm_hosted_tags (
    repository_id TEXT NOT NULL REFERENCES repositories(id) ON DELETE CASCADE,
    package_name TEXT NOT NULL,
    tag TEXT NOT NULL,
    version TEXT NOT NULL,
    PRIMARY KEY (repository_id, package_name, tag),
    FOREIGN KEY (repository_id, package_name, version)
        REFERENCES npm_hosted_versions(repository_id, package_name, version)
        ON DELETE CASCADE
);
