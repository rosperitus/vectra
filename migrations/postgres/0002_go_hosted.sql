-- One row per uploaded Go module version. `module` is the escaped module path
-- as it appears in request paths (`!x` for an uppercase letter); `version` is
-- the canonical version as `@v/list` lists it. `go_mod` is served as `.mod`,
-- `digest` is the module zip. Versions are immutable.
CREATE TABLE go_hosted_versions (
    repository_id TEXT NOT NULL REFERENCES repositories(id) ON DELETE CASCADE,
    module TEXT NOT NULL,
    version TEXT NOT NULL,
    go_mod TEXT NOT NULL,
    digest TEXT NOT NULL REFERENCES blobs(digest),
    published_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    PRIMARY KEY (repository_id, module, version)
);

CREATE INDEX go_hosted_versions_digest ON go_hosted_versions(digest);
