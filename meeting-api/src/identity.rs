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

//! Who a verified ID token signs in as.
//!
//! The user id is the account's email: the `users` primary key, the session
//! `sub`, and what meetings, participants and devices store. The
//! `identities` table maps an issuer's stable `(provider, issuer, sub)` to
//! it:
//!
//! 1. A known `(provider, issuer, sub)` signs in as its user, whatever
//!    address the issuer now asserts.
//! 2. An unknown one needs a verified email in a form meeting-api accepts
//!    ([`normalize_email`]). If no account has that address (ASCII case
//!    ignored), a new account is created with the normalised address as its
//!    id. If one does, it is linked only when the issuer is authoritative
//!    for the address ([`email_authority`]), or when the account predates
//!    identities and this is its grandfathered first link (see
//!    [`crate::db::identities::Attach::Grandfathered`]). Otherwise the login
//!    is refused rather than merged.

use axum::http::StatusCode;
use sha2::{Digest, Sha256};
use videocall_meeting_types::APIError;

use crate::config::{LegacyIssuer, OAuthConfig, OAuthProviders};
use crate::db::identities::{self as db_identities, Attach, Linked, NewIdentity};
use crate::db::DbPool;
use crate::error::AppError;
use crate::oauth::{canonical_issuer, is_google_issuer, IdTokenClaims};

/// How far an issuer's word on an email address goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EmailAuthority {
    /// The issuer controls the address: it may link to an existing account.
    Authoritative,
    /// The address is verified (or assumed verified), but the issuer doesn't
    /// own it: it may create an account, never take over an existing one.
    VerifiedOnly,
}

pub use videocall_meeting_types::login::LoginRefusal;

/// The words shown with a refusal in its 403 body.
fn refusal_message(refusal: LoginRefusal) -> &'static str {
    match refusal {
        LoginRefusal::EmailMissing => "Your sign-in provider did not share an email address.",
        LoginRefusal::EmailInvalid => {
            "Your sign-in provider shared an email address this server can't use."
        }
        LoginRefusal::EmailNotVerified => {
            "Your sign-in provider has not verified your email address. \
             Verify it there, then sign in again."
        }
        LoginRefusal::AccountExistsUnlinked => {
            "An account with this email address already exists. \
             Sign in the way you did before."
        }
        LoginRefusal::UserInfoSubjectMismatch => {
            "Your sign-in provider returned inconsistent account details. Try again."
        }
    }
}

/// A login that didn't produce a user: refused by the rules, or failed.
#[derive(Debug)]
pub enum LoginFailure {
    /// The rules said no; the browser is told why with the code.
    Refused(LoginRefusal),
    /// Anything else: a server or provider error.
    Failed(AppError),
}

impl From<LoginRefusal> for LoginFailure {
    fn from(refusal: LoginRefusal) -> Self {
        Self::Refused(refusal)
    }
}

impl From<AppError> for LoginFailure {
    fn from(error: AppError) -> Self {
        Self::Failed(error)
    }
}

impl From<sqlx::Error> for LoginFailure {
    fn from(error: sqlx::Error) -> Self {
        Self::Failed(error.into())
    }
}

impl From<LoginFailure> for AppError {
    fn from(failure: LoginFailure) -> Self {
        match failure {
            LoginFailure::Refused(refusal) => refusal.into(),
            LoginFailure::Failed(error) => error,
        }
    }
}

impl From<LoginRefusal> for AppError {
    fn from(refusal: LoginRefusal) -> Self {
        AppError::new(
            StatusCode::FORBIDDEN,
            APIError {
                code: refusal.code().to_string(),
                message: refusal_message(refusal).to_string(),
                engineering_error: None,
            },
        )
    }
}

