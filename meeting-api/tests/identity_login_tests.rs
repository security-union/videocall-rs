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

//! Who a browser login signs in as.
//!
//! The `identities` table maps an issuer's `(provider, sub)` to a user id.
//! A known pair signs in as its user. An unknown pair needs a verified
//! email; it links to an existing account only when the issuer is
//! authoritative for that address (Google: `@gmail.com` or a Workspace `hd`;
//! other issuers: a verified address on one of their listed domains), and is
//! refused rather than merged when it isn't. The user id stays the email, so
//! sessions, devices and meeting ownership keep working. Run against Postgres or SQLite via `DATABASE_URL`.

mod mock_oidc;
mod test_helpers;

use axum::http::StatusCode;
use meeting_api::db::DbPool;
use mock_oidc::*;
use serde_json::json;
use serial_test::serial;
use test_helpers::get_test_pool;

const OTHER_ISSUER: &str = "https://issuer.example";

/// A lowercase token unique to this run, for subjects and addresses.
fn uniq() -> String {
    format!(
        "{:x}",
        chrono::Utc::now().timestamp_nanos_opt().unwrap() as u64
    )
}

async fn identity_user(pool: &DbPool, provider: &str, subject: &str) -> Option<String> {
    sqlx::query_scalar("SELECT user_id FROM identities WHERE provider = $1 AND subject = $2")
        .bind(provider)
        .bind(subject)
        .fetch_optional(pool)
        .await
        .unwrap()
}

async fn user_exists(pool: &DbPool, email: &str) -> bool {
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM users WHERE email = $1")
        .bind(email)
        .fetch_one(pool)
        .await
        .unwrap();
    count > 0
}

async fn insert_user(pool: &DbPool, email: &str) {
    sqlx::query("INSERT INTO users (email, name) VALUES ($1, 'Existing')")
        .bind(email)
        .execute(pool)
        .await
        .unwrap();
}

/// `now + days` as the timestamp `users.legacy_until` holds.
fn in_days(days: i64) -> chrono::DateTime<chrono::Utc> {
    chrono::Utc::now() + chrono::Duration::days(days)
}

/// A `users` row as the identities migration leaves it.
async fn insert_legacy_user(
    pool: &DbPool,
    email: &str,
    issuer: Option<&str>,
    until: chrono::DateTime<chrono::Utc>,
) {
    sqlx::query(
        "INSERT INTO users (email, name, legacy_issuer, legacy_until) \
         VALUES ($1, 'Legacy', $2, $3)",
    )
    .bind(email)
    .bind(issuer)
    .bind(until)
    .execute(pool)
    .await
    .unwrap();
}

/// Drop the unstamped legacy rows earlier runs left behind, so the startup
/// stamp tests see only their own.
async fn forget_unstamped_legacy_users(pool: &DbPool) {
    sqlx::query("DELETE FROM users WHERE legacy_issuer IS NULL AND legacy_until IS NOT NULL")
        .execute(pool)
        .await
        .unwrap();
}

/// `(legacy_issuer, legacy_until IS NOT NULL)` of a user.
async fn legacy_marker(pool: &DbPool, email: &str) -> (Option<String>, bool) {
    let (issuer, marked): (Option<String>, bool) = sqlx::query_as(
        "SELECT legacy_issuer, legacy_until IS NOT NULL FROM users WHERE email = $1",
    )
    .bind(email)
    .fetch_one(pool)
    .await
    .unwrap();
    (issuer, marked)
}

async fn assert_refused(resp: axum::response::Response, code: &str) {
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    assert_eq!(session_jwt(&resp), None, "no session on a refused login");
    let body = body_text(resp).await;
    assert!(body.contains(code), "{code} in {body}");
}

