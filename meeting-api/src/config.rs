/*
 * Copyright 2025 Security Union LLC
 *
 * Licensed under either of
 *
 * * Apache License, Version 2.0
 *   (http://www.apache.org/licenses/LICENSE-2.0)
 * * MIT license
 *   (http://opensource.org/licenses/MIT)
 *
 * at your option.
 */

//! Application configuration loaded from environment variables.

use crate::constants::{AFTER_LOGIN_URL, DEVICE_TOKEN_AUDIENCE};
use std::env;

/// Configuration for the Meeting Backend API.
#[derive(Debug, Clone)]
pub struct Config {
    /// Address to bind the HTTP server (e.g. "0.0.0.0:8081").
    pub listen_addr: String,
    /// PostgreSQL connection string.
    pub database_url: String,
    /// Shared secret used to sign room access tokens (HMAC-SHA256).
    pub jwt_secret: String,
    /// Room access token time-to-live in seconds (default: 60 = 1 minute).
    /// Tokens are "single-burner": short-lived admission tickets that the UI
    /// refreshes automatically on every reconnect.
    pub token_ttl_secs: i64,
    /// Session JWT time-to-live in seconds (default: 315360000 = ~10 years).
    pub session_ttl_secs: i64,
    /// The OIDC providers, in configured order. `None` when OAuth is off
    /// (no `OAUTH_PROVIDERS` and no `OAUTH_CLIENT_ID`).
    pub oauth: Option<OAuthProviders>,
    /// Cookie domain (optional, e.g. ".example.com").
    pub cookie_domain: Option<String>,
    /// Name of the session cookie (default: "session").
    /// Override in PR preview environments to avoid collisions with the
    /// production cookie (which also uses `session` on a parent domain).
    pub cookie_name: String,
    /// Whether to set the `Secure` flag on cookies (default: true).
    /// Set `COOKIE_SECURE=false` for local development over HTTP.
    pub cookie_secure: bool,
    /// Explicit CORS allowed origins for production (e.g. "https://app.videocall.rs").
    /// Comma-separated for multiple origins. Empty list mirrors the request origin (development only).
    pub cors_allowed_origin: Vec<String>,
    /// NATS server URL (e.g. "nats://localhost:4222"). `None` if `NATS_URL` is unset.
    /// When not configured, NATS event publishing is silently skipped (graceful degradation).
    pub nats_url: Option<String>,
    /// Internal URLs for fetching version info from peer services.
    /// Used by the aggregated `/api/v1/versions` endpoint.
    pub service_version_urls: Vec<String>,
    pub device: DeviceAuthConfig,
}

#[derive(Debug, Clone, Default)]
pub struct DeviceAuthConfig {
    /// `DEVICE_TOKEN_AUDIENCE`, the `aud` of every device JWT; `None` disables device auth.
    pub audience: Option<String>,
    /// Origin of `AFTER_LOGIN_URL`; read directly so device login doesn't need OAuth.
    pub ui_origin: Option<String>,
    /// `CORS_ALLOWED_ORIGIN` plus `ui_origin`, compared as exact strings.
    pub browser_origins: Vec<String>,
}

impl DeviceAuthConfig {
    pub fn from_env(cors_allowed_origin: &[String]) -> Result<Self, String> {
        let audience = DEVICE_TOKEN_AUDIENCE
            .clone()
            .filter(|v| !v.trim().is_empty())
            .map(|s| {
                parse_origin(s.trim())
                    .ok_or_else(|| format!("DEVICE_TOKEN_AUDIENCE is not an http(s) origin: {s}"))
            })
            .transpose()?;
        let ui_origin = AFTER_LOGIN_URL
            .clone()
            .and_then(|url| parse_origin(url.trim()));
        let mut browser_origins = cors_allowed_origin.to_vec();
        browser_origins.extend(ui_origin.clone());
        Ok(Self {
            audience,
            ui_origin,
            browser_origins,
        })
    }
}

