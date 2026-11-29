// SPDX-License-Identifier: MIT OR Apache-2.0

//! Context providers for the application
//!
//! This module centralises shared state that needs to be accessed across
//! the component tree through Dioxus context providers.

use dioxus::prelude::*;
use videocall_client::VideoCallClient;

/// Wrapper for the display name signal used as context.
#[derive(Clone, Copy)]
pub struct DisplayNameCtx(pub Signal<Option<String>>);

/// Local user's audio level signal, provided as context so that child
/// components (e.g. Host) can subscribe to audio-level updates without
/// forcing the parent AttendantsComponent to re-render.
#[derive(Clone, Copy)]
pub struct LocalAudioLevelCtx(pub Signal<f32>);

/// VideoCallClient context for sharing the client instance across components.
pub type VideoCallClientCtx = VideoCallClient;

/// Holds meeting timing information shared via context.
#[derive(Clone, PartialEq, Default)]
pub struct MeetingTime {
    pub call_start_time: Option<f64>,
    pub meeting_start_time: Option<f64>,
}

pub type MeetingTimeCtx = Signal<MeetingTime>;

/// Per-peer media state tracked by the shared diagnostics subscriber.
#[derive(Clone, Default, PartialEq)]
pub struct PeerMediaState {
    pub audio_enabled: bool,
    pub video_enabled: bool,
    pub screen_enabled: bool,
}

/// Shared map of per-peer media state signals, provided as a Dioxus context.
///
/// A single async task subscribes to the diagnostics broadcast channel and
/// updates per-peer signals.  Each `PeerTile` reads only its own
/// `Signal<PeerMediaState>`, so a state change for peer A does not cause
/// peer B's tile to re-render.
pub type PeerStatusMap = Signal<std::collections::HashMap<String, Signal<PeerMediaState>>>;

/// Holds meeting host information shared via context.
#[derive(Clone, PartialEq, Default)]
#[allow(dead_code)]
pub struct MeetingHost {
    pub host_user_id: Option<String>,
}

impl MeetingHost {
    #[allow(dead_code)]
    pub fn is_host(&self, user_id: &str) -> bool {
        self.host_user_id.as_deref() == Some(user_id)
    }
}

#[allow(dead_code)]
pub type MeetingHostCtx = Signal<MeetingHost>;

// ---------------------------------------------------------------------------
// Local-storage helpers
// ---------------------------------------------------------------------------

const STORAGE_KEY: &str = "vc_display_name";

/// The saved name, normalized, if it passes the shared display-name rule.
///
/// A saved name that fails the rule (written by a build with an older rule)
/// is removed from `localStorage` here, so every reader (auto-join, waiting
/// room, home page) sees "no saved name" and the name prompt appears.
pub fn load_display_name_from_storage() -> Option<String> {
    let raw = web_sys::window()
        .and_then(|w| w.local_storage().ok().flatten())
        .and_then(|storage| storage.get_item(STORAGE_KEY).ok().flatten());
    let valid = valid_saved_name(raw.as_deref());
    if raw.is_some() && valid.is_none() {
        clear_display_name_from_storage();
    }
    valid
}

/// The normalized name when `saved` passes `validate_display_name`.
pub fn valid_saved_name(saved: Option<&str>) -> Option<String> {
    saved.and_then(|name| validate_display_name(name).ok())
}

/// Why the server refused the display name on join.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NameRefusal {
    /// The name breaks the display-name rule (`INVALID_DISPLAY_NAME`).
    /// It fails everywhere, so the saved copy should be dropped.
    Invalid(String),
    /// The name looks like the host's (`DISPLAY_NAME_LOOKALIKE`). It is
    /// refused in this meeting only, so the saved copy stays.
    LooksLikeHost(String),
}

/// The server's display-name refusal carried by `error`, with its message,
/// or `None` when the join failed for another reason.
pub fn name_refusal(error: &videocall_meeting_client::ApiError) -> Option<NameRefusal> {
    let api_error = error.api_error()?;
    match api_error.code.as_str() {
        "INVALID_DISPLAY_NAME" => Some(NameRefusal::Invalid(api_error.message)),
        "DISPLAY_NAME_LOOKALIKE" => Some(NameRefusal::LooksLikeHost(api_error.message)),
        _ => None,
    }
}

pub fn save_display_name_to_storage(display_name: &str) {
    if let Some(storage) = web_sys::window().and_then(|w| w.local_storage().ok().flatten()) {
        let _ = storage.set_item(STORAGE_KEY, display_name);
    }
}

/// Remove the display name from `localStorage` entirely (e.g. on logout).
pub fn clear_display_name_from_storage() {
    if let Some(storage) = web_sys::window().and_then(|w| w.local_storage().ok().flatten()) {
        let _ = storage.remove_item(STORAGE_KEY);
    }
}

// ---------------------------------------------------------------------------
// Persistent local user ID
// ---------------------------------------------------------------------------

const USER_ID_STORAGE_KEY: &str = "vc_user_id";

/// Get or create a persistent local user ID.
///
/// When OAuth is enabled the meeting API provides the `user_id` from the
/// identity service.  When OAuth is disabled we generate a unique identifier
/// and persist it in `localStorage` so the same browser always presents the
/// same identity.
pub fn get_or_create_local_user_id() -> String {
    let window = web_sys::window().expect("no window");
    if let Some(storage) = window.local_storage().ok().flatten() {
        if let Ok(Some(id)) = storage.get_item(USER_ID_STORAGE_KEY) {
            if !id.is_empty() {
                return id;
            }
        }
        let id = generate_local_id();
        let _ = storage.set_item(USER_ID_STORAGE_KEY, &id);
        id
    } else {
        // localStorage unavailable — generate an ephemeral ID.
        generate_local_id()
    }
}

/// Generate a unique identifier from the current timestamp and a random
/// component.  We intentionally avoid pulling in the `uuid` crate to keep
/// the WASM binary small.
fn generate_local_id() -> String {
    use js_sys::Math;
    let millis = web_time::SystemTime::now()
        .duration_since(web_time::SystemTime::UNIX_EPOCH)
        .unwrap()
        .as_millis();
    let rand = (Math::random() * 1_000_000_000.0) as u64;
    format!("{millis:x}-{rand:x}")
}

// ---------------------------------------------------------------------------
// Legacy storage migration
// ---------------------------------------------------------------------------

/// Migrate old `localStorage` keys to their current names (one-time).
///
/// Earlier builds stored the display name under `vc_username`.  This helper
/// copies the value to `vc_display_name` and removes the old key so that
/// returning users keep their name without manual re-entry.
pub fn migrate_legacy_storage() {
    let window = web_sys::window().expect("no window");
    if let Some(storage) = window.local_storage().ok().flatten() {
        // Migrate vc_username -> vc_display_name
        if storage.get_item(STORAGE_KEY).ok().flatten().is_none() {
            if let Ok(Some(old_val)) = storage.get_item("vc_username") {
                let _ = storage.set_item(STORAGE_KEY, &old_val);
                let _ = storage.remove_item("vc_username");
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Validation helpers (re-exported from shared crate)
// ---------------------------------------------------------------------------

pub use videocall_types::validation::{
    email_to_display_name, is_valid_meeting_id, validate_display_name, DISPLAY_NAME_MAX_LEN,
    DISPLAY_NAME_MAX_SCALARS,
};
