// Copyright 2025 Security Union LLC
// Licensed under MIT OR Apache-2.0
//
// Component tests for the Login screen (Dioxus).
//
// The page fetches `GET /login/providers` and renders one "Continue with X"
// button per provider, with the Google and Okta brand marks. When the list
// can't be had it falls back to the `oauthProvider` from
// `window.__APP_CONFIG`. A refused sign-in shows a banner above the buttons.
// `window.fetch` is stubbed per test so no network is involved.

#![cfg(all(target_arch = "wasm32", not(target_os = "wasi")))]

mod support;

use gloo_timers::future::TimeoutFuture;
use support::{cleanup, create_mount_point, render_into, restore_fetch, yield_now};
use wasm_bindgen::JsCast;
use wasm_bindgen_test::*;

use dioxus::prelude::*;
use dioxus_ui::components::login::{Login, LoginRefused, PROVIDERS_FETCH_TIMEOUT_MS};

wasm_bindgen_test::wasm_bindgen_test_configure!(run_in_browser);

// ---------------------------------------------------------------------------
// Config injection helpers with provider
// ---------------------------------------------------------------------------

fn inject_app_config_with_provider(provider: &str) {
    let config = js_sys::Object::new();
    let set = |key: &str, val: &wasm_bindgen::JsValue| {
        js_sys::Reflect::set(&config, &key.into(), val).unwrap();
    };
    set("apiBaseUrl", &"http://test:8080".into());
    set("meetingApiBaseUrl", &"http://test:8081".into());
    set("wsUrl", &"ws://test:8080".into());
    set("webTransportHost", &"https://test:4433".into());
    set("oauthEnabled", &"true".into());
    set("e2eeEnabled", &"false".into());
    set("webTransportEnabled", &"false".into());
    set("firefoxEnabled", &"false".into());
    set("usersAllowedToStream", &"".into());
    set("oauthProvider", &provider.into());
    set("serverElectionPeriodMs", &wasm_bindgen::JsValue::from(2000));
    set("audioBitrateKbps", &wasm_bindgen::JsValue::from(65));
    set("videoBitrateKbps", &wasm_bindgen::JsValue::from(100));
    set("screenBitrateKbps", &wasm_bindgen::JsValue::from(100));

    let frozen = js_sys::Object::freeze(&config);
    let window = gloo_utils::window();
    js_sys::Reflect::set(&window, &"__APP_CONFIG".into(), &frozen).unwrap();
}

fn remove_app_config() {
    let window = gloo_utils::window();
    let _ = js_sys::Reflect::delete_property(&window.into(), &"__APP_CONFIG".into());
}

// ---------------------------------------------------------------------------
// Fetch stubs
// ---------------------------------------------------------------------------

/// Answer every fetch with `status` and the JSON `body`.
fn mock_fetch_json(status: u16, body: &str) {
    let window = gloo_utils::window();
    js_sys::Reflect::set(&window, &"__login_test_body".into(), &body.into()).unwrap();
    js_sys::Reflect::set(
        &window,
        &"__login_test_status".into(),
        &wasm_bindgen::JsValue::from(status),
    )
    .unwrap();
    js_sys::eval(
        r#"
        window.__original_fetch = window.__original_fetch || window.fetch;
        window.fetch = function(input) {
            var url = typeof input === 'string' ? input : input.url;
            var resp = new Response(window.__login_test_body, {
                status: window.__login_test_status,
                headers: { 'Content-Type': 'application/json' }
            });
            Object.defineProperty(resp, 'url', { value: url });
            return Promise.resolve(resp);
        };
        "#,
    )
    .expect("failed to mock fetch");
}

/// A fetch that waits until the test calls `release_fetch`.
fn mock_fetch_deferred() {
    js_sys::eval(
        r#"
        window.__original_fetch = window.__original_fetch || window.fetch;
        window.__login_test_release = null;
        window.fetch = function(input) {
            var url = typeof input === 'string' ? input : input.url;
            return new Promise(function(resolve) {
                window.__login_test_release = function(status, body) {
                    var resp = new Response(body, {
                        status: status,
                        headers: { 'Content-Type': 'application/json' }
                    });
                    Object.defineProperty(resp, 'url', { value: url });
                    resolve(resp);
                };
            });
        };
        "#,
    )
    .expect("failed to mock deferred fetch");
}

