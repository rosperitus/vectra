-- Cache npm metadata separately for each Accept representation so abbreviated
-- and full documents never overwrite each other.
CREATE TABLE npm_package_cache_v2 (
    repository_id TEXT NOT NULL REFERENCES repositories(id) ON DELETE CASCADE,
    package_name TEXT NOT NULL,
    variant TEXT NOT NULL,
    metadata_json TEXT NOT NULL,
    etag TEXT,
    last_modified TEXT,
    expires_at TEXT NOT NULL,
    updated_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    PRIMARY KEY (repository_id, package_name, variant)
);

INSERT INTO npm_package_cache_v2
    (repository_id, package_name, variant, metadata_json, etag, last_modified, expires_at, updated_at)
SELECT repository_id, package_name, 'default', metadata_json, etag, last_modified, expires_at, updated_at
FROM npm_package_cache;

DROP TABLE npm_package_cache;

ALTER TABLE npm_package_cache_v2 RENAME TO npm_package_cache;
