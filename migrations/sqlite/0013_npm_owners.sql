CREATE TABLE IF NOT EXISTS npm_package_owners (
    repository_id TEXT NOT NULL REFERENCES repositories(id) ON DELETE CASCADE,
    package_name  TEXT NOT NULL,
    username      TEXT NOT NULL,
    email         TEXT NOT NULL DEFAULT '',
    created_at    TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    PRIMARY KEY (repository_id, package_name, username)
);

CREATE INDEX IF NOT EXISTS idx_npm_package_owners_repo_pkg
    ON npm_package_owners(repository_id, package_name);