/// One OIDC provider. Its settings come from `OAUTH_<NAME>_*`, or from the
/// unprefixed `OAUTH_*` when `OAUTH_PROVIDERS` is unset.
#[derive(Debug, Clone)]
pub struct OAuthConfig {
    /// The provider's name: `identities.provider`, the `provider` query
    /// parameter of `/login`, `[a-z0-9-]{1,32}`. Renaming a provider on a
    /// live deployment makes every returning user look new to the identity
    /// lookup, so set it once.
    pub provider_name: String,
    /// Button label on the login page (`..._DISPLAY_NAME`; default "Google"
    /// for Google, else the name with its first letter capitalised).
    pub display_name: String,
    /// Prefix of this provider's variables (`OAUTH_` or `OAUTH_OKTA_`), for
    /// error messages.
    pub env_prefix: String,
    /// `prompt` sent to the authorization endpoint (`..._PROMPT`). Google
    /// defaults to `select_account`, so a browser signed in to several Google
    /// accounts gets to choose; other providers send none unless set.
    pub prompt: Option<String>,
    /// Email domains this provider may link existing accounts for
    /// (`..._AUTHORITATIVE_DOMAINS`, lowercase, exact match). Empty by
    /// default: the provider may create accounts but never claims one.
    /// Not allowed for Google, whose rule is fixed.
    pub authoritative_domains: Vec<String>,
    pub client_id: String,
    /// Client secret. `None` for public clients (e.g. native apps using PKCE only).
    pub client_secret: Option<String>,
    pub redirect_url: String,
    /// OIDC issuer URL (e.g. "https://accounts.google.com"). Required: used
    /// for discovery and pinned as the ID token's `iss`.
    pub issuer: String,
    /// Authorization endpoint URL.
    pub auth_url: String,
    /// Token endpoint URL.
    pub token_url: String,
    /// JWKS endpoint URL for ID token signature verification.
    pub jwks_url: Option<String>,
    /// UserInfo endpoint URL. Used as fallback when ID token lacks email claim.
    pub userinfo_url: Option<String>,
    /// Space-separated OAuth scopes (default: "openid email profile").
    pub scopes: String,
    pub after_login_url: String,
    /// Comma-separated list of allowed redirect URL origins (e.g.
    /// "http://localhost:80,http://localhost:3001"). The origin of
    /// `after_login_url` is implicitly allowed.
    pub allowed_redirect_urls: Vec<String>,
    /// `OAUTH_ASSUME_EMAIL_VERIFIED` (default `false`): treat an ID token
    /// that has no `email_verified` claim, and no UserInfo answer carrying
    /// one, as verified. For issuers that never send the claim (Microsoft
    /// Entra ID, for one). An explicit `false` is still refused.
    pub assume_email_verified: bool,
    /// HTTP client for every call to this issuer, built by
    /// [`crate::oauth::idp_http_client`] with fixed timeouts and shared by
    /// all providers. A field so tests can swap in a shorter timeout; there
    /// is no setting for it.
    pub http: reqwest::Client,
}

/// The OIDC providers meeting-api signs users in with, in configured order.
/// Never empty; names are unique.
#[derive(Debug, Clone)]
pub struct OAuthProviders {
    providers: Vec<OAuthConfig>,
    /// Where the accounts that predate identities came from.
    pub legacy_issuer: LegacyIssuer,
}

/// The issuer the accounts made before identities are bound to at startup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LegacyIssuer {
    /// `OAUTH_LEGACY_ISSUER`, or the only provider's issuer, in canonical
    /// form.
    Issuer(String),
    /// `OAUTH_LEGACY_ISSUER=none`: no grandfathering. Nothing is bound and
    /// nothing is cleared.
    Disabled,
    /// Several providers and no setting. Startup refuses this while
    /// unbound accounts are waiting.
    Unset,
}

impl LegacyIssuer {
    /// The issuer to bind to, if there is one.
    pub fn issuer(&self) -> Option<&str> {
        match self {
            Self::Issuer(issuer) => Some(issuer),
            Self::Disabled | Self::Unset => None,
        }
    }
}

/// The `OAUTH_LEGACY_ISSUER` value that turns grandfathering off.
pub const LEGACY_ISSUER_NONE: &str = "none";

/// A provider name that can't be used: its variables would start with
/// `OAUTH_LEGACY_`, where `OAUTH_LEGACY_ISSUER` lives.
pub const RESERVED_PROVIDER_NAME: &str = "legacy";

/// Longest provider name.
pub const MAX_PROVIDER_NAME_LEN: usize = 32;

