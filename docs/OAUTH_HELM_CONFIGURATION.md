# OAuth/OIDC Helm Configuration Guide

This guide covers configuring the `meeting-api` Helm chart for OAuth2/OIDC authentication with different identity providers.

## Overview

The Meeting API supports any OAuth2/OIDC-compliant identity provider. `OAUTH_ISSUER` is always required: meeting-api pins the ID token's `iss` to it. There are two ways to find the endpoints:

1. **OIDC Discovery** (recommended): endpoints come from `{OAUTH_ISSUER}/.well-known/openid-configuration`
2. **Manual**: set `OAUTH_AUTH_URL`, `OAUTH_TOKEN_URL` and `OAUTH_JWKS_URL` explicitly, and discovery is skipped

Every ID token is verified against the issuer's JWKS: signature, `iss`, `aud`, `exp`, `sub` and the nonce. There is no unverified mode. meeting-api refuses to start with OAuth enabled when no JWKS URL is known.

---

## Kubernetes Secrets

OAuth credentials should be stored in a Kubernetes secret and not in Helm values. The secret name is referenced in the Helm values file.

### Create the secret

```bash
# For confidential clients (e.g. Google):
kubectl create secret generic oauth-credentials \
  --from-literal=client-id='YOUR_CLIENT_ID' \
  --from-literal=client-secret='YOUR_CLIENT_SECRET'

# For public clients (e.g. Okta with PKCE only):
kubectl create secret generic oauth-credentials \
  --from-literal=client-id='YOUR_CLIENT_ID'
```

> **Security:** Never put credentials in `values.yaml` or any file committed to git. Always use Kubernetes secrets.

---

## Provider Configuration

### Google

Google is a confidential client — a client secret is required.

**Helm values (`values.yaml`):**

```yaml
env:
  # ... other env vars ...

  - name: OAUTH_CLIENT_ID
    valueFrom:
      secretKeyRef:
        name: oauth-credentials
        key: client-id
  - name: OAUTH_SECRET
    valueFrom:
      secretKeyRef:
        name: oauth-credentials
        key: client-secret
  - name: OAUTH_ISSUER
    value: "https://accounts.google.com"
  - name: OAUTH_REDIRECT_URL
    value: "https://api.videocall.rs/login/callback"
  - name: OAUTH_SCOPES
    value: "openid email profile"
  - name: AFTER_LOGIN_URL
    value: "https://app.videocall.rs"
  - name: ALLOWED_REDIRECT_URLS
    value: "https://app.videocall.rs"
```

**What happens at startup:**
1. Discovery fetches `https://accounts.google.com/.well-known/openid-configuration`
2. Auto-populates:
   - `auth_url` → `https://accounts.google.com/o/oauth2/v2/auth`
   - `token_url` → `https://oauth2.googleapis.com/token`
   - `jwks_url` → `https://www.googleapis.com/oauth2/v3/certs`
   - `userinfo_url` → `https://openidconnect.googleapis.com/v1/userinfo`
3. ID tokens are verified using Google's JWKS keys (RS256)

**Google Cloud Console setup:**
1. Go to APIs & Services → Credentials
2. Create an OAuth 2.0 Client ID (Web application)
3. Add `https://api.videocall.rs/login/callback` as an Authorized redirect URI
4. Copy the Client ID and Client Secret into the Kubernetes secret

---

### Okta

Okta can be configured as either a confidential or public client. For browser-based apps using PKCE, a public client (no secret) is typical.

**Helm values (`values.yaml`) — public client (PKCE only):**

```yaml
env:
  # ... other env vars ...

  - name: OAUTH_CLIENT_ID
    valueFrom:
      secretKeyRef:
        name: oauth-credentials
        key: client-id
  # OAUTH_SECRET intentionally omitted — public client
  - name: OAUTH_ISSUER
    value: "https://your-org.okta.com"
  - name: OAUTH_REDIRECT_URL
    value: "https://api.videocall.rs/login/callback"
  - name: OAUTH_SCOPES
    value: "openid email profile"
  - name: AFTER_LOGIN_URL
    value: "https://app.videocall.rs"
  - name: ALLOWED_REDIRECT_URLS
    value: "https://app.videocall.rs"
```

**Helm values (`values.yaml`) — confidential client:**

