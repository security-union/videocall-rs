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

//! Meeting Backend API server entry point.
//!
//! A standalone Axum service that manages meetings, waiting rooms,
//! and issues JWT room access tokens for the Media Server.

use axum::http;
use meeting_api::config::Config;
use meeting_api::routes;
use meeting_api::state::AppState;
use tower_http::cors::{AllowOrigin, CorsLayer};
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::from_default_env())
        .init();

    let mut config = Config::from_env().expect("failed to load configuration");

    // Run OIDC discovery to fill in auth/token/jwks URLs when an issuer is configured.
    config
        .resolve_discovery()
        .await
        .expect("OIDC discovery failed");

    #[cfg(feature = "postgres")]
    let pool = {
        use sqlx::postgres::PgPoolOptions;
        let pool = PgPoolOptions::new()
            .max_connections(20)
            .connect(&config.database_url)
            .await
            .expect("failed to connect to PostgreSQL");
        tracing::info!("Connected to PostgreSQL");
        pool
    };

    #[cfg(all(feature = "sqlite", not(feature = "postgres")))]
    let pool = {
        use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions};
        use std::str::FromStr;
        use std::time::Duration;

        // Configure PRAGMAs on the connect options so every pooled connection
        // gets them (a one-shot `PRAGMA` only affects a single connection), and
        // enable foreign keys so `ON DELETE CASCADE` actually fires. No
        // create_if_missing: dbmate provisions the file, so a missing database
        // should fail fast rather than silently create an empty one.
        let options = SqliteConnectOptions::from_str(&config.database_url)
            .expect("invalid SQLite DATABASE_URL")
            .journal_mode(SqliteJournalMode::Wal)
            .busy_timeout(Duration::from_secs(5))
            .foreign_keys(true);
        let pool = SqlitePoolOptions::new()
            .max_connections(5)
            .connect_with(options)
            .await
            .expect("failed to connect to SQLite");
        tracing::info!("Connected to SQLite");
        pool
    };

    // Bind the accounts the identities migration marked to the issuer
    // configured now (first start after the migration; idempotent after).
    if let Some(oauth) = &config.oauth {
        let stamped = meeting_api::db::identities::stamp_legacy_issuer(&pool, &oauth.issuer)
            .await
            .expect("failed to stamp pre-existing accounts with OAUTH_ISSUER");
        if stamped > 0 {
            tracing::info!(
                "bound {stamped} pre-existing accounts to {}",
                meeting_api::oauth::canonical_issuer(&oauth.issuer)
            );
        }
    }

    // Connect to NATS if configured. The server works without NATS (graceful degradation).
    let nats = match &config.nats_url {
        Some(url) => match async_nats::connect(url).await {
            Ok(client) => {
                tracing::info!("Connected to NATS at {url}");
                Some(client)
            }
            Err(e) => {
                tracing::warn!("Failed to connect to NATS at {url}: {e}. Continuing without NATS.");
                None
            }
        },
        None => {
            tracing::info!("NATS_URL not set — meeting event push notifications disabled");
            None
        }
    };

    // CORS: In production set `CORS_ALLOWED_ORIGIN` to the exact frontend
    // origin (e.g. "https://app.videocall.rs").  Comma-separate for multiple
    // origins. When unset, the server mirrors the request origin which is
    // convenient for development but **insecure** in production (any site can
    // make credentialed requests).
    //
    // `AllowOrigin::list` echoes back only the matched origin so the response
    // header always contains a single value, which is required by the spec.
    //
    // `allow_credentials(true)` requires explicit methods and headers (not *).
    let cors = CorsLayer::new()
        .allow_origin(match config.cors_allowed_origin.as_slice() {
            [] => AllowOrigin::mirror_request(),
            origins => {
                let hvs: Vec<http::HeaderValue> = origins
                    .iter()
                    .map(|o| o.parse().expect("invalid CORS_ALLOWED_ORIGIN"))
                    .collect();
                AllowOrigin::list(hvs)
            }
        })
        .allow_methods([
            http::Method::GET,
            http::Method::POST,
            http::Method::PUT,
            http::Method::DELETE,
            http::Method::PATCH,
            http::Method::OPTIONS,
        ])
        .allow_headers([
            http::header::CONTENT_TYPE,
            http::header::AUTHORIZATION,
            http::header::COOKIE,
            http::header::ACCEPT,
        ])
        .allow_credentials(true);

    let state = AppState::new(pool, &config, nats);
    let app = routes::router().layer(cors).with_state(state);

    let listener = tokio::net::TcpListener::bind(&config.listen_addr)
        .await
        .expect("failed to bind listener");

    tracing::info!("Meeting Backend listening on {}", config.listen_addr);

    axum::serve(listener, app).await.expect("server error");
}