/// `[a-z0-9-]{1,32}`.
pub fn is_valid_provider_name(name: &str) -> bool {
    (1..=MAX_PROVIDER_NAME_LEN).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

impl OAuthProviders {
    /// Check names and resolve the legacy issuer. `legacy_issuer` is the
    /// `OAUTH_LEGACY_ISSUER` setting: `none`, or one of the providers'
    /// issuers. Names must be valid, unique and not `legacy`; one client id
    /// of one issuer is configured once.
    pub fn new(providers: Vec<OAuthConfig>, legacy_issuer: Option<String>) -> Result<Self, String> {
        if providers.is_empty() {
            return Err("OAUTH_PROVIDERS names no provider".to_string());
        }
        for (i, provider) in providers.iter().enumerate() {
            if !is_valid_provider_name(&provider.provider_name) {
                return Err(format!(
                    "OAuth provider name {:?} must be 1 to {MAX_PROVIDER_NAME_LEN} of a-z, 0-9 and -",
                    provider.provider_name
                ));
            }
            if provider.provider_name == RESERVED_PROVIDER_NAME {
                return Err(format!(
                    "OAuth provider name {RESERVED_PROVIDER_NAME:?} is reserved \
                     (OAUTH_LEGACY_ISSUER); pick another"
                ));
            }
            if providers[..i]
                .iter()
                .any(|p| p.provider_name == provider.provider_name)
            {
                return Err(format!(
                    "OAuth provider {:?} is configured twice",
                    provider.provider_name
                ));
            }
            let issuer = crate::oauth::canonical_issuer(&provider.issuer);
            if let Some(twin) = providers[..i].iter().find(|p| {
                p.client_id == provider.client_id
                    && crate::oauth::canonical_issuer(&p.issuer) == issuer
            }) {
                return Err(format!(
                    "OAuth providers {:?} and {:?} have the same issuer and client id; \
                     configure that client once",
                    twin.provider_name, provider.provider_name
                ));
            }
        }
        let legacy_issuer = match legacy_issuer {
            Some(setting) if setting == LEGACY_ISSUER_NONE => LegacyIssuer::Disabled,
            Some(issuer) => {
                let issuer = crate::oauth::canonical_issuer(&issuer).to_string();
                if !providers
                    .iter()
                    .any(|p| crate::oauth::canonical_issuer(&p.issuer) == issuer)
                {
                    return Err(format!(
                        "OAUTH_LEGACY_ISSUER {issuer:?} is not the issuer of a configured provider"
                    ));
                }
                LegacyIssuer::Issuer(issuer)
            }
            None if providers.len() == 1 => LegacyIssuer::Issuer(
                crate::oauth::canonical_issuer(&providers[0].issuer).to_string(),
            ),
            None => LegacyIssuer::Unset,
        };
        Ok(Self {
            providers,
            legacy_issuer,
        })
    }

    /// The first configured provider: `/login` without `provider` uses it.
    pub fn first(&self) -> &OAuthConfig {
        &self.providers[0]
    }

    /// The provider called `name`.
    pub fn get(&self, name: &str) -> Option<&OAuthConfig> {
        self.providers.iter().find(|p| p.provider_name == name)
    }

    /// The providers in configured order.
    pub fn iter(&self) -> impl Iterator<Item = &OAuthConfig> {
        self.providers.iter()
    }

    fn iter_mut(&mut self) -> impl Iterator<Item = &mut OAuthConfig> {
        self.providers.iter_mut()
    }

    /// Read the providers from the environment, through `lookup`.
    ///
    /// - `OAUTH_PROVIDERS=google,okta` configures each named provider from
    ///   `OAUTH_<NAME>_*` (upper case, `-` as `_`): `CLIENT_ID` (required),
    ///   `SECRET`, `REDIRECT_URL` (required), `ISSUER` (required),
    ///   `AUTH_URL`, `TOKEN_URL`, `JWKS_URL`, `USERINFO_URL`, `SCOPES`,
    ///   `ASSUME_EMAIL_VERIFIED`, `DISPLAY_NAME`, `PROMPT`.
    /// - Without `OAUTH_PROVIDERS`, the same settings unprefixed (`OAUTH_*`)
    ///   make one provider named by `OAUTH_PROVIDER_NAME` (default
    ///   `google`), or none when `OAUTH_CLIENT_ID` is unset.
    /// - `OAUTH_LEGACY_ISSUER`: see [`OAuthProviders::new`].
    ///
    /// `AFTER_LOGIN_URL` and `ALLOWED_REDIRECT_URLS` are shared by all.
    pub fn from_lookup(lookup: impl Fn(&str) -> Option<String>) -> Result<Option<Self>, String> {
        let get = |key: &str| {
            lookup(key)
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
        };
        let list = get("OAUTH_PROVIDERS");
        if list.is_none() && get("OAUTH_CLIENT_ID").is_none() {
            return Ok(None);
        }
        let shared = SharedLoginSettings::from_lookup(&get)?;
        let providers = match list {
            Some(list) => list
                .split(',')
                .map(|name| {
                    let name = name.trim().to_string();
                    if !is_valid_provider_name(&name) {
                        return Err(format!(
                            "OAUTH_PROVIDERS entry {name:?} must be 1 to \
                             {MAX_PROVIDER_NAME_LEN} of a-z, 0-9 and -"
                        ));
                    }
                    let prefix = format!("OAUTH_{}_", name.to_ascii_uppercase().replace('-', "_"));
                    load_provider(name, prefix, &get, &shared)
                })
                .collect::<Result<Vec<_>, _>>()?,
            None => {
                let name = get("OAUTH_PROVIDER_NAME").unwrap_or_else(|| "google".to_string());
                vec![load_provider(name, "OAUTH_".to_string(), &get, &shared)?]
            }
        };
        Self::new(providers, get("OAUTH_LEGACY_ISSUER")).map(Some)
    }
}

/// A comma-separated list of exact email domains: ASCII labels of letters,
/// digits and hyphens, lowercased. No wildcards.
fn parse_domains(var: &str, value: Option<String>) -> Result<Vec<String>, String> {
    let Some(value) = value else {
        return Ok(Vec::new());
    };
    value
        .split(',')
        .map(str::trim)
        .filter(|d| !d.is_empty())
        .map(|domain| {
            let label_ok = |label: &str| {
                !label.is_empty()
                    && label
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-')
            };
            if domain.split('.').all(label_ok) {
                Ok(domain.to_ascii_lowercase())
            } else {
                Err(format!(
                    "{var} entry {domain:?} is not a domain (letters, digits, hyphens and \
                     dots; no wildcards)"
                ))
            }
        })
        .collect()
}

/// Settings every provider shares.
struct SharedLoginSettings {
    after_login_url: String,
    allowed_redirect_urls: Vec<String>,
    /// One timed client for every provider (see [`crate::oauth::idp_http_client`]).
    http: reqwest::Client,
}

impl SharedLoginSettings {
    fn from_lookup(get: &dyn Fn(&str) -> Option<String>) -> Result<Self, String> {
        let allowed_redirect_urls: Vec<String> = get("ALLOWED_REDIRECT_URLS")
            .map(|s| s.split(',').map(|u| u.trim().to_string()).collect())
            .unwrap_or_default();
        // Validate at startup so malformed entries fail fast.
        for u in &allowed_redirect_urls {
            url::Url::parse(u)
                .map_err(|e| format!("ALLOWED_REDIRECT_URLS contains invalid URL {u:?}: {e}"))?;
        }
        Ok(Self {
            after_login_url: get("AFTER_LOGIN_URL").unwrap_or_else(|| "/".to_string()),
            allowed_redirect_urls,
            http: crate::oauth::idp_http_client(),
        })
    }
}

/// One provider from the variables starting with `prefix`.
fn load_provider(
    name: String,
    prefix: String,
    get: &dyn Fn(&str) -> Option<String>,
    shared: &SharedLoginSettings,
) -> Result<OAuthConfig, String> {
    let var = |key: &str| get(&format!("{prefix}{key}"));
    let required = |key: &str| {
        var(key).ok_or_else(|| format!("{prefix}{key} is required for OAuth provider {name:?}"))
    };
    let client_id = required("CLIENT_ID")?;
    // The ID token's `iss` is pinned to this, so there is no configuration
    // without it.
    let issuer = required("ISSUER")?;
    let redirect_url = required("REDIRECT_URL")?;
    let google = crate::oauth::is_google_issuer(&issuer);
    let display_name = var("DISPLAY_NAME").unwrap_or_else(|| {
        if google {
            "Google".to_string()
        } else {
            let mut chars = name.chars();
            chars
                .next()
                .map(|first| first.to_ascii_uppercase().to_string() + chars.as_str())
                .unwrap_or_default()
        }
    });
    let prompt = var("PROMPT").or_else(|| google.then(|| "select_account".to_string()));
    let domains_var = format!("{prefix}AUTHORITATIVE_DOMAINS");
    let authoritative_domains = parse_domains(&domains_var, var("AUTHORITATIVE_DOMAINS"))?;
    if google && !authoritative_domains.is_empty() {
        return Err(format!(
            "{domains_var} can't be set for Google: its rule (gmail.com and Workspace \
             accounts) is fixed"
        ));
    }
    Ok(OAuthConfig {
        client_secret: var("SECRET"),
        redirect_url,
        issuer,
        // Explicit endpoints override discovery; empty ones are filled in
        // by resolve_discovery().
        auth_url: var("AUTH_URL").unwrap_or_default(),
        token_url: var("TOKEN_URL").unwrap_or_default(),
        jwks_url: var("JWKS_URL"),
        userinfo_url: var("USERINFO_URL"),
        scopes: var("SCOPES").unwrap_or_else(|| "openid email profile".to_string()),
        after_login_url: shared.after_login_url.clone(),
        allowed_redirect_urls: shared.allowed_redirect_urls.clone(),
        assume_email_verified: var("ASSUME_EMAIL_VERIFIED")
            .is_some_and(|v| v == "true" || v == "1"),
        http: shared.http.clone(),
        client_id,
        display_name,
        env_prefix: prefix,
        prompt,
        authoritative_domains,
        provider_name: name,
    })
}

impl Config {
    /// Load configuration from environment variables.
    ///
    /// # Required
    /// - `DATABASE_URL`
    /// - `JWT_SECRET`
    ///
    /// # Optional
    /// - `LISTEN_ADDR` (default: `"0.0.0.0:8081"`)
    /// - `TOKEN_TTL_SECS` (default: `"60"`)
    /// - `COOKIE_DOMAIN`
    /// - `COOKIE_NAME` (default: `"session"`) — set to a unique value (e.g. `"pr-session"`)
    ///   in PR preview environments to avoid collision with the production cookie
    /// - OAuth: see [`OAuthProviders::from_lookup`]; `AFTER_LOGIN_URL`,
    ///   `ALLOWED_REDIRECT_URLS`
    /// - `CORS_ALLOWED_ORIGIN` (production: e.g. `"https://app.videocall.rs"` or comma-separated for multiple origins)
    pub fn from_env() -> Result<Self, String> {
        let database_url = env::var("DATABASE_URL")
            .map_err(|_| "DATABASE_URL environment variable is required")?;
        let jwt_secret =
            env::var("JWT_SECRET").map_err(|_| "JWT_SECRET environment variable is required")?;

        let listen_addr = env::var("LISTEN_ADDR").unwrap_or_else(|_| "0.0.0.0:8081".to_string());
        let token_ttl_secs = env::var("TOKEN_TTL_SECS")
            .unwrap_or_else(|_| "60".to_string())
            .parse::<i64>()
            .map_err(|_| "TOKEN_TTL_SECS must be a valid integer")?;
        let session_ttl_secs = env::var("SESSION_TTL_SECS")
            .unwrap_or_else(|_| "315360000".to_string()) // ~10 years
            .parse::<i64>()
            .map_err(|_| "SESSION_TTL_SECS must be a valid integer")?;
        let cookie_domain = env::var("COOKIE_DOMAIN").ok().filter(|s| !s.is_empty());
        let cookie_name = env::var("COOKIE_NAME")
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "session".to_string());
        let cookie_secure = env::var("COOKIE_SECURE")
            .map(|v| v != "false" && v != "0")
            .unwrap_or(true);
        let cors_allowed_origin: Vec<String> = env::var("CORS_ALLOWED_ORIGIN")
            .ok()
            .filter(|s| !s.is_empty())
            .map(|s| s.split(',').map(|o| o.trim().to_string()).collect())
            .unwrap_or_default();
        let nats_url = env::var("NATS_URL").ok().filter(|s| !s.is_empty());

        // Internal URLs for the aggregated /api/v1/versions endpoint.
        // Comma-separated list, e.g. "http://rustlemania-websocket:8080/version,http://rustlemania-webtransport:444/version"
        let service_version_urls = env::var("SERVICE_VERSION_URLS")
            .ok()
            .filter(|s| !s.is_empty())
            .map(|s| s.split(',').map(|u| u.trim().to_string()).collect())
            .unwrap_or_default();

        let oauth = OAuthProviders::from_lookup(|key| env::var(key).ok())?;

        let device = DeviceAuthConfig::from_env(&cors_allowed_origin)?;

        Ok(Self {
            listen_addr,
            database_url,
            jwt_secret,
            token_ttl_secs,
            session_ttl_secs,
            oauth,
            cookie_domain,
            cookie_name,
            cookie_secure,
            cors_allowed_origin,
            nats_url,
            service_version_urls,
            device,
        })
    }

    /// Perform OIDC discovery to fill in missing OAuth endpoint URLs, then
    /// check the result can verify an ID token.
    ///
    /// Call this after `from_env()`. Fetches the issuer's
    /// `.well-known/openid-configuration` unless every endpoint was set
    /// explicitly; explicit values take precedence over discovered ones.
    /// Fails when no JWKS URL is known: meeting-api never accepts an ID
    /// token it cannot verify.
    pub async fn resolve_discovery(&mut self) -> Result<(), String> {
        let Some(providers) = &mut self.oauth else {
            return Ok(());
        };
        // Concurrently, so startup waits for the slowest provider, not the
        // sum of them. Any failure still fails startup.
        futures::future::try_join_all(providers.iter_mut().map(OAuthConfig::resolve_discovery))
            .await?;
        Ok(())
    }
}

