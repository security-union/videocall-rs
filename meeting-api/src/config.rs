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
    /// OAuth configuration. `None` if `OAUTH_CLIENT_ID` is unset or empty.
    pub oauth: Option<OAuthConfig>,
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

/// OAuth/OIDC configuration — provider-agnostic.
#[derive(Debug, Clone)]
pub struct OAuthConfig {
    /// Name of this issuer in `identities.provider` (`OAUTH_PROVIDER_NAME`,
    /// default `"google"`). Changing it on a live deployment makes every
    /// returning user look new to the identity lookup, so set it once.
    pub provider_name: String,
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
    /// [`crate::oauth::idp_http_client`] with fixed timeouts. A field so
    /// tests can swap in a shorter timeout; there is no setting for it.
    pub http: reqwest::Client,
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
    /// - OAuth: `OAUTH_CLIENT_ID`, `OAUTH_SECRET` (optional), `OAUTH_REDIRECT_URL`,
    ///   `OAUTH_ISSUER` (required with `OAUTH_CLIENT_ID`), `OAUTH_AUTH_URL`,
    ///   `OAUTH_TOKEN_URL`, `OAUTH_JWKS_URL`, `OAUTH_USERINFO_URL`, `OAUTH_SCOPES`
    ///   (default: `"openid email profile"`), `OAUTH_PROVIDER_NAME` (default:
    ///   `"google"`), `OAUTH_ASSUME_EMAIL_VERIFIED` (default: `false`), `AFTER_LOGIN_URL`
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

        let oauth = env::var("OAUTH_CLIENT_ID")
            .ok()
            .filter(|s| !s.is_empty())
            .map(|client_id| {
                let client_secret = env::var("OAUTH_SECRET").ok().filter(|s| !s.is_empty());
                // The ID token's `iss` is pinned to this, so there is no
                // configuration without it.
                let issuer = env::var("OAUTH_ISSUER")
                    .ok()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .ok_or("OAUTH_ISSUER is required when OAUTH_CLIENT_ID is set")?;
                // Explicit endpoints override discovery; empty ones are filled
                // in by resolve_discovery().
                let auth_url = env::var("OAUTH_AUTH_URL").unwrap_or_default();
                let token_url = env::var("OAUTH_TOKEN_URL").unwrap_or_default();
                let jwks_url = env::var("OAUTH_JWKS_URL").ok().filter(|s| !s.is_empty());
                let userinfo_url = env::var("OAUTH_USERINFO_URL")
                    .ok()
                    .filter(|s| !s.is_empty());
                let scopes = env::var("OAUTH_SCOPES")
                    .ok()
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| "openid email profile".to_string());
                let provider_name = env::var("OAUTH_PROVIDER_NAME")
                    .ok()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| "google".to_string());
                if provider_name.len() > 64 {
                    return Err("OAUTH_PROVIDER_NAME must be at most 64 bytes".to_string());
                }
                let assume_email_verified = env::var("OAUTH_ASSUME_EMAIL_VERIFIED")
                    .map(|v| v == "true" || v == "1")
                    .unwrap_or(false);

                Ok::<_, String>(OAuthConfig {
                    provider_name,
                    client_id,
                    client_secret,
                    redirect_url: env::var("OAUTH_REDIRECT_URL")
                        .map_err(|_| "OAUTH_REDIRECT_URL required when OAUTH_CLIENT_ID is set")?,
                    issuer,
                    auth_url,
                    token_url,
                    jwks_url,
                    userinfo_url,
                    scopes,
                    after_login_url: env::var("AFTER_LOGIN_URL")
                        .unwrap_or_else(|_| "/".to_string()),
                    allowed_redirect_urls: {
                        let urls: Vec<String> = env::var("ALLOWED_REDIRECT_URLS")
                            .ok()
                            .filter(|s| !s.is_empty())
                            .map(|s| s.split(',').map(|u| u.trim().to_string()).collect())
                            .unwrap_or_default();
                        // Validate at startup so malformed entries fail fast.
                        for u in &urls {
                            url::Url::parse(u).map_err(|e| {
                                format!("ALLOWED_REDIRECT_URLS contains invalid URL {u:?}: {e}")
                            })?;
                        }
                        urls
                    },
                    assume_email_verified,
                    http: crate::oauth::idp_http_client(),
                })
            })
            .transpose()?;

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
        let oauth = match &mut self.oauth {
            Some(o) => o,
            None => return Ok(()),
        };

        let fully_configured =
            !oauth.auth_url.is_empty() && !oauth.token_url.is_empty() && oauth.jwks_url.is_some();
        if !fully_configured {
            tracing::info!("Running OIDC discovery for issuer: {}", oauth.issuer);

            let endpoints = crate::oauth::discover_oidc_endpoints(&oauth.http, &oauth.issuer)
                .await
                .map_err(|e| format!("OIDC discovery failed: {e:?}"))?;
            check_discovered_issuer(&oauth.issuer, &endpoints.issuer)?;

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
pub fn check_discovered_issuer(configured: &str, discovered: &str) -> Result<(), String> {
    if configured == discovered {
        Ok(())
    } else {
        Err(format!(
            "OIDC discovery for OAUTH_ISSUER {configured:?} returned issuer {discovered:?}; \
             set OAUTH_ISSUER to exactly the provider's issuer"
        ))
    }
}

impl OAuthConfig {
    /// Fail closed: every endpoint the login needs is known, including the
    /// JWKS that verifies the ID token.
    pub fn check_verifiable(&self) -> Result<(), String> {
        if self.auth_url.is_empty() {
            return Err("OAuth authorization endpoint unknown: set OAUTH_AUTH_URL".to_string());
        }
        if self.token_url.is_empty() {
            return Err("OAuth token endpoint unknown: set OAUTH_TOKEN_URL".to_string());
        }
        if self.jwks_url.as_deref().is_none_or(str::is_empty) {
            return Err(
                "OAuth JWKS URL unknown: the issuer's discovery document has no jwks_uri; \
                 set OAUTH_JWKS_URL. ID tokens are never accepted unverified."
                    .to_string(),
            );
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
    use super::{check_discovered_issuer, OAuthConfig};

    #[test]
    fn the_discovered_issuer_must_match_exactly() {
        assert_eq!(
            check_discovered_issuer("https://accounts.google.com", "https://accounts.google.com"),
            Ok(())
        );
        assert!(check_discovered_issuer("https://x.example/", "https://x.example").is_err());
        assert!(check_discovered_issuer("https://x.example", "https://evil.example").is_err());
    }

    fn config() -> OAuthConfig {
        OAuthConfig {
            provider_name: "google".to_string(),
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
}
