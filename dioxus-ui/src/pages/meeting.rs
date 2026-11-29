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

use crate::components::attendants::AttendantsComponent;
use crate::components::waiting_room::WaitingRoom;
use crate::constants::{
    actix_websocket_base, e2ee_enabled, oauth_enabled, webtransport_enabled, webtransport_host_base,
};
use crate::context::{
    clear_display_name_from_storage, get_or_create_local_user_id, load_display_name_from_storage,
    name_refusal, save_display_name_to_storage, validate_display_name, DisplayNameCtx, NameRefusal,
};
use crate::meeting_api::{join_meeting, JoinError, JoinMeetingResponse};
use dioxus::prelude::*;
use videocall_client::Callback as VcCallback;
use videocall_client::{VideoCallClient, VideoCallClientOptions};
use videocall_theme::{icons, Button, ButtonType, ButtonVariant, Card, Icon, Spinner, TextField};
use web_sys::window;

use crate::auth::{check_session, get_user_profile, logout, UserProfile};
use crate::routing::Route;

/// Meeting participant status from the API
#[derive(Clone, PartialEq, Debug)]
pub enum MeetingStatus {
    NotJoined,
    Joining,
    WaitingForMeeting {
        observer_token: String,
    },
    Waiting {
        observer_token: String,
    },
    Admitted {
        is_host: bool,
        host_display_name: Option<String>,
        host_user_id: Option<String>,
        room_token: String,
        waiting_room_enabled: bool,
    },
    Rejected,
    Error(String),
}