/// The per-issuer rule: is this address the issuer's to vouch for?
///
/// - Every issuer: `email_verified` must be true. An explicit false is
///   refused. A missing claim is refused unless `assume_email_verified` is
///   set, and then the address is [`EmailAuthority::VerifiedOnly`]: an
///   issuer that doesn't say it verified an address (Entra ID's `email`)
///   never links to an existing account.
/// - Google: authoritative for `@gmail.com` addresses and for Workspace
///   accounts (an `hd` claim). Any other address on a Google account is
///   verified only.
///   `authoritative_domains` is ignored: that rule is fixed.
/// - Any other issuer: authoritative only for a verified address whose
///   domain is exactly one of `authoritative_domains` (the provider's
///   `..._AUTHORITATIVE_DOMAINS`); any other verified address is verified
///   only. An operator's Okta tenant can say `alice@gmail.com` is verified,
///   but it doesn't own gmail.com, and it must not reach the account Alice
///   made with Google.
///
/// This is the one place per-provider rules live.
pub fn email_authority(
    issuer: &str,
    authoritative_domains: &[String],
    claims: &IdTokenClaims,
    assume_email_verified: bool,
) -> Result<EmailAuthority, LoginRefusal> {
    match claims.email_verified {
        Some(true) => {}
        None if assume_email_verified => return Ok(EmailAuthority::VerifiedOnly),
        Some(false) | None => return Err(LoginRefusal::EmailNotVerified),
    }
    if is_google_issuer(issuer) {
        let email = claims
            .email
            .as_deref()
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase();
        let workspace = claims.hd.as_deref().is_some_and(|hd| !hd.trim().is_empty());
        return Ok(if email.ends_with("@gmail.com") || workspace {
            EmailAuthority::Authoritative
        } else {
            EmailAuthority::VerifiedOnly
        });
    }
    let domain = claims
        .email
        .as_deref()
        .unwrap_or_default()
        .trim()
        .rsplit_once('@')
        .map(|(_, domain)| domain.to_ascii_lowercase());
    Ok(
        if domain.is_some_and(|d| authoritative_domains.contains(&d)) {
            EmailAuthority::Authoritative
        } else {
            EmailAuthority::VerifiedOnly
        },
    )
}

/// The id a new account gets from an asserted address: trimmed and
/// ASCII-lowercased, nothing else.
///
/// Only plain ASCII addresses are accepted, so the id is always a string
/// the issuer asserted up to ASCII case. Anything a host parser would
/// rewrite into a different domain is refused instead: non-ASCII (fullwidth
/// letters, soft hyphens, zero-width characters, which UTS-46 maps or
/// strips), controls and spaces. The domain must be dot-separated labels of
/// letters, digits and hyphens, so a percent sign there is refused too.
///
/// The local part takes any printable ASCII, `%` included (`a%b@x.example`
/// is a legal address). That is harmless: nothing parses the local part as
/// a host or percent-decodes it. It is only ever compared byte for byte.
/// `None` also for anything over the 255 characters `users.email` holds.
pub fn normalize_email(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.len() > 255 || !trimmed.bytes().all(|b| b.is_ascii_graphic()) {
        return None;
    }
    let (local, domain) = trimmed.rsplit_once('@')?;
    if local.is_empty() || local.contains('@') {
        return None;
    }
    let label_ok = |label: &str| {
        !label.is_empty()
            && label
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
    };
    if !domain.split('.').all(label_ok) {
        return None;
    }
    Some(trimmed.to_ascii_lowercase())
}