#[tokio::test]
#[serial]
async fn first_login_creates_the_user_and_its_identity_with_a_normalised_email() {
    let pool = get_test_pool().await;
    let idp = MockIdp::start(OTHER_ISSUER).await;
    let u = uniq();
    let sub = format!("okta-{u}");
    idp.set_claims(json!({
        "sub": sub,
        "email": format!("  Bob.Smith-{u}@Example.COM "),
        "email_verified": true,
        "name": "Bob Smith",
    }));
    let state = idp.state(&pool, "okta");

    let resp = sign_in(&state).await;
    assert!(resp.status().is_redirection(), "{}", resp.status());
    let expected = format!("bob.smith-{u}@example.com");
    assert_eq!(session_sub(&resp), expected);
    assert_eq!(
        identity_user(&pool, "okta", &sub).await,
        Some(expected.clone())
    );
    assert!(user_exists(&pool, &expected).await);
}

#[tokio::test]
#[serial]
async fn a_known_identity_signs_in_as_its_user_whatever_email_it_now_asserts() {
    let pool = get_test_pool().await;
    let idp = MockIdp::start(OTHER_ISSUER).await;
    let u = uniq();
    let sub = format!("sub-{u}");
    let original = format!("original-{u}@example.com");
    idp.set_claims(json!({"sub": sub, "email": original, "email_verified": true}));
    let state = idp.state(&pool, "okta");
    assert_eq!(session_sub(&sign_in(&state).await), original);

    // The address at the IdP changes; the account does not.
    idp.set_claims(json!({
        "sub": sub,
        "email": format!("renamed-{u}@example.com"),
        "email_verified": true,
    }));
    assert_eq!(session_sub(&sign_in(&state).await), original);
}

#[tokio::test]
#[serial]
async fn an_unverified_email_is_refused_without_creating_anything() {
    let pool = get_test_pool().await;
    let idp = MockIdp::start(OTHER_ISSUER).await;
    let u = uniq();
    let sub = format!("sub-{u}");
    let email = format!("unverified-{u}@example.com");
    idp.set_claims(json!({"sub": sub, "email": email, "email_verified": false}));
    let state = idp.state(&pool, "okta");

    assert_refused(sign_in(&state).await, "EMAIL_NOT_VERIFIED").await;
    assert_eq!(identity_user(&pool, "okta", &sub).await, None);
    assert!(!user_exists(&pool, &email).await);

    // A string "false" means the same thing.
    idp.set_claims(json!({"sub": sub, "email": email, "email_verified": "false"}));
    assert_refused(sign_in(&state).await, "EMAIL_NOT_VERIFIED").await;
}

#[tokio::test]
#[serial]
async fn a_missing_email_verified_claim_is_refused_by_default() {
    let pool = get_test_pool().await;
    let idp = MockIdp::start(OTHER_ISSUER).await;
    let u = uniq();
    idp.set_claims(json!({"sub": format!("sub-{u}"), "email": format!("silent-{u}@example.com")}));
    let state = idp.state(&pool, "okta");
    assert_refused(sign_in(&state).await, "EMAIL_NOT_VERIFIED").await;
}

#[tokio::test]
#[serial]
async fn a_string_email_verified_claim_is_accepted() {
    let pool = get_test_pool().await;
    let idp = MockIdp::start(OTHER_ISSUER).await;
    let u = uniq();
    let email = format!("apple-style-{u}@example.com");
    idp.set_claims(json!({
        "sub": format!("sub-{u}"),
        "email": email,
        "email_verified": "true",
        "is_private_email": "false",
    }));
    let state = idp.state(&pool, "okta");
    assert_eq!(session_sub(&sign_in(&state).await), email);
}

/// Okta's org authorization server can leave `email_verified` out of the ID
/// token; UserInfo always carries it.
#[tokio::test]
#[serial]
async fn a_missing_email_verified_claim_is_read_from_userinfo() {
    let pool = get_test_pool().await;
    let idp = MockIdp::start(OTHER_ISSUER).await;
    let u = uniq();
    let sub = format!("sub-{u}");
    let email = format!("okta-org-{u}@example.com");
    idp.set_claims(json!({"sub": sub, "email": email}));
    idp.set_userinfo(Some(
        json!({"sub": sub, "email": email, "email_verified": true}),
    ));
    let mut oauth = idp.oauth_config("okta");
    oauth.userinfo_url = Some(idp.userinfo_url());
    let state = idp.state_with(&pool, oauth);

    assert_eq!(session_sub(&sign_in(&state).await), email);
    assert_eq!(idp.userinfo_calls(), 1);
}