impl OAuthConfig {
    /// Discovery for this one provider; see [`Config::resolve_discovery`].
    async fn resolve_discovery(&mut self) -> Result<(), String> {
        let oauth = self;
        let fully_configured =
            !oauth.auth_url.is_empty() && !oauth.token_url.is_empty() && oauth.jwks_url.is_some();
        if !fully_configured {
            tracing::info!(
                provider = oauth.provider_name,
                "Running OIDC discovery for issuer: {}",
                oauth.issuer
            );

            let endpoints = crate::oauth::discover_oidc_endpoints(&oauth.http, &oauth.issuer)
                .await
                .map_err(|e| format!("OIDC discovery failed: {e:?}"))?;
            check_discovered_issuer(&oauth.env_prefix, &oauth.issuer, &endpoints.issuer)?;

            if oauth.auth_url.is_empty() {
                oauth.auth_url = endpoints.authorization_endpoint;
            }
            if oauth.token_url.is_empty() {
                oauth.token_url = endpoints.token_endpoint;
            }
            if oauth.jwks_url.is_none() {
                oauth.jwks_url = endpoints.jwks_uri;
            }
            if oauth.userinfo_url.is_none() {
                oauth.userinfo_url = endpoints.userinfo_endpoint;
            }

            tracing::info!(
                provider = oauth.provider_name,
                "OIDC discovery complete: auth_url={}, token_url={}, jwks_url={:?}, userinfo_url={:?}",
                oauth.auth_url,
                oauth.token_url,
                oauth.jwks_url,
                oauth.userinfo_url
            );
        }

        oauth.check_verifiable()
    }
}

