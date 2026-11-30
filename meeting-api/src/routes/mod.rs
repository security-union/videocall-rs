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

//! Axum router configuration for the Meeting Backend API.

pub mod cli_login;
pub mod devices_api;
pub mod meetings;
pub mod oauth;
pub mod participants;
pub mod waiting_room;

use axum::{
    extract::{DefaultBodyLimit, State},
    routing::{delete, get, patch, post},
    Router,
};

use serde::{Deserialize, Serialize};

use videocall_meeting_types::device as devices;
use videocall_meeting_types::login;

use crate::state::AppState;

/// Build version metadata returned by all service `/version` endpoints.
#[derive(Clone, Serialize, Deserialize)]
pub struct BuildInfo {
    pub service: String,
    pub version: String,
    pub git_sha: String,
    pub git_branch: String,
    pub build_timestamp: String,
}

fn own_build_info() -> BuildInfo {
    BuildInfo {
        service: "meeting-api".into(),
        version: env!("CARGO_PKG_VERSION").into(),
        git_sha: env!("GIT_SHA").into(),
        git_branch: env!("GIT_BRANCH").into(),
        build_timestamp: env!("BUILD_TIMESTAMP").into(),
    }
}

/// Handler that returns build version info for the meeting-api service.
pub async fn version() -> axum::Json<BuildInfo> {
    axum::Json(own_build_info())
}

/// Aggregated version info from meeting-api and all configured peer services.
///
/// Fetches `/version` from each URL in `SERVICE_VERSION_URLS` (with a short
/// timeout) and returns them alongside this service's own build info.
/// Peer responses are deserialized into [`BuildInfo`]; unexpected payloads
/// are silently dropped.
pub async fn versions(State(state): State<AppState>) -> axum::Json<serde_json::Value> {
    let mut components = vec![own_build_info()];

    let fetches: Vec<_> = state
        .service_version_urls
        .iter()
        .map(|url| {
            let client = state.http_client.clone();
            let url = url.clone();
            async move {
                match client.get(&url).send().await {
                    Ok(resp) => resp.json::<BuildInfo>().await.ok(),
                    Err(_) => None,
                }
            }
        })
        .collect();

    let results = futures::future::join_all(fetches).await;
    for result in results.into_iter().flatten() {
        components.push(result);
    }

    axum::Json(serde_json::json!({ "components": components }))
}

/// The CORS layer for `CORS_ALLOWED_ORIGIN`: an exact list, or with none
/// the request's origin mirrored (development only: any site could make
/// credentialed requests). `AllowOrigin::list` echoes back only the matched
/// origin, so the header always holds one value as the spec requires.
/// `allow_credentials(true)` requires explicit methods and headers (not *).
///
/// # Panics
/// On an origin that isn't a valid header value; startup config.
pub fn cors_layer(allowed_origins: &[String]) -> tower_http::cors::CorsLayer {
    use axum::http::{header, HeaderValue, Method};
    use tower_http::cors::{AllowOrigin, CorsLayer};
    CorsLayer::new()
        .allow_origin(match allowed_origins {
            [] => AllowOrigin::mirror_request(),
            origins => AllowOrigin::list(origins.iter().map(|o| {
                o.parse::<HeaderValue>()
                    .expect("invalid CORS_ALLOWED_ORIGIN")
            })),
        })
        .allow_methods([
            Method::GET,
            Method::POST,
            Method::PUT,
            Method::DELETE,
            Method::PATCH,
            Method::OPTIONS,
        ])
        .allow_headers([
            header::CONTENT_TYPE,
            header::AUTHORIZATION,
            header::COOKIE,
            header::ACCEPT,
        ])
        .allow_credentials(true)
}

/// Build the full application router with all meeting API routes.
pub fn router() -> Router<AppState> {
    Router::new()
        // Version info
        .route("/version", get(version))
        .route("/api/v1/versions", get(versions))
        // OAuth / session
        .route(login::LOGIN_PATH, get(oauth::login))
        .route(login::LOGIN_CALLBACK_PATH, get(oauth::callback))
        .route(login::LOGIN_PROVIDERS_PATH, get(oauth::login_providers))
        .route("/session", get(oauth::check_session))
        .route("/profile", get(oauth::get_profile))
        .route("/logout", get(oauth::logout))
        // Meeting CRUD
        .route("/api/v1/meetings", get(meetings::list_meetings))
        .route("/api/v1/meetings", post(meetings::create_meeting))
        .route("/api/v1/meetings/{meeting_id}", get(meetings::get_meeting))
        .route(
            "/api/v1/meetings/{meeting_id}",
            delete(meetings::delete_meeting),
        )
        .route(
            "/api/v1/meetings/{meeting_id}",
            patch(meetings::update_meeting),
        )
        .route(
            "/api/v1/meetings/{meeting_id}/end",
            post(meetings::end_meeting_handler),
        )
        // Participant actions
        .route(
            "/api/v1/meetings/{meeting_id}/join",
            post(participants::join_meeting),
        )
        .route(
            "/api/v1/meetings/{meeting_id}/leave",
            post(participants::leave_meeting),
        )
        .route(
            "/api/v1/meetings/{meeting_id}/status",
            get(participants::get_my_status),
        )
        .route(
            "/api/v1/meetings/{meeting_id}/participants",
            get(participants::get_participants),
        )
        // Waiting room
        .route(
            "/api/v1/meetings/{meeting_id}/waiting",
            get(waiting_room::get_waiting_room),
        )
        .route(
            "/api/v1/meetings/{meeting_id}/admit",
            post(waiting_room::admit_participant),
        )
        .route(
            "/api/v1/meetings/{meeting_id}/admit-all",
            post(waiting_room::admit_all),
        )
        .route(
            "/api/v1/meetings/{meeting_id}/reject",
            post(waiting_room::reject_participant),
        )
        .route(devices::CLI_AUTHORIZE_PATH, get(cli_login::authorize))
        .route(
            devices::DEVICES_PATH,
            post(devices_api::register)
                .layer(DefaultBodyLimit::max(devices_api::MAX_REGISTER_BODY))
                .get(devices_api::list_devices),
        )
        .route(
            devices::DEVICE_AUTHORIZATIONS_PATH,
            post(devices_api::create_authorization)
                .layer(DefaultBodyLimit::max(devices_api::MAX_REGISTER_BODY)),
        )
        .route(
            devices::DEVICES_ME_PATH,
            get(devices_api::me).delete(devices_api::revoke_me),
        )
        .route(
            "/api/v1/devices/{device_id}",
            delete(devices_api::revoke_device),
        )
}
