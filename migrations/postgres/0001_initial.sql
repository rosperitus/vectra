-- PostgreSQL schema, equivalent to the SQLite migrations 0001-0016.
--
-- Queries are written once for both databases, so this file also defines the
-- few SQLite functions they use. Timestamps stay ISO-8601 text
-- (`2026-12-18T12:28:43.854Z`), compared as text exactly as in SQLite.

-- strftime(format, 'now' | timestamp [, modifier]): the formats Vectra uses
-- (%Y %m %d %H %M %S %f) and interval modifiers such as '+3600 seconds'.
-- Like SQLite, an unparsable timestamp gives NULL instead of an error, and a
-- timestamp without an offset is UTC.
CREATE FUNCTION strftime(fmt text, base text, modifier text DEFAULT NULL) RETURNS text
LANGUAGE plpgsql STABLE SET timezone TO 'UTC' AS $$
DECLARE
    moment timestamptz;
BEGIN
    BEGIN
        moment := CASE WHEN base = 'now' THEN now() ELSE base::timestamptz END
            + COALESCE(modifier, '0 seconds')::interval;
    EXCEPTION WHEN others THEN
        RETURN NULL;
    END;
    RETURN to_char(moment AT TIME ZONE 'UTC',
        replace(replace(replace(replace(replace(replace(replace(replace(replace(
            fmt, 'T', '"T"'), 'Z', '"Z"'), '%Y', 'YYYY'), '%m', 'MM'), '%d', 'DD'),
            '%H', 'HH24'), '%M', 'MI'), '%f', 'SS.MS'), '%S', 'SS'));
END
$$;

-- julianday('now' | timestamp): only differences are used, in days.
CREATE FUNCTION julianday(base text) RETURNS double precision
LANGUAGE sql STABLE SET timezone TO 'UTC' AS $$
    SELECT extract(epoch FROM CASE WHEN base = 'now' THEN now() ELSE base::timestamptz END)::double precision
        / 86400.0 + 2440587.5
$$;

-- json_each(text) over a JSON array of strings, as SQLite's `value` column.
CREATE FUNCTION json_each(items text) RETURNS TABLE (value text)
LANGUAGE sql IMMUTABLE AS $$
    SELECT json_array_elements_text(items::json)
$$;

CREATE TABLE repositories (
    id TEXT PRIMARY KEY NOT NULL,
    name TEXT NOT NULL UNIQUE,
    format TEXT NOT NULL,
    kind TEXT NOT NULL CHECK (kind IN ('proxy', 'hosted', 'group')),
    config TEXT NOT NULL DEFAULT '{}',
    created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
);

CREATE TABLE blobs (
    digest TEXT PRIMARY KEY NOT NULL,
    size BIGINT NOT NULL CHECK (size >= 0),
    storage_key TEXT NOT NULL,
    content_type TEXT,
    created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    last_accessed_at TEXT
);

CREATE TABLE artifacts (
    id TEXT PRIMARY KEY NOT NULL,
    repository_id TEXT NOT NULL REFERENCES repositories(id) ON DELETE CASCADE,
    package_name TEXT NOT NULL,
    version TEXT,
    filename TEXT NOT NULL,
    digest TEXT NOT NULL REFERENCES blobs(digest),
    created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
);
CREATE INDEX idx_artifacts_package ON artifacts(repository_id, package_name);
CREATE INDEX idx_artifacts_digest ON artifacts(digest);

CREATE TABLE blob_references (
    digest TEXT NOT NULL REFERENCES blobs(digest) ON DELETE CASCADE,
    owner_type TEXT NOT NULL,
    owner_id TEXT NOT NULL,
    created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    PRIMARY KEY (digest, owner_type, owner_id)
);
CREATE INDEX idx_blob_references_owner ON blob_references(owner_type, owner_id);

