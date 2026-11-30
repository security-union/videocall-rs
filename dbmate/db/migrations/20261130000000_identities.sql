-- migrate:up

-- Who an issuer's subject is: `(provider, issuer, subject)` → `user_id`. The
-- user id stays the account's email (the `users` primary key and the
-- session `sub`), so meetings, participants and devices that store it keep
-- working. A returning login is looked up by the issuer's stable `sub`, so
-- a changed address at the IdP no longer splits the account. `issuer` is
-- part of the key so that pointing `OAUTH_ISSUER` somewhere else while
-- keeping `OAUTH_PROVIDER_NAME` can't map the new issuer's subjects onto
-- the old issuer's users. No backfill: existing users get their row on
-- their next login.
CREATE TABLE identities (
    provider       TEXT NOT NULL CHECK (length(provider) BETWEEN 1 AND 64),
    issuer         TEXT NOT NULL CHECK (length(issuer) BETWEEN 1 AND 2048),
    subject        TEXT NOT NULL CHECK (length(subject) BETWEEN 1 AND 255),
    user_id        VARCHAR(255) NOT NULL REFERENCES users(email) ON DELETE CASCADE,
    -- The address and its verification as last asserted; NULL when the
    -- issuer did not say.
    email          TEXT,
    email_verified BOOLEAN,
    created_at     TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    last_login     TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    PRIMARY KEY (provider, issuer, subject)
);
CREATE INDEX idx_identities_user_id ON identities(user_id);

-- Grandfathering. Every account that exists now was made by the one issuer
-- configured today, so its first login after this migration may link it
-- even when that issuer isn't authoritative for the address (a Google
-- account on an Outlook address). `legacy_until` marks these rows and bounds
-- the window; meeting-api stamps `legacy_issuer` with its configured
-- `OAUTH_ISSUER` at startup (SQL can't read the environment), only where it
-- is still NULL. Both are cleared when the account gets its first identity.
--
-- The same pass drops the IdP access and refresh tokens. They were stored
-- on every login and never read; meeting-api no longer writes them, and the
-- down migration can't bring them back. The chart's Deployment uses the
-- default RollingUpdate strategy, so an old pod still serving during the
-- rollout may write a few more until it exits; nothing reads them.
ALTER TABLE users ADD COLUMN legacy_issuer TEXT;
ALTER TABLE users ADD COLUMN legacy_until TIMESTAMPTZ;
UPDATE users SET legacy_until = NOW() + INTERVAL '180 days',
    access_token = NULL, refresh_token = NULL;

-- migrate:down
DROP TABLE IF EXISTS identities;
ALTER TABLE users DROP COLUMN IF EXISTS legacy_until;
ALTER TABLE users DROP COLUMN IF EXISTS legacy_issuer;
