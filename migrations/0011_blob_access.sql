-- When a blob was last served, for evicting the least recently used proxy
-- cache files. Accesses are collected in memory and written by the
-- maintenance pass; NULL means not served since it was stored.
ALTER TABLE blobs ADD COLUMN last_accessed_at TEXT;
