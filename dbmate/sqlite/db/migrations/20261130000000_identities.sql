-- migrate:up

-- See the Postgres migration of the same name.
CREATE TABLE identities (
    provider       TEXT NOT NULL CHECK (length(provider) BETWEEN 1 AND 64),
    issuer         TEXT NOT NULL CHECK (length(issuer) BETWEEN 1 AND 2048),
    subject        TEXT NOT NULL CHECK (length(subject) BETWEEN 1 AND 255),
    user_id        TEXT NOT NULL REFERENCES users(email) ON DELETE CASCADE,
    email          TEXT,
    email_verified INTEGER CHECK (email_verified IS NULL OR email_verified IN (0, 1)),
    created_at     TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%f+00:00','now')),
    last_login     TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%f+00:00','now')),
    PRIMARY KEY (provider, issuer, subject)
);
CREATE INDEX idx_identities_user_id ON identities(user_id);

-- Grandfathering and the token drop; see the Postgres migration. Same
-- timestamp format as `db::SQL_NOW`, so the string comparison with it is
-- chronological.
ALTER TABLE users ADD COLUMN legacy_issuer TEXT;
ALTER TABLE users ADD COLUMN legacy_until TEXT;
UPDATE users SET legacy_until = strftime('%Y-%m-%dT%H:%M:%f+00:00','now','+180 days'),
    access_token = NULL, refresh_token = NULL;

-- migrate:down
DROP INDEX IF EXISTS idx_identities_user_id;
DROP TABLE IF EXISTS identities;
ALTER TABLE users DROP COLUMN legacy_until;
ALTER TABLE users DROP COLUMN legacy_issuer;
