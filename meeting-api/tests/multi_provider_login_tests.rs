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

//! Several OIDC providers side by side: choosing one at `/login`, the
//! callback sticking to the one the login started with, one account reached
//! from two providers, and refusals sent to the app's refused-sign-in page.
//! Run against Postgres or SQLite via `DATABASE_URL`.

mod mock_oidc;
mod test_helpers;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use meeting_api::config::OAuthConfig;
use meeting_api::db::DbPool;
use mock_oidc::*;
use serde_json::{json, Value};
use serial_test::serial;
use test_helpers::{build_state, get_test_pool, TEST_UI_ORIGIN};

const B_ISSUER: &str = "https://issuer-b.example";

fn uniq() -> String {
    format!(
        "{:x}",
        chrono::Utc::now().timestamp_nanos_opt().unwrap() as u64
    )
}

/// Provider `name` at `idp`, with an authorization endpoint of its own so
/// the redirect shows which one `/login` picked.
fn provider(idp: &MockIdp, name: &str) -> OAuthConfig {
    let mut config = idp.oauth_config(name);
    config.auth_url = format!("{}/authorize", idp.base_url);
    config.display_name = format!("{name} display");
    config
}

/// Google-style provider `a` first, provider `b` second.
async fn two_providers(pool: &DbPool) -> (MockIdp, MockIdp, meeting_api::state::AppState) {
    let a = MockIdp::start(GOOGLE_ISSUER).await;
    let b = MockIdp::start(B_ISSUER).await;
    let state = state_with_providers(pool, vec![provider(&a, "a"), provider(&b, "b")], None);
    (a, b, state)
}

async fn get(state: &meeting_api::state::AppState, uri: &str) -> axum::response::Response {
    send(state, Request::get(uri).body(Body::empty()).unwrap()).await
}

async fn identity_rows(pool: &DbPool, user_id: &str) -> Vec<(String, String)> {
    sqlx::query_as("SELECT provider, issuer FROM identities WHERE user_id = $1 ORDER BY provider")
        .bind(user_id)
        .fetch_all(pool)
        .await
        .unwrap()
}

#[tokio::test]
#[serial]
async fn the_provider_list_is_public_and_in_configured_order() {
    let pool = get_test_pool().await;
    let (_a, _b, state) = two_providers(&pool).await;

    let resp = get(&state, "/login/providers").await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        resp.headers()["cache-control"].to_str().unwrap(),
        "public, max-age=300"
    );
    let body: Value = serde_json::from_str(&body_text(resp).await).unwrap();
    assert_eq!(
        body,
        json!({
            "providers": [
                {"name": "a", "display_name": "a display", "kind": "google"},
                {"name": "b", "display_name": "b display", "kind": "oidc"},
            ],
            "email_login": false,
        })
    );

    // OAuth off: an empty list, not an error.
    let resp = get(&build_state(pool.clone()), "/login/providers").await;
    assert_eq!(resp.status(), StatusCode::OK);
    let body: Value = serde_json::from_str(&body_text(resp).await).unwrap();
    assert_eq!(body, json!({"providers": [], "email_login": false}));
}

#[tokio::test]
#[serial]
async fn login_goes_to_the_chosen_provider_or_the_first() {
    let pool = get_test_pool().await;
    let (a, b, state) = two_providers(&pool).await;

    let resp = get(&state, "/login?provider=b").await;
    assert!(location(&resp).starts_with(&format!("{}/authorize?", b.base_url)));
    // Existing links without `provider` keep working.
    let resp = get(&state, "/login?returnTo=%2Fmeeting%2F1").await;
    assert!(location(&resp).starts_with(&format!("{}/authorize?", a.base_url)));
}

#[tokio::test]
#[serial]
async fn an_unknown_provider_is_a_typed_400() {
    let pool = get_test_pool().await;
    let (_a, _b, state) = two_providers(&pool).await;

    let resp = get(&state, "/login?provider=nope").await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    assert!(set_cookies(&resp).is_empty(), "no login cookie");
    let body = body_text(resp).await;
    assert!(body.contains("UNKNOWN_PROVIDER"), "{body}");
}

/// Google keeps `prompt=select_account`; other providers send no prompt
/// unless configured.
#[tokio::test]
#[serial]
async fn the_prompt_is_per_provider() {
    let pool = get_test_pool().await;
    let a = MockIdp::start(GOOGLE_ISSUER).await;
    let b = MockIdp::start(B_ISSUER).await;
    let mut google = provider(&a, "a");
    google.prompt = Some("select_account".to_string());
    let state = state_with_providers(&pool, vec![google, provider(&b, "b")], None);

    let to_a = location(&get(&state, "/login?provider=a").await);
    assert!(to_a.contains("&prompt=select_account"), "{to_a}");
    let to_b = location(&get(&state, "/login?provider=b").await);
    assert!(!to_b.contains("prompt="), "{to_b}");
}