#[tokio::test]
#[serial]
async fn userinfo_about_another_subject_is_not_trusted() {
    let pool = get_test_pool().await;
    let idp = MockIdp::start(OTHER_ISSUER).await;
    let u = uniq();
    let email = format!("mixup-{u}@example.com");
    idp.set_claims(json!({"sub": format!("sub-{u}"), "email": email}));
    idp.set_userinfo(Some(json!({
        "sub": format!("someone-else-{u}"),
        "email": email,
        "email_verified": true,
    })));
    let mut oauth = idp.oauth_config("okta");
    oauth.userinfo_url = Some(idp.userinfo_url());
    let state = idp.state_with(&pool, oauth);

    assert_refused(sign_in(&state).await, "USERINFO_SUBJECT_MISMATCH").await;
    assert_eq!(idp.userinfo_calls(), 1);
    assert!(!user_exists(&pool, &email).await);
}

#[tokio::test]
#[serial]
async fn assume_email_verified_accepts_a_missing_claim_but_never_false() {
    let pool = get_test_pool().await;
    let idp = MockIdp::start(OTHER_ISSUER).await;
    let u = uniq();
    let email = format!("entra-{u}@example.com");
    let mut oauth = idp.oauth_config("entra");
    oauth.assume_email_verified = true;
    let state = idp.state_with(&pool, oauth);

    idp.set_claims(json!({"sub": format!("sub-{u}"), "email": email}));
    assert_eq!(session_sub(&sign_in(&state).await), email);

    idp.set_claims(json!({
        "sub": format!("other-{u}"),
        "email": format!("entra-false-{u}@example.com"),
        "email_verified": false,
    }));
    assert_refused(sign_in(&state).await, "EMAIL_NOT_VERIFIED").await;
}

#[tokio::test]
#[serial]
async fn google_gmail_links_the_existing_account_and_keeps_its_id() {
    let pool = get_test_pool().await;
    let idp = MockIdp::start(GOOGLE_ISSUER).await;
    let u = uniq();
    let sub = format!("g-{u}");
    // Stored before identities existed, with its original casing.
    let existing = format!("Carol.{u}@Gmail.com");
    insert_user(&pool, &existing).await;
    idp.set_claims(json!({
        "sub": sub,
        "email": format!("carol.{u}@gmail.com"),
        "email_verified": true,
    }));
    let state = idp.state(&pool, "google");

    assert_eq!(session_sub(&sign_in(&state).await), existing);
    assert_eq!(identity_user(&pool, "google", &sub).await, Some(existing));
}

#[tokio::test]
#[serial]
async fn google_workspace_hd_links_the_existing_account() {
    let pool = get_test_pool().await;
    let idp = MockIdp::start(GOOGLE_ISSUER).await;
    let u = uniq();
    let existing = format!("erin-{u}@corp.example");
    insert_user(&pool, &existing).await;
    idp.set_claims(json!({
        "sub": format!("g-{u}"),
        "email": existing,
        "email_verified": true,
        "hd": "corp.example",
    }));
    let state = idp.state(&pool, "google");
    assert_eq!(session_sub(&sign_in(&state).await), existing);
}