/// OIDC Discovery 4.3: the document's `issuer` must be exactly the issuer it
/// was fetched for. Anything else means the configuration (or the server)
/// is not the issuer meeting-api pins ID tokens to.
pub fn check_discovered_issuer(
    env_prefix: &str,
    configured: &str,
    discovered: &str,
) -> Result<(), String> {
    if configured == discovered {
        Ok(())
    } else {
        Err(format!(
            "OIDC discovery for {env_prefix}ISSUER {configured:?} returned issuer \
             {discovered:?}; set {env_prefix}ISSUER to exactly the provider's issuer"
        ))
    }
}

impl OAuthConfig {
    /// Fail closed: every endpoint the login needs is known, including the
    /// JWKS that verifies the ID token.
    pub fn check_verifiable(&self) -> Result<(), String> {
        if self.auth_url.is_empty() {
            return Err(format!(
                "OAuth authorization endpoint unknown: set {}AUTH_URL",
                self.env_prefix
            ));
        }
        if self.token_url.is_empty() {
            return Err(format!(
                "OAuth token endpoint unknown: set {}TOKEN_URL",
                self.env_prefix
            ));
        }
        if self.jwks_url.as_deref().is_none_or(str::is_empty) {
            return Err(format!(
                "OAuth JWKS URL unknown: the issuer's discovery document has no jwks_uri; \
                 set {}JWKS_URL. ID tokens are never accepted unverified.",
                self.env_prefix
            ));
        }
        Ok(())
    }
}

