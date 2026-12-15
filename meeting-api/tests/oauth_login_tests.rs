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

//! The browser login (`/login` → IdP → `/login/callback`) with the login-CSRF
//! binding: `/login` sets a short-lived pre-login cookie whose SHA-256 is
//! stored on the OAuth request, and the callback only completes in a
//! browser presenting it. The IdP is the local mock issuer in `mock_oidc`,
//! which signs real RS256 ID tokens against its own JWKS. Also covers the
//! fail-closed rules: no JWKS, no session; unsigned tokens are refused. Run
//! against Postgres or SQLite via `DATABASE_URL`.

mod mock_oidc;
mod test_helpers;

use axum::http::StatusCode;
use axum::response::Response;
use chrono::{Duration, Utc};
use mock_oidc::*;
use serial_test::serial;
use sha2::{Digest, Sha256};
use test_helpers::{get_test_pool, TEST_UI_ORIGIN};

fn sha256_hex(value: &str) -> String {
    Sha256::digest(value.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn unique(prefix: &str) -> String {
    format!("{prefix}-{}", Utc::now().timestamp_nanos_opt().unwrap())
}

/// Test state pointed at a fresh mock issuer.
async fn oauth_state(pool: &meeting_api::db::DbPool) -> meeting_api::state::AppState {
    let idp = MockIdp::start("https://issuer.example").await;
    idp.set_claims(serde_json::json!({
        "sub": unique("alice"),
        "email": "alice@example.com",
        "email_verified": true,
        "name": "Alice Example",
    }));
    // Every run is a new subject for the same address, so the issuer has to
    // be allowed to link it.
    let mut oauth = idp.oauth_config("google");
    oauth.authoritative_domains = vec!["example.com".to_string()];
    idp.state_with(pool, oauth)
}

/// The callback failed closed: a 500 whose engineering detail names the
/// reason, and no session.
async fn assert_refused_with(resp: Response, detail: &str) {
    assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(session_jwt(&resp), None);
    let body = body_text(resp).await;
    assert!(body.contains(detail), "{detail} in {body}");
}

fn assert_signed_in(resp: &Response) {
    assert!(resp.status().is_redirection(), "{}", resp.status());
    let cookies = set_cookies(resp);
    assert!(
        cookies.iter().any(|c| c.starts_with("session=")),
        "session cookie set"
    );
    assert!(
        cookies
            .iter()
            .any(|c| c.starts_with("session-login=;") && c.contains("Max-Age=0")),
        "pre-login cookie cleared: {cookies:?}"
    );
}

#[tokio::test]
#[serial]
async fn login_sets_a_host_only_binding_cookie_and_stores_its_hash() {
    let pool = get_test_pool().await;
    let state = oauth_state(&pool).await;
    let started = start_login(&state, None, None).await;

    let (name, value) = started.cookie.split_once('=').unwrap();
    assert_eq!(name, "session-login");
    assert_eq!(value.len(), 43);
    let attrs = started.set_cookie.to_ascii_lowercase();
    for attr in ["httponly", "samesite=lax", "path=/", "max-age=600"] {
        assert!(attrs.contains(attr), "{attr} in {attrs}");
    }
    assert!(!attrs.contains("domain="), "host-only: {attrs}");
    assert!(!attrs.contains("secure"), "COOKIE_SECURE=false: {attrs}");

    let stored: Option<String> =
        sqlx::query_scalar("SELECT browser_binding_hash FROM oauth_requests WHERE csrf_state = $1")
            .bind(&started.csrf_state)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(stored, Some(sha256_hex(value)));

    // With COOKIE_SECURE the cookie gets the __Host- prefix and Secure.
    let mut secure = state.clone();
    secure.cookie_secure = true;
    let started = start_login(&secure, None, None).await;
    assert!(started.cookie.starts_with("__Host-session-login="));
    assert!(started.set_cookie.contains("; Secure"));
    assert!(!started.set_cookie.to_ascii_lowercase().contains("domain="));
}

#[tokio::test]
#[serial]
async fn callback_completes_only_in_the_browser_that_started_the_login() {
    let pool = get_test_pool().await;
    let state = oauth_state(&pool).await;

    // Same browser: signed in, sent to the web app.
    let started = start_login(&state, None, None).await;
    let resp = finish_login(
        &state,
        &started.csrf_state,
        &started.nonce,
        Some(&started.cookie),
    )
    .await;
    assert_signed_in(&resp);
    assert_eq!(location(&resp), TEST_UI_ORIGIN);

    // No cookie (the victim of a forwarded callback link): refused, no session.
    let started = start_login(&state, None, None).await;
    let resp = finish_login(&state, &started.csrf_state, &started.nonce, None).await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    assert!(set_cookies(&resp)
        .iter()
        .all(|c| !c.starts_with("session=")));
    assert!(body_text(resp).await.contains("different browser"));
    // The state was consumed by the failed attempt.
    let resp = finish_login(
        &state,
        &started.csrf_state,
        &started.nonce,
        Some(&started.cookie),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    assert!(body_text(resp).await.contains("invalid OAuth state"));

    // Another browser's cookie: refused.
    let attacker = start_login(&state, None, None).await;
    let victim = start_login(&state, None, None).await;
    let resp = finish_login(
        &state,
        &attacker.csrf_state,
        &attacker.nonce,
        Some(&victim.cookie),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

    // A malformed cookie value is treated as absent.
    let started = start_login(&state, None, Some("session-login=short")).await;
    assert_ne!(started.cookie, "session-login=short");
    let resp = finish_login(
        &state,
        &started.csrf_state,
        &started.nonce,
        Some("session-login=short"),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
#[serial]
async fn a_second_tab_does_not_break_the_first_login() {
    let pool = get_test_pool().await;
    let state = oauth_state(&pool).await;
    let first = start_login(&state, None, None).await;
    // The second tab sends the cookie the first one set and keeps it, so
    // whichever tab finishes first completes.
    let second = start_login(&state, None, Some(&first.cookie)).await;
    assert_eq!(second.cookie, first.cookie);
    assert_ne!(second.csrf_state, first.csrf_state);

    let resp = finish_login(&state, &first.csrf_state, &first.nonce, Some(&first.cookie)).await;
    assert_signed_in(&resp);
    // That success cleared the cookie; the other tab's callback, arriving
    // without it, is refused (the browser is already signed in).
    let resp = finish_login(&state, &second.csrf_state, &second.nonce, None).await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
#[serial]
async fn rows_from_before_the_binding_are_accepted_for_their_ttl_only() {
    let pool = get_test_pool().await;
    let state = oauth_state(&pool).await;
    let insert = |csrf: String, age: Duration| {
        let pool = pool.clone();
        async move {
            sqlx::query(
                "INSERT INTO oauth_requests \
                   (pkce_challenge, pkce_verifier, csrf_state, return_to, nonce, created_at) \
                 VALUES ('c', 'v', $1, NULL, NULL, $2)",
            )
            .bind(csrf)
            .bind(Utc::now() - age)
            .execute(&pool)
            .await
            .unwrap();
        }
    };
    let fresh = unique("legacy");
    insert(fresh.clone(), Duration::minutes(1)).await;
    assert_signed_in(&finish_login(&state, &fresh, "no-nonce", None).await);

    let stale = unique("legacy");
    insert(stale.clone(), Duration::minutes(11)).await;
    let resp = finish_login(&state, &stale, "no-nonce", None).await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
#[serial]
async fn return_targets_survive_the_bound_login() {
    let pool = get_test_pool().await;
    let state = oauth_state(&pool).await;
    let cases = [
        (None, TEST_UI_ORIGIN.to_string()),
        (
            Some("/meeting/abc".to_string()),
            format!("{TEST_UI_ORIGIN}/meeting/abc"),
        ),
        (
            Some("https://evil.example/x".to_string()),
            TEST_UI_ORIGIN.to_string(),
        ),
    ];
    for (return_to, expected) in cases {
        let started = start_login(&state, return_to.as_deref(), None).await;
        let resp = finish_login(
            &state,
            &started.csrf_state,
            &started.nonce,
            Some(&started.cookie),
        )
        .await;
        assert_signed_in(&resp);
        assert_eq!(location(&resp), expected, "{return_to:?}");
    }
}

/// Fail closed: with no JWKS to verify against, the callback refuses
/// instead of reading the ID token unverified.
#[tokio::test]
#[serial]
async fn callback_without_jwks_never_signs_in() {
    let pool = get_test_pool().await;
    let mut state = oauth_state(&pool).await;
    state.jwks_cache = None;
    assert_refused_with(sign_in(&state).await, "OAuth is misconfigured").await;
}

/// An unsigned ID token is refused even though everything else is valid.
/// `alg: none` is not an algorithm `jsonwebtoken` knows, so it is rejected
/// while decoding the header, before any key is looked up.
#[tokio::test]
#[serial]
async fn unsigned_id_token_is_refused() {
    let pool = get_test_pool().await;
    let idp = MockIdp::start("https://issuer.example").await;
    idp.set_claims(serde_json::json!({
        "sub": unique("mallory"),
        "email": "mallory@example.com",
        "email_verified": true,
    }));
    idp.set_unsigned(true);
    let state = idp.state(&pool, "google");
    assert_refused_with(sign_in(&state).await, "Invalid JWT header").await;
}

/// The ID token's `iss` must be the configured issuer.
#[tokio::test]
#[serial]
async fn id_token_from_another_issuer_is_refused() {
    let pool = get_test_pool().await;
    let idp = MockIdp::start("https://issuer.example").await;
    idp.set_claims(serde_json::json!({
        "iss": "https://evil.example",
        "sub": unique("mallory"),
        "email": "mallory@example.com",
        "email_verified": true,
    }));
    let state = idp.state(&pool, "google");
    assert_refused_with(sign_in(&state).await, "InvalidIssuer").await;
}

/// An ID token without `sub` has no stable identity to link: refused.
#[tokio::test]
#[serial]
async fn id_token_without_sub_is_refused() {
    let pool = get_test_pool().await;
    let idp = MockIdp::start("https://issuer.example").await;
    idp.set_claims(serde_json::json!({
        "email": "nosub@example.com",
        "email_verified": true,
    }));
    let state = idp.state(&pool, "google");
    assert_refused_with(sign_in(&state).await, "missing field `sub`").await;
}