/// A Google account can carry any verified address (say an Outlook one).
/// Google isn't authoritative for it, so it must not take over an account
/// created with that address after identities existed.
#[tokio::test]
#[serial]
async fn an_account_created_after_the_migration_is_not_grandfathered() {
    let pool = get_test_pool().await;
    let idp = MockIdp::start(GOOGLE_ISSUER).await;
    let u = uniq();
    let sub = format!("g-{u}");
    let existing = format!("dave-{u}@outlook.example");
    insert_user(&pool, &existing).await;
    idp.set_claims(json!({"sub": sub, "email": existing, "email_verified": true}));
    let state = idp.state(&pool, "google");

    assert_refused(sign_in(&state).await, "ACCOUNT_EXISTS_UNLINKED").await;
    assert_eq!(identity_user(&pool, "google", &sub).await, None);
}

/// Accounts that existed when the identities migration ran were all made by
/// the one configured issuer. Each may be linked by that issuer once, even
/// for an address it isn't authoritative for; after that the account is
/// like any other.
#[tokio::test]
#[serial]
async fn a_pre_existing_account_is_grandfathered_once_for_its_issuer() {
    let pool = get_test_pool().await;
    let idp = MockIdp::start(GOOGLE_ISSUER).await;
    let u = uniq();
    let sub = format!("g-{u}");
    let existing = format!("Hank-{u}@Outlook.example");
    insert_legacy_user(&pool, &existing, Some(GOOGLE_ISSUER), in_days(30)).await;
    idp.set_claims(json!({
        "sub": sub,
        "email": existing.to_lowercase(),
        "email_verified": true,
    }));
    let state = idp.state(&pool, "google");

    assert_eq!(session_sub(&sign_in(&state).await), existing);
    assert_eq!(
        identity_user(&pool, "google", &sub).await,
        Some(existing.clone())
    );
    assert_eq!(legacy_marker(&pool, &existing).await, (None, false));
    // The same subject keeps signing in.
    assert_eq!(session_sub(&sign_in(&state).await), existing);

    // Another Google account with the same address: the one-shot is spent.
    let other = format!("g2-{u}");
    idp.set_claims(json!({
        "sub": other,
        "email": existing.to_lowercase(),
        "email_verified": true,
    }));
    assert_refused(sign_in(&state).await, "ACCOUNT_EXISTS_UNLINKED").await;
    assert_eq!(identity_user(&pool, "google", &other).await, None);
}

#[tokio::test]
#[serial]
async fn an_expired_grandfather_window_is_refused() {
    let pool = get_test_pool().await;
    let idp = MockIdp::start(GOOGLE_ISSUER).await;
    let u = uniq();
    let existing = format!("ivy-{u}@outlook.example");
    insert_legacy_user(&pool, &existing, Some(GOOGLE_ISSUER), in_days(-1)).await;
    idp.set_claims(json!({"sub": format!("g-{u}"), "email": existing, "email_verified": true}));
    let state = idp.state(&pool, "google");
    assert_refused(sign_in(&state).await, "ACCOUNT_EXISTS_UNLINKED").await;
}

#[tokio::test]
#[serial]
async fn grandfathering_is_bound_to_the_issuer_that_made_the_account() {
    let pool = get_test_pool().await;
    let idp = MockIdp::start(GOOGLE_ISSUER).await;
    let u = uniq();
    let existing = format!("jack-{u}@outlook.example");
    insert_legacy_user(&pool, &existing, Some("https://okta.example"), in_days(30)).await;
    idp.set_claims(json!({"sub": format!("g-{u}"), "email": existing, "email_verified": true}));
    let state = idp.state(&pool, "google");
    assert_refused(sign_in(&state).await, "ACCOUNT_EXISTS_UNLINKED").await;
    // Not consumed by the refusal.
    assert_eq!(
        legacy_marker(&pool, &existing).await,
        (Some("https://okta.example".to_string()), true)
    );
}