/// The account `claims` sign in as, creating or linking it as the rules in
/// this module's docs say. `claims` must come from a verified ID token.
pub async fn resolve_user(
    pool: &DbPool,
    oauth: &OAuthConfig,
    claims: &IdTokenClaims,
    display_name: &str,
) -> Result<String, LoginFailure> {
    let provider = oauth.provider_name.as_str();
    // Stored and looked up in one form, so either Google spelling of
    // `OAUTH_ISSUER` finds the same identities and grandfathered accounts.
    let issuer = canonical_issuer(&oauth.issuer);
    let email = claims
        .email
        .as_deref()
        .map(str::trim)
        .filter(|e| !e.is_empty());
    // `user_id` is filled in per use with struct update syntax.
    let base = NewIdentity {
        provider,
        issuer,
        subject: &claims.sub,
        user_id: "",
        email,
        email_verified: claims.email_verified,
        name: display_name,
    };
    // Only consulted when the subject is new; a known subject signs in
    // whatever its address now looks like.
    let checked = (|| {
        let raw = email.ok_or(LoginRefusal::EmailMissing)?;
        let authority = email_authority(
            issuer,
            &oauth.authoritative_domains,
            claims,
            oauth.assume_email_verified,
        )?;
        let normalized = normalize_email(raw).ok_or(LoginRefusal::EmailInvalid)?;
        Ok::<_, LoginRefusal>((raw, normalized, authority))
    })();

    // A pass repeats only when an account with this address was created
    // between our lookup and our insert. Every pass looks the subject up
    // first: if that concurrent login was this same subject, its identity
    // is ours too.
    for _ in 0..3 {
        if let Some(user_id) = known_user(pool, &base).await? {
            return Ok(user_id);
        }
        let (raw, normalized, authority) = checked.clone()?;
        let existing = db_identities::users_with_email(pool, &normalized).await?;
        // A login of this same subject may have created the account between
        // the lookup above and this query. It commits the account and the
        // identity together, so having seen the account, look again before
        // treating it as someone else's.
        if !existing.is_empty() {
            if let Some(user_id) = known_user(pool, &base).await? {
                return Ok(user_id);
            }
        }
        let (pick, candidates) = pick_account(&existing, raw, &normalized);
        let (user_id, attach) = match pick {
            Pick::None => (normalized.clone(), Attach::CreateUser),
            Pick::One(user_id) if authority == EmailAuthority::Authoritative => {
                (user_id, Attach::Existing)
            }
            // Grandfathering needs a real `email_verified` claim and exactly
            // one candidate account.
            Pick::One(user_id) if claims.email_verified == Some(true) && candidates == 1 => {
                (user_id, Attach::Grandfathered { issuer })
            }
            Pick::One(_) => {
                tracing::info!(
                    provider,
                    "login refused: address belongs to an unlinked account"
                );
                return Err(LoginRefusal::AccountExistsUnlinked.into());
            }
            Pick::Ambiguous => {
                tracing::warn!(
                    provider,
                    "login refused: several accounts differ from this address only by case"
                );
                return Err(LoginRefusal::AccountExistsUnlinked.into());
            }
        };
        let new_identity = NewIdentity {
            user_id: &user_id,
            email: Some(raw),
            ..base
        };
        match db_identities::link(pool, &new_identity, attach).await? {
            Linked::User(user_id) => {
                if matches!(attach, Attach::Grandfathered { .. }) {
                    tracing::info!(
                        provider,
                        sub = user_hash(&claims.sub),
                        user = user_hash(&user_id),
                        "grandfathered a pre-existing account to this identity"
                    );
                }
                return Ok(user_id);
            }
            Linked::UserAppeared => continue,
            Linked::NotGrandfathered => {
                tracing::info!(
                    provider,
                    "login refused: address belongs to an unlinked account, not grandfathered"
                );
                return Err(LoginRefusal::AccountExistsUnlinked.into());
            }
        }
    }
    Err(AppError::internal("account changed during sign-in; try again").into())
}

/// Why the startup stamp stopped meeting-api from starting.
#[derive(Debug)]
pub enum StampError {
    Db(sqlx::Error),
    /// Several providers, no `OAUTH_LEGACY_ISSUER`, and accounts waiting to
    /// be bound: starting anyway would let their window lapse unnoticed.
    LegacyIssuerUnset {
        accounts: i64,
    },
}

impl std::fmt::Display for StampError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Db(e) => write!(f, "binding pre-existing accounts failed: {e}"),
            Self::LegacyIssuerUnset { accounts } => write!(
                f,
                "{accounts} accounts made before identities are waiting to be grandfathered, \
                 and with several OAuth providers meeting-api can't tell which one made them. \
                 Set OAUTH_LEGACY_ISSUER to that provider's issuer, or to \"none\" to \
                 grandfather nobody."
            ),
        }
    }
}

impl std::error::Error for StampError {}

impl From<sqlx::Error> for StampError {
    fn from(e: sqlx::Error) -> Self {
        Self::Db(e)
    }
}

/// Bind the accounts that predate identities to the legacy issuer at
/// startup (see [`db_identities::stamp_legacy_issuer`]).
///
/// - An issuer (`OAUTH_LEGACY_ISSUER`, or the only provider's): bound.
/// - `OAUTH_LEGACY_ISSUER=none`: nothing is bound or cleared.
/// - Several providers and no setting: fine while no account waits;
///   [`StampError::LegacyIssuerUnset`] otherwise, which fails startup.
pub async fn stamp_legacy_accounts(
    pool: &DbPool,
    providers: &OAuthProviders,
) -> Result<u64, StampError> {
    match &providers.legacy_issuer {
        LegacyIssuer::Issuer(issuer) => Ok(db_identities::stamp_legacy_issuer(pool, issuer).await?),
        LegacyIssuer::Disabled => {
            tracing::info!("OAUTH_LEGACY_ISSUER=none: no pre-existing account is grandfathered");
            Ok(0)
        }
        LegacyIssuer::Unset => match db_identities::count_unbound_legacy(pool).await? {
            0 => Ok(0),
            accounts => Err(StampError::LegacyIssuerUnset { accounts }),
        },
    }
}

