/*
 * Copyright 2025 Security Union LLC
 * Licensed under MIT OR Apache-2.0
 */

//! Okta-branded sign-in button with the Okta logo and matching
//! dark-theme styling consistent with the Google GSI button appearance.

use dioxus::prelude::*;
use videocall_theme::{Button, ButtonSize};

#[component]
pub fn OktaSignInButton(
    onclick: EventHandler<MouseEvent>,
    /// Visible label. The login page says "Continue with <display name>".
    #[props(default = "Sign in with Okta".to_string())]
    label: String,
    /// `data-testid` on the button.
    #[props(default)]
    testid: Option<String>,
    /// `data-provider` on the button: the provider name it signs in with.
    #[props(default)]
    provider: Option<String>,
) -> Element {
    rsx! {
        Button {
            size: ButtonSize::Large,
            block: true,
            class: "okta-sign-in-button",
            onclick: move |e| onclick.call(e),
            "data-testid": testid,
            "data-provider": provider,
            span { class: "okta-sign-in-button-icon",
                svg {
                    view_box: "0 0 24 24",
                    xmlns: "http://www.w3.org/2000/svg",
                    "aria-hidden": "true",
                    circle { cx: "12", cy: "12", r: "12", fill: "#007DC1" }
                    circle { cx: "12", cy: "12", r: "5", fill: "#FFFFFF" }
                }
            }
            span { class: "okta-sign-in-button-label", "{label}" }
        }
    }
}