```yaml
env:
  # ... other env vars ...

  - name: OAUTH_CLIENT_ID
    valueFrom:
      secretKeyRef:
        name: oauth-credentials
        key: client-id
  - name: OAUTH_SECRET
    valueFrom:
      secretKeyRef:
        name: oauth-credentials
        key: client-secret
  - name: OAUTH_ISSUER
    value: "https://your-org.okta.com"
  - name: OAUTH_REDIRECT_URL
    value: "https://api.videocall.rs/login/callback"
  - name: OAUTH_SCOPES
    value: "openid email profile"
  - name: AFTER_LOGIN_URL
    value: "https://app.videocall.rs"
  - name: ALLOWED_REDIRECT_URLS
    value: "https://app.videocall.rs"
```

**What happens at startup:**
1. Discovery fetches `https://your-org.okta.com/.well-known/openid-configuration`
2. Auto-populates:
   - `auth_url` → `https://your-org.okta.com/oauth2/v1/authorize`
   - `token_url` → `https://your-org.okta.com/oauth2/v1/token`
   - `jwks_url` → `https://your-org.okta.com/oauth2/v1/keys`
   - `userinfo_url` → `https://your-org.okta.com/oauth2/v1/userinfo`
3. ID tokens are verified using Okta's JWKS keys
4. Nonce is validated to prevent replay attacks

**Okta Admin Console setup:**
1. Go to Applications → Create App Integration
2. Select "OIDC - OpenID Connect" → "Web Application" (or "Single-Page Application" for public client)
3. Grant type: Authorization Code
4. Sign-in redirect URI: `https://api.videocall.rs/login/callback`
5. Assignments: Assign to the appropriate users/groups
6. Copy the Client ID (and Client Secret if confidential) into the Kubernetes secret

---

### Generic OIDC Provider

Any OIDC-compliant provider works with the discovery flow:

```yaml
env:
  - name: OAUTH_CLIENT_ID
    valueFrom:
      secretKeyRef:
        name: oauth-credentials
        key: client-id
  - name: OAUTH_SECRET
    valueFrom:
      secretKeyRef:
        name: oauth-credentials
        key: client-secret
        optional: true
  - name: OAUTH_ISSUER
    value: "https://your-provider.example.com"
  - name: OAUTH_REDIRECT_URL
    value: "https://api.videocall.rs/login/callback"
  - name: OAUTH_SCOPES
    value: "openid email profile"
  - name: AFTER_LOGIN_URL
    value: "https://app.videocall.rs"
  - name: ALLOWED_REDIRECT_URLS
    value: "https://app.videocall.rs"
```

The provider must serve a valid discovery document at `{OAUTH_ISSUER}/.well-known/openid-configuration`.

---

## Manual Configuration (No Discovery)

For providers that don't support OIDC Discovery, set endpoints manually:

```yaml
env:
  - name: OAUTH_CLIENT_ID
    valueFrom:
      secretKeyRef:
        name: oauth-credentials
        key: client-id
  - name: OAUTH_SECRET
    valueFrom:
      secretKeyRef:
        name: oauth-credentials
        key: client-secret
  # Still required: the ID token's iss must equal it.
  - name: OAUTH_ISSUER
    value: "https://provider.example.com"
  - name: OAUTH_AUTH_URL
    value: "https://provider.example.com/authorize"
  - name: OAUTH_TOKEN_URL
    value: "https://provider.example.com/token"
  - name: OAUTH_JWKS_URL
    value: "https://provider.example.com/.well-known/jwks.json"
  - name: OAUTH_USERINFO_URL
    value: "https://provider.example.com/userinfo"
  - name: OAUTH_REDIRECT_URL
    value: "https://api.videocall.rs/login/callback"
  - name: OAUTH_SCOPES
    value: "openid email profile"
  - name: AFTER_LOGIN_URL
    value: "https://app.videocall.rs"
  - name: ALLOWED_REDIRECT_URLS
    value: "https://app.videocall.rs"
```

> **Note:** With `OAUTH_AUTH_URL`, `OAUTH_TOKEN_URL` and `OAUTH_JWKS_URL` all set, meeting-api skips discovery. Leave any of them out and it runs discovery to fill the gaps. Startup fails if the JWKS URL is still unknown.

---

## Environment Variable Reference

