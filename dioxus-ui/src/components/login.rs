/*
 * Copyright 2025 Security Union LLC
 * Licensed under MIT OR Apache-2.0
 */

//! Login page component.
//!
//! The page asks meeting-api which providers it signs in with
//! (`GET /login/providers`, once per mount) and shows one full-width
//! "Continue with X" button per provider, in the order meeting-api lists
//! them. When the list can't be had (an older meeting-api, a network blip) or
//! comes back empty (OAuth off), it falls back to the single button chosen by
//! `oauthProvider` in `window.__APP_CONFIG`, which is what the page did before
//! meeting-api learned several providers.
//!
//! A refused sign-in comes back as `/login/refused?error=<CODE>&provider=<name>`. The
//! code is only ever mapped through [`LoginRefusal::from_code`] and the name
//! only ever matched against the fetched list, so nothing from the query
//! string reaches the page as text.
//!
//! Every button is a top-level navigation (`window.location`), never a fetch:
//! meeting-api sets the session cookie on the callback's top-level response.

use dioxus::prelude::*;
use futures::future::{select, Either};
use gloo_timers::future::TimeoutFuture;
use gloo_utils::window;
use videocall_meeting_types::login::{
    LoginProvider, LoginRefusal, ProviderKind, PROVIDER_PARAM, RETURN_TO_PARAM,
};
use videocall_theme::{icons, Button, ButtonSize, ButtonVariant, Card, Icon};
use wasm_bindgen::JsCast;

use crate::components::google_sign_in_button::GoogleSignInButton;
use crate::components::okta_sign_in_button::OktaSignInButton;
use crate::constants::{login_url, meeting_api_client, oauth_enabled, oauth_provider};

/// sessionStorage key the meeting and devices pages leave the return URL in.
const RETURN_TO_STORAGE_KEY: &str = "vc_oauth_return_to";

/// How long the page waits for `GET /login/providers` before it gives up and
/// shows the configured fallback button. A cached or healthy answer takes
/// well under a second; 6 s leaves room for a slow mobile link's DNS + TLS +
/// one round trip at 200 ms+ RTT, and is still short enough that nobody sits
/// looking at a placeholder.
pub const PROVIDERS_FETCH_TIMEOUT_MS: u32 = 6_000;

/// localStorage key remembering how many provider buttons were last shown, so
/// the loading placeholder has the same height as the buttons it stands for.
const PROVIDER_COUNT_STORAGE_KEY: &str = "vc_login_provider_count";

/// Most placeholder pills drawn, whatever localStorage says.
const MAX_SKELETON_PILLS: usize = 4;

/// Start a login with meeting-api's default (first configured) provider.
///
/// Used by the sign-in buttons outside the login page (home header, meetings
/// list), which still show the single configured provider.
pub fn do_login() {
    start_login(None);
}

/// Navigate the browser to meeting-api's `/login`, naming `provider` when
/// given and forwarding the page's `returnTo`.
pub fn start_login(provider: Option<&str>) {
    let base = match login_url() {
        Ok(url) => url,
        Err(e) => {
            log::error!("Failed to get login URL: {e:?}");
            return;
        }
    };
    let url = login_href(&base, provider, encoded_return_to().as_deref());
    let _ = window().location().set_href(&url);
}

/// The `returnTo` value to send, already percent-encoded.
///
/// Prefer sessionStorage: the meeting page stores the return URL there before
/// navigating to /login, because Dioxus 0.7's router strips undeclared query
/// params via history.replaceState on boot. The key is consumed on use.
fn encoded_return_to() -> Option<String> {
    let stored = window().session_storage().ok().flatten().and_then(|s| {
        let val = s.get_item(RETURN_TO_STORAGE_KEY).ok().flatten();
        if val.is_some() {
            let _ = s.remove_item(RETURN_TO_STORAGE_KEY);
        }
        val
    });
    if let Some(return_to) = stored {
        return Some(urlencoding::encode(&return_to).into_owned());
    }
    // Fallback: returnTo still in the query string (a direct
    // /login?returnTo= navigation). Only that parameter is forwarded; the
    // page's own `error` and `provider` must not reach meeting-api.
    if let Some(raw) = window()
        .location()
        .search()
        .ok()
        .and_then(|search| raw_query_param(&search, RETURN_TO_PARAM).map(str::to_owned))
    {
        return Some(raw);
    }
    // No returnTo anywhere: tell the backend which frontend to return to.
    window()
        .location()
        .origin()
        .ok()
        .map(|origin| urlencoding::encode(&format!("{origin}/")).into_owned())
}

