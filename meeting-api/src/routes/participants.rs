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

//! Handlers for participant actions: join, leave, status, list participants.

use axum::{
    extract::{Path, Query, State},
    Json,
};
use chrono::Utc;
use serde::Deserialize;
use videocall_meeting_types::{
    requests::JoinMeetingRequest,
    responses::{APIResponse, ParticipantStatusResponse},
};
use videocall_types::validation::{
    display_name_or_fallback, is_lookalike, parse_display_name, DisplayName,
};

use crate::auth::{AuthVia, CliOrBrowserUser};
use crate::db::{meetings as db_meetings, participants as db_participants, MeetingRow};
use crate::error::AppError;
use crate::nats_events;
use crate::state::AppState;
use crate::token::{generate_observer_token, generate_room_token};

/// Query of `GET /status`.
#[derive(Debug, Default, Deserialize)]
pub struct StatusQuery {
    /// This device session's display name, for its room token only.
    pub display_name: Option<String>,
}

/// POST /api/v1/meetings/{meeting_id}/join
///
/// If the meeting doesn't exist, create it with the joining user as host.
/// Hosts are auto-admitted and receive a room_token immediately.
/// Attendees enter the waiting room.
///
/// CLI credentials never create a meeting. A creator on the CLI hosts: it starts their own
/// idle meeting and joins it, or their active one, as host. An ended meeting is never
/// reactivated from the CLI. The creator's row is shared with their browser, so the CLI
/// keeps its stored display name and only names its own room token.
///
/// The requested display name must pass the shared name rule (`INVALID_DISPLAY_NAME`
/// otherwise), and a caller who is not the creator may not use a name that looks like the
/// host's (`DISPLAY_NAME_LOOKALIKE`). Every name signed into a token is a [`DisplayName`].
pub async fn join_meeting(
    State(state): State<AppState>,
    CliOrBrowserUser {
        user_id, name, via, ..
    }: CliOrBrowserUser,
    Path(meeting_id): Path<String>,
    body: Option<Json<JoinMeetingRequest>>,
) -> Result<Json<APIResponse<ParticipantStatusResponse>>, AppError> {
    // Validated before anything is created or stored; the normalised form is what gets
    // stored and signed.
    let requested = body
        .as_ref()
        .and_then(|b| b.display_name.as_deref())
        .map(parse_display_name)
        .transpose()
        .map_err(|e| AppError::invalid_display_name(e.to_string()))?;
    let display_name = requested.as_ref().map(DisplayName::as_str);
    let fallback_name = fallback_display_name(via, &user_id, &name);

    let mut meeting = match db_meetings::get_by_room_id(&state.db, &meeting_id).await? {
        Some(m) => m,
        None if via == AuthVia::Cli => return Err(AppError::meeting_not_found(&meeting_id)),
        None => {
            // Auto-create meeting with this user as host. Only new ids are validated, so
            // rows stored before this check can still be joined.
            super::meetings::validate_meeting_id(&meeting_id)?;
            let attendees = serde_json::Value::Array(vec![]);
            db_meetings::create(&state.db, &meeting_id, &user_id, None, &attendees).await?
        }
    };

    let is_creator = meeting.creator_id.as_deref() == Some(user_id.as_str());
    if !is_creator
        && looks_like_host(
            &state,
            &meeting,
            requested.as_ref().unwrap_or(&fallback_name),
        )
        .await?
    {
        return Err(AppError::display_name_lookalike());
    }
    let is_host = is_creator && via == AuthVia::Browser;
    let creator_via_cli = is_creator && via == AuthVia::Cli;
    if creator_via_cli
        && meeting.state.as_deref() == Some("idle")
        && db_meetings::activate_if_idle(&state.db, meeting.id).await?
    {
        nats_events::publish_meeting_activated(state.nats.as_ref(), &meeting_id).await;
        meeting.state = Some("active".to_string());
    }
    // No re-read if activation lost a race: the meeting stays "idle" here, so the CLI gets
    // `waiting_for_meeting` and no room token, then polls get-meeting for the real state.

    if creator_via_cli && meeting.state.as_deref() == Some("active") {
        let row =
            db_participants::upsert_host_via_cli(&state.db, meeting.id, &user_id, display_name)
                .await?;
        let token_name = requested
            .clone()
            .unwrap_or_else(|| stored_or(row.display_name.as_deref(), &fallback_name));
        // As for a browser host, the signed name is stored so guests are checked against it.
        db_meetings::set_host_display_name(&state.db, meeting.id, token_name.as_str()).await?;
        let token = room_token(
            &state,
            room_token_ttl(&state, via),
            &user_id,
            &meeting_id,
            true,
            &token_name,
        )?;
        let mut resp = row.into_participant_status(Some(token));
        resp.waiting_room_enabled = Some(meeting.waiting_room_enabled);
        resp.host_display_name = Some(token_name.as_str().to_string());
        resp.host_user_id = meeting.creator_id;
        return Ok(Json(APIResponse::ok(resp)));
    }

    if is_host {
        // Activate the meeting if it's idle or ended.
        let current_state = meeting.state.as_deref().unwrap_or("idle");
        if current_state != "active" {
            db_meetings::activate(&state.db, meeting.id).await?;
            nats_events::publish_meeting_activated(state.nats.as_ref(), &meeting_id).await;
        }

        // The name signed for the host is the one stored, so guests are checked against it.
        let host_name = requested.clone().unwrap_or(fallback_name);
        db_meetings::set_host_display_name(&state.db, meeting.id, host_name.as_str()).await?;

        let row =
            db_participants::upsert_host(&state.db, meeting.id, &user_id, display_name).await?;

        let token = room_token(
            &state,
            state.token_ttl_secs,
            &user_id,
            &meeting_id,
            true,
            &host_name,
        )?;

        let mut resp = row.into_participant_status(Some(token));
        resp.waiting_room_enabled = Some(meeting.waiting_room_enabled);
        resp.host_display_name = Some(host_name.as_str().to_string());
        resp.host_user_id = meeting.creator_id;
        Ok(Json(APIResponse::ok(resp)))
    } else {
        // Attendee: must wait for admission if meeting is active.
        let current_state = meeting.state.as_deref().unwrap_or("idle");
        if current_state != "active" {
            // Meeting exists but isn't active yet. Return a "waiting_for_meeting"
            // status with an observer token so the client can receive a push
            // notification when the host activates the meeting.
            let dn = requested.as_ref().unwrap_or(&fallback_name);
            let observer = observer_token(&state, &user_id, &meeting_id, dn)?;
            let resp = ParticipantStatusResponse {
                user_id: user_id.clone(),
                display_name: display_name.map(String::from),
                status: "waiting_for_meeting".to_string(),
                is_host: false,
                joined_at: Utc::now().timestamp(),
                admitted_at: None,
                room_token: None,
                observer_token: Some(observer),
                waiting_room_enabled: Some(meeting.waiting_room_enabled),
                host_display_name: meeting.host_display_name,
                host_user_id: meeting.creator_id,
            };
            return Ok(Json(APIResponse::ok(resp)));
        }

        // Atomically check waiting_room_enabled and insert participant in one
        // transaction, using FOR UPDATE to serialize against concurrent toggles.
        let (auto_admitted, row, waiting_room_enabled) = db_participants::join_attendee(
            &state.db,
            meeting.id,
            &user_id,
            display_name,
            via == AuthVia::Cli,
        )
        .await?;
        // The CLI's requested name wins in its own token; the shared row is not renamed.
        let token_name = match (requested, via) {
            (Some(name), _) => name,
            (None, AuthVia::Cli) => stored_or(row.display_name.as_deref(), &fallback_name),
            (None, AuthVia::Browser) => fallback_name,
        };

        let token = if auto_admitted {
            Some(room_token(
                &state,
                room_token_ttl(&state, via),
                &user_id,
                &meeting_id,
                false,
                &token_name,
            )?)
        } else {
            None
        };

        let mut resp = row.into_participant_status(token);
        // When the participant is placed in the waiting room (not auto-admitted),
        // include an observer token so they can receive push notifications.
        if !auto_admitted {
            resp.observer_token = Some(observer_token(&state, &user_id, &meeting_id, &token_name)?);
            // Notify the host that the waiting room list has changed.
            nats_events::publish_waiting_room_updated(state.nats.as_ref(), &meeting_id).await;
        }
        resp.waiting_room_enabled = Some(waiting_room_enabled);
        resp.host_display_name = meeting.host_display_name;
        resp.host_user_id = meeting.creator_id;
        Ok(Json(APIResponse::ok(resp)))
    }
}

