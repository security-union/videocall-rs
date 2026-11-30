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

//! Shared application state passed to every Axum handler via `State`.

use std::sync::Arc;

use crate::config::{Config, DeviceAuthConfig, OAuthProviders};
use crate::db::DbPool;
use crate::oauth::JwksCaches;

/// Application state shared across all request handlers.
#[derive(Clone)]
pub struct AppState {
    /// Database connection pool (PostgreSQL or SQLite depending on feature flag).
    pub db: DbPool,
    /// JWT signing secret (shared with the Media Server).
    pub jwt_secret: String,
    /// Room access token time-to-live in seconds.
    pub token_ttl_secs: i64,
    /// Session JWT time-to-live in seconds.
    pub session_ttl_secs: i64,
    /// The OIDC providers, in configured order. `None` disables the login
    /// endpoints.
    pub oauth: Option<Arc<OAuthProviders>>,
    /// Each provider's JWKS cache, by provider name. A provider without one
    /// can't complete a login: ID tokens are never read unverified.
    pub jwks_cache: Option<Arc<JwksCaches>>,
    /// Cookie domain (e.g. ".example.com"), or `None` for default.
    pub cookie_domain: Option<String>,
    /// Name of the session cookie (default: "session").
    /// Set to a unique value in PR preview environments to avoid collision
    /// with the production cookie that shares the same parent domain.
    pub cookie_name: String,
    /// Whether to set the `Secure` flag on cookies.
    pub cookie_secure: bool,
    /// NATS client for publishing meeting events. `None` when `NATS_URL` is not configured.
    pub nats: Option<async_nats::Client>,
    /// Internal URLs for fetching version info from peer services.
    pub service_version_urls: Vec<String>,
    /// Shared HTTP client for outbound requests (e.g. version fan-out).
    pub http_client: reqwest::Client,
    pub device: DeviceAuthConfig,
}

impl AppState {
    pub fn new(db: DbPool, config: &Config, nats: Option<async_nats::Client>) -> Self {
        let jwks_cache = config
            .oauth
            .as_ref()
            .map(|providers| Arc::new(JwksCaches::for_providers(providers)));

        Self {
            db,
            jwt_secret: config.jwt_secret.clone(),
            token_ttl_secs: config.token_ttl_secs,
            session_ttl_secs: config.session_ttl_secs,
            oauth: config.oauth.clone().map(Arc::new),
            jwks_cache,
            cookie_domain: config.cookie_domain.clone(),
            cookie_name: config.cookie_name.clone(),
            cookie_secure: config.cookie_secure,
            nats,
            service_version_urls: config.service_version_urls.clone(),
            http_client: reqwest::Client::builder()
                .timeout(std::time::Duration::from_secs(3))
                .build()
                .expect("failed to build reqwest client"),
            device: config.device.clone(),
        }
    }
}
