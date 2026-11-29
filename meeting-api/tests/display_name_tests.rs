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

//! Display names on `/join` and `/status`: the shared name rule, the host-lookalike
//! rule, and stored names that are checked again before they are signed.

mod test_helpers;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use meeting_api::db::{self, meetings as db_meetings};
use meeting_api::state::AppState;
use serde_json::{json, Value};
use serial_test::serial;
use test_helpers::*;
use videocall_types::validation::display_name_or_fallback;

/// An active meeting owned by a fresh browser user. Returns the host's user id.
async fn open_meeting(state: &AppState, room: &str, waiting_room: bool) -> String {
    cleanup_test_data(&state.db, room).await;
    let host = unique_user();
    let row = db_meetings::create(&state.db, room, &host, None, &json!([]))
        .await
        .expect("create meeting");
    db_meetings::activate(&state.db, row.id)
        .await
        .expect("activate");
    db_meetings::update_waiting_room_enabled(&state.db, room, &host, waiting_room)
        .await
        .expect("toggle waiting room")
        .expect("meeting");
    host
}

fn join(room: &str, user: &str, name: Option<&str>) -> Request<Body> {
    let body = name.map_or(json!({}), |name| json!({ "display_name": name }));
    request_with_cookie("POST", &format!("/api/v1/meetings/{room}/join"), user)
        .header("Content-Type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap()
}

async fn call(state: &AppState, req: Request<Body>) -> (StatusCode, Value) {
    let resp = send(state, req).await;
    let status = resp.status();
    let body: Value = response_json(resp).await;
    (status, body["result"].clone())
}

async fn stored_name(state: &AppState, room: &str, user: &str) -> Option<String> {
    let meeting = meeting(&state.db, room).await.expect("meeting");
    db::participants::get_status(&state.db, meeting.id, user)
        .await
        .unwrap()
        .and_then(|row| row.display_name)
}

#[tokio::test]
#[serial]
async fn unicode_name_is_accepted_and_normalised() {
    let pool = get_test_pool().await;
    let state = build_state(pool.clone());
    let room = "dn-unicode";
    open_meeting(&state, room, false).await;

    // NFD input is stored, returned and signed as NFC.
    let jose = unique_user();
    let (status, result) = call(&state, join(room, &jose, Some("  Jose\u{301}  "))).await;
    assert_eq!(status, StatusCode::OK, "{result}");
    assert_eq!(result["display_name"], "Jos\u{E9}");
    assert_eq!(room_token_claims(&result).display_name, "Jos\u{E9}");
    assert_eq!(
        stored_name(&state, room, &jose).await.as_deref(),
        Some("Jos\u{E9}")
    );

    // Fullwidth folds to plain letters; other scripts pass unchanged.
    for (input, expected) in [
        ("\u{FF2E}\u{FF45}\u{FF48}\u{FF41}", "Neha"),
        ("李明", "李明"),
        ("Олена", "Олена"),
        ("محمد", "محمد"),
        ("नेहा", "नेहा"),
    ] {
        let user = unique_user();
        let (status, result) = call(&state, join(room, &user, Some(input))).await;
        assert_eq!(status, StatusCode::OK, "{input:?}: {result}");
        assert_eq!(room_token_claims(&result).display_name, expected);
        assert_eq!(
            stored_name(&state, room, &user).await.as_deref(),
            Some(expected)
        );
    }

    cleanup_test_data(&pool, room).await;
}

#[tokio::test]
#[serial]
async fn bidi_override_is_rejected() {
    let pool = get_test_pool().await;
    let state = build_state(pool.clone());
    let room = "dn-bidi";
    open_meeting(&state, room, false).await;

    let user = unique_user();
    let (status, result) = call(&state, join(room, &user, Some("Bob\u{202E} nimdA"))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{result}");
    assert_eq!(result["code"], "INVALID_DISPLAY_NAME");
    let message = result["message"].as_str().expect("message");
    assert!(message.contains("U+202E"), "{message}");
    // Nothing was stored for the refused join.
    let meeting_id = meeting(&pool, room).await.expect("meeting").id;
    assert!(db::participants::get_status(&pool, meeting_id, &user)
        .await
        .unwrap()
        .is_none());

    // A refused name does not auto-create a meeting either.
    let fresh = "dn-bidi-fresh";
    cleanup_test_data(&pool, fresh).await;
    let (status, result) = call(&state, join(fresh, &user, Some("\u{2067}Host\u{2069}"))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(result["code"], "INVALID_DISPLAY_NAME");
    assert!(meeting(&pool, fresh).await.is_none());

    cleanup_test_data(&pool, room).await;
}

#[tokio::test]
#[serial]
async fn host_lookalike_is_rejected_except_for_the_creator() {
    let pool = get_test_pool().await;
    let state = build_state(pool.clone());
    let room = "dn-lookalike";
    let host = open_meeting(&state, room, false).await;

    let (status, result) = call(&state, join(room, &host, Some("Alice"))).await;
    assert_eq!(status, StatusCode::OK, "{result}");
    assert_eq!(result["is_host"], true);

    for lookalike in [
        "\u{FF21}\u{FF4C}\u{FF49}\u{FF43}\u{FF45}", // fullwidth
        "\u{1D400}\u{1D425}\u{1D422}\u{1D41C}\u{1D41E}", // math bold
        "ALICE",
        "A1ice",
        "alice.",
    ] {
        let user = unique_user();
        let (status, result) = call(&state, join(room, &user, Some(lookalike))).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{lookalike:?}: {result}");
        assert_eq!(result["code"], "DISPLAY_NAME_LOOKALIKE", "{lookalike:?}");
        let meeting_id = meeting(&pool, room).await.expect("meeting").id;
        assert!(db::participants::get_status(&pool, meeting_id, &user)
            .await
            .unwrap()
            .is_none());
    }

    // A name that only shares letters with the host's is fine.
    let (status, result) = call(&state, join(room, &unique_user(), Some("Alice B"))).await;
    assert_eq!(status, StatusCode::OK, "{result}");

    // The creator may rejoin under any spelling of their own name.
    let fullwidth = "\u{FF21}\u{FF4C}\u{FF49}\u{FF43}\u{FF45}";
    let (status, result) = call(&state, join(room, &host, Some(fullwidth))).await;
    assert_eq!(status, StatusCode::OK, "{result}");
    assert_eq!(room_token_claims(&result).display_name, "Alice");

    // All-Cyrillic letters that look like a Latin host name are caught too.
    let room_bob = "dn-lookalike-bob";
    let host_bob = open_meeting(&state, room_bob, false).await;
    let (status, _) = call(&state, join(room_bob, &host_bob, Some("BOB"))).await;
    assert_eq!(status, StatusCode::OK);
    let (status, result) = call(
        &state,
        join(room_bob, &unique_user(), Some("\u{412}\u{41E}\u{412}")),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{result}");
    assert_eq!(result["code"], "DISPLAY_NAME_LOOKALIKE");

    cleanup_test_data(&pool, room).await;
    cleanup_test_data(&pool, room_bob).await;
}

#[tokio::test]
#[serial]
async fn stored_invalid_name_is_not_signed() {
    let pool = get_test_pool().await;
    let state = build_state(pool.clone());
    let room = "dn-legacy";
    open_meeting(&state, room, false).await;
    let meeting_id = meeting(&pool, room).await.expect("meeting").id;

    // A row written before the server checked names.
    let user = unique_user();
    let legacy = "Bob\u{202E}nimdA <script>";
    let (admitted, _, _) =
        db::participants::join_attendee(&pool, meeting_id, &user, Some(legacy), false)
            .await
            .expect("legacy row");
    assert!(admitted);
    assert_eq!(
        stored_name(&state, room, &user).await.as_deref(),
        Some(legacy)
    );

    let status_req = request_with_cookie("GET", &format!("/api/v1/meetings/{room}/status"), &user)
        .body(Body::empty())
        .unwrap();
    let (status, result) = call(&state, status_req).await;
    assert_eq!(status, StatusCode::OK, "{result}");
    let signed = room_token_claims(&result).display_name;
    assert_ne!(signed, legacy);
    assert_eq!(signed, display_name_or_fallback(None, &user).as_str());

    // Rejoining without a name signs the same fallback, never the stored value.
    let (status, result) = call(&state, join(room, &user, None)).await;
    assert_eq!(status, StatusCode::OK, "{result}");
    assert_eq!(
        room_token_claims(&result).display_name,
        display_name_or_fallback(None, &user).as_str()
    );

    cleanup_test_data(&pool, room).await;
}

#[tokio::test]
#[serial]
async fn host_fallback_name_is_protected() {
    let pool = get_test_pool().await;
    let state = build_state(pool.clone());
    let room = "dn-host-fallback";
    let host = open_meeting(&state, room, false).await;

    let (status, result) = call(&state, join(room, &host, None)).await;
    assert_eq!(status, StatusCode::OK, "{result}");
    let host_name = room_token_claims(&result).display_name;
    assert_eq!(host_name, display_name_or_fallback(None, &host).as_str());
    assert_eq!(result["host_display_name"], host_name.as_str());

    let (status, result) = call(&state, join(room, &unique_user(), Some(&host_name))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{result}");
    assert_eq!(result["code"], "DISPLAY_NAME_LOOKALIKE");

    cleanup_test_data(&pool, room).await;
}

#[tokio::test]
#[serial]
async fn status_does_not_sign_a_name_the_host_took_later() {
    let pool = get_test_pool().await;
    let state = build_state(pool.clone());
    let room = "dn-host-took-name";
    let host = open_meeting(&state, room, false).await;

    let guest = unique_user();
    let (status, result) = call(&state, join(room, &guest, Some("Alice"))).await;
    assert_eq!(status, StatusCode::OK, "{result}");
    assert_eq!(result["status"], "admitted");
    assert_eq!(room_token_claims(&result).display_name, "Alice");

    let (status, result) = call(&state, join(room, &host, Some("Alice"))).await;
    assert_eq!(status, StatusCode::OK, "{result}");
    assert_eq!(result["is_host"], true);

    let status_req = request_with_cookie("GET", &format!("/api/v1/meetings/{room}/status"), &guest)
        .body(Body::empty())
        .unwrap();
    let (status, result) = call(&state, status_req).await;
    assert_eq!(status, StatusCode::OK, "{result}");
    let signed = room_token_claims(&result).display_name;
    assert_ne!(signed, "Alice");
    assert_eq!(signed, display_name_or_fallback(None, &guest).as_str());

    cleanup_test_data(&pool, room).await;
}