/// GET /api/v1/meetings/{meeting_id}/status
///
/// Polling endpoint. When status is 'admitted', the response includes the room_token.
///
/// A device may send `?display_name=` to name this session's room token; the stored row is
/// not renamed. It must pass the name rule (`INVALID_DISPLAY_NAME` otherwise) and is
/// honoured only if the caller hosts or it equals the stored name; otherwise the stored
/// name is signed. A browser session's parameter is ignored.
pub async fn get_my_status(
    State(state): State<AppState>,
    CliOrBrowserUser {
        user_id, name, via, ..
    }: CliOrBrowserUser,
    Path(meeting_id): Path<String>,
    Query(query): Query<StatusQuery>,
) -> Result<Json<APIResponse<ParticipantStatusResponse>>, AppError> {
    let requested = match via {
        AuthVia::Cli => query
            .display_name
            .as_deref()
            .map(parse_display_name)
            .transpose()
            .map_err(|e| AppError::invalid_display_name(e.to_string()))?,
        AuthVia::Browser => None,
    };
    let meeting = db_meetings::get_by_room_id(&state.db, &meeting_id)
        .await?
        .ok_or_else(|| AppError::meeting_not_found(&meeting_id))?;

    // Refuse to issue tokens for ended meetings.
    if meeting.state.as_deref() == Some("ended") {
        return Err(AppError::meeting_not_active(&meeting_id));
    }

    let row = db_participants::get_status(&state.db, meeting.id, &user_id)
        .await?
        .ok_or_else(AppError::not_in_meeting)?;

    let token = if row.status == "admitted" {
        // A stored name may predate the name rule, or the host may have taken a name like
        // it since, so it is checked again before signing.
        let fallback_name = fallback_display_name(via, &user_id, &name);
        let stored = stored_or(row.display_name.as_deref(), &fallback_name);
        let is_creator = meeting.creator_id.as_deref() == Some(user_id.as_str());
        let mut token_name = match requested {
            Some(name) if row.is_host || is_creator || name == stored => name,
            _ => stored,
        };
        if !is_creator && looks_like_host(&state, &meeting, &token_name).await? {
            token_name = fallback_name;
        }
        Some(room_token(
            &state,
            room_token_ttl(&state, via),
            &user_id,
            &meeting_id,
            row.is_host,
            &token_name,
        )?)
    } else {
        None
    };

    let mut resp = row.into_participant_status(token);
    resp.waiting_room_enabled = Some(meeting.waiting_room_enabled);
    resp.host_display_name = meeting.host_display_name;
    resp.host_user_id = meeting.creator_id;
    Ok(Json(APIResponse::ok(resp)))
}

