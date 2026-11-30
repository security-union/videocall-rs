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

//! `identities` and the `users` writes a browser login makes.
//!
//! Shared across the PostgreSQL and SQLite backends; see [`crate::db`].
//!
//! Every writer of `users.email` stores normalised ids (see
//! [`crate::identity::normalize_email`]) or an id that already existed. The
//! "write nothing if the account appeared" guarantee of [`link`] relies on
//! that: `ON CONFLICT (email)` only sees a concurrent insert of the same
//! string.

use crate::db::{begin_write_tx, Db, DbPool, SQL_NOW};

/// The user an issuer's subject already signs in as.
pub async fn find_user(
    pool: &DbPool,
    provider: &str,
    issuer: &str,
    subject: &str,
) -> Result<Option<String>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT user_id FROM identities WHERE provider = $1 AND issuer = $2 AND subject = $3",
    )
    .bind(provider)
    .bind(issuer)
    .bind(subject)
    .fetch_optional(pool)
    .await
}

/// Ids of the accounts whose email may equal `email` ignoring case.
///
/// The database narrows with `lower()`; callers must still compare with
/// ASCII-only folding, because SQLite's `lower()` folds ASCII only while
/// Postgres folds Unicode (the Kelvin sign `K` lowercases to `k` there).
pub async fn users_with_email(pool: &DbPool, email: &str) -> Result<Vec<String>, sqlx::Error> {
    sqlx::query_scalar("SELECT email FROM users WHERE lower(email) = lower($1)")
        .bind(email)
        .fetch_all(pool)
        .await
}

/// Record a returning login: the identity's latest assertion and the
/// user's name and login time.
pub async fn record_login(pool: &DbPool, identity: &NewIdentity<'_>) -> Result<(), sqlx::Error> {
    let mut tx = begin_write_tx(pool).await?;
    sqlx::query(&format!(
        "UPDATE identities SET email = $4, email_verified = $5, last_login = {SQL_NOW} \
         WHERE provider = $1 AND issuer = $2 AND subject = $3"
    ))
    .bind(identity.provider)
    .bind(identity.issuer)
    .bind(identity.subject)
    .bind(identity.email)
    .bind(identity.email_verified)
    .execute(&mut *tx)
    .await?;
    touch_user(&mut tx, identity.user_id, identity.name).await?;
    tx.commit().await
}

/// An issuer's subject and what it asserted, ready to store.
#[derive(Debug, Clone, Copy)]
pub struct NewIdentity<'a> {
    pub provider: &'a str,
    pub issuer: &'a str,
    pub subject: &'a str,
    /// The account this identity signs in as.
    pub user_id: &'a str,
    pub email: Option<&'a str>,
    pub email_verified: Option<bool>,
    pub name: &'a str,
}

/// How [`link`] attaches the identity to `user_id`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Attach<'a> {
    /// Insert the `users` row; it must not exist yet.
    CreateUser,
    /// The `users` row exists and the caller may claim it.
    Existing,
    /// The `users` row exists and may be claimed only through its
    /// grandfather marker: `legacy_issuer` equal to this issuer and
    /// `legacy_until` in the future. The marker is spent in the same
    /// transaction.
    Grandfathered { issuer: &'a str },
}

/// What [`link`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Linked {
    /// The identity now signs in as this user.
    User(String),
    /// [`Attach::CreateUser`], but an account with that id appeared in the
    /// meantime; nothing was written.
    UserAppeared,
    /// [`Attach::Grandfathered`], but the marker was absent, expired, for
    /// another issuer, or already spent; nothing was written.
    NotGrandfathered,
}

