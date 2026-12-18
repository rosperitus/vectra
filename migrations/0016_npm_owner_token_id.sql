-- npm package owners are matched by token id, not by name: a new token that
-- reuses a deleted token's name must not inherit its packages. Existing rows
-- point at the token that holds the name today; rows with no such token match
-- nobody (an admin can still rewrite the owner list).
ALTER TABLE npm_package_owners ADD COLUMN token_id TEXT;
UPDATE npm_package_owners
   SET token_id = (SELECT id FROM auth_tokens WHERE auth_tokens.name = npm_package_owners.username);