/// Short, so revoking a device stops it reaching the relay within minutes.
pub const CLI_ROOM_TOKEN_TTL_SECS: i64 = 300;

fn room_token_ttl(state: &AppState, via: AuthVia) -> i64 {
    match via {
        AuthVia::Cli => CLI_ROOM_TOKEN_TTL_SECS.min(state.token_ttl_secs),
        AuthVia::Browser => state.token_ttl_secs,
    }
}

/// The name signed when the caller gave none. The CLI uses the account's profile name
/// from the identity provider, which nobody validated, so it is repaired; the browser
/// uses the title-cased local part of the user id (see [`display_name_or_fallback`]).
fn fallback_display_name(via: AuthVia, user_id: &str, account_name: &str) -> DisplayName {
    let candidate = match via {
        AuthVia::Cli if !account_name.trim().is_empty() => Some(account_name),
        _ => None,
    };
    display_name_or_fallback(candidate, user_id)
}

/// A stored name if it still passes the name rule, else `fallback`. Rows written before
/// the rule existed may hold anything.
fn stored_or(stored: Option<&str>, fallback: &DisplayName) -> DisplayName {
    stored
        .and_then(|name| parse_display_name(name).ok())
        .unwrap_or_else(|| fallback.clone())
}

/// `true` when `name` looks like the host's: the meeting's host display name, or the
/// name on the creator's own participant row, which their browser session signs even
/// after a CLI join replaced the host display name.
async fn looks_like_host(
    state: &AppState,
    meeting: &MeetingRow,
    name: &DisplayName,
) -> Result<bool, AppError> {
    if let Some(host_name) = meeting.host_display_name.as_deref() {
        if is_lookalike(name.as_str(), host_name) {
            return Ok(true);
        }
    }
    let Some(creator_id) = meeting.creator_id.as_deref() else {
        return Ok(false);
    };
    let creator_row = db_participants::get_status(&state.db, meeting.id, creator_id).await?;
    Ok(creator_row
        .and_then(|row| row.display_name)
        .is_some_and(|creator_name| is_lookalike(name.as_str(), &creator_name)))
}

