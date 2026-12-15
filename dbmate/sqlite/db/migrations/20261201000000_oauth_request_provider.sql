-- migrate:up

-- See the Postgres migration of the same name.
ALTER TABLE oauth_requests ADD COLUMN provider TEXT;

-- migrate:down
ALTER TABLE oauth_requests DROP COLUMN provider;
