ALTER TABLE auth_tokens ADD COLUMN expires_at TEXT;
ALTER TABLE auth_tokens ADD COLUMN last_used_at TEXT;
CREATE INDEX IF NOT EXISTS idx_auth_tokens_expires_at ON auth_tokens(expires_at);