| Variable | Required | Default | Description |
|---|---|---|---|
| `OAUTH_CLIENT_ID` | Yes | — | OAuth client ID. OAuth is disabled if unset. |
| `OAUTH_SECRET` | No | — | Client secret. Omit for public clients (PKCE only). |
| `OAUTH_REDIRECT_URL` | Yes | — | Callback URL registered with the provider. Must be on the same host that serves `/login` (see below). |
| `OAUTH_ISSUER` | Yes | — | OIDC issuer URL. Used for discovery and pinned as the ID token's `iss`. Startup fails without it. |
| `OAUTH_AUTH_URL` | No | discovered | Authorization endpoint. Overrides discovery. |
| `OAUTH_TOKEN_URL` | No | discovered | Token endpoint. Overrides discovery. |
| `OAUTH_JWKS_URL` | No | discovered | JWKS endpoint. Overrides discovery. Startup fails if neither this nor discovery provides one. |
| `OAUTH_USERINFO_URL` | No | discovered | UserInfo endpoint. Asked when the ID token lacks `email` or `email_verified`. |
| `OAUTH_PROVIDER_NAME` | No | `google` | Name of this issuer in the `identities` table. Set it once: changing it makes every returning user look new. |
| `OAUTH_ASSUME_EMAIL_VERIFIED` | No | `false` | Accept a missing `email_verified` claim, for new accounts only (never links). Only for issuers that never send it. See [Accounts and email verification](#accounts-and-email-verification). |
| `OAUTH_SCOPES` | No | `openid email profile` | Space-separated scopes. |
| `AFTER_LOGIN_URL` | No | `/` | Default redirect after login (primary frontend URL). |
| `ALLOWED_REDIRECT_URLS` | No | — | Comma-separated list of additional allowed redirect origins (e.g. `https://app2.example.com`). The origin of `AFTER_LOGIN_URL` is implicitly allowed. |

**Redirect URL host:** `/login` sets a short-lived, host-only `<COOKIE_NAME>-login` cookie (`__Host-<COOKIE_NAME>-login` when `COOKIE_SECURE` is on), and the callback refuses the login without it. So `OAUTH_REDIRECT_URL` has to point at the same host that served `/login`.

**CLI device login** uses the normal browser login, so nothing extra is registered with the provider. Set `DEVICE_TOKEN_AUDIENCE` to meeting-api's public origin to turn it on; the approval page is the app at the `AFTER_LOGIN_URL` origin.

The WebSocket and WebTransport relays take no OAuth configuration. For authentication they only need `JWT_SECRET`, the same value meeting-api signs room access tokens with.

**Resolution order:**
1. `OAUTH_ISSUER` must be set, or startup fails
2. If any of `OAUTH_AUTH_URL`, `OAUTH_TOKEN_URL`, `OAUTH_JWKS_URL` is unset → discover endpoints and fill in the missing ones (explicit values win). The discovery document's `issuer` must equal `OAUTH_ISSUER`, or startup fails
3. If the JWKS URL is still unknown → startup fails

---

## Accounts and email verification

An account's id is its email address. That's what the session JWT carries as `sub`, and what meetings, participants and CLI devices store. meeting-api also keeps an `identities` table that maps the issuer's stable `sub` to that id, keyed by `OAUTH_PROVIDER_NAME` and `OAUTH_ISSUER` together. An address change at the provider doesn't split the account, and pointing `OAUTH_ISSUER` somewhere else never maps the new issuer's users onto old accounts.

On each login:

1. **Known subject**: signs in as its account, whatever address the token now carries.
2. **New subject**: the email must be verified (`email_verified` true, as a bool or the string `"true"`) and in a form meeting-api accepts (below). Then:
   - No account with that address (ASCII case ignored): a new account is created. Its id is the address trimmed and ASCII-lowercased.
   - An account exists and the issuer is **authoritative** for the address: the login links to it and keeps its id.
   - An account exists, it predates identities, and this is its **grandfathered** first link (below): the login links to it.
   - Otherwise the login is refused rather than merged.

Google is authoritative for `@gmail.com` addresses and for Workspace accounts (an `hd` claim). Any other address on a Google account is only verified. Every other issuer is authoritative for an address it marks verified. Google's ID tokens may carry either `https://accounts.google.com` or `accounts.google.com` as `iss`; both are accepted when `OAUTH_ISSUER` is either one.

**Addresses meeting-api accepts.** Only printable ASCII: a local part, `@`, and a domain made of letters, digits, hyphens and dots. Anything else is refused with `EMAIL_INVALID` instead of being cleaned up. That's deliberate: a URL host parser would turn `example%2ecom`, fullwidth `ｇｍａｉｌ.com` or a soft hyphen inside `gmail.com` into a real domain the issuer never asserted. A `%` in the local part is accepted, since nothing ever parses or decodes the local part. Internationalised domains are refused for now. Matching against existing accounts folds ASCII case only, the same on Postgres and SQLite.

**Grandfathering.** Every account that existed when the identities migration ran was made by the one issuer configured then, but some of those addresses aren't ones that issuer is authoritative for (a Google account on an Outlook address). So the migration marks those accounts, and on its first start afterwards meeting-api binds them to its `OAUTH_ISSUER`. Such an account links on its first login after the upgrade if all of these hold:

- the login's issuer is the one the account was bound to,
- the ID token says `email_verified: true` (the assume flag doesn't count),
- exactly one account matches the address,
- it's within 180 days of the migration.

The marker is spent by that first link, and any link clears it. A second, different account at the same provider with the same address is refused. If you change `OAUTH_ISSUER` in the same deploy as this upgrade, the accounts bind to the new issuer, so don't. Google's two spellings, `accounts.google.com` and `https://accounts.google.com`, count as one issuer here and in `identities`, so switching between them is safe.

Existing accounts have no `identities` row yet. Each gets one on its user's next login, by the rules above.

**Refused logins** return 403 with one of these codes:

| Code | Meaning |
|---|---|
| `EMAIL_NOT_VERIFIED` | `email_verified` is false, or missing and `OAUTH_ASSUME_EMAIL_VERIFIED` is off |
| `EMAIL_MISSING` | No email in the ID token or UserInfo |
| `EMAIL_INVALID` | The address isn't one meeting-api accepts (see above) |
| `ACCOUNT_EXISTS_UNLINKED` | An account with this address exists and this issuer may not claim it |
| `USERINFO_SUBJECT_MISMATCH` | UserInfo answered about a different `sub` than the ID token |

**Providers that leave out `email_verified`.** Okta's org authorization server can put `email` in the ID token without `email_verified`. When that happens meeting-api asks the UserInfo endpoint (from discovery or `OAUTH_USERINFO_URL`), which carries the full set of claims. It only trusts the answer when its `sub` matches the ID token's. If UserInfo fails, the claim counts as absent.

Some issuers never send the claim, Microsoft Entra ID among them. For those, `OAUTH_ASSUME_EMAIL_VERIFIED=true` lets a missing claim through, but only to create new accounts: such a login never links to an existing account, grandfathered or not. Entra's `email` claim isn't verified by Entra, and linking on it is the nOAuth account-takeover pattern. With the flag on, UserInfo isn't asked when the token already has an email. An explicit `email_verified: false` is still refused. Reading Entra's `xms_edov` (email domain owner verified) optional claim is future work.

meeting-api doesn't store the provider's access or refresh tokens.

---

## Deploying

### Before you deploy the identities upgrade

Count the accounts the new address rules would lock out. Their id is an email that a login now refuses with `EMAIL_INVALID`: anything with whitespace, a non-ASCII character, no single `@`, or a domain that isn't dot-separated letters, digits and hyphens. Uppercase is fine, matching folds ASCII case. If the count isn't zero, decide what to do with those accounts before you roll out.

On Postgres:

```sql
SELECT COUNT(*) FROM users
WHERE email COLLATE "C" !~ '^[!-?A-~]+@[A-Za-z0-9-]+(\.[A-Za-z0-9-]+)*$';
```

On SQLite, which has no regex by default:

```sql
SELECT COUNT(*) FROM users
WHERE email GLOB '*[^!-~]*'
   OR length(email) - length(replace(email, '@', '')) <> 1
   OR email GLOB '@*'
   OR substr(email, instr(email, '@') + 1) = ''
   OR substr(email, instr(email, '@') + 1) GLOB '*[^A-Za-z0-9.-]*'
   OR substr(email, instr(email, '@') + 1) GLOB '.*'
   OR substr(email, instr(email, '@') + 1) GLOB '*.'
   OR substr(email, instr(email, '@') + 1) GLOB '*..*';
```

The chart rolls pods one at a time. An account an old pod creates after the migration ran gets no grandfather marker, so if it sits on an address the issuer isn't authoritative for, its next login is refused with `ACCOUNT_EXISTS_UNLINKED`. The window is a few minutes; check for new accounts made during the rollout if you care.

Turn OAuth on in the same deploy as the migration, or within a week of it. The startup stamp refuses to bind accounts whose migration ran more than 7 days earlier and logs `not binding pre-existing accounts to ...`, because the issuer configured now may not be the one that made them. If you know it is, bind them by hand: `UPDATE users SET legacy_issuer = 'https://accounts.google.com' WHERE legacy_issuer IS NULL AND legacy_until IS NOT NULL;` with your issuer (Google always as `https://accounts.google.com`). To give up on grandfathering them, set `legacy_until = NULL` on the same rows instead.

### Rolling out

```bash
# 1. Create the secret (do this once per cluster/namespace)
kubectl create secret generic oauth-credentials \
  --from-literal=client-id='YOUR_CLIENT_ID' \
  --from-literal=client-secret='YOUR_CLIENT_SECRET'

# 2. Install or upgrade the chart
helm upgrade --install meeting-api helm/meeting-api/ \
  -f helm/global/us-east/meeting-api/values.yaml

# 3. Verify the pod starts and discovery succeeds
kubectl logs -l app=meeting-api | grep "OIDC discovery"
```

Expected log output on successful startup:
```
INFO Running OIDC discovery for issuer: https://accounts.google.com
INFO OIDC discovery complete: auth_url=https://accounts.google.com/o/oauth2/v2/auth, token_url=https://oauth2.googleapis.com/token, jwks_url=Some("https://www.googleapis.com/oauth2/v3/certs"), userinfo_url=Some("https://openidconnect.googleapis.com/v1/userinfo")
```

---

## Troubleshooting

### OIDC discovery failed

```
ERROR OIDC discovery failed: ...
```

- Verify the issuer URL is correct and reachable from the pod
- Check `curl https://your-issuer/.well-known/openid-configuration` from inside the cluster
- Some providers require a path suffix (e.g. `https://your-org.okta.com/oauth2/default`)

### JWT validation failed: InvalidIssuer

The `iss` claim in the ID token doesn't match `OAUTH_ISSUER`. Ensure the issuer URL matches exactly what the provider puts in its tokens (trailing slash matters).

### JWT validation failed: InvalidAudience

The `aud` claim doesn't match `OAUTH_CLIENT_ID`. Verify the client ID is correct.

### OAuth token exchange failed

- Check that `OAUTH_REDIRECT_URL` matches exactly what's registered in the provider's console
- For confidential clients, ensure `OAUTH_SECRET` is set correctly
- Check pod logs for the HTTP status and response body

### OAuth JWKS URL unknown (startup)

OAuth is enabled but there's no JWKS URL to verify ID tokens with: the discovery document has no `jwks_uri` and `OAUTH_JWKS_URL` isn't set. Set `OAUTH_JWKS_URL`.

### OAUTH_ISSUER is required when OAUTH_CLIENT_ID is set (startup)

Set `OAUTH_ISSUER` to the exact `iss` value the provider puts in its ID tokens.

### OIDC discovery for OAUTH_ISSUER ... returned issuer ... (startup)

The discovery document's `issuer` must be exactly `OAUTH_ISSUER`. Copy the provider's `issuer` value into `OAUTH_ISSUER` (trailing slash included or not, exactly as served).

### Login refused with EMAIL_MISSING, EMAIL_INVALID or EMAIL_NOT_VERIFIED

The ID token (and UserInfo, if configured) didn't carry a verified email. Make sure the `email` scope is in `OAUTH_SCOPES` and that the user's address is verified at the provider. See [Accounts and email verification](#accounts-and-email-verification) for providers that never send `email_verified`.

### Login refused with ACCOUNT_EXISTS_UNLINKED

An account with that address already exists, and this issuer isn't authoritative for it (for Google: an address that isn't `@gmail.com` and has no Workspace `hd`). The user should sign in the way they did before.

### JWKS key not found for kid

The ID token references a key ID that isn't in the provider's JWKS. This can happen if keys were recently rotated. The cache refreshes every 5 minutes — wait and retry. If persistent, verify `OAUTH_JWKS_URL` points to the correct endpoint.
