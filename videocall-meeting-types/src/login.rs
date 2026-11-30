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

//! Browser sign-in: the routes, the provider list, and the refusal codes the
//! callback hands back to the app's login page.

use serde::{Deserialize, Serialize};

/// GET `?provider=<name>&returnTo=<url>`: starts a sign-in with that
/// provider. Without `provider` the first configured one is used.
pub const LOGIN_PATH: &str = "/login";

/// Where the identity provider sends the browser back to.
pub const LOGIN_CALLBACK_PATH: &str = "/login/callback";

/// GET, unauthenticated: [`LoginProvidersResponse`].
pub const LOGIN_PROVIDERS_PATH: &str = "/login/providers";

/// Query parameter of [`LOGIN_PATH`] naming the provider.
pub const PROVIDER_PARAM: &str = "provider";

/// Query parameter of [`LOGIN_PATH`] with the URL to land on afterwards.
pub const RETURN_TO_PARAM: &str = "returnTo";

/// The app's login page. `/login` with an unknown `provider`, followed in a
/// browser, is redirected here, without query parameters.
pub const APP_LOGIN_PATH: &str = "/login";

/// The app's page for a refused sign-in. The callback redirects a browser
/// here with [`LOGIN_ERROR_PARAM`] and [`PROVIDER_PARAM`], so the app's
/// plain `/login` route needs no query parameters.
pub const APP_LOGIN_REFUSED_PATH: &str = "/login/refused";

/// Query parameter carrying a [`LoginRefusal::code`] on [`APP_LOGIN_REFUSED_PATH`].
pub const LOGIN_ERROR_PARAM: &str = "error";

/// 400 from [`LOGIN_PATH`]: `provider` names no configured provider. A
/// browser gets a redirect to [`APP_LOGIN_PATH`] instead.
pub const UNKNOWN_PROVIDER: &str = "UNKNOWN_PROVIDER";

/// One way to sign in, as the login page lists it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoginProvider {
    /// Stable id, `[a-z0-9-]{1,32}`: the value of [`PROVIDER_PARAM`].
    pub name: String,
    /// Label for the button, e.g. `"Google"`.
    pub display_name: String,
    /// What the provider is, for picking its mark. Absent in responses from
    /// servers older than this field, which read as [`ProviderKind::Oidc`].
    #[serde(default)]
    pub kind: ProviderKind,
}

/// The kind of a sign-in provider, decided by its issuer, never by the
/// operator-chosen name.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProviderKind {
    /// Google's issuer: the UI may show the Google mark.
    Google,
    /// Any other OpenID Connect issuer.
    #[default]
    Oidc,
}

/// Body of [`LOGIN_PROVIDERS_PATH`]: the providers in configured order.
/// Served as is, not inside an `APIResponse`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoginProvidersResponse {
    pub providers: Vec<LoginProvider>,
    /// Whether "continue with email" is offered. Always `false` for now.
    pub email_login: bool,
}

/// Why a sign-in was refused. The callback answers these with a 403 JSON
/// body, or, for a browser, a redirect to [`APP_LOGIN_REFUSED_PATH`] carrying the
/// [`code`](Self::code). Nothing else ever appears in that parameter.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LoginRefusal {
    /// No email in the ID token or UserInfo.
    EmailMissing,
    /// An email meeting-api won't turn into an account id.
    EmailInvalid,
    /// `email_verified` is false, or absent and not assumed.
    EmailNotVerified,
    /// An account with this address exists and this provider may not claim it.
    AccountExistsUnlinked,
    /// UserInfo answered about a different `sub` than the ID token's.
    UserInfoSubjectMismatch,
}

impl LoginRefusal {
    /// Every refusal, for matching a code back.
    pub const ALL: [LoginRefusal; 5] = [
        Self::EmailMissing,
        Self::EmailInvalid,
        Self::EmailNotVerified,
        Self::AccountExistsUnlinked,
        Self::UserInfoSubjectMismatch,
    ];

    /// The stable code, e.g. `"EMAIL_NOT_VERIFIED"`.
    pub fn code(self) -> &'static str {
        match self {
            Self::EmailMissing => "EMAIL_MISSING",
            Self::EmailInvalid => "EMAIL_INVALID",
            Self::EmailNotVerified => "EMAIL_NOT_VERIFIED",
            Self::AccountExistsUnlinked => "ACCOUNT_EXISTS_UNLINKED",
            Self::UserInfoSubjectMismatch => "USERINFO_SUBJECT_MISMATCH",
        }
    }

    /// The refusal with this code, if any.
    pub fn from_code(code: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|r| r.code() == code)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes_round_trip() {
        for refusal in LoginRefusal::ALL {
            assert_eq!(LoginRefusal::from_code(refusal.code()), Some(refusal));
        }
        assert_eq!(LoginRefusal::from_code("email_missing"), None);
    }

    #[test]
    fn providers_response_shape() {
        let body = LoginProvidersResponse {
            providers: vec![LoginProvider {
                name: "google".to_string(),
                display_name: "Google".to_string(),
                kind: ProviderKind::Google,
            }],
            email_login: false,
        };
        assert_eq!(
            serde_json::to_value(&body).unwrap(),
            serde_json::json!({
                "providers": [{"name": "google", "display_name": "Google", "kind": "google"}],
                "email_login": false,
            })
        );
    }

    #[test]
    fn an_older_server_without_kind_reads_as_oidc() {
        let provider: LoginProvider =
            serde_json::from_str(r#"{"name": "okta", "display_name": "Okta"}"#).unwrap();
        assert_eq!(provider.kind, ProviderKind::Oidc);
        let oidc = serde_json::to_value(ProviderKind::Oidc).unwrap();
        assert_eq!(oidc, serde_json::json!("oidc"));
    }
}