/// `{base}?provider=<name>&returnTo=<encoded>`, leaving out what's absent.
/// `encoded_return_to` must already be percent-encoded.
pub fn login_href(base: &str, provider: Option<&str>, encoded_return_to: Option<&str>) -> String {
    let mut params = Vec::with_capacity(2);
    if let Some(name) = provider {
        params.push(format!("{PROVIDER_PARAM}={}", urlencoding::encode(name)));
    }
    if let Some(return_to) = encoded_return_to {
        params.push(format!("{RETURN_TO_PARAM}={return_to}"));
    }
    if params.is_empty() {
        base.to_string()
    } else {
        format!("{base}?{}", params.join("&"))
    }
}

/// The raw (still percent-encoded) value of `name` in a `?a=b&c=d` string.
fn raw_query_param<'a>(search: &'a str, name: &str) -> Option<&'a str> {
    search
        .strip_prefix('?')
        .unwrap_or(search)
        .split('&')
        .filter_map(|pair| pair.split_once('='))
        .find(|(key, _)| *key == name)
        .map(|(_, value)| value)
        .filter(|value| !value.is_empty())
}

/// The `display_name` of the provider called `name` in `providers`, if listed.
pub fn listed_display_name<'a>(
    providers: &'a [LoginProvider],
    name: Option<&str>,
) -> Option<&'a str> {
    let name = name?;
    providers
        .iter()
        .find(|p| p.name == name)
        .map(|p| p.display_name.as_str())
}

/// What the error banner says for `refusal`. `provider` is the listed display
/// name of the provider that refused, or `None` for a generic phrase.
pub fn refusal_message(refusal: LoginRefusal, provider: Option<&str>) -> String {
    match (refusal, provider) {
        (LoginRefusal::EmailNotVerified, Some(p)) => {
            format!("{p} hasn't verified your email address. Verify it with {p}, then try again.")
        }
        (LoginRefusal::EmailNotVerified, None) => "Your sign-in provider hasn't verified your \
             email address. Verify it there, then try again."
            .to_string(),
        (LoginRefusal::EmailMissing, Some(p)) => format!(
            "{p} didn't share an email address. Allow {p} to share your email, or choose \
             another option below."
        ),
        (LoginRefusal::EmailMissing, None) => "Your sign-in provider didn't share an email \
             address. Allow it to share your email, or choose another option below."
            .to_string(),
        (LoginRefusal::EmailInvalid, _) => {
            "That email address can't be used here. Choose another sign-in option below."
                .to_string()
        }
        (LoginRefusal::AccountExistsUnlinked, _) => "An account with this email already exists. \
             Sign in with the option you used before."
            .to_string(),
        (LoginRefusal::UserInfoSubjectMismatch, _) => {
            "Sign-in failed. Please try again.".to_string()
        }
    }
}

/// Which brand mark a sign-in button carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderMark {
    Google,
    Okta,
    /// No mark: the plain button.
    Plain,
}

/// The mark for a listed provider. The Google mark follows the
/// server-declared `kind` (decided by the issuer), never the operator-chosen
/// name, so a provider called "google" that isn't Google gets no Google logo.
/// The Okta mark only goes on a provider that is both named `okta` and shown
/// as "Okta"; a custom label such as "Acme SSO" gets the plain button.
pub fn mark_for(provider: &LoginProvider) -> ProviderMark {
    match provider.kind {
        ProviderKind::Google => ProviderMark::Google,
        ProviderKind::Oidc if provider.name == "okta" && provider.display_name == "Okta" => {
            ProviderMark::Okta
        }
        ProviderKind::Oidc => ProviderMark::Plain,
    }
}

