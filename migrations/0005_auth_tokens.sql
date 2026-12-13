-- API tokens. Only the SHA-256 hash of a token is stored; the plaintext value is
-- returned once at creation time. A token is either an admin token (full access)
-- or scoped to a single repository (data-plane access only).
CREATE TABLE auth_tokens (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL UNIQUE,
    token_hash TEXT NOT NULL UNIQUE,
    scope TEXT NOT NULL CHECK (scope IN ('admin', 'repository')),
    repository_id TEXT REFERENCES repositories(id) ON DELETE CASCADE,
    created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    CHECK (
        (scope = 'admin' AND repository_id IS NULL)
        OR (scope = 'repository' AND repository_id IS NOT NULL)
    )
);

CREATE INDEX auth_tokens_repository_id ON auth_tokens(repository_id);