/// The assume flag never vouches for an address enough to link, not even a
/// grandfathered one: Entra's `email` is not verified.
#[tokio::test]
#[serial]
async fn assume_email_verified_never_links_an_existing_account() {
    let pool = get_test_pool().await;
    let idp = MockIdp::start(OTHER_ISSUER).await;
    let u = uniq();
    let existing = format!("kim-{u}@example.com");
    insert_user(&pool, &existing).await;
    let marked = format!("lee-{u}@example.com");
    insert_legacy_user(&pool, &marked, Some(OTHER_ISSUER), in_days(30)).await;
    let mut oauth = idp.oauth_config("entra");
    oauth.assume_email_verified = true;
    let state = idp.state_with(&pool, oauth);

    idp.set_claims(json!({"sub": format!("e-{u}"), "email": existing}));
    assert_refused(sign_in(&state).await, "ACCOUNT_EXISTS_UNLINKED").await;
    idp.set_claims(json!({"sub": format!("e2-{u}"), "email": marked}));
    assert_refused(sign_in(&state).await, "ACCOUNT_EXISTS_UNLINKED").await;
}

/// Startup binds every pre-existing account to the issuer configured at the
/// time, once: a later issuer change does not rebind them.
#[tokio::test]
#[serial]
async fn legacy_accounts_are_stamped_with_the_configured_issuer_once() {
    let pool = get_test_pool().await;
    forget_unstamped_legacy_users(&pool).await;
    let u = uniq();
    let legacy = format!("mo-{u}@example.com");
    insert_legacy_user(&pool, &legacy, None, in_days(180)).await;
    let fresh = format!("ned-{u}@example.com");
    insert_user(&pool, &fresh).await;

    meeting_api::db::identities::stamp_legacy_issuer(&pool, "https://first.example")
        .await
        .unwrap();
    meeting_api::db::identities::stamp_legacy_issuer(&pool, "https://second.example")
        .await
        .unwrap();
    assert_eq!(
        legacy_marker(&pool, &legacy).await,
        (Some("https://first.example".to_string()), true)
    );
    assert_eq!(legacy_marker(&pool, &fresh).await, (None, false));
}

#[tokio::test]
#[serial]
async fn google_non_authoritative_address_creates_a_new_account_when_free() {
    let pool = get_test_pool().await;
    let idp = MockIdp::start(GOOGLE_ISSUER).await;
    let u = uniq();
    let sub = format!("g-{u}");
    let email = format!("frank-{u}@outlook.example");
    idp.set_claims(json!({"sub": sub, "email": email, "email_verified": true}));
    let state = idp.state(&pool, "google");

    assert_eq!(session_sub(&sign_in(&state).await), email);
    assert_eq!(identity_user(&pool, "google", &sub).await, Some(email));
}

/// Another issuer links an existing account only for a domain it is listed
/// as authoritative for; by default it is refused.
#[tokio::test]
#[serial]
async fn another_issuer_links_an_existing_account_only_for_its_listed_domains() {
    let pool = get_test_pool().await;
    let idp = MockIdp::start(OTHER_ISSUER).await;
    let u = uniq();
    let existing = format!("gina-{u}@example.com");
    insert_user(&pool, &existing).await;
    idp.set_claims(json!({
        "sub": format!("okta-{u}"),
        "email": existing.to_uppercase(),
        "email_verified": true,
    }));
    assert_refused(
        sign_in(&idp.state(&pool, "okta")).await,
        "ACCOUNT_EXISTS_UNLINKED",
    )
    .await;

    let mut oauth = idp.oauth_config("okta");
    oauth.authoritative_domains = vec!["example.com".to_string()];
    assert_eq!(
        session_sub(&sign_in(&idp.state_with(&pool, oauth)).await),
        existing
    );
}

#[tokio::test]
#[serial]
async fn the_idp_tokens_are_not_stored() {
    let pool = get_test_pool().await;
    let idp = MockIdp::start(OTHER_ISSUER).await;
    let u = uniq();
    let email = format!("tokens-{u}@example.com");
    idp.set_claims(json!({"sub": format!("sub-{u}"), "email": email, "email_verified": true}));
    let state = idp.state(&pool, "okta");
    assert_eq!(session_sub(&sign_in(&state).await), email);

    let (access, refresh): (Option<String>, Option<String>) =
        sqlx::query_as("SELECT access_token, refresh_token FROM users WHERE email = $1")
            .bind(&email)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!((access, refresh), (None, None));
}