/// Store a new identity attached to `identity.user_id`.
///
/// When two first logins of the same subject race, the first identity
/// wins and both sign in as its user. Any link to an existing account
/// clears that account's grandfather marker: once it has an identity it is
/// an ordinary account.
pub async fn link(
    pool: &DbPool,
    identity: &NewIdentity<'_>,
    attach: Attach<'_>,
) -> Result<Linked, sqlx::Error> {
    let mut tx = begin_write_tx(pool).await?;
    match attach {
        Attach::CreateUser => {
            let inserted = sqlx::query(&format!(
                "INSERT INTO users (email, name, created_at, last_login) \
                 VALUES ($1, $2, {SQL_NOW}, {SQL_NOW}) ON CONFLICT (email) DO NOTHING"
            ))
            .bind(identity.user_id)
            .bind(identity.name)
            .execute(&mut *tx)
            .await?
            .rows_affected();
            if inserted == 0 {
                return Ok(Linked::UserAppeared);
            }
        }
        Attach::Existing => {
            clear_legacy_marker(&mut tx, identity.user_id).await?;
            touch_user(&mut tx, identity.user_id, identity.name).await?;
        }
        Attach::Grandfathered { issuer } => {
            let spent = sqlx::query(&format!(
                "UPDATE users SET legacy_issuer = NULL, legacy_until = NULL \
                 WHERE email = $1 AND legacy_issuer = $2 AND legacy_until > {SQL_NOW}"
            ))
            .bind(identity.user_id)
            .bind(issuer)
            .execute(&mut *tx)
            .await?
            .rows_affected();
            if spent != 1 {
                return Ok(Linked::NotGrandfathered);
            }
            touch_user(&mut tx, identity.user_id, identity.name).await?;
        }
    }
    sqlx::query(&format!(
        "INSERT INTO identities \
           (provider, issuer, subject, user_id, email, email_verified, created_at, last_login) \
         VALUES ($1, $2, $3, $4, $5, $6, {SQL_NOW}, {SQL_NOW}) \
         ON CONFLICT (provider, issuer, subject) DO NOTHING"
    ))
    .bind(identity.provider)
    .bind(identity.issuer)
    .bind(identity.subject)
    .bind(identity.user_id)
    .bind(identity.email)
    .bind(identity.email_verified)
    .execute(&mut *tx)
    .await?;
    let winner: String = sqlx::query_scalar(
        "SELECT user_id FROM identities WHERE provider = $1 AND issuer = $2 AND subject = $3",
    )
    .bind(identity.provider)
    .bind(identity.issuer)
    .bind(identity.subject)
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(Linked::User(winner))
}

/// How long after the identities migration the startup stamp still binds
/// unstamped accounts: the 180-day window minus this is the newest
/// `legacy_until` it refuses. Past a week the issuer configured now is a
/// guess about who made those accounts, not a fact.
const STAMP_GRACE_DAYS: i64 = 7;

/// Bind the accounts the identities migration marked to `issuer`, the one
/// configured now, in its canonical form. Only rows still unbound change,
/// so the first start after the migration decides and later issuer changes
/// don't rebind. Idempotent; run at every start with OAuth enabled.
///
/// Refuses, with a warning, when an unbound row's window was opened more
/// than [`STAMP_GRACE_DAYS`] ago: the migration ran on a deployment that
/// didn't start with OAuth on, and the issuer configured now may not be the
/// one those accounts came from. Returns the number of rows bound.
pub async fn stamp_legacy_issuer(pool: &DbPool, issuer: &str) -> Result<u64, sqlx::Error> {
    let issuer = crate::oauth::canonical_issuer(issuer);
    let cutoff = chrono::Utc::now() + chrono::Duration::days(180 - STAMP_GRACE_DAYS);
    let stale: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM users \
         WHERE legacy_issuer IS NULL AND legacy_until IS NOT NULL AND legacy_until < $1",
    )
    .bind(cutoff)
    .fetch_one(pool)
    .await?;
    if stale > 0 {
        tracing::warn!(
            accounts = stale,
            "not binding pre-existing accounts to {issuer}: the identities migration ran more \
             than {STAMP_GRACE_DAYS} days ago, so this may not be the issuer that made them. \
             They can't be grandfathered until an operator binds them by hand; see \
             'Before you deploy' in docs/OAUTH_HELM_CONFIGURATION.md"
        );
        return Ok(0);
    }
    Ok(sqlx::query(
        "UPDATE users SET legacy_issuer = $1 \
         WHERE legacy_issuer IS NULL AND legacy_until IS NOT NULL",
    )
    .bind(issuer)
    .execute(pool)
    .await?
    .rows_affected())
}

/// Accounts the migration marked that are not bound to an issuer yet and
/// whose window is still open.
pub async fn count_unbound_legacy(pool: &DbPool) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar(&format!(
        "SELECT COUNT(*) FROM users \
         WHERE legacy_issuer IS NULL AND legacy_until > {SQL_NOW}"
    ))
    .fetch_one(pool)
    .await
}

async fn clear_legacy_marker(
    tx: &mut sqlx::Transaction<'static, Db>,
    user_id: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE users SET legacy_issuer = NULL, legacy_until = NULL \
         WHERE email = $1 AND legacy_until IS NOT NULL",
    )
    .bind(user_id)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Update the account's name (when the issuer sent one) and login time.
/// The IdP's access and refresh tokens are never stored.
async fn touch_user(
    tx: &mut sqlx::Transaction<'static, Db>,
    user_id: &str,
    name: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(&format!(
        "UPDATE users SET name = COALESCE(NULLIF($2, ''), name), last_login = {SQL_NOW} \
         WHERE email = $1"
    ))
    .bind(user_id)
    .bind(name)
    .execute(&mut **tx)
    .await?;
    Ok(())
}