/// The user `identity`'s subject already signs in as, recording this login.
async fn known_user(
    pool: &DbPool,
    identity: &NewIdentity<'_>,
) -> Result<Option<String>, sqlx::Error> {
    let Some(user_id) =
        db_identities::find_user(pool, identity.provider, identity.issuer, identity.subject)
            .await?
    else {
        return Ok(None);
    };
    let known = NewIdentity {
        user_id: &user_id,
        ..*identity
    };
    db_identities::record_login(pool, &known).await?;
    Ok(Some(user_id))
}

/// A short, stable stand-in for a user id in logs, which must not carry
/// the email.
fn user_hash(user_id: &str) -> String {
    Sha256::digest(user_id.as_bytes())
        .iter()
        .take(8)
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

#[derive(Debug)]
enum Pick {
    None,
    One(String),
    Ambiguous,
}

/// Choose among the accounts the database returned: only ids equal to the
/// normalised address under ASCII case folding count (Postgres `lower()`
/// also folds Unicode, so its candidates are filtered again here). An exact
/// match wins (as asserted, then normalised), else the only candidate.
/// Also returns how many candidates there were.
fn pick_account(existing: &[String], raw: &str, normalized: &str) -> (Pick, usize) {
    let candidates: Vec<&String> = existing
        .iter()
        .filter(|id| id.to_ascii_lowercase() == normalized)
        .collect();
    if let Some(exact) = candidates
        .iter()
        .find(|id| id.as_str() == raw)
        .or_else(|| candidates.iter().find(|id| id.as_str() == normalized))
    {
        return (Pick::One((*exact).clone()), candidates.len());
    }
    let pick = match candidates.as_slice() {
        [] => Pick::None,
        [only] => Pick::One((*only).clone()),
        _ => Pick::Ambiguous,
    };
    (pick, candidates.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    const NO_DOMAINS: &[String] = &[];

    fn claims(email: &str, verified: Option<bool>, hd: Option<&str>) -> IdTokenClaims {
        serde_json::from_value(serde_json::json!({
            "sub": "subject",
            "email": email,
            "email_verified": verified,
            "hd": hd,
        }))
        .unwrap()
    }

    const GOOGLE: &str = "https://accounts.google.com";
    const OKTA: &str = "https://example.okta.com";

    #[test]
    fn unverified_is_refused_everywhere() {
        for issuer in [GOOGLE, OKTA] {
            let c = claims("a@gmail.com", Some(false), None);
            assert_eq!(
                email_authority(issuer, NO_DOMAINS, &c, true),
                Err(LoginRefusal::EmailNotVerified)
            );
            let c = claims("a@gmail.com", None, None);
            assert_eq!(
                email_authority(issuer, NO_DOMAINS, &c, false),
                Err(LoginRefusal::EmailNotVerified)
            );
        }
    }

    #[test]
    fn an_assumed_claim_is_never_authoritative() {
        let c = claims("a@example.com", None, None);
        assert_eq!(
            email_authority(OKTA, NO_DOMAINS, &c, true),
            Ok(EmailAuthority::VerifiedOnly)
        );
        let c = claims("a@gmail.com", None, None);
        assert_eq!(
            email_authority(GOOGLE, NO_DOMAINS, &c, true),
            Ok(EmailAuthority::VerifiedOnly)
        );
    }

    #[test]
    fn google_is_authoritative_for_gmail_and_workspace_only() {
        let gmail = claims("Someone@GMAIL.com", Some(true), None);
        assert_eq!(
            email_authority(GOOGLE, NO_DOMAINS, &gmail, false),
            Ok(EmailAuthority::Authoritative)
        );
        let workspace = claims("a@corp.example", Some(true), Some("corp.example"));
        assert_eq!(
            email_authority("accounts.google.com", NO_DOMAINS, &workspace, false),
            Ok(EmailAuthority::Authoritative)
        );
        let other = claims("a@outlook.example", Some(true), None);
        assert_eq!(
            email_authority(GOOGLE, NO_DOMAINS, &other, false),
            Ok(EmailAuthority::VerifiedOnly)
        );
        let lookalike = claims("a@notgmail.com", Some(true), Some(""));
        assert_eq!(
            email_authority(GOOGLE, NO_DOMAINS, &lookalike, false),
            Ok(EmailAuthority::VerifiedOnly)
        );
    }

    /// Another issuer may create an account for any verified address but
    /// only links for the domains it is configured authoritative for: an
    /// operator's Okta tenant asserting `alice@gmail.com` must not reach
    /// Alice's Google-made account.
    #[test]
    fn other_issuers_are_authoritative_only_for_their_listed_domains() {
        let acme = ["acme.example".to_string()];
        let c = claims("a@outlook.example", Some(true), None);
        assert_eq!(
            email_authority(OKTA, NO_DOMAINS, &c, false),
            Ok(EmailAuthority::VerifiedOnly)
        );
        let gmail = claims("alice@gmail.com", Some(true), None);
        assert_eq!(
            email_authority(OKTA, &acme, &gmail, false),
            Ok(EmailAuthority::VerifiedOnly)
        );
        let listed = claims(" Bob@ACME.example ", Some(true), None);
        assert_eq!(
            email_authority(OKTA, &acme, &listed, false),
            Ok(EmailAuthority::Authoritative)
        );
        // Exact domain only: no subdomains, no suffix tricks.
        for address in [
            "b@sub.acme.example",
            "b@evilacme.example",
            "b@acme.example.evil",
        ] {
            let c = claims(address, Some(true), None);
            assert_eq!(
                email_authority(OKTA, &acme, &c, false),
                Ok(EmailAuthority::VerifiedOnly),
                "{address}"
            );
        }
        // Google's rule is fixed; a list can't widen it.
        let outlook = claims("c@outlook.example", Some(true), None);
        assert_eq!(
            email_authority(GOOGLE, &["outlook.example".to_string()], &outlook, false),
            Ok(EmailAuthority::VerifiedOnly)
        );
        // Listing needs a real verification; the assume flag never links.
        let assumed = claims("b@acme.example", None, None);
        assert_eq!(
            email_authority(OKTA, &acme, &assumed, true),
            Ok(EmailAuthority::VerifiedOnly)
        );
    }

    #[test]
    fn normalize_email_cases() {
        assert_eq!(
            normalize_email("  Bob.Smith+tag@Example.COM ").as_deref(),
            Some("bob.smith+tag@example.com")
        );
        assert_eq!(normalize_email("no-at-sign"), None);
        assert_eq!(normalize_email("@example.com"), None);
        assert_eq!(normalize_email("a@"), None);
        assert_eq!(normalize_email("a@example..com"), None);
        assert_eq!(normalize_email("a@.example.com"), None);
        assert_eq!(normalize_email("a b@example.com"), None);
        assert_eq!(normalize_email("a@b@example.com"), None);
        assert_eq!(normalize_email("a@[::1]"), None);
        assert_eq!(
            normalize_email(&format!("{}@example.com", "a".repeat(250))),
            None
        );
    }

    /// Each of these is a real domain after `url::Host::parse`, which is why
    /// it isn't used: the issuer asserted none of them.
    #[test]
    fn addresses_a_host_parser_would_rewrite_are_refused() {
        // Percent-decoded to `example.com`.
        assert_eq!(normalize_email("a@example%2ecom"), None);
        // Fullwidth letters, mapped by UTS-46 to `gmail.com`.
        assert_eq!(
            normalize_email("a@\u{ff47}\u{ff4d}\u{ff41}\u{ff49}\u{ff4c}.com"),
            None
        );
        // Soft hyphen, stripped by UTS-46.
        assert_eq!(normalize_email("a@gmai\u{ad}l.com"), None);
        // Zero-width space and an IDN, refused rather than encoded.
        assert_eq!(normalize_email("a\u{200b}@example.com"), None);
        assert_eq!(normalize_email("anna@b\u{fc}cher.example"), None);
    }

    #[test]
    fn pick_prefers_exact_then_single() {
        let rows = vec!["Carol@Gmail.com".to_string()];
        assert!(matches!(
            pick_account(&rows, "carol@gmail.com", "carol@gmail.com"),
            (Pick::One(id), 1) if id == "Carol@Gmail.com"
        ));
        let rows = vec!["A@x.com".to_string(), "a@x.com".to_string()];
        assert!(matches!(
            pick_account(&rows, "a@X.com", "a@x.com"),
            (Pick::One(id), 2) if id == "a@x.com"
        ));
        let rows = vec!["A@x.com".to_string(), "A@X.com".to_string()];
        assert!(matches!(
            pick_account(&rows, "a@x.com", "a@x.com"),
            (Pick::Ambiguous, 2)
        ));
        assert!(matches!(
            pick_account(&[], "a@x.com", "a@x.com"),
            (Pick::None, 0)
        ));
    }

    /// Postgres `lower()` folds the Kelvin sign to `k`; the ASCII filter
    /// drops that candidate so both databases agree.
    #[test]
    fn unicode_case_folds_are_not_candidates() {
        let rows = vec!["\u{212a}im@x.com".to_string()];
        assert!(matches!(
            pick_account(&rows, "kim@x.com", "kim@x.com"),
            (Pick::None, 0)
        ));
    }
}
