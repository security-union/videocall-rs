// SPDX-License-Identifier: MIT OR Apache-2.0

//! Application route definitions.

use dioxus::prelude::*;
use videocall_theme::Card;

use crate::components::login::{Login, LoginRefused};
use crate::pages::device_authorize::DeviceAuthorizePage;
use crate::pages::devices::DevicesPage;
use crate::pages::home::Home;
use crate::pages::meeting::MeetingPage;
use crate::pages::meeting_settings::MeetingSettingsPage;

#[derive(Clone, Routable, PartialEq, Debug)]
pub enum Route {
    #[route("/")]
    Home {},
    #[route("/login")]
    Login {},
    /// Where meeting-api sends a refused sign-in (`APP_LOGIN_REFUSED_PATH`).
    /// The params live on their own route so plain `/login` stays param-free
    /// (a route with query params always prints a trailing `?`). The router
    /// drops undeclared params on boot, so both must be declared here.
    #[route("/login/refused?:error&:provider")]
    LoginRefused {
        error: Option<String>,
        provider: Option<String>,
    },
    #[route("/devices", DevicesPage)]
    Devices {},
    #[route("/devices/authorize?:request", DeviceAuthorizePage)]
    DeviceAuthorize { request: String },
    #[route("/meeting/:id/settings")]
    MeetingSettings { id: String },
    #[route("/meeting/:id", MeetingPage)]
    Meeting { id: String },
    #[route("/meeting/:id/:webtransport_enabled", MeetingPage2)]
    Meeting2 {
        id: String,
        webtransport_enabled: String,
    },
    #[route("/404")]
    NotFound {},
    /// Any other URL. Without this the router renders its own parse error.
    #[route("/:..segments", UnknownRoute)]
    Unknown { segments: Vec<String> },
}

/// Wrapper component for MeetingSettings route.
#[component]
fn MeetingSettings(id: String) -> Element {
    rsx! { MeetingSettingsPage { id } }
}

/// Wrapper component for Meeting2 route that passes only `id` to MeetingPage.
#[component]
fn MeetingPage2(id: String, webtransport_enabled: String) -> Element {
    rsx! { MeetingPage { id: id } }
}

/// Catch-all wrapper: an unknown URL shows the same page as `/404`.
#[component]
fn UnknownRoute(segments: Vec<String>) -> Element {
    let _ = segments;
    rsx! { NotFound {} }
}

/// Simple 404 page component.
#[component]
fn NotFound() -> Element {
    rsx! {
        div { class: "screen-center surface-grouped",
            Card { class: "status-card",
                h1 { class: "text-large-title", "404" }
                p { class: "text-body text-secondary", "Page not found" }
                a { href: "/", class: "btn btn-prominent", "Go Home" }
            }
        }
    }
}

// `#[wasm_bindgen_test]` so CI's wasm lib test binary runs these too.
#[cfg(test)]
mod tests {
    use super::Route;
    use videocall_meeting_types::login::{
        APP_LOGIN_REFUSED_PATH, LOGIN_ERROR_PARAM, PROVIDER_PARAM,
    };
    use wasm_bindgen_test::wasm_bindgen_test;

    /// The route macro takes a literal, so pin it to meeting-api's constants.
    #[wasm_bindgen_test]
    fn refused_route_matches_the_backend_redirect() {
        let route = Route::LoginRefused {
            error: Some("EMAIL_MISSING".to_string()),
            provider: Some("okta".to_string()),
        };
        assert_eq!(
            route.to_string(),
            format!(
                "{APP_LOGIN_REFUSED_PATH}?{LOGIN_ERROR_PARAM}=EMAIL_MISSING&{PROVIDER_PARAM}=okta"
            )
        );
    }

    #[wasm_bindgen_test]
    fn login_route_prints_without_a_query() {
        assert_eq!(Route::Login {}.to_string(), "/login");
        assert_eq!("/login".parse::<Route>().ok(), Some(Route::Login {}));
    }

    /// A refused sign-in lands on `/login/refused?error=..&provider=..`; the
    /// route must keep both or the banner never shows.
    #[wasm_bindgen_test]
    fn refused_route_keeps_its_params() {
        assert_eq!(
            "/login/refused?error=EMAIL_NOT_VERIFIED&provider=google"
                .parse::<Route>()
                .ok(),
            Some(Route::LoginRefused {
                error: Some("EMAIL_NOT_VERIFIED".to_string()),
                provider: Some("google".to_string()),
            })
        );
        assert_eq!(
            "/login/refused".parse::<Route>().ok(),
            Some(Route::LoginRefused {
                error: None,
                provider: None,
            })
        );
    }
}
