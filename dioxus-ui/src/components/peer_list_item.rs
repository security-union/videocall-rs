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
 *
 * Unless you explicitly state otherwise, any contribution intentionally
 * submitted for inclusion in the work by you, as defined in the Apache-2.0
 * license, shall be dual licensed as above, without any additional terms or
 * conditions.
 */

use dioxus::prelude::*;
use videocall_theme::{icons, Icon};

#[component]
pub fn PeerListItem(
    name: String,
    #[props(default)] tooltip: String,
    #[props(default)] is_host: bool,
    #[props(default)] is_self: bool,
    #[props(default = true)] muted: bool,
    #[props(default = false)] speaking: bool,
) -> Element {
    let effective_tooltip = if tooltip.is_empty() {
        name.clone()
    } else {
        tooltip.clone()
    };
    let title = if is_host {
        format!("Host: {effective_tooltip}")
    } else {
        effective_tooltip
    };

    let mic_class = if speaking {
        "peer_item_mic speaking"
    } else {
        "peer_item_mic"
    };

    let indicator = match (is_self, is_host) {
        (true, true) => Some("(You/Host)"),
        (true, false) => Some("(You)"),
        (false, true) => Some("(Host)"),
        (false, false) => None,
    };

    rsx! {
        li { class: "peer_item list-row", title,
            div { class: "peer_item_icon",
                Icon { glyph: &icons::AVATAR, size: "40px", "aria-hidden": "true" }
            }
            div { class: "peer_item_text list-row-label",
                span { class: "peer_item_name", dir: "auto", "{name}" }
                if let Some(label) = indicator {
                    span { class: "badge", "{label}" }
                }
            }
            div { class: "{mic_class}",
                Icon { glyph: if muted { &icons::MIC_OFF } else { &icons::MIC }, "aria-hidden": "true" }
            }
        }
    }
}
