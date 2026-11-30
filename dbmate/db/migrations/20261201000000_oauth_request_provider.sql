-- migrate:up

-- The provider a login started with, so the callback verifies the answer
-- against that provider's issuer, JWKS and client id and never one the
-- callback's query names (IdP mix-up). NULL on rows stored before this
-- migration; those finish with the first configured provider.
ALTER TABLE oauth_requests ADD COLUMN provider TEXT;

-- migrate:down
ALTER TABLE oauth_requests DROP COLUMN IF EXISTS provider;