/// Answer the fetch `mock_fetch_deferred` is holding, once it has been made.
async fn release_fetch(status: u16, body: &str) {
    let window = gloo_utils::window();
    for _ in 0..100 {
        let release = js_sys::Reflect::get(&window, &"__login_test_release".into()).unwrap();
        if let Some(release) = release.dyn_ref::<js_sys::Function>() {
            js_sys::Reflect::set(
                &window,
                &"__login_test_release".into(),
                &wasm_bindgen::JsValue::NULL,
            )
            .unwrap();
            release
                .call2(
                    &wasm_bindgen::JsValue::NULL,
                    &wasm_bindgen::JsValue::from(status),
                    &body.into(),
                )
                .unwrap();
            return;
        }
        TimeoutFuture::new(20).await;
    }
    panic!("the page never made the deferred fetch");
}

/// A fetch that never settles, to hold the page in its loading state.
fn mock_fetch_pending() {
    js_sys::eval(
        r#"
        window.__original_fetch = window.__original_fetch || window.fetch;
        window.fetch = function() { return new Promise(function() {}); };
        "#,
    )
    .expect("failed to mock pending fetch");
}

const TWO_PROVIDERS: &str = r#"{"providers":[{"name":"google","display_name":"Google","kind":"google"},{"name":"okta","display_name":"Acme SSO","kind":"oidc"}],"email_login":false}"#;
const OKTA_AND_SPOOF: &str = r#"{"providers":[{"name":"okta","display_name":"Okta","kind":"oidc"},{"name":"google","display_name":"Google","kind":"oidc"}],"email_login":false}"#;
const NO_PROVIDERS: &str = r#"{"providers":[],"email_login":false}"#;

/// Wait (up to ~2 s of frames) until `selector` matches inside `mount`.
async fn wait_for(mount: &web_sys::Element, selector: &str) -> web_sys::Element {
    for _ in 0..60 {
        if let Some(el) = mount.query_selector(selector).unwrap() {
            return el;
        }
        yield_now().await;
    }
    panic!("timed out waiting for {selector}");
}

/// Wait up to `ms` of wall time until `selector` matches inside `mount`.
async fn wait_for_ms(mount: &web_sys::Element, selector: &str, ms: u32) -> web_sys::Element {
    for _ in 0..(ms / 50).max(1) {
        if let Some(el) = mount.query_selector(selector).unwrap() {
            return el;
        }
        TimeoutFuture::new(50).await;
    }
    panic!("timed out after {ms} ms waiting for {selector}");
}

/// Wait until `selector`'s text is `text`.
async fn wait_for_text(mount: &web_sys::Element, selector: &str, text: &str) -> web_sys::Element {
    for _ in 0..100 {
        if let Some(el) = mount.query_selector(selector).unwrap() {
            if text_of(&el) == text {
                return el;
            }
        }
        TimeoutFuture::new(20).await;
    }
    panic!("timed out waiting for {selector} to read {text:?}");
}

fn click(el: &web_sys::Element) {
    el.dyn_ref::<web_sys::HtmlElement>().unwrap().click();
}

fn set_remembered_count(value: Option<&str>) {
    let storage = gloo_utils::window().local_storage().unwrap().unwrap();
    match value {
        Some(v) => storage.set_item("vc_login_provider_count", v).unwrap(),
        None => storage.remove_item("vc_login_provider_count").unwrap(),
    }
}

fn text_of(el: &web_sys::Element) -> String {
    el.text_content().unwrap_or_default()
}

// ---------------------------------------------------------------------------
// Roots (render_into takes a plain fn)
// ---------------------------------------------------------------------------

#[allow(non_snake_case)]
fn LoginRefusedNoParams() -> Element {
    rsx! { LoginRefused {} }
}

#[allow(non_snake_case)]
fn LoginEmailNotVerifiedOkta() -> Element {
    rsx! { LoginRefused { error: "EMAIL_NOT_VERIFIED".to_string(), provider: "okta".to_string() } }
}

#[allow(non_snake_case)]
fn LoginEmailMissingUnlisted() -> Element {
    rsx! { LoginRefused { error: "EMAIL_MISSING".to_string(), provider: "<b>evil</b>".to_string() } }
}

#[allow(non_snake_case)]
fn LoginUnknownCode() -> Element {
    rsx! { LoginRefused { error: "<img src=x onerror=alert(1)>".to_string(), provider: "google".to_string() } }
}