/// How many placeholder pills to draw: the stored count, clamped to
/// `1..=MAX_SKELETON_PILLS`, or 1 when there is none or it doesn't parse.
pub fn skeleton_pills(stored: Option<&str>) -> usize {
    stored
        .and_then(|value| value.trim().parse::<usize>().ok())
        .unwrap_or(1)
        .clamp(1, MAX_SKELETON_PILLS)
}

/// localStorage, if this browser lets us have it. Every call that touches it
/// goes through `Result`/`Option`, so a private window or blocked storage
/// just means "no memory", never a panic.
fn local_storage() -> Option<web_sys::Storage> {
    window().local_storage().ok().flatten()
}

fn remembered_provider_count() -> usize {
    let stored =
        local_storage().and_then(|s| s.get_item(PROVIDER_COUNT_STORAGE_KEY).ok().flatten());
    skeleton_pills(stored.as_deref())
}

fn remember_provider_count(count: usize) {
    if let Some(storage) = local_storage() {
        let _ = storage.set_item(
            PROVIDER_COUNT_STORAGE_KEY,
            &count.clamp(1, MAX_SKELETON_PILLS).to_string(),
        );
    }
}

/// The `oauthProvider` from the runtime config, with its label and mark,
/// when it is one this UI has a button for. The operator set this value in
/// the deployment config, so naming it "google" is trusted here.
fn configured_provider() -> Option<(&'static str, &'static str, ProviderMark)> {
    match oauth_provider().as_deref() {
        Some("google") => Some(("google", "Google", ProviderMark::Google)),
        Some("okta") => Some(("okta", "Okta", ProviderMark::Okta)),
        _ => None,
    }
}

/// What the login page offers once the provider list has settled.
#[derive(Debug, Clone, PartialEq)]
enum ProviderOptions {
    /// meeting-api's providers, in its order.
    Listed(Vec<LoginProvider>),
    /// No list: the single button from `oauthProvider`, navigating without a
    /// `provider` param exactly as before. `offer_retry` when the fetch failed
    /// and that button is only the generic one.
    Configured { offer_retry: bool },
}

async fn load_provider_options() -> ProviderOptions {
    // OAuth off in this build: the page has always shown the configured
    // button here, so keep that and skip the request.
    if !oauth_enabled().unwrap_or(false) {
        return ProviderOptions::Configured { offer_retry: false };
    }
    let failed = || ProviderOptions::Configured {
        offer_retry: configured_provider().is_none(),
    };
    let client = match meeting_api_client() {
        Ok(client) => client,
        Err(e) => {
            log::warn!("Login providers: no meeting-api client: {e}");
            return failed();
        }
    };
    let request = Box::pin(client.login_providers());
    let timeout = TimeoutFuture::new(PROVIDERS_FETCH_TIMEOUT_MS);
    // Dropping the losing request on timeout drops reqwest's fetch.
    let outcome = select(request, timeout).await;
    match outcome {
        Either::Left((Ok(response), _)) if !response.providers.is_empty() => {
            remember_provider_count(response.providers.len());
            ProviderOptions::Listed(response.providers)
        }
        // meeting-api answered with OAuth off.
        Either::Left((Ok(_), _)) => ProviderOptions::Configured { offer_retry: false },
        Either::Left((Err(e), _)) => {
            log::warn!("Login providers unavailable, using the configured provider: {e}");
            failed()
        }
        Either::Right(_) => {
            log::warn!(
                "Login providers timed out after {PROVIDERS_FETCH_TIMEOUT_MS} ms, using the configured provider"
            );
            failed()
        }
    }
}