#[component]
pub fn MeetingPage(id: String) -> Element {
    let mut display_name_ctx = use_context::<DisplayNameCtx>();
    let mut auth_checked = use_signal(|| false);
    let navigator = use_navigator();
    let mut user_profile = use_signal(|| None::<UserProfile>);
    let mut meeting_status = use_signal(|| MeetingStatus::NotJoined);
    let mut host_display_name = use_signal(|| None::<String>);
    let mut host_user_id = use_signal(|| None::<String>);
    let mut current_user_id = use_signal(|| None::<String>);
    let mut came_from_waiting_room = use_signal(|| false);

    // Separate signal that tracks only the observer token for the WaitingForMeeting
    // state. The observer `use_effect` subscribes to THIS signal instead of
    // `meeting_status`, breaking the circular dependency that caused a
    // `RefCell already borrowed` panic in dioxus-core when `on_meeting_activated`
    // set `meeting_status` and the effect tried to re-run synchronously.
    let mut observer_token_signal = use_signal(|| None::<String>);

    let initial_username: String = if let Some(name) = (display_name_ctx.0)() {
        name
    } else {
        load_display_name_from_storage().unwrap_or_default()
    };
    let mut input_value_state = use_signal(|| initial_username);
    // Shown above the name prompt: why the last name was not accepted.
    let mut name_notice = use_signal(|| None::<String>);
    // Set once the auto-join has fired for the current name; cleared when the
    // server refuses the name, so the next name submitted joins again.
    let mut auto_join_attempted = use_signal(|| false);

    // The server refused the name: show the name prompt with its message and
    // the refused name left in the field to edit.
    let mut on_name_refused = move |refusal: NameRefusal| {
        let notice = match refusal {
            NameRefusal::Invalid(message) => {
                // The name fails everywhere: drop it from storage.
                clear_display_name_from_storage();
                message
            }
            // Valid in other meetings: keep it saved.
            NameRefusal::LooksLikeHost(message) => message,
        };
        observer_token_signal.set(None);
        name_notice.set(Some(if notice.trim().is_empty() {
            "That name was not accepted. Please choose another.".to_string()
        } else {
            notice
        }));
        auto_join_attempted.set(false);
        meeting_status.set(MeetingStatus::NotJoined);
        (display_name_ctx.0).set(None);
    };

    // Auth check effect
    use_effect(move || {
        if oauth_enabled().unwrap_or(false) {
            wasm_bindgen_futures::spawn_local(async move {
                match check_session().await {
                    Ok(_) => auth_checked.set(true),
                    Err(_) => {
                        if let Some(win) = window() {
                            if let Ok(current_url) = win.location().href() {
                                // Store the return URL in sessionStorage before
                                // navigating to /login. Dioxus 0.7's router strips
                                // unrecognized query params via history.replaceState,
                                // so we cannot rely on ?returnTo= surviving in the URL.
                                match win.session_storage() {
                                    Ok(Some(storage)) => {
                                        if storage
                                            .set_item("vc_oauth_return_to", &current_url)
                                            .is_err()
                                        {
                                            log::warn!("Failed to write vc_oauth_return_to to sessionStorage — post-login redirect will fall back to app root");
                                        }
                                    }
                                    _ => {
                                        log::warn!("sessionStorage unavailable — post-login redirect will fall back to app root");
                                    }
                                }
                                let _ = win.location().set_href("/login");
                            }
                        }
                    }
                }
            });
        } else {
            auth_checked.set(true);
        }
    });

    // Fetch user profile
    use_effect(move || {
        let auth_done = auth_checked();
        if auth_done && oauth_enabled().unwrap_or(false) {
            wasm_bindgen_futures::spawn_local(async move {
                if let Ok(profile) = get_user_profile().await {
                    user_profile.set(Some(profile));
                }
            });
        }
    });

    // When WaitingForMeeting, create an observer WebSocket client that receives
    // a push notification when the host activates the meeting, replacing the
    // old 2-second polling loop.
    //
    // IMPORTANT: This effect subscribes to `observer_token_signal` (NOT
    // `meeting_status`) to avoid a circular reactive dependency. The
    // `on_meeting_activated` callback sets `meeting_status` to Admitted (or
    // another variant) and clears `observer_token_signal` to None. Because the
    // effect only watches `observer_token_signal`, writing to `meeting_status`
    // does not cause re-entrant execution of this effect.
    let mut observer_client = use_signal(|| None::<VideoCallClient>);
    {
        let meeting_id = id.clone();
        use_effect(move || {
            let observer_token = match observer_token_signal() {
                Some(t) if !t.is_empty() => t,
                _ => {
                    // Clean up observer client when leaving WaitingForMeeting
                    if let Some(client) = observer_client.write().take() {
                        let _ = client.disconnect();
                    }
                    return;
                }
            };

            let meeting_id = meeting_id.clone();
            let display_name = input_value_state();

            // Build observer lobby URLs using the observer token
            let lobby_url = |base: &str| format!("{base}/lobby?token={observer_token}");
            let websocket_urls: Vec<String> = actix_websocket_base()
                .unwrap_or_default()
                .split(',')
                .map(&lobby_url)
                .collect();
            let webtransport_urls: Vec<String> = webtransport_host_base()
                .unwrap_or_default()
                .split(',')
                .map(&lobby_url)
                .collect();

            // Use the user's ID so the server can match
            // push-notification `target_user_id` to this observer client.
            let user_id_for_client = current_user_id().unwrap_or_else(|| display_name.clone());

            let opts = VideoCallClientOptions {
                user_id: user_id_for_client,
                meeting_id: meeting_id.clone(),
                websocket_urls,
                webtransport_urls,
                enable_e2ee: false,
                enable_webtransport: webtransport_enabled().unwrap_or(false),
                on_connected: VcCallback::from(move |_| {
                    log::info!("Observer connection established (waiting for meeting)");
                }),
                on_connection_lost: VcCallback::from(move |_| {
                    log::warn!("Observer connection lost (waiting for meeting)");
                }),
                on_peer_added: VcCallback::noop(),
                on_peer_first_frame: VcCallback::noop(),
                on_peer_removed: None,
                get_peer_video_canvas_id: VcCallback::from(|id| id),
                get_peer_screen_canvas_id: VcCallback::from(|id| id),
                enable_diagnostics: false,
                diagnostics_update_interval_ms: None,
                enable_health_reporting: false,
                health_reporting_interval_ms: None,
                on_encoder_settings_update: None,
                rtt_testing_period_ms: 3000,
                rtt_probe_interval_ms: None,
                on_meeting_info: None,
                on_meeting_ended: None,
                on_meeting_activated: Some(VcCallback::from({
                    let meeting_id = meeting_id.clone();
                    move |_| {
                        log::info!("Meeting activated push received, re-joining...");
                        let meeting_id = meeting_id.clone();
                        let display_name = display_name.clone();
                        // Use spawn_local instead of dioxus::spawn because
                        // this callback fires from a WebSocket message
                        // handler (Inner::on_inbound_media) which runs
                        // outside any Dioxus runtime context. Calling
                        // dioxus::spawn() here would panic.
                        wasm_bindgen_futures::spawn_local(async move {
                            // Clear the observer token FIRST so the observer
                            // effect tears down the client without re-entering.
                            observer_token_signal.set(None);

                            match join_meeting(&meeting_id, Some(&display_name)).await {
                                Ok(response) => {
                                    let effective_user_id = if response.user_id.is_empty() {
                                        get_or_create_local_user_id()
                                    } else {
                                        response.user_id.clone()
                                    };
                                    current_user_id.set(Some(effective_user_id));
                                    let determined_host = response.host_display_name.clone();
                                    let determined_host_uid = response.host_user_id.clone();
                                    let wr_enabled = response.waiting_room_enabled.unwrap_or(true);
                                    host_display_name.set(determined_host.clone());
                                    host_user_id.set(determined_host_uid.clone());
                                    match response.status.as_str() {
                                        "admitted" => {
                                            if let Some(token) = response.room_token {
                                                meeting_status.set(MeetingStatus::Admitted {
                                                    is_host: response.is_host,
                                                    host_display_name: determined_host,
                                                    host_user_id: determined_host_uid,
                                                    room_token: token,
                                                    waiting_room_enabled: wr_enabled,
                                                });
                                            } else {
                                                meeting_status.set(MeetingStatus::Error(
                                                    "Admitted but no room token".to_string(),
                                                ));
                                            }
                                        }
                                        "waiting" => {
                                            let obs_token =
                                                response.observer_token.unwrap_or_default();
                                            came_from_waiting_room.set(true);
                                            // Also set observer_token_signal for
                                            // the Waiting state (observer stays alive).
                                            observer_token_signal.set(Some(obs_token.clone()));
                                            meeting_status.set(MeetingStatus::Waiting {
                                                observer_token: obs_token,
                                            });
                                        }
                                        "rejected" => {
                                            meeting_status.set(MeetingStatus::Rejected);
                                        }
                                        _ => meeting_status.set(MeetingStatus::Error(format!(
                                            "Unknown status: {}",
                                            response.status
                                        ))),
                                    }
                                }
                                Err(e) => match name_refusal(&e) {
                                    Some(refusal) => on_name_refused(refusal),
                                    None => {
                                        meeting_status.set(MeetingStatus::Error(e.to_string()));
                                    }
                                },
                            }
                        });
                    }
                })),
                on_participant_admitted: None,
                on_participant_rejected: None,
                on_waiting_room_updated: None,
                on_speaking_changed: None,
                on_audio_level_changed: None,
                vad_threshold: None,
                on_peer_left: None,
                on_peer_joined: None,
            };

            let mut client = VideoCallClient::new(opts);
            if let Err(e) = client.connect() {
                log::error!("Failed to connect observer client: {e}");
            }
            observer_client.set(Some(client));
        });
    }

    // Logout handler
    let on_logout = move |_| {
        let navigator = navigator;
        wasm_bindgen_futures::spawn_local(async move {
            let _ = logout().await;
            navigator.push(Route::Login {});
        });
    };

    // Early return for auth check
    if !auth_checked() && oauth_enabled().unwrap_or(false) {
        return rsx! {
            div { class: "screen-center prejoin-screen",
                div { class: "prejoin-status",
                    Spinner { large: true, label: None }
                    p { class: "text-body", "Checking authentication..." }
                }
            }
        };
    }

    // Join meeting handler
    let on_join_meeting = {
        let meeting_id = id.clone();
        move || {
            let meeting_id = meeting_id.clone();
            let display_name = input_value_state();
            meeting_status.set(MeetingStatus::Joining);

            wasm_bindgen_futures::spawn_local(async move {
                match join_meeting(&meeting_id, Some(&display_name)).await {
                    Ok(response) => {
                        // Use the API-provided user_id when available;
                        // fall back to a locally-generated stable UUID
                        // so non-OAuth users still get a persistent identity.
                        let effective_user_id = if response.user_id.is_empty() {
                            get_or_create_local_user_id()
                        } else {
                            response.user_id.clone()
                        };
                        current_user_id.set(Some(effective_user_id.clone()));
                        let determined_host = if response.is_host {
                            Some(display_name.clone())
                        } else {
                            response.host_display_name.clone()
                        };
                        // Use the API-provided host_user_id; if the current user
                        // is the host and the API didn't include it, fall back to
                        // the effective_user_id we just computed.
                        let determined_host_uid = response.host_user_id.clone().or_else(|| {
                            if response.is_host {
                                Some(effective_user_id.clone())
                            } else {
                                None
                            }
                        });
                        let wr_enabled = response.waiting_room_enabled.unwrap_or(true);
                        host_display_name.set(determined_host.clone());
                        host_user_id.set(determined_host_uid.clone());
                        match response.status.as_str() {
                            "admitted" => {
                                observer_token_signal.set(None);
                                if let Some(token) = response.room_token {
                                    meeting_status.set(MeetingStatus::Admitted {
                                        is_host: response.is_host,
                                        host_display_name: determined_host,
                                        host_user_id: determined_host_uid,
                                        room_token: token,
                                        waiting_room_enabled: wr_enabled,
                                    });
                                } else {
                                    meeting_status.set(MeetingStatus::Error(
                                        "Admitted but no room token".to_string(),
                                    ));
                                }
                            }
                            "waiting_for_meeting" => {
                                let obs_token = response.observer_token.unwrap_or_default();
                                observer_token_signal.set(Some(obs_token.clone()));
                                meeting_status.set(MeetingStatus::WaitingForMeeting {
                                    observer_token: obs_token,
                                });
                            }
                            "waiting" => {
                                let obs_token = response.observer_token.unwrap_or_default();
                                observer_token_signal.set(Some(obs_token.clone()));
                                came_from_waiting_room.set(true);
                                meeting_status.set(MeetingStatus::Waiting {
                                    observer_token: obs_token,
                                });
                            }
                            "rejected" => {
                                observer_token_signal.set(None);
                                meeting_status.set(MeetingStatus::Rejected);
                            }
                            _ => {
                                observer_token_signal.set(None);
                                meeting_status.set(MeetingStatus::Error(format!(
                                    "Unknown status: {}",
                                    response.status
                                )));
                            }
                        }
                    }
                    Err(JoinError::MeetingNotActive) => {
                        // Fallback for older server versions that still return 400
                        observer_token_signal.set(Some(String::new()));
                        meeting_status.set(MeetingStatus::WaitingForMeeting {
                            observer_token: String::new(),
                        });
                    }
                    Err(e) => match name_refusal(&e) {
                        Some(refusal) => on_name_refused(refusal),
                        None => {
                            observer_token_signal.set(None);
                            meeting_status.set(MeetingStatus::Error(e.to_string()));
                        }
                    },
                }
            });
        }
    };

    // Handle waiting room admission
    let on_admitted = {
        move |status: JoinMeetingResponse| {
            let determined_host = status.host_display_name.clone();
            let determined_host_uid = status.host_user_id.clone();
            let wr_enabled = status.waiting_room_enabled.unwrap_or(true);
            let token = status.room_token.unwrap_or_default();
            host_display_name.set(determined_host.clone());
            host_user_id.set(determined_host_uid.clone());
            observer_token_signal.set(None);
            meeting_status.set(MeetingStatus::Admitted {
                is_host: false,
                host_display_name: determined_host,
                host_user_id: determined_host_uid,
                room_token: token,
                waiting_room_enabled: wr_enabled,
            });
        }
    };

    let on_rejected = move |_| {
        observer_token_signal.set(None);
        meeting_status.set(MeetingStatus::Rejected);
    };

    let on_cancel_waiting = {
        let meeting_id = id.clone();
        move |_| {
            let meeting_id = meeting_id.clone();
            wasm_bindgen_futures::spawn_local(async move {
                let _ = crate::meeting_api::leave_meeting(&meeting_id).await;
                if let Some(w) = web_sys::window() {
                    let _ = w.location().set_href("/");
                }
            });
        }
    };

    // Auto-join: when the username is already set and the meeting status is
    // NotJoined, trigger the join flow automatically so the user does not
    // have to interact with a redundant form.
    {
        let mut on_join = on_join_meeting.clone();
        use_effect(move || {
            let has_username = (display_name_ctx.0)().is_some();
            let is_not_joined = matches!(meeting_status(), MeetingStatus::NotJoined);
            if has_username && is_not_joined && !auto_join_attempted() {
                auto_join_attempted.set(true);
                on_join();
            }
        });
    }

    let maybe_username = (display_name_ctx.0)();
    let current_meeting_status = meeting_status();
    let should_auto_join = came_from_waiting_room();

    rsx! {
        match (&maybe_username, &current_meeting_status) {
            // User is admitted - show the meeting
            (Some(username), MeetingStatus::Admitted { is_host, host_display_name, host_user_id, room_token, waiting_room_enabled }) => rsx! {
                AttendantsComponent {
                    display_name: username.clone(),
                    id: id.clone(),
                    webtransport_enabled: webtransport_enabled().unwrap_or(false),
                    e2ee_enabled: e2ee_enabled().unwrap_or(false),
                    user_name: user_profile().as_ref().map(|p| p.name.clone()),
                    user_id: current_user_id()
                        .or_else(|| user_profile().as_ref().map(|p| p.user_id.clone()))
                        .or_else(|| Some(get_or_create_local_user_id())),
                    on_logout: Some(EventHandler::new(on_logout)),
                    host_display_name: host_display_name.clone(),
                    host_user_id: host_user_id.clone(),
                    auto_join: should_auto_join,
                    is_owner: *is_host,
                    room_token: room_token.clone(),
                    waiting_room_enabled: *waiting_room_enabled,
                }
            },

            // Waiting room
            (Some(_), MeetingStatus::Waiting { observer_token }) => rsx! {
                WaitingRoom {
                    meeting_id: id.clone(),
                    user_id: current_user_id().unwrap_or_default(),
                    display_name: input_value_state(),
                    observer_token: observer_token.clone(),
                    on_admitted: on_admitted,
                    on_rejected: on_rejected,
                    on_cancel: on_cancel_waiting,
                }
            },

            // Waiting for host to start
            (Some(_), MeetingStatus::WaitingForMeeting { .. }) => rsx! {
                div { class: "screen-center prejoin-screen",
                    Card { class: "prejoin-card",
                        div { class: "waiting-room-icon",
                            // Raw: a div, where Spinner renders a span.
                            div { class: "spinner spinner-lg" }
                        }
                        h2 { class: "text-title-2", "Waiting for meeting to start" }
                        p { class: "waiting-room-message text-secondary",
                            "The host hasn't started this meeting yet. You'll automatically join once the meeting begins."
                        }
                        Button {
                            onclick: move |_| {
                                if let Some(w) = web_sys::window() {
                                    let _ = w.location().set_href("/");
                                }
                            },
                            "Leave"
                        }
                    }
                }
            },

            // Rejected
            (Some(_), MeetingStatus::Rejected) => rsx! {
                div { class: "screen-center prejoin-screen",
                    Card { class: "prejoin-card",
                        Icon { glyph: &icons::ERROR, size: "64", stroke_width: "1.5", class: "prejoin-icon prejoin-icon-danger", "aria-hidden": "true" }
                        h2 { class: "text-title-2", "Entry denied" }
                        p { class: "text-secondary", "The meeting host has denied your request to join." }
                        Button {
                            variant: ButtonVariant::Prominent,
                            onclick: move |_| {
                                if let Some(w) = web_sys::window() { let _ = w.location().set_href("/"); }
                            },
                            "Return to Home"
                        }
                    }
                }
            },

            // Error
            (Some(_), MeetingStatus::Error(error)) => rsx! {
                div { class: "error-container screen-center prejoin-screen",
                    Card { class: "prejoin-card",
                        Icon { glyph: &icons::ALERT, size: "64", stroke_width: "1.5", class: "prejoin-icon prejoin-icon-warning", "aria-hidden": "true" }
                        h2 { class: "text-title-2", "Unable to join" }
                        p { class: "text-secondary", "{error}" }
                        Button {
                            variant: ButtonVariant::Prominent,
                            onclick: move |_| {
                                if let Some(w) = web_sys::window() { let _ = w.location().set_href("/"); }
                            },
                            "Return to Home"
                        }
                    }
                }
            },

            // Joining in progress
            (Some(_), MeetingStatus::Joining) => {
                let display_name = maybe_username.as_deref().unwrap_or("...");
                rsx! {
                    div { class: "screen-center prejoin-screen",
                        div { class: "prejoin-status",
                            Spinner { large: true, label: None }
                            p { class: "text-body",
                                "Joining as "
                                strong { dir: "auto", "{display_name}" }
                                "..."
                            }
                        }
                    }
                }
            },

            // No username set, or waiting for auto-join to fire
            _ => {
                if maybe_username.is_none() {
                    // Show inline display name prompt instead of redirecting
                    rsx! {
                        div { class: "screen-center prejoin-screen",
                            Card { class: "prejoin-card",
                                h2 { class: "text-title-2", "Enter your display name" }
                                p { class: "text-subheadline text-secondary",
                                    "Choose a name to join the meeting"
                                }
                                if let Some(notice) = name_notice() {
                                    p { class: "field-error",
                                        role: "alert",
                                        "data-testid": "display-name-notice",
                                        "{notice}"
                                    }
                                }
                                form { class: "field prejoin-form",
                                    onsubmit: move |e| {
                                        e.prevent_default();
                                        let raw = input_value_state();
                                        match validate_display_name(&raw) {
                                            Ok(valid_name) => {
                                                name_notice.set(None);
                                                save_display_name_to_storage(&valid_name);
                                                input_value_state.set(valid_name.clone());
                                                (display_name_ctx.0).set(Some(valid_name));
                                            }
                                            Err(msg) => {
                                                name_notice.set(Some(msg));
                                            }
                                        }
                                    },
                                    TextField {
                                        "data-testid": "display-name-input",
                                        "aria-label": "Display name",
                                        r#type: "text",
                                        placeholder: "Enter your display name",
                                        required: true,
                                        // Quoted: `autofocus` is both a global and
                                        // an input attribute (ambiguous bare).
                                        "autofocus": crate::platform::autofocus_allowed(),
                                        value: "{input_value_state}",
                                        oninput: move |e: Event<FormData>| {
                                            input_value_state.set(e.value());
                                        },
                                    }
                                    Button {
                                        button_type: ButtonType::Submit,
                                        variant: ButtonVariant::Prominent,
                                        block: true,
                                        "Join Meeting"
                                    }
                                }
                            }
                        }
                    }
                } else {
                    // Username is set; the auto-join effect will fire momentarily
                    let display_name = maybe_username.as_deref().unwrap_or("Unknown");
                    rsx! {
                        div { class: "screen-center prejoin-screen",
                            div { class: "prejoin-status",
                                Spinner { large: true, label: None }
                                p { class: "text-body",
                                    "Joining as "
                                    strong { dir: "auto", "{display_name}" }
                                    "..."
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}