fn teardown(mount: &web_sys::Element) {
    cleanup(mount);
    restore_fetch();
    remove_app_config();
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[wasm_bindgen_test]
async fn shows_skeleton_while_providers_load() {
    inject_app_config_with_provider("google");
    set_remembered_count(None);
    mock_fetch_pending();

    let mount = create_mount_point();
    let _app = render_into(&mount, Login);
    yield_now().await;

    let loading = wait_for(&mount, "[data-testid='login-providers-loading']").await;
    assert_eq!(loading.get_attribute("role").as_deref(), Some("status"));
    assert_eq!(loading.get_attribute("aria-busy"), None);
    let hidden = loading
        .query_selector(".visually-hidden")
        .unwrap()
        .expect("status text");
    assert_eq!(text_of(&hidden), "Loading sign-in options");
    assert_eq!(
        mount
            .query_selector_all(".login-provider-skeleton")
            .unwrap()
            .length(),
        1
    );
    assert!(mount.query_selector("button").unwrap().is_none());

    teardown(&mount);
}

#[wasm_bindgen_test]
async fn skeleton_matches_the_last_provider_count() {
    inject_app_config_with_provider("google");
    // What an earlier visit leaves behind after a two-provider list.
    set_remembered_count(Some("2"));
    mock_fetch_pending();

    let mount = create_mount_point();
    let _app = render_into(&mount, Login);
    wait_for(&mount, "[data-testid='login-providers-loading']").await;
    assert_eq!(
        mount
            .query_selector_all(".login-provider-skeleton")
            .unwrap()
            .length(),
        2
    );

    teardown(&mount);
    set_remembered_count(None);
}

#[wasm_bindgen_test]
async fn a_list_is_remembered_for_the_next_skeleton() {
    inject_app_config_with_provider("google");
    set_remembered_count(None);
    mock_fetch_json(200, TWO_PROVIDERS);

    let mount = create_mount_point();
    let _app = render_into(&mount, Login);
    wait_for(&mount, "[data-testid='login-providers']").await;
    let stored = gloo_utils::window()
        .local_storage()
        .unwrap()
        .unwrap()
        .get_item("vc_login_provider_count")
        .unwrap();
    assert_eq!(stored.as_deref(), Some("2"));

    teardown(&mount);
    set_remembered_count(None);
}

#[wasm_bindgen_test]
async fn a_fetch_that_never_answers_times_out_to_the_fallback() {
    inject_app_config_with_provider("");
    mock_fetch_pending();

    let mount = create_mount_point();
    let _app = render_into(&mount, Login);
    wait_for(&mount, "[data-testid='login-providers-loading']").await;

    let btn = wait_for_ms(
        &mount,
        ".generic-sign-in-button",
        PROVIDERS_FETCH_TIMEOUT_MS + 2_000,
    )
    .await;
    assert_eq!(text_of(&btn), "Sign in");
    wait_for(&mount, "[data-testid='login-providers-retry']").await;

    teardown(&mount);
}

#[wasm_bindgen_test]
async fn lists_one_button_per_provider_in_order() {
    inject_app_config_with_provider("google");
    mock_fetch_json(200, TWO_PROVIDERS);

    let mount = create_mount_point();
    let _app = render_into(&mount, Login);
    wait_for(&mount, "[data-testid='login-providers']").await;

    let buttons = mount
        .query_selector_all("[data-testid='login-providers'] button")
        .unwrap();
    assert_eq!(buttons.length(), 2);

    let google = wait_for(&mount, "[data-testid='login-provider-google']").await;
    assert!(google.class_list().contains("gsi-material-button"));
    assert_eq!(
        google.get_attribute("data-provider").as_deref(),
        Some("google")
    );
    let label = google
        .query_selector(".gsi-material-button-contents")
        .unwrap()
        .expect("Google label");
    assert_eq!(text_of(&label), "Continue with Google");
    assert!(google
        .query_selector(".gsi-material-button-icon svg")
        .unwrap()
        .is_some());

    // Named okta but labelled "Acme SSO": the plain button, no Okta mark.
    let okta = wait_for(&mount, "[data-testid='login-provider-okta']").await;
    assert!(okta.class_list().contains("generic-sign-in-button"));
    assert_eq!(text_of(&okta), "Continue with Acme SSO");
    assert!(okta.query_selector("svg").unwrap().is_none());

    // Order follows the response.
    let first = buttons.item(0).unwrap();
    let first: web_sys::Element = wasm_bindgen::JsCast::dyn_into(first).unwrap();
    assert_eq!(
        first.get_attribute("data-provider").as_deref(),
        Some("google")
    );

    assert!(mount
        .query_selector("[data-testid='login-error']")
        .unwrap()
        .is_none());

    teardown(&mount);
}

#[wasm_bindgen_test]
async fn fetch_failure_falls_back_to_configured_google() {
    inject_app_config_with_provider("google");
    mock_fetch_json(500, r#"{"error":"boom"}"#);

    let mount = create_mount_point();
    let _app = render_into(&mount, Login);
    let btn = wait_for(&mount, ".gsi-material-button").await;

    let label = btn
        .query_selector(".gsi-material-button-contents")
        .unwrap()
        .expect("should have .gsi-material-button-contents span");
    assert_eq!(text_of(&label), "Continue with Google");
    assert!(btn
        .query_selector(".gsi-material-button-icon svg")
        .unwrap()
        .is_some());
    assert!(mount
        .query_selector(".okta-sign-in-button")
        .unwrap()
        .is_none());
    assert!(mount
        .query_selector(".generic-sign-in-button")
        .unwrap()
        .is_none());
    // A working button is on screen, so no retry.
    assert!(mount
        .query_selector("[data-testid='login-providers-retry']")
        .unwrap()
        .is_none());

    teardown(&mount);
}

#[wasm_bindgen_test]
async fn fetch_failure_falls_back_to_configured_okta() {
    inject_app_config_with_provider("okta");
    mock_fetch_json(404, r#"{"error":"not found"}"#);

    let mount = create_mount_point();
    let _app = render_into(&mount, Login);
    let btn = wait_for(&mount, ".okta-sign-in-button").await;

    let label = btn
        .query_selector(".okta-sign-in-button-label")
        .unwrap()
        .expect("should have .okta-sign-in-button-label span");
    assert_eq!(text_of(&label), "Continue with Okta");
    assert!(btn
        .query_selector(".okta-sign-in-button-icon svg")
        .unwrap()
        .is_some());
    assert!(mount
        .query_selector(".gsi-material-button")
        .unwrap()
        .is_none());

    teardown(&mount);
}

#[wasm_bindgen_test]
async fn fetch_failure_without_provider_offers_retry() {
    inject_app_config_with_provider("");
    mock_fetch_json(500, r#"{"error":"boom"}"#);

    let mount = create_mount_point();
    let _app = render_into(&mount, Login);
    let btn = wait_for(&mount, ".generic-sign-in-button").await;

    assert_eq!(text_of(&btn), "Sign in");
    assert!(btn.query_selector("svg").unwrap().is_none());
    let retry = wait_for(&mount, "[data-testid='login-providers-retry']").await;
    assert_eq!(text_of(&retry), "Try again");

    teardown(&mount);
}

#[wasm_bindgen_test]
async fn unknown_configured_provider_falls_back_to_generic() {
    inject_app_config_with_provider("azure-ad");
    mock_fetch_json(500, r#"{"error":"boom"}"#);

    let mount = create_mount_point();
    let _app = render_into(&mount, Login);
    let btn = wait_for(&mount, ".generic-sign-in-button").await;

    assert_eq!(text_of(&btn), "Sign in");
    assert!(btn.query_selector("svg").unwrap().is_none());

    teardown(&mount);
}

#[wasm_bindgen_test]
async fn empty_list_keeps_the_configured_button_without_retry() {
    inject_app_config_with_provider("google");
    mock_fetch_json(200, NO_PROVIDERS);

    let mount = create_mount_point();
    let _app = render_into(&mount, Login);
    wait_for(&mount, ".gsi-material-button").await;

    assert!(mount
        .query_selector("[data-testid='login-providers-retry']")
        .unwrap()
        .is_none());

    teardown(&mount);
}

#[wasm_bindgen_test]
async fn refusal_banner_names_the_listed_provider() {
    inject_app_config_with_provider("google");
    mock_fetch_json(200, TWO_PROVIDERS);

    let mount = create_mount_point();
    let _app = render_into(&mount, LoginEmailNotVerifiedOkta);
    let banner = wait_for(&mount, "[data-testid='login-error']").await;

    assert_eq!(banner.get_attribute("role").as_deref(), Some("alert"));
    assert_eq!(
        text_of(&banner),
        "Acme SSO hasn't verified your email address. Verify it with Acme SSO, then try again."
    );
    // The banner sits above the buttons.
    let card = mount.query_selector(".login-card").unwrap().unwrap();
    let html = card.inner_html();
    let banner_at = html.find("login-error").unwrap();
    let buttons_at = html.find("data-testid=\"login-providers\"").unwrap();
    assert!(banner_at < buttons_at);

    teardown(&mount);
}

#[wasm_bindgen_test]
async fn refusal_banner_never_echoes_an_unlisted_provider() {
    inject_app_config_with_provider("google");
    mock_fetch_json(200, TWO_PROVIDERS);

    let mount = create_mount_point();
    let _app = render_into(&mount, LoginEmailMissingUnlisted);
    let banner = wait_for(&mount, "[data-testid='login-error']").await;

    assert_eq!(
        text_of(&banner),
        "Your sign-in provider didn't share an email address. Allow it to share your email, or choose another option below."
    );
    assert!(!mount.inner_html().contains("evil"));

    teardown(&mount);
}

#[wasm_bindgen_test]
async fn unknown_error_code_shows_no_banner() {
    inject_app_config_with_provider("google");
    mock_fetch_json(200, TWO_PROVIDERS);

    let mount = create_mount_point();
    let _app = render_into(&mount, LoginUnknownCode);
    wait_for(&mount, "[data-testid='login-providers']").await;

    assert!(mount
        .query_selector("[data-testid='login-error']")
        .unwrap()
        .is_none());
    assert!(!mount.inner_html().contains("onerror"));

    teardown(&mount);
}

#[wasm_bindgen_test]
async fn refused_route_without_params_is_the_plain_page() {
    inject_app_config_with_provider("google");
    mock_fetch_json(200, TWO_PROVIDERS);

    let mount = create_mount_point();
    let _app = render_into(&mount, LoginRefusedNoParams);
    wait_for(&mount, "[data-testid='login-provider-google']").await;

    assert!(mount
        .query_selector("[data-testid='login-error']")
        .unwrap()
        .is_none());

    teardown(&mount);
}

#[wasm_bindgen_test]
async fn marks_follow_the_declared_kind() {
    inject_app_config_with_provider("google");
    mock_fetch_json(200, OKTA_AND_SPOOF);

    let mount = create_mount_point();
    let _app = render_into(&mount, Login);

    let okta = wait_for(&mount, "[data-testid='login-provider-okta']").await;
    assert!(okta.class_list().contains("okta-sign-in-button"));
    let label = okta
        .query_selector(".okta-sign-in-button-label")
        .unwrap()
        .expect("Okta label");
    assert_eq!(text_of(&label), "Continue with Okta");

    // Called "google" but not Google's issuer: no Google logo.
    let spoof = wait_for(&mount, "[data-testid='login-provider-google']").await;
    assert!(spoof.class_list().contains("generic-sign-in-button"));
    assert!(mount
        .query_selector(".gsi-material-button")
        .unwrap()
        .is_none());

    teardown(&mount);
}

#[wasm_bindgen_test]
async fn retry_that_fails_again_returns_to_try_again() {
    inject_app_config_with_provider("");
    mock_fetch_json(500, r#"{"error":"boom"}"#);

    let mount = create_mount_point();
    let _app = render_into(&mount, Login);
    let retry = wait_for(&mount, "[data-testid='login-providers-retry']").await;
    assert_eq!(text_of(&retry), "Try again");
    let status = wait_for(&mount, "[data-testid='login-providers-status']").await;
    assert_eq!(status.get_attribute("aria-live").as_deref(), Some("polite"));

    restore_fetch();
    mock_fetch_deferred();
    click(&retry);

    let retry = wait_for_text(
        &mount,
        "[data-testid='login-providers-retry']",
        "Trying again\u{2026}",
    )
    .await;
    assert_eq!(
        retry.get_attribute("aria-disabled").as_deref(),
        Some("true")
    );
    // The fallback button stays usable while the retry runs.
    assert!(mount
        .query_selector(".generic-sign-in-button")
        .unwrap()
        .is_some());

    release_fetch(500, r#"{"error":"boom"}"#).await;
    let retry = wait_for_text(&mount, "[data-testid='login-providers-retry']", "Try again").await;
    assert_eq!(
        retry.get_attribute("aria-disabled").as_deref(),
        Some("false")
    );
    assert!(text_of(&status).starts_with("Couldn't load sign-in options."));

    teardown(&mount);
}

#[wasm_bindgen_test]
async fn retry_that_succeeds_focuses_the_first_provider() {
    inject_app_config_with_provider("");
    mock_fetch_json(500, r#"{"error":"boom"}"#);

    let mount = create_mount_point();
    let _app = render_into(&mount, Login);
    let retry = wait_for(&mount, "[data-testid='login-providers-retry']").await;
    retry
        .dyn_ref::<web_sys::HtmlElement>()
        .unwrap()
        .focus()
        .unwrap();

    restore_fetch();
    mock_fetch_deferred();
    click(&retry);
    release_fetch(200, TWO_PROVIDERS).await;

    let google = wait_for(&mount, "[data-testid='login-provider-google']").await;
    assert!(mount
        .query_selector("[data-testid='login-providers-retry']")
        .unwrap()
        .is_none());
    let mut focused = false;
    for _ in 0..50 {
        if gloo_utils::document().active_element().as_ref() == Some(&google) {
            focused = true;
            break;
        }
        TimeoutFuture::new(20).await;
    }
    assert!(focused, "focus should move to the first provider button");

    teardown(&mount);
}