/// One full-width sign-in button. `mark` picks the brand treatment, `name`
/// only feeds the test hooks, and `login_provider` is what goes in the
/// `provider` param (`None` lets meeting-api choose).
#[component]
fn ProviderSignInButton(
    name: String,
    label: String,
    mark: ProviderMark,
    login_provider: Option<String>,
) -> Element {
    let testid = format!("login-provider-{name}");
    let onclick = move |_| start_login(login_provider.as_deref());
    match mark {
        ProviderMark::Google => rsx! {
            GoogleSignInButton { label, onclick, testid, provider: name }
        },
        ProviderMark::Okta => rsx! {
            OktaSignInButton { label, onclick, testid, provider: name }
        },
        ProviderMark::Plain => rsx! {
            Button {
                size: ButtonSize::Large,
                block: true,
                class: "generic-sign-in-button",
                "data-testid": testid,
                "data-provider": name,
                onclick,
                "{label}"
            }
        },
    }
}

/// Render the sign-in button for the configured OAuth provider.
///
/// Kept for the home header and meetings list, which offer one button only.
#[component]
pub fn ProviderButton(onclick: EventHandler<MouseEvent>) -> Element {
    match oauth_provider().as_deref() {
        Some("google") => rsx! { GoogleSignInButton { onclick } },
        Some("okta") => rsx! { OktaSignInButton { onclick } },
        _ => rsx! {
            Button {
                size: ButtonSize::Large,
                block: true,
                class: "generic-sign-in-button",
                onclick: move |e| onclick.call(e),
                "Sign in"
            }
        },
    }
}

/// The refused-sign-in banner. Announced on insertion (`role="alert"`).
#[component]
fn LoginErrorBanner(message: String) -> Element {
    rsx! {
        div { class: "login-error", role: "alert", "data-testid": "login-error",
            Icon { glyph: &icons::ERROR, "aria-hidden": "true" }
            p { "{message}" }
        }
    }
}

fn is_settled(state: &UseResourceState) -> bool {
    matches!(state, UseResourceState::Ready | UseResourceState::Stopped)
}

/// Focus the first provider button on the page, if there is one.
fn focus_first_provider_button() {
    let first = window()
        .document()
        .and_then(|doc| {
            doc.query_selector("[data-testid='login-providers'] button")
                .ok()
                .flatten()
        })
        .and_then(|el| el.dyn_into::<web_sys::HtmlElement>().ok());
    if let Some(button) = first {
        let _ = button.focus();
    }
}

/// The `/login` route.
#[component]
pub fn Login() -> Element {
    rsx! { LoginPage {} }
}

/// The `/login/refused` route, where meeting-api sends a refused sign-in.
/// Same page plus the banner; with no or an unknown `error` it is the plain
/// login page.
#[component]
pub fn LoginRefused(error: Option<String>, provider: Option<String>) -> Element {
    rsx! { LoginPage { error, provider } }
}