/// The callback verifies against the provider stored with the state, and a
/// `provider` in the callback's own query changes nothing.
#[tokio::test]
#[serial]
async fn the_callback_uses_the_provider_the_login_started_with() {
    let pool = get_test_pool().await;
    let (_a, b, state) = two_providers(&pool).await;
    let u = uniq();
    let email = format!("bea-{u}@example.com");
    b.set_claims(json!({"sub": format!("b-{u}"), "email": email, "email_verified": true}));

    let started = start_login_with(&state, Some("b"), None, None).await;
    let resp = finish_login_with(
        &state,
        &started.csrf_state,
        &started.nonce,
        Some(&started.cookie),
        &[("provider", "a")],
        &[],
    )
    .await;
    assert_eq!(session_sub(&resp), email);
    assert_eq!(
        identity_rows(&pool, &email).await,
        vec![("b".to_string(), B_ISSUER.to_string())]
    );
}

/// RFC 9207: an `iss` in the authorization response must be the issuer the
/// login was sent to.
#[tokio::test]
#[serial]
async fn an_iss_naming_another_issuer_is_refused() {
    let pool = get_test_pool().await;
    let (_a, b, state) = two_providers(&pool).await;
    let u = uniq();
    b.set_claims(json!({
        "sub": format!("b-{u}"),
        "email": format!("iss-{u}@example.com"),
        "email_verified": true,
    }));

    let started = start_login_with(&state, Some("b"), None, None).await;
    let resp = finish_login_with(
        &state,
        &started.csrf_state,
        &started.nonce,
        Some(&started.cookie),
        &[("iss", GOOGLE_ISSUER)],
        &[],
    )
    .await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    assert_eq!(session_jwt(&resp), None);

    let started = start_login_with(&state, Some("b"), None, None).await;
    let resp = finish_login_with(
        &state,
        &started.csrf_state,
        &started.nonce,
        Some(&started.cookie),
        &[("iss", B_ISSUER)],
        &[],
    )
    .await;
    assert!(session_jwt(&resp).is_some(), "{}", resp.status());
}