/// Addresses a URL host parser would rewrite into a different domain are
/// refused, not normalised into an address the issuer never asserted.
#[tokio::test]
#[serial]
async fn addresses_a_host_parser_would_rewrite_are_refused() {
    let pool = get_test_pool().await;
    let idp = MockIdp::start(OTHER_ISSUER).await;
    let state = idp.state(&pool, "okta");
    let u = uniq();
    for (i, email) in [
        format!("pct-{u}@example%2ecom"),
        format!("wide-{u}@\u{ff47}\u{ff4d}\u{ff41}\u{ff49}\u{ff4c}.com"),
        format!("shy-{u}@gmai\u{ad}l.com"),
    ]
    .into_iter()
    .enumerate()
    {
        idp.set_claims(json!({"sub": format!("n{i}-{u}"), "email": email, "email_verified": true}));
        assert_refused(sign_in(&state).await, "EMAIL_INVALID").await;
    }
}

/// `OAUTH_ISSUER` changed while `OAUTH_PROVIDER_NAME` stayed: the new
/// issuer's subjects are new identities, never the old issuer's users.
#[tokio::test]
#[serial]
async fn an_identity_from_another_issuer_under_the_same_name_is_not_reused() {
    let pool = get_test_pool().await;
    let u = uniq();
    let sub = format!("shared-sub-{u}");
    let first = MockIdp::start("https://first-issuer.example").await;
    let first_email = format!("old-{u}@example.com");
    first.set_claims(json!({"sub": sub, "email": first_email, "email_verified": true}));
    assert_eq!(
        session_sub(&sign_in(&first.state(&pool, "sso")).await),
        first_email
    );

    let second = MockIdp::start("https://second-issuer.example").await;
    let second_email = format!("new-{u}@example.com");
    second.set_claims(json!({"sub": sub, "email": second_email, "email_verified": true}));
    assert_eq!(
        session_sub(&sign_in(&second.state(&pool, "sso")).await),
        second_email
    );
}

/// Two first logins of one subject at once: whichever creates the account,
/// both sign in as it (the loser must not be refused against its own account).
#[tokio::test]
#[serial]
async fn concurrent_first_logins_of_one_subject_share_its_account() {
    let pool = get_test_pool().await;
    let idp = MockIdp::start(GOOGLE_ISSUER).await;
    let u = uniq();
    let email = format!("race-{u}@outlook.example");
    idp.set_claims(json!({"sub": format!("g-{u}"), "email": email, "email_verified": true}));
    let state = idp.state(&pool, "google");
    let mut started = Vec::new();
    for _ in 0..8 {
        started.push(start_login(&state, None, None).await);
    }
    let logins = started.iter().map(|s| {
        let state = state.clone();
        async move { finish_login(&state, &s.csrf_state, &s.nonce, Some(&s.cookie)).await }
    });
    for resp in futures::future::join_all(logins).await {
        assert!(resp.status().is_redirection(), "{}", resp.status());
        assert_eq!(session_sub(&resp), email);
    }
}

/// The step the race above relies on: `link` with `create_user` never
/// attaches to an account it didn't create.
#[tokio::test]
#[serial]
async fn link_reports_an_account_that_appeared_and_writes_nothing() {
    use meeting_api::db::identities::{link, Attach, Linked, NewIdentity};
    let pool = get_test_pool().await;
    let u = uniq();
    let email = format!("appeared-{u}@example.com");
    insert_user(&pool, &email).await;
    let sub = format!("sub-{u}");
    let identity = NewIdentity {
        provider: "okta",
        issuer: OTHER_ISSUER,
        subject: &sub,
        user_id: &email,
        email: Some(&email),
        email_verified: Some(true),
        name: "Name",
    };
    let linked = link(&pool, &identity, Attach::CreateUser).await.unwrap();
    assert_eq!(linked, Linked::UserAppeared);
    assert_eq!(identity_user(&pool, "okta", &sub).await, None);
}