/// The login page. `error` and `provider` are untrusted query values from
/// [`LoginRefused`]; see the module docs for how they are used.
#[component]
pub fn LoginPage(error: Option<String>, provider: Option<String>) -> Element {
    // No signal is read inside, so this runs once per mount (and on retry).
    let mut options = use_resource(load_provider_options);
    // Read once per mount; the fetch updates it for next time.
    let pills = use_hook(remembered_provider_count);
    // Set by "Try again"; consumed once the retry settles.
    let mut focus_after_retry = use_signal(|| false);
    let refusal = error.as_deref().and_then(LoginRefusal::from_code);
    // `restart` keeps the previous value while the new request runs, so
    // "retrying" is: we have a value, and a request is in flight.
    // `state()` is read (not `finished()`, which peeks) so the page re-renders
    // when a retry starts even though the value hasn't changed.
    let retrying = !is_settled(&options.state().read());
    let state = options.read().clone();

    // A retry that brought the list (or a working button) back unmounts the
    // retry button; hand focus to the first provider so keyboard users don't
    // land on <body>. A retry that failed again leaves focus on "Try again".
    use_effect(move || {
        let settled = is_settled(&options.state().read());
        let still_failing = matches!(
            &*options.read(),
            Some(ProviderOptions::Configured { offer_retry: true })
        );
        if settled && *focus_after_retry.peek() {
            focus_after_retry.set(false);
            if !still_failing {
                focus_first_provider_button();
            }
        }
    });

    let providers = match state {
        // As many pills as buttons were shown last time, so the card keeps
        // its height when they land.
        None => rsx! {
            div {
                class: "login-providers",
                role: "status",
                "data-testid": "login-providers-loading",
                span { class: "visually-hidden", "Loading sign-in options" }
                for i in 0..pills {
                    div { key: "{i}", class: "login-provider-skeleton", "aria-hidden": "true" }
                }
            }
        },
        Some(ProviderOptions::Listed(list)) => {
            let banner = refusal
                .map(|r| refusal_message(r, listed_display_name(&list, provider.as_deref())));
            rsx! {
                if let Some(message) = banner {
                    LoginErrorBanner { message }
                }
                div { class: "login-providers", "data-testid": "login-providers",
                    for p in list {
                        ProviderSignInButton {
                            key: "{p.name}",
                            label: format!("Continue with {}", p.display_name),
                            mark: mark_for(&p),
                            login_provider: Some(p.name.clone()),
                            name: p.name,
                        }
                    }
                }
            }
        }
        Some(ProviderOptions::Configured { offer_retry }) => {
            let banner = refusal.map(|r| refusal_message(r, None));
            let (name, label, mark) = match configured_provider() {
                Some((name, display, mark)) => {
                    (name.to_string(), format!("Continue with {display}"), mark)
                }
                None => (
                    "generic".to_string(),
                    "Sign in".to_string(),
                    ProviderMark::Plain,
                ),
            };
            rsx! {
                if let Some(message) = banner {
                    LoginErrorBanner { message }
                }
                div { class: "login-providers", "data-testid": "login-providers",
                    ProviderSignInButton { name, label, mark, login_provider: None::<String> }
                }
                if offer_retry {
                    // Polite live region: the outcome of a retry is announced
                    // without stealing focus.
                    p {
                        class: "login-providers-status",
                        "aria-live": "polite",
                        "data-testid": "login-providers-status",
                        if retrying {
                            "Trying again\u{2026} "
                        } else {
                            "Couldn't load sign-in options. "
                        }
                        // aria-disabled, not disabled: a disabled button drops
                        // keyboard focus to <body> mid-retry.
                        Button {
                            variant: ButtonVariant::Plain,
                            size: ButtonSize::Small,
                            "data-testid": "login-providers-retry",
                            "aria-disabled": if retrying { "true" } else { "false" },
                            onclick: move |_| {
                                if !options.finished() {
                                    return;
                                }
                                focus_after_retry.set(true);
                                options.restart();
                            },
                            if retrying { "Trying again\u{2026}" } else { "Try again" }
                        }
                    }
                }
            }
        }
    };

    rsx! {
        div { class: "screen-center surface-grouped",
            Card { class: "login-card",
                div { class: "login-header",
                    h1 { class: "login-title", "videocall.rs" }
                    p { class: "login-subtitle", "Sign in to continue" }
                }

                {providers}

                p { class: "login-footer",
                    "By signing in, you agree to our "
                    a { class: "link", href: "https://github.com/security-union/videocall-rs", "Terms of Service" }
                    " and "
                    a { class: "link", href: "https://github.com/security-union/videocall-rs", "Privacy Policy" }
                }
            }
        }
    }
}

// `#[wasm_bindgen_test]` so CI runs these: dioxus-ui's CI only executes the
// wasm test binaries (nix/dioxus-ui-component-tests.sh, `--lib --tests`),
// and the macro still makes a plain test under native `cargo test --lib`.
#[cfg(test)]
mod tests {
    use super::*;
    use wasm_bindgen_test::wasm_bindgen_test;

    fn provider(name: &str, display_name: &str, kind: ProviderKind) -> LoginProvider {
        LoginProvider {
            name: name.to_string(),
            display_name: display_name.to_string(),
            kind,
        }
    }

    #[wasm_bindgen_test]
    fn login_href_names_provider_and_return_to() {
        assert_eq!(
            login_href(
                "https://api/login",
                Some("google"),
                Some("https%3A%2F%2Fapp%2F")
            ),
            "https://api/login?provider=google&returnTo=https%3A%2F%2Fapp%2F"
        );
        assert_eq!(
            login_href("https://api/login", None, Some("x")),
            "https://api/login?returnTo=x"
        );
        assert_eq!(
            login_href("https://api/login", None, None),
            "https://api/login"
        );
    }