CREATE TABLE npm_tarball_cache (
    repository_id TEXT NOT NULL REFERENCES repositories(id) ON DELETE CASCADE,
    package_name TEXT NOT NULL,
    filename TEXT NOT NULL,
    digest TEXT NOT NULL REFERENCES blobs(digest),
    upstream_url TEXT NOT NULL,
    content_type TEXT,
    PRIMARY KEY (repository_id, package_name, filename)
);

CREATE TABLE npm_package_cache (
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

CREATE TABLE go_file_cache (
    repository_id TEXT NOT NULL REFERENCES repositories(id) ON DELETE CASCADE,
    path TEXT NOT NULL,
    digest TEXT NOT NULL REFERENCES blobs(digest),
    upstream_url TEXT NOT NULL,
    PRIMARY KEY (repository_id, path)
);
CREATE INDEX go_file_cache_digest ON go_file_cache(digest);

CREATE TABLE auth_tokens (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL UNIQUE,
    token_hash TEXT NOT NULL UNIQUE,
    scope TEXT NOT NULL CHECK (scope IN ('admin', 'repository', 'publish')),
    repository_id TEXT REFERENCES repositories(id) ON DELETE CASCADE,
    created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    expires_at TEXT,
    last_used_at TEXT,
    CHECK (
        (scope = 'admin' AND repository_id IS NULL)
        OR (scope IN ('repository', 'publish') AND repository_id IS NOT NULL)
    )
);
CREATE INDEX auth_tokens_repository_id ON auth_tokens(repository_id);
CREATE INDEX idx_auth_tokens_expires_at ON auth_tokens(expires_at);

-- `rowid` breaks ties of equal publication times, as SQLite's implicit rowid.
CREATE TABLE cargo_hosted_versions (
    repository_id TEXT NOT NULL REFERENCES repositories(id) ON DELETE CASCADE,
    name TEXT NOT NULL,
    version TEXT NOT NULL,
    index_entry TEXT NOT NULL,
    digest TEXT NOT NULL REFERENCES blobs(digest),
    yanked BIGINT NOT NULL DEFAULT 0,
    published_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    rowid BIGSERIAL,
    PRIMARY KEY (repository_id, name, version)
);
CREATE INDEX cargo_hosted_versions_digest ON cargo_hosted_versions(digest);

CREATE TABLE pypi_hosted_files (
    repository_id TEXT NOT NULL REFERENCES repositories(id) ON DELETE CASCADE,
    project TEXT NOT NULL,
    filename TEXT NOT NULL,
    version TEXT NOT NULL,
    digest TEXT NOT NULL REFERENCES blobs(digest),
    requires_python TEXT,
    uploaded_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    yanked BIGINT NOT NULL DEFAULT 0,
    yanked_reason TEXT,
    rowid BIGSERIAL,
    PRIMARY KEY (repository_id, filename)
);
CREATE INDEX pypi_hosted_files_project ON pypi_hosted_files(repository_id, project);
CREATE INDEX pypi_hosted_files_digest ON pypi_hosted_files(digest);

CREATE TABLE npm_hosted_versions (
    repository_id TEXT NOT NULL REFERENCES repositories(id) ON DELETE CASCADE,
    package_name TEXT NOT NULL,
    version TEXT NOT NULL,
    manifest_json TEXT NOT NULL,
    digest TEXT NOT NULL REFERENCES blobs(digest),
    filename TEXT NOT NULL,
    published_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    rowid BIGSERIAL,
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

CREATE TABLE npm_package_owners (
    repository_id TEXT NOT NULL REFERENCES repositories(id) ON DELETE CASCADE,
    package_name TEXT NOT NULL,
    username TEXT NOT NULL,
    email TEXT NOT NULL DEFAULT '',
    created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    token_id TEXT,
    PRIMARY KEY (repository_id, package_name, username)
);
CREATE INDEX idx_npm_package_owners_repo_pkg ON npm_package_owners(repository_id, package_name);