/// The ASCII origin of an absolute http(s) URL.
pub fn parse_origin(value: &str) -> Option<String> {
    let url = url::Url::parse(value).ok()?;
    if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
        return None;
    }
    Some(url.origin().ascii_serialization())
}

#[cfg(test)]
mod origin_tests {
    use super::parse_origin;

    #[test]
    fn parse_origin_normalizes() {
        assert_eq!(
            parse_origin("https://api.videocall.rs/").as_deref(),
            Some("https://api.videocall.rs")
        );
        assert_eq!(
            parse_origin("http://localhost:8081").as_deref(),
            Some("http://localhost:8081")
        );
        assert_eq!(
            parse_origin("https://api.videocall.rs:443").as_deref(),
            Some("https://api.videocall.rs")
        );
        assert_eq!(parse_origin("ftp://x"), None);
        assert_eq!(parse_origin("not a url"), None);
    }
}

#[cfg(test)]
mod oauth_config_tests {
    use super::{check_discovered_issuer, LegacyIssuer, OAuthConfig, OAuthProviders};
    use std::collections::HashMap;

    #[test]
    fn the_discovered_issuer_must_match_exactly() {
        assert_eq!(
            check_discovered_issuer(
                "OAUTH_",
                "https://accounts.google.com",
                "https://accounts.google.com"
            ),
            Ok(())
        );
        assert!(
            check_discovered_issuer("OAUTH_", "https://x.example/", "https://x.example").is_err()
        );
        let err =
            check_discovered_issuer("OAUTH_OKTA_", "https://x.example", "https://evil.example")
                .unwrap_err();
        assert!(err.contains("OAUTH_OKTA_ISSUER"), "{err}");
    }

    fn config() -> OAuthConfig {
        OAuthConfig {
            provider_name: "google".to_string(),
            display_name: "Google".to_string(),
            env_prefix: "OAUTH_".to_string(),
            prompt: Some("select_account".to_string()),
            authoritative_domains: Vec::new(),
            client_id: "client".to_string(),
            client_secret: None,
            redirect_url: "https://api.example/login/callback".to_string(),
            issuer: "https://accounts.google.com".to_string(),
            auth_url: "https://accounts.google.com/o/oauth2/v2/auth".to_string(),
            token_url: "https://oauth2.googleapis.com/token".to_string(),
            jwks_url: Some("https://www.googleapis.com/oauth2/v3/certs".to_string()),
            userinfo_url: None,
            scopes: "openid email profile".to_string(),
            after_login_url: "https://app.example".to_string(),
            allowed_redirect_urls: Vec::new(),
            assume_email_verified: false,
            http: crate::oauth::idp_http_client(),
        }
    }

    #[test]
    fn a_complete_config_is_verifiable() {
        assert_eq!(config().check_verifiable(), Ok(()));
    }

    #[test]
    fn no_jwks_url_fails_closed() {
        let mut c = config();
        c.jwks_url = None;
        assert!(c.check_verifiable().unwrap_err().contains("OAUTH_JWKS_URL"));
        c.jwks_url = Some(String::new());
        assert!(c.check_verifiable().is_err());
    }

    #[test]
    fn missing_endpoints_are_reported() {
        let mut c = config();
        c.auth_url.clear();
        assert!(c.check_verifiable().unwrap_err().contains("OAUTH_AUTH_URL"));
        let mut c = config();
        c.token_url.clear();
        assert!(c
            .check_verifiable()
            .unwrap_err()
            .contains("OAUTH_TOKEN_URL"));
    }

