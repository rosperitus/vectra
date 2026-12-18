ALTER TABLE pypi_hosted_files ADD COLUMN yanked INTEGER NOT NULL DEFAULT 0;
ALTER TABLE pypi_hosted_files ADD COLUMN yanked_reason TEXT;