/// Two accounts that differ only by case, neither equal to the asserted or
/// normalised address: there is no telling which one is meant.
#[tokio::test]
#[serial]
async fn accounts_differing_only_by_case_are_refused() {
    let pool = get_test_pool().await;
    let idp = MockIdp::start(OTHER_ISSUER).await;
    let u = uniq();
    insert_user(&pool, &format!("Pat-{u}@Example.com")).await;
    insert_user(&pool, &format!("pAT-{u}@example.COM")).await;
    idp.set_claims(json!({
        "sub": format!("sub-{u}"),
        "email": format!("PAT-{u}@EXAMPLE.com"),
        "email_verified": true,
    }));
    let state = idp.state(&pool, "okta");
    assert_refused(sign_in(&state).await, "ACCOUNT_EXISTS_UNLINKED").await;
}

#[tokio::test]
#[serial]
async fn the_assume_flag_skips_userinfo_when_the_token_has_an_email() {
    let pool = get_test_pool().await;
    let idp = MockIdp::start(OTHER_ISSUER).await;
    let u = uniq();
    let email = format!("skip-{u}@example.com");
    idp.set_claims(json!({"sub": format!("sub-{u}"), "email": email}));
    let mut oauth = idp.oauth_config("entra");
    oauth.userinfo_url = Some(idp.userinfo_url());
    oauth.assume_email_verified = true;
    let state = idp.state_with(&pool, oauth);

    assert_eq!(session_sub(&sign_in(&state).await), email);
    assert_eq!(idp.userinfo_calls(), 0);
}

/// UserInfo asked only to learn `email_verified` is best effort: if it
/// fails, the claim is absent, and the login is refused as unverified
/// rather than failing with a server error.
#[tokio::test]
#[serial]
async fn a_failed_userinfo_call_counts_as_no_email_verified_claim() {
    let pool = get_test_pool().await;
    let idp = MockIdp::start(OTHER_ISSUER).await;
    let u = uniq();
    idp.set_claims(json!({"sub": format!("sub-{u}"), "email": format!("down-{u}@example.com")}));
    idp.set_userinfo(None); // 404
    let mut oauth = idp.oauth_config("okta");
    oauth.userinfo_url = Some(idp.userinfo_url());
    let state = idp.state_with(&pool, oauth);

    assert_refused(sign_in(&state).await, "EMAIL_NOT_VERIFIED").await;
    assert_eq!(idp.userinfo_calls(), 1);
}

/// The ID token has no email at all; the one UserInfo returns decides which
/// existing account is linked.
#[tokio::test]
#[serial]
async fn an_email_from_userinfo_decides_the_link() {
    let pool = get_test_pool().await;
    let idp = MockIdp::start(OTHER_ISSUER).await;
    let u = uniq();
    let sub = format!("sub-{u}");
    let existing = format!("Quinn-{u}@Example.com");
    insert_user(&pool, &existing).await;
    idp.set_claims(json!({"sub": sub}));
    idp.set_userinfo(Some(json!({
        "sub": sub,
        "email": existing.to_lowercase(),
        "email_verified": true,
    })));
    let mut oauth = idp.oauth_config("okta");
    oauth.userinfo_url = Some(idp.userinfo_url());
    oauth.authoritative_domains = vec!["example.com".to_string()];
    let state = idp.state_with(&pool, oauth);

    assert_eq!(session_sub(&sign_in(&state).await), existing);
    assert_eq!(idp.userinfo_calls(), 1);
}