    fn load(vars: &[(&str, &str)]) -> Result<Option<OAuthProviders>, String> {
        let vars: HashMap<String, String> = vars
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        OAuthProviders::from_lookup(|key| vars.get(key).cloned())
    }

    const LEGACY: &[(&str, &str)] = &[
        ("OAUTH_CLIENT_ID", "legacy-client"),
        ("OAUTH_ISSUER", "https://accounts.google.com"),
        ("OAUTH_REDIRECT_URL", "https://api.example/login/callback"),
    ];

    fn google_and_okta() -> Vec<(&'static str, &'static str)> {
        vec![
            ("OAUTH_PROVIDERS", "google, okta"),
            ("OAUTH_GOOGLE_CLIENT_ID", "g-client"),
            ("OAUTH_GOOGLE_ISSUER", "https://accounts.google.com"),
            (
                "OAUTH_GOOGLE_REDIRECT_URL",
                "https://api.example/login/callback",
            ),
            ("OAUTH_OKTA_CLIENT_ID", "o-client"),
            ("OAUTH_OKTA_ISSUER", "https://acme.okta.com"),
            (
                "OAUTH_OKTA_REDIRECT_URL",
                "https://api.example/login/callback",
            ),
            ("OAUTH_OKTA_DISPLAY_NAME", "Acme SSO"),
        ]
    }

    #[test]
    fn no_client_id_and_no_list_means_no_oauth() {
        assert!(load(&[]).unwrap().is_none());
    }

    #[test]
    fn unprefixed_variables_make_one_provider() {
        let providers = load(LEGACY).unwrap().unwrap();
        let only: Vec<_> = providers.iter().collect();
        assert_eq!(only.len(), 1);
        assert_eq!(only[0].provider_name, "google");
        assert_eq!(only[0].client_id, "legacy-client");
        assert_eq!(only[0].display_name, "Google");
        assert_eq!(only[0].prompt.as_deref(), Some("select_account"));
        assert_eq!(
            providers.legacy_issuer,
            LegacyIssuer::Issuer("https://accounts.google.com".to_string())
        );

        let mut named = LEGACY.to_vec();
        named.push(("OAUTH_PROVIDER_NAME", "okta"));
        named[1] = ("OAUTH_ISSUER", "https://acme.okta.com");
        let providers = load(&named).unwrap().unwrap();
        assert_eq!(providers.first().provider_name, "okta");
        assert_eq!(providers.first().display_name, "Okta");
        assert_eq!(providers.first().prompt, None);
    }

    #[test]
    fn a_provider_list_reads_prefixed_variables_in_order() {
        let mut vars = google_and_okta();
        vars.push(("OAUTH_OKTA_PROMPT", "login"));
        let providers = load(&vars).unwrap().unwrap();
        let names: Vec<_> = providers.iter().map(|p| p.provider_name.as_str()).collect();
        assert_eq!(names, ["google", "okta"]);
        let okta = providers.get("okta").unwrap();
        assert_eq!(okta.client_id, "o-client");
        assert_eq!(okta.display_name, "Acme SSO");
        assert_eq!(okta.prompt.as_deref(), Some("login"));
        assert_eq!(okta.env_prefix, "OAUTH_OKTA_");
        assert_eq!(providers.first().client_id, "g-client");
        // Several providers and no OAUTH_LEGACY_ISSUER: nothing to stamp.
        assert_eq!(providers.legacy_issuer, LegacyIssuer::Unset);
    }

    #[test]
    fn a_hyphenated_name_reads_underscored_variables() {
        let vars = [
            ("OAUTH_PROVIDERS", "acme-sso"),
            ("OAUTH_ACME_SSO_CLIENT_ID", "c"),
            ("OAUTH_ACME_SSO_ISSUER", "https://sso.acme.example"),
            (
                "OAUTH_ACME_SSO_REDIRECT_URL",
                "https://api.example/login/callback",
            ),
        ];
        let providers = load(&vars).unwrap().unwrap();
        assert_eq!(providers.first().provider_name, "acme-sso");
    }

    #[test]
    fn the_legacy_issuer_must_be_a_configured_one() {
        let mut vars = google_and_okta();
        vars.push(("OAUTH_LEGACY_ISSUER", "accounts.google.com"));
        assert_eq!(
            load(&vars).unwrap().unwrap().legacy_issuer,
            LegacyIssuer::Issuer("https://accounts.google.com".to_string())
        );
        let mut vars = google_and_okta();
        vars.push(("OAUTH_LEGACY_ISSUER", "https://elsewhere.example"));
        assert!(load(&vars).unwrap_err().contains("OAUTH_LEGACY_ISSUER"));
    }