/// Sign a room token. Takes a [`DisplayName`] so only validated or repaired names are
/// ever signed.
fn room_token(
    state: &AppState,
    ttl_secs: i64,
    user_id: &str,
    meeting_id: &str,
    is_host: bool,
    name: &DisplayName,
) -> Result<String, AppError> {
    generate_room_token(
        &state.jwt_secret,
        ttl_secs,
        user_id,
        meeting_id,
        is_host,
        name.as_str(),
    )
}

/// Sign an observer token for a validated or repaired [`DisplayName`].
fn observer_token(
    state: &AppState,
    user_id: &str,
    meeting_id: &str,
    name: &DisplayName,
) -> Result<String, AppError> {
    generate_observer_token(&state.jwt_secret, user_id, meeting_id, name.as_str())
}

/// POST /api/v1/meetings/{meeting_id}/leave
///
/// From a browser: marks the user's row left, and ends the meeting when the creator leaves
/// or nobody admitted remains.
///
/// From a CLI device: only a `waiting` row is marked left. An admitted row is shared with
/// the user's browser sessions, so it is returned unchanged and the meeting goes on.
pub async fn leave_meeting(
    State(state): State<AppState>,
    caller: CliOrBrowserUser,
    Path(meeting_id): Path<String>,
) -> Result<Json<APIResponse<ParticipantStatusResponse>>, AppError> {
    let user_id = caller.user_id.as_str();
    let meeting = db_meetings::get_by_room_id(&state.db, &meeting_id)
        .await?
        .ok_or_else(|| AppError::meeting_not_found(&meeting_id))?;

    if caller.via == AuthVia::Cli {
        // The UPDATE is conditional on `waiting`, so an admit racing this leave wins.
        let row = match db_participants::leave_waiting(&state.db, meeting.id, user_id).await? {
            Some(row) => {
                nats_events::publish_waiting_room_updated(state.nats.as_ref(), &meeting_id).await;
                row
            }
            None => db_participants::get_status(&state.db, meeting.id, user_id)
                .await?
                .filter(|row| row.status == "admitted")
                .ok_or_else(AppError::not_in_meeting)?,
        };
        return Ok(Json(APIResponse::ok(row.into_participant_status(None))));
    }

    let row = db_participants::leave(&state.db, meeting.id, user_id)
        .await?
        .ok_or_else(AppError::not_in_meeting)?;

    // If host left or no admitted participants remain, end the meeting.
    let is_host = meeting.creator_id.as_deref() == Some(user_id);
    if is_host {
        db_meetings::end_meeting(&state.db, meeting.id).await?;
    } else {
        let remaining = db_participants::count_admitted(&state.db, meeting.id).await?;
        if remaining == 0 {
            db_meetings::end_meeting(&state.db, meeting.id).await?;
        }
    }

    Ok(Json(APIResponse::ok(row.into_participant_status(None))))
}

/// GET /api/v1/meetings/{meeting_id}/participants
///
/// Only the creator and admitted participants can list participants.
pub async fn get_participants(
    State(state): State<AppState>,
    CliOrBrowserUser { user_id, .. }: CliOrBrowserUser,
    Path(meeting_id): Path<String>,
) -> Result<Json<APIResponse<Vec<ParticipantStatusResponse>>>, AppError> {
    let meeting = db_meetings::get_by_room_id(&state.db, &meeting_id)
        .await?
        .ok_or_else(|| AppError::meeting_not_found(&meeting_id))?;

    if meeting.creator_id.as_deref() != Some(user_id.as_str()) {
        db_participants::get_status(&state.db, meeting.id, &user_id)
            .await?
            .filter(|row| row.status == "admitted")
            .ok_or_else(AppError::not_in_meeting)?;
    }

    let rows = db_participants::get_admitted(&state.db, meeting.id).await?;
    let participants: Vec<ParticipantStatusResponse> = rows
        .into_iter()
        .map(|r| r.into_participant_status(None))
        .collect();

    Ok(Json(APIResponse::ok(participants)))
}