#[tokio::test]
#[serial]
async fn google_accepts_both_of_its_issuer_forms() {
    let pool = get_test_pool().await;
    let idp = MockIdp::start(GOOGLE_ISSUER).await;
    let u = uniq();
    let email = format!("bare-iss-{u}@gmail.com");
    idp.set_claims(json!({
        "iss": "accounts.google.com",
        "sub": format!("g-{u}"),
        "email": email,
        "email_verified": true,
    }));
    let state = idp.state(&pool, "google");
    assert_eq!(session_sub(&sign_in(&state).await), email);
}

/// The migration ran more than a week before OAuth was first enabled. The
/// configured issuer then may not be the one those accounts used, so the
/// startup stamp leaves them unbound instead of guessing.
#[tokio::test]
#[serial]
async fn a_stale_migration_is_not_stamped() {
    let pool = get_test_pool().await;
    forget_unstamped_legacy_users(&pool).await;
    let u = uniq();
    let legacy = format!("old-{u}@example.com");
    insert_legacy_user(&pool, &legacy, None, in_days(100)).await;

    let stamped = meeting_api::db::identities::stamp_legacy_issuer(&pool, OTHER_ISSUER)
        .await
        .unwrap();
    assert_eq!(stamped, 0);
    assert_eq!(legacy_marker(&pool, &legacy).await, (None, true));
    forget_unstamped_legacy_users(&pool).await;
}

/// Google documents two `iss` forms. Flipping `OAUTH_ISSUER` between them
/// keeps the same identity row and the same grandfathering.
#[tokio::test]
#[serial]
async fn both_google_issuer_forms_are_stored_as_one() {
    let pool = get_test_pool().await;
    forget_unstamped_legacy_users(&pool).await;
    let idp = MockIdp::start(GOOGLE_ISSUER).await;
    let u = uniq();
    let existing = format!("ivy-{u}@outlook.example");
    insert_legacy_user(&pool, &existing, None, in_days(180)).await;
    meeting_api::db::identities::stamp_legacy_issuer(&pool, "accounts.google.com")
        .await
        .unwrap();
    assert_eq!(
        legacy_marker(&pool, &existing).await,
        (Some(GOOGLE_ISSUER.to_string()), true)
    );

    let sub = format!("g-{u}");
    idp.set_claims(json!({"sub": sub, "email": existing, "email_verified": true}));
    let mut bare = idp.oauth_config("google");
    bare.issuer = "accounts.google.com".to_string();
    assert_eq!(
        session_sub(&sign_in(&idp.state_with(&pool, bare)).await),
        existing
    );
    // Back to the URL form: the same identity, no second row.
    assert_eq!(
        session_sub(&sign_in(&idp.state(&pool, "google")).await),
        existing
    );
    let issuers: Vec<String> = sqlx::query_scalar(
        "SELECT issuer FROM identities WHERE provider = 'google' AND subject = $1",
    )
    .bind(&sub)
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(issuers, vec![GOOGLE_ISSUER.to_string()]);
}

/// A UserInfo endpoint that accepts the request and never answers is a
/// failed call: the login is refused as unverified instead of hanging.
#[tokio::test]
#[serial]
async fn a_stalled_userinfo_call_counts_as_a_failed_one() {
    let pool = get_test_pool().await;
    let idp = MockIdp::start(OTHER_ISSUER).await;
    let u = uniq();
    idp.set_claims(json!({"sub": format!("sub-{u}"), "email": format!("slow-{u}@example.com")}));
    idp.set_userinfo_stalls(true);
    let mut oauth = idp.oauth_config("okta");
    oauth.userinfo_url = Some(idp.userinfo_url());
    // The production client waits 15 s; the test needn't. Two seconds
    // leaves the token request (RSA signing in a debug build) room to finish.
    oauth.http = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(2))
        .build()
        .unwrap();
    let state = idp.state_with(&pool, oauth);

    let resp = tokio::time::timeout(std::time::Duration::from_secs(30), sign_in(&state))
        .await
        .expect("the login hung on a stalled UserInfo");
    assert_refused(resp, "EMAIL_NOT_VERIFIED").await;
    assert_eq!(idp.userinfo_calls(), 1);
}