    #[test]
    fn bad_provider_lists_fail_at_startup() {
        for list in ["Google", "google,,okta", "a_b", &"x".repeat(33)] {
            let vars = [("OAUTH_PROVIDERS", list)];
            assert!(load(&vars).is_err(), "{list:?} accepted");
        }
        let mut vars = google_and_okta();
        vars[0] = ("OAUTH_PROVIDERS", "google,okta,google");
        assert!(load(&vars).unwrap_err().contains("twice"));
        let mut named = LEGACY.to_vec();
        named.push(("OAUTH_PROVIDER_NAME", "Google Workspace"));
        assert!(load(&named).is_err());
    }

    #[test]
    fn a_listed_provider_needs_its_own_settings() {
        let vars = [
            ("OAUTH_PROVIDERS", "okta"),
            ("OAUTH_CLIENT_ID", "unprefixed-is-ignored"),
            ("OAUTH_ISSUER", "https://acme.okta.com"),
        ];
        assert!(load(&vars).unwrap_err().contains("OAUTH_OKTA_CLIENT_ID"));
    }

    #[test]
    fn authoritative_domains_are_read_per_provider() {
        let mut vars = google_and_okta();
        vars.push((
            "OAUTH_OKTA_AUTHORITATIVE_DOMAINS",
            " Acme.example, corp.acme.example ,",
        ));
        let providers = load(&vars).unwrap().unwrap();
        assert_eq!(
            providers.get("okta").unwrap().authoritative_domains,
            ["acme.example", "corp.acme.example"]
        );
        assert!(providers
            .get("google")
            .unwrap()
            .authoritative_domains
            .is_empty());

        let mut legacy = LEGACY.to_vec();
        legacy[1] = ("OAUTH_ISSUER", "https://acme.okta.com");
        legacy.push(("OAUTH_AUTHORITATIVE_DOMAINS", "acme.example"));
        assert_eq!(
            load(&legacy)
                .unwrap()
                .unwrap()
                .first()
                .authoritative_domains,
            ["acme.example"]
        );
    }

    #[test]
    fn bad_authoritative_domains_fail_at_startup() {
        for bad in [
            "*.acme.example",
            "acme example",
            "ａcme.example",
            "@acme.example",
            "a..b",
        ] {
            let mut vars = google_and_okta();
            vars.push(("OAUTH_OKTA_AUTHORITATIVE_DOMAINS", bad));
            let err = load(&vars).unwrap_err();
            assert!(
                err.contains("OAUTH_OKTA_AUTHORITATIVE_DOMAINS"),
                "{bad}: {err}"
            );
        }
        // Google's rule is fixed: setting a list there is a mistake.
        let mut vars = google_and_okta();
        vars.push(("OAUTH_GOOGLE_AUTHORITATIVE_DOMAINS", "acme.example"));
        assert!(load(&vars)
            .unwrap_err()
            .contains("OAUTH_GOOGLE_AUTHORITATIVE_DOMAINS"));
    }

    #[test]
    fn the_name_legacy_is_reserved() {
        let vars = [
            ("OAUTH_PROVIDERS", "legacy"),
            ("OAUTH_LEGACY_CLIENT_ID", "c"),
            ("OAUTH_LEGACY_ISSUER", "https://sso.acme.example"),
            (
                "OAUTH_LEGACY_REDIRECT_URL",
                "https://api.example/login/callback",
            ),
        ];
        assert!(load(&vars).unwrap_err().contains("reserved"));
    }

    #[test]
    fn one_client_of_one_issuer_is_configured_once() {
        let mut vars = google_and_okta();
        vars[0] = ("OAUTH_PROVIDERS", "google,okta,workspace");
        vars.push(("OAUTH_WORKSPACE_CLIENT_ID", "g-client"));
        vars.push(("OAUTH_WORKSPACE_ISSUER", "accounts.google.com"));
        vars.push((
            "OAUTH_WORKSPACE_REDIRECT_URL",
            "https://api.example/login/callback",
        ));
        let err = load(&vars).unwrap_err();
        assert!(err.contains("same issuer and client id"), "{err}");
        // Another client of the same issuer is fine.
        let last = vars.len() - 3;
        vars[last] = ("OAUTH_WORKSPACE_CLIENT_ID", "other-client");
        assert!(load(&vars).is_ok());
    }

    #[test]
    fn legacy_issuer_none_turns_grandfathering_off() {
        let mut vars = google_and_okta();
        vars.push(("OAUTH_LEGACY_ISSUER", "none"));
        assert_eq!(
            load(&vars).unwrap().unwrap().legacy_issuer,
            LegacyIssuer::Disabled
        );
        assert_eq!(
            load(&google_and_okta()).unwrap().unwrap().legacy_issuer,
            LegacyIssuer::Unset
        );
    }

    #[test]
    fn redirect_settings_are_not_read_with_oauth_off() {
        let vars = [("ALLOWED_REDIRECT_URLS", "not a url")];
        assert!(load(&vars).unwrap().is_none());
        let mut on = LEGACY.to_vec();
        on.push(("ALLOWED_REDIRECT_URLS", "not a url"));
        assert!(load(&on).unwrap_err().contains("ALLOWED_REDIRECT_URLS"));
    }
}