    #[wasm_bindgen_test]
    fn only_return_to_is_taken_from_the_query() {
        let search = "?error=EMAIL_MISSING&provider=google&returnTo=https%3A%2F%2Fapp%2Fm%2F1";
        assert_eq!(
            raw_query_param(search, RETURN_TO_PARAM),
            Some("https%3A%2F%2Fapp%2Fm%2F1")
        );
        assert_eq!(
            raw_query_param("?error=EMAIL_MISSING", RETURN_TO_PARAM),
            None
        );
        assert_eq!(raw_query_param("", RETURN_TO_PARAM), None);
        assert_eq!(raw_query_param("?returnTo=", RETURN_TO_PARAM), None);
    }

    #[wasm_bindgen_test]
    fn provider_param_is_matched_against_the_list() {
        let list = [
            provider("google", "Google", ProviderKind::Google),
            provider("okta", "Acme SSO", ProviderKind::Oidc),
        ];
        assert_eq!(listed_display_name(&list, Some("okta")), Some("Acme SSO"));
        assert_eq!(listed_display_name(&list, Some("<script>")), None);
        assert_eq!(listed_display_name(&list, None), None);
    }

    #[wasm_bindgen_test]
    fn refusal_copy_names_the_provider_or_stays_generic() {
        assert_eq!(
            refusal_message(LoginRefusal::EmailNotVerified, Some("Acme SSO")),
            "Acme SSO hasn't verified your email address. Verify it with Acme SSO, then try again."
        );
        assert_eq!(
            refusal_message(LoginRefusal::EmailMissing, Some("Google")),
            "Google didn't share an email address. Allow Google to share your email, or choose \
             another option below."
        );
        assert_eq!(
            refusal_message(LoginRefusal::EmailMissing, None),
            "Your sign-in provider didn't share an email address. Allow it to share your email, \
             or choose another option below."
        );
        assert_eq!(
            refusal_message(LoginRefusal::EmailInvalid, Some("Google")),
            "That email address can't be used here. Choose another sign-in option below."
        );
        assert_eq!(
            refusal_message(LoginRefusal::AccountExistsUnlinked, None),
            "An account with this email already exists. Sign in with the option you used before."
        );
        assert_eq!(
            refusal_message(LoginRefusal::UserInfoSubjectMismatch, None),
            "Sign-in failed. Please try again."
        );
    }

    #[wasm_bindgen_test]
    fn unknown_codes_show_no_banner() {
        assert_eq!(LoginRefusal::from_code("<img src=x>"), None);
        assert_eq!(LoginRefusal::from_code("email_missing"), None);
    }

    #[wasm_bindgen_test]
    fn marks_follow_kind_not_name() {
        let mark = |name, display, kind| mark_for(&provider(name, display, kind));
        assert_eq!(
            mark("google", "Google", ProviderKind::Google),
            ProviderMark::Google
        );
        assert_eq!(
            mark("work", "Work", ProviderKind::Google),
            ProviderMark::Google
        );
        // A non-Google issuer named "google" gets no Google logo.
        assert_eq!(
            mark("google", "Google", ProviderKind::Oidc),
            ProviderMark::Plain
        );
        assert_eq!(mark("okta", "Okta", ProviderKind::Oidc), ProviderMark::Okta);
        assert_eq!(
            mark("okta", "Acme SSO", ProviderKind::Oidc),
            ProviderMark::Plain
        );
        assert_eq!(
            mark("acme", "Okta", ProviderKind::Oidc),
            ProviderMark::Plain
        );
    }

    #[wasm_bindgen_test]
    fn skeleton_pill_count_is_clamped() {
        assert_eq!(skeleton_pills(None), 1);
        assert_eq!(skeleton_pills(Some("2")), 2);
        assert_eq!(skeleton_pills(Some("0")), 1);
        assert_eq!(skeleton_pills(Some("99")), MAX_SKELETON_PILLS);
        assert_eq!(skeleton_pills(Some("lots")), 1);
    }
}
