-- Publishing: a `publish` token reads and writes one repository, and hosted
-- Cargo repositories keep their published versions.

-- SQLite cannot alter a CHECK constraint, so the token table is rebuilt.
CREATE TABLE auth_tokens_v2 (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL UNIQUE,
    token_hash TEXT NOT NULL UNIQUE,
    scope TEXT NOT NULL CHECK (scope IN ('admin', 'repository', 'publish')),
    repository_id TEXT REFERENCES repositories(id) ON DELETE CASCADE,
    created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    CHECK (
        (scope = 'admin' AND repository_id IS NULL)
        OR (scope IN ('repository', 'publish') AND repository_id IS NOT NULL)
    )
);

INSERT INTO auth_tokens_v2 (id, name, token_hash, scope, repository_id, created_at)
SELECT id, name, token_hash, scope, repository_id, created_at FROM auth_tokens;

DROP TABLE auth_tokens;
ALTER TABLE auth_tokens_v2 RENAME TO auth_tokens;
CREATE INDEX auth_tokens_repository_id ON auth_tokens(repository_id);

-- One row per published crate version. `name` is the lowercase crate name the
-- sparse index is keyed by; `index_entry` is the index line as published, and
-- `yanked` is applied when the index file is rendered.
CREATE TABLE cargo_hosted_versions (
    repository_id TEXT NOT NULL REFERENCES repositories(id) ON DELETE CASCADE,
    name TEXT NOT NULL,
    version TEXT NOT NULL,
    index_entry TEXT NOT NULL,
    digest TEXT NOT NULL REFERENCES blobs(digest),
    yanked INTEGER NOT NULL DEFAULT 0,
    published_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    PRIMARY KEY (repository_id, name, version)
);

CREATE INDEX cargo_hosted_versions_digest ON cargo_hosted_versions(digest);