/// A login started before the deploy that added the column has no stored
/// provider: it finishes with the first one. One naming a provider that has
/// since been removed fails with a 400, not a 500.
#[tokio::test]
#[serial]
async fn logins_in_flight_across_a_deploy_finish_or_fail_cleanly() {
    let pool = get_test_pool().await;
    let (a, _b, state) = two_providers(&pool).await;
    let u = uniq();
    let email = format!("old-{u}@gmail.com");
    a.set_claims(json!({"sub": format!("a-{u}"), "email": email, "email_verified": true}));

    let started = start_login(&state, None, None).await;
    sqlx::query("UPDATE oauth_requests SET provider = NULL WHERE csrf_state = $1")
        .bind(&started.csrf_state)
        .execute(&pool)
        .await
        .unwrap();
    let resp = finish_login(
        &state,
        &started.csrf_state,
        &started.nonce,
        Some(&started.cookie),
    )
    .await;
    assert_eq!(session_sub(&resp), email);

    let started = start_login(&state, None, None).await;
    sqlx::query("UPDATE oauth_requests SET provider = 'retired' WHERE csrf_state = $1")
        .bind(&started.csrf_state)
        .execute(&pool)
        .await
        .unwrap();
    let resp = finish_login(
        &state,
        &started.csrf_state,
        &started.nonce,
        Some(&started.cookie),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    assert_eq!(session_jwt(&resp), None);
}

/// The owner's scenario, on a company domain the way the docs recommend:
/// Google Workspace (an `hd` claim) for `acme.example`, and a second
/// provider asserting the same verified address. By default the second
/// provider may not claim the account. Listing `acme.example` as its
/// domain makes the two one person, in either order. Without
/// `email_verified` the second provider is refused even when listed.
#[tokio::test]
#[serial]
async fn a_second_provider_links_only_for_its_listed_domains() {
    let pool = get_test_pool().await;
    let a = MockIdp::start(GOOGLE_ISSUER).await;
    let b = MockIdp::start(B_ISSUER).await;
    let u = uniq();
    let workspace = |sub: String, email: &str| json!({"sub": sub, "email": email, "email_verified": true, "hd": "acme.example"});

    // Default: nothing listed for B.
    let state = state_with_providers(&pool, vec![provider(&a, "a"), provider(&b, "b")], None);
    let email = format!("owner-{u}@acme.example");
    a.set_claims(workspace(format!("a1-{u}"), &email));
    assert_eq!(session_sub(&sign_in_with(&state, "a").await), email);
    b.set_claims(json!({"sub": format!("b1-{u}"), "email": email, "email_verified": true}));
    let resp = sign_in_with(&state, "b").await;
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    assert_eq!(session_jwt(&resp), None);
    assert!(body_text(resp).await.contains("ACCOUNT_EXISTS_UNLINKED"));
    assert_eq!(identity_rows(&pool, &email).await.len(), 1);

    // B listed for acme.example: the same login now links. Google first, then B.
    let mut listed = provider(&b, "b");
    listed.authoritative_domains = vec!["acme.example".to_string()];
    let state = state_with_providers(&pool, vec![provider(&a, "a"), listed], None);
    assert_eq!(session_sub(&sign_in_with(&state, "b").await), email);
    assert_eq!(
        identity_rows(&pool, &email).await,
        vec![
            ("a".to_string(), GOOGLE_ISSUER.to_string()),
            ("b".to_string(), B_ISSUER.to_string()),
        ]
    );

    // B first, creating the account, then Google Workspace links to it.
    let other = format!("second-{u}@acme.example");
    b.set_claims(json!({"sub": format!("b2-{u}"), "email": other, "email_verified": true}));
    assert_eq!(session_sub(&sign_in_with(&state, "b").await), other);
    a.set_claims(workspace(format!("a2-{u}"), &other));
    assert_eq!(session_sub(&sign_in_with(&state, "a").await), other);
    assert_eq!(identity_rows(&pool, &other).await.len(), 2);

    // A new B account on the first address, without `email_verified`.
    b.set_claims(json!({"sub": format!("b3-{u}"), "email": email}));
    let resp = sign_in_with(&state, "b").await;
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    assert_eq!(session_jwt(&resp), None);
    assert!(body_text(resp).await.contains("EMAIL_NOT_VERIFIED"));
    assert_eq!(identity_rows(&pool, &email).await.len(), 2);
}

/// A browser following a stale link with an unknown provider gets the
/// app's plain login page, not JSON. A script still gets the typed 400.
#[tokio::test]
#[serial]
async fn an_unknown_provider_in_a_browser_goes_to_the_login_page() {
    let pool = get_test_pool().await;
    let (_a, _b, state) = two_providers(&pool).await;

    let req = Request::get("/login?provider=nope")
        .header("accept", "text/html")
        .header("host", "evil.example")
        .body(Body::empty())
        .unwrap();
    let resp = send(&state, req).await;
    assert_eq!(resp.status(), StatusCode::SEE_OTHER);
    assert_eq!(location(&resp), format!("{TEST_UI_ORIGIN}/login"));
    assert!(set_cookies(&resp).is_empty(), "no login cookie");
}

/// `/login/providers` is `Cache-Control: public`; with CORS a shared cache
/// must key it by `Origin`, or one site's allowed-origin header is served
/// to another.
#[tokio::test]
#[serial]
async fn the_provider_list_varies_by_origin_under_cors() {
    let pool = get_test_pool().await;
    let (_a, _b, state) = two_providers(&pool).await;
    for origins in [vec![TEST_UI_ORIGIN.to_string()], Vec::new()] {
        let app = meeting_api::routes::router()
            .layer(meeting_api::routes::cors_layer(&origins))
            .with_state(state.clone());
        let req = Request::get("/login/providers")
            .header("origin", TEST_UI_ORIGIN)
            .body(Body::empty())
            .unwrap();
        let resp = tower::ServiceExt::oneshot(app, req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let vary: Vec<String> = resp
            .headers()
            .get_all("vary")
            .iter()
            .flat_map(|v| {
                v.to_str()
                    .unwrap()
                    .split(',')
                    .map(|p| p.trim().to_ascii_lowercase())
            })
            .collect();
        assert!(vary.iter().any(|v| v == "origin"), "{origins:?}: {vary:?}");
    }
}

/// A refused login in a browser lands on the app's refused-sign-in page with the
/// code and the provider, on the origin the login would have returned to.
/// Nothing from the request or the ID token is in the URL.
#[tokio::test]
#[serial]
async fn a_refused_browser_login_goes_back_to_the_login_page() {
    let pool = get_test_pool().await;
    let a = MockIdp::start(GOOGLE_ISSUER).await;
    let b = MockIdp::start(B_ISSUER).await;
    let mut b_config = provider(&b, "b");
    b_config.allowed_redirect_urls = vec!["http://other.example:8080".to_string()];
    let mut a_config = provider(&a, "a");
    a_config.allowed_redirect_urls = b_config.allowed_redirect_urls.clone();
    let state = state_with_providers(&pool, vec![a_config, b_config], None);
    let u = uniq();
    b.set_claims(json!({"sub": format!("b-{u}"), "email": format!("nv-{u}@example.com")}));
    let browser = [
        ("accept", "text/html,application/xhtml+xml"),
        ("host", "evil.example"),
    ];

    for (return_to, origin) in [
        (None, TEST_UI_ORIGIN),
        (Some("/meeting/1"), TEST_UI_ORIGIN),
        (
            Some("http://other.example:8080/meeting/1"),
            "http://other.example:8080",
        ),
    ] {
        let started = start_login_with(&state, Some("b"), return_to, None).await;
        let resp = finish_login_with(
            &state,
            &started.csrf_state,
            &started.nonce,
            Some(&started.cookie),
            &[],
            &browser,
        )
        .await;
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);
        assert_eq!(session_jwt(&resp), None);
        assert_eq!(
            location(&resp),
            format!("{origin}/login/refused?error=EMAIL_NOT_VERIFIED&provider=b")
        );
    }

    // The same refusal for a script keeps its JSON 403.
    let started = start_login_with(&state, Some("b"), None, None).await;
    let resp = finish_login(
        &state,
        &started.csrf_state,
        &started.nonce,
        Some(&started.cookie),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
}

/// A server error in a browser is not dressed up as a refusal.
#[tokio::test]
#[serial]
async fn a_server_error_in_a_browser_is_not_redirected() {
    let pool = get_test_pool().await;
    let (_a, b, state) = two_providers(&pool).await;
    b.set_unsigned(true);

    let started = start_login_with(&state, Some("b"), None, None).await;
    let resp = finish_login_with(
        &state,
        &started.csrf_state,
        &started.nonce,
        Some(&started.cookie),
        &[],
        &[("accept", "text/html")],
    )
    .await;
    assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
}

async fn forget_unstamped_legacy_users(pool: &DbPool) {
    sqlx::query("DELETE FROM users WHERE legacy_issuer IS NULL AND legacy_until IS NOT NULL")
        .execute(pool)
        .await
        .unwrap();
}

async fn insert_unstamped_user(pool: &DbPool, email: &str) {
    sqlx::query("INSERT INTO users (email, name, legacy_until) VALUES ($1, 'Legacy', $2)")
        .bind(email)
        .bind(chrono::Utc::now() + chrono::Duration::days(180))
        .execute(pool)
        .await
        .unwrap();
}

async fn legacy_issuer(pool: &DbPool, email: &str) -> Option<String> {
    sqlx::query_scalar("SELECT legacy_issuer FROM users WHERE email = $1")
        .bind(email)
        .fetch_one(pool)
        .await
        .unwrap()
}

/// With several providers, pre-identity accounts are bound only to an
/// explicit `OAUTH_LEGACY_ISSUER`. Unset while such accounts wait, startup
/// fails instead of letting their window lapse; `none` says "don't".
#[tokio::test]
#[serial]
async fn several_providers_need_an_explicit_legacy_issuer() {
    let pool = get_test_pool().await;
    forget_unstamped_legacy_users(&pool).await;
    let a = MockIdp::start(GOOGLE_ISSUER).await;
    let b = MockIdp::start(B_ISSUER).await;
    let both = || vec![provider(&a, "a"), provider(&b, "b")];
    let stamp = |setting: Option<&str>| {
        let providers =
            meeting_api::config::OAuthProviders::new(both(), setting.map(str::to_string)).unwrap();
        let pool = pool.clone();
        async move { meeting_api::identity::stamp_legacy_accounts(&pool, &providers).await }
    };

    // Nothing waiting: unset is fine.
    assert_eq!(stamp(None).await.unwrap(), 0);

    let u = uniq();
    let legacy = format!("leg-{u}@example.com");
    insert_unstamped_user(&pool, &legacy).await;

    let err = stamp(None).await.unwrap_err().to_string();
    assert!(err.contains("OAUTH_LEGACY_ISSUER"), "{err}");
    assert_eq!(legacy_issuer(&pool, &legacy).await, None);

    assert_eq!(stamp(Some("none")).await.unwrap(), 0);
    assert_eq!(legacy_issuer(&pool, &legacy).await, None);
    let (_, until): (Option<String>, bool) = sqlx::query_as(
        "SELECT legacy_issuer, legacy_until IS NOT NULL FROM users WHERE email = $1",
    )
    .bind(&legacy)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(until, "none clears nothing");

    stamp(Some(B_ISSUER)).await.unwrap();
    assert_eq!(
        legacy_issuer(&pool, &legacy).await.as_deref(),
        Some(B_ISSUER)
    );
}
