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

//! A CLI device runs host and participant actions with exactly its user's authority: the
//! owner's device succeeds, another user's device gets that user's refusal, a revoked
//! device gets 401, and a browser cookie always wins over a device bearer. Also who may
//! name a room token with `GET /status?display_name=`.

mod test_helpers;

use axum::body::Body;
use axum::http::{request::Builder, StatusCode};
use meeting_api::db::{self, DbPool};
use meeting_api::state::AppState;
use serde_json::{json, Value};
use serial_test::serial;
use test_helpers::*;

/// Send a JSON request and return its status and `result`.
async fn call(state: &AppState, req: Builder, body: Value) -> (StatusCode, Value) {
    let req = req
        .header("Content-Type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let resp = send(state, req).await;
    (
        resp.status(),
        response_json::<Value>(resp).await["result"].clone(),
    )
}

/// The owner, a live and a revoked device of the owner, and another user with a device.
struct Cast {
    pool: DbPool,
    state: AppState,
    owner: TestDevice,
    revoked: TestDevice,
    stranger: TestDevice,
    room: String,
}

impl Cast {
    async fn new(tag: &str) -> Self {
        let pool = get_test_pool().await;
        let owner = insert_device(&pool, &unique_user(), Fixture::Live).await;
        let revoked = insert_device(&pool, &owner.user_id, Fixture::Revoked).await;
        let stranger = insert_device(&pool, &unique_user(), Fixture::Live).await;
        let room = format!(
            "dh{tag}{}",
            &owner.user_id.replace(['@', '.', '_'], "")[..12]
        );
        cleanup_test_data(&pool, &room).await;
        Cast {
            state: build_state(pool.clone()),
            pool,
            owner,
            revoked,
            stranger,
            room,
        }
    }

    fn uri(&self, suffix: &str) -> String {
        format!("/api/v1/meetings/{}{suffix}", self.room)
    }

    /// A browser join; the owner's makes the meeting, active, with the owner as host.
    async fn browser_join(&self, user: &str) -> Value {
        let req = request_with_cookie("POST", &self.uri("/join"), user);
        let (status, result) = call(&self.state, req, json!({})).await;
        assert_eq!(status, StatusCode::OK, "{user} join: {result}");
        result
    }

    /// `method uri` with the given device's JWT.
    async fn device(
        &self,
        who: &TestDevice,
        method: &str,
        uri: &str,
        body: Value,
    ) -> (StatusCode, Value) {
        call(&self.state, bearer(method, uri, &who.token()), body).await
    }

    /// `method uri` with a browser session for `user`.
    async fn browser(
        &self,
        user: &str,
        method: &str,
        uri: &str,
        body: Value,
    ) -> (StatusCode, Value) {
        call(&self.state, request_with_cookie(method, uri, user), body).await
    }

    /// The stranger's device gets exactly the stranger's browser refusal, and the owner's
    /// revoked device gets 401.
    async fn assert_refusals(&self, method: &str, uri: &str, body: Value, code: &str) {
        let (browser_status, browser) = self
            .browser(&self.stranger.user_id, method, uri, body.clone())
            .await;
        let (device_status, device) = self.device(&self.stranger, method, uri, body.clone()).await;
        assert_eq!(browser["code"], code, "browser {method} {uri}: {browser}");
        assert_eq!(
            (device_status, &device["code"]),
            (browser_status, &browser["code"]),
            "stranger device {method} {uri}: {device}"
        );
        let (status, result) = self.device(&self.revoked, method, uri, body).await;
        assert_eq!(
            status,
            StatusCode::UNAUTHORIZED,
            "revoked {method} {uri}: {result}"
        );
    }

    async fn teardown(self) {
        cleanup_test_data(&self.pool, &self.room).await;
        delete_device_data(&self.pool, &[&self.owner.user_id, &self.stranger.user_id]).await;
    }
}

async fn participant(pool: &DbPool, room: &str, user: &str) -> db::ParticipantRow {
    let meeting = meeting(pool, room).await.expect("meeting");
    db::participants::get_status(pool, meeting.id, user)
        .await
        .unwrap()
        .expect("participant row")
}

#[tokio::test]
#[serial]
async fn owner_device_runs_the_waiting_room() {
    let cast = Cast::new("w").await;
    cast.browser_join(&cast.owner.user_id).await;
    let (guest, late, third) = (unique_user(), unique_user(), unique_user());
    for user in [&guest, &late, &third] {
        assert_eq!(cast.browser_join(user).await["status"], "waiting");
    }

    let waiting = cast.uri("/waiting");
    let admit = cast.uri("/admit");
    let reject = cast.uri("/reject");
    let admit_all = cast.uri("/admit-all");
    cast.assert_refusals("GET", &waiting, json!({}), "NOT_HOST")
        .await;
    for uri in [&admit, &reject] {
        cast.assert_refusals("POST", uri, json!({ "user_id": guest }), "NOT_HOST")
            .await;
    }
    cast.assert_refusals("POST", &admit_all, json!({}), "NOT_HOST")
        .await;
    assert_eq!(
        participant(&cast.pool, &cast.room, &guest).await.status,
        "waiting",
        "refusals change nothing"
    );

    let owner = &cast.owner;
    let (status, result) = cast.device(owner, "GET", &waiting, json!({})).await;
    assert_eq!(status, StatusCode::OK, "{result}");
    assert_eq!(result["waiting"].as_array().unwrap().len(), 3);

    let (status, result) = cast
        .device(owner, "POST", &admit, json!({ "user_id": guest }))
        .await;
    assert_eq!(
        (status, &result["status"]),
        (StatusCode::OK, &json!("admitted"))
    );
    let (status, result) = cast
        .device(owner, "POST", &reject, json!({ "user_id": late }))
        .await;
    assert_eq!(
        (status, &result["status"]),
        (StatusCode::OK, &json!("rejected"))
    );
    let (status, result) = cast.device(owner, "POST", &admit_all, json!({})).await;
    assert_eq!(status, StatusCode::OK, "{result}");
    assert_eq!(result["admitted_count"], 1);
    assert_eq!(
        participant(&cast.pool, &cast.room, &third).await.status,
        "admitted"
    );

    cast.teardown().await;
}

/// A creator who joins only from the CLI hosts like a browser creator: host row, host
/// token, and the waiting room. Another user's device waits like a browser would.
#[tokio::test]
#[serial]
async fn cli_only_creator_hosts_the_waiting_room() {
    let cast = Cast::new("c").await;
    db::meetings::create(
        &cast.pool,
        &cast.room,
        &cast.owner.user_id,
        None,
        &json!([]),
    )
    .await
    .unwrap();
    let (status, result) = cast
        .device(
            &cast.owner,
            "POST",
            &cast.uri("/join"),
            json!({ "display_name": "Term" }),
        )
        .await;
    assert_eq!(
        (status, &result["status"]),
        (StatusCode::OK, &json!("admitted"))
    );
    assert_eq!(result["is_host"], true);
    assert!(room_token_claims(&result).is_host);
    assert_eq!(room_token_claims(&result).display_name, "Term");

    let (status, result) = cast
        .device(&cast.stranger, "POST", &cast.uri("/join"), json!({}))
        .await;
    assert_eq!(
        (status, &result["status"]),
        (StatusCode::OK, &json!("waiting"))
    );
    assert_eq!(result["is_host"], false);
    assert_eq!(result["host_display_name"], "Term");

    let (status, result) = cast
        .device(&cast.owner, "GET", &cast.uri("/waiting"), json!({}))
        .await;
    assert_eq!(status, StatusCode::OK, "{result}");
    assert_eq!(
        result["waiting"][0]["user_id"],
        cast.stranger.user_id.as_str()
    );
    let admit = json!({ "user_id": cast.stranger.user_id });
    let (status, _) = cast
        .device(&cast.owner, "POST", &cast.uri("/admit"), admit)
        .await;
    assert_eq!(status, StatusCode::OK);
    let (_, result) = cast
        .device(&cast.stranger, "GET", &cast.uri("/status"), json!({}))
        .await;
    assert_eq!(result["status"], "admitted");
    assert!(!room_token_claims(&result).is_host);

    cast.teardown().await;
}

#[tokio::test]
#[serial]
async fn owner_device_updates_ends_and_deletes() {
    let cast = Cast::new("m").await;
    cast.browser_join(&cast.owner.user_id).await;
    let guest = unique_user();
    assert_eq!(cast.browser_join(&guest).await["status"], "waiting");

    let settings = cast.uri("");
    let end = cast.uri("/end");
    let open = json!({ "waiting_room_enabled": false });
    cast.assert_refusals("PATCH", &settings, open.clone(), "NOT_OWNER")
        .await;
    cast.assert_refusals("POST", &end, json!({}), "NOT_OWNER")
        .await;
    cast.assert_refusals("DELETE", &settings, json!({}), "NOT_OWNER")
        .await;
    let row = meeting(&cast.pool, &cast.room).await.expect("not deleted");
    assert!(row.waiting_room_enabled);
    assert_eq!(row.state.as_deref(), Some("active"));

    let owner = &cast.owner;
    let (status, result) = cast.device(owner, "PATCH", &settings, open).await;
    assert_eq!(status, StatusCode::OK, "{result}");
    assert_eq!(result["waiting_room_enabled"], false);
    assert_eq!(
        participant(&cast.pool, &cast.room, &guest).await.status,
        "admitted",
        "turning the waiting room off admits everyone waiting"
    );

    let (status, result) = cast.device(owner, "POST", &end, json!({})).await;
    assert_eq!(
        (status, &result["state"]),
        (StatusCode::OK, &json!("ended"))
    );

    let (status, result) = cast.device(owner, "DELETE", &settings, json!({})).await;
    assert_eq!(status, StatusCode::OK, "{result}");
    assert!(meeting(&cast.pool, &cast.room).await.is_none());

    cast.teardown().await;
}

#[tokio::test]
#[serial]
async fn owner_device_lists_participants() {
    let cast = Cast::new("p").await;
    cast.browser_join(&cast.owner.user_id).await;

    let participants = cast.uri("/participants");
    cast.assert_refusals("GET", &participants, json!({}), "NOT_IN_MEETING")
        .await;
    let owner = &cast.owner;
    let (status, result) = cast.device(owner, "GET", &participants, json!({})).await;
    assert_eq!(status, StatusCode::OK, "{result}");
    assert_eq!(result[0]["user_id"], owner.user_id.as_str());

    cast.teardown().await;
}

/// The cookie decides who is calling; a device bearer next to it is ignored, so adding
/// device support can't lend a browser request someone else's authority.
#[tokio::test]
#[serial]
async fn browser_cookie_wins_over_a_device_bearer() {
    let cast = Cast::new("k").await;
    cast.browser_join(&cast.owner.user_id).await;
    let req = request_with_cookie("POST", &cast.uri("/end"), &cast.stranger.user_id)
        .header("Authorization", format!("Bearer {}", cast.owner.token()));
    let (status, result) = call(&cast.state, req, json!({})).await;
    assert_eq!(
        (status, &result["code"]),
        (StatusCode::FORBIDDEN, &json!("NOT_OWNER"))
    );
    let row = meeting(&cast.pool, &cast.room).await.unwrap();
    assert_eq!(row.state.as_deref(), Some("active"));

    cast.teardown().await;
}

/// The host in a browser, then the same account from a terminal with its own name. Each
/// session's token carries its own name; the browser's row isn't renamed. The host display
/// name is the one signed last, so guests are checked against it.
#[tokio::test]
#[serial]
async fn two_sessions_of_the_host_keep_their_own_names() {
    let cast = Cast::new("n").await;
    let user = cast.owner.user_id.as_str();
    let join = cast.uri("/join");
    let status = cast.uri("/status");
    let named = |name: &str| json!({ "display_name": name });
    let (_, browser) = cast.browser(user, "POST", &join, named("Dario")).await;
    assert_eq!(room_token_claims(&browser).display_name, "Dario");

    let (code, terminal) = cast
        .device(&cast.owner, "POST", &join, named("Terminal Dario"))
        .await;
    assert_eq!(code, StatusCode::OK, "{terminal}");
    assert_eq!(room_token_claims(&terminal).display_name, "Terminal Dario");
    assert!(room_token_claims(&terminal).is_host);

    // The CLI fetches every room token from status, so the name must ride along there.
    let terminal_status = format!("{status}?display_name=Terminal%20Dario");
    let (_, terminal) = cast
        .device(&cast.owner, "GET", &terminal_status, json!({}))
        .await;
    assert_eq!(room_token_claims(&terminal).display_name, "Terminal Dario");
    let (_, browser) = cast.browser(user, "GET", &status, json!({})).await;
    assert_eq!(room_token_claims(&browser).display_name, "Dario");
    let row = meeting(&cast.pool, &cast.room).await.unwrap();
    assert_eq!(row.host_display_name.as_deref(), Some("Terminal Dario"));

    cast.teardown().await;
}

/// The owner's browser opens the room as host, named "The Host", with the waiting room off.
async fn open_with_named_host(cast: &Cast) {
    let (status, result) = cast
        .browser(
            &cast.owner.user_id,
            "POST",
            &cast.uri("/join"),
            json!({ "display_name": "The Host" }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "host join: {result}");
    db::meetings::update_waiting_room_enabled(&cast.pool, &cast.room, &cast.owner.user_id, false)
        .await
        .unwrap()
        .expect("meeting");
}

fn token_name(result: &Value) -> String {
    room_token_claims(result).display_name
}

/// An admitted guest's terminal can't take a new name on `/status`: the room would
/// announce a name the host never admitted. Its stored name, after normalisation, works.
#[tokio::test]
#[serial]
async fn admitted_guest_device_cannot_rename_on_status() {
    let cast = Cast::new("g").await;
    open_with_named_host(&cast).await;
    let guest = &cast.stranger;
    let status = |query: &str| format!("{}?display_name={query}", cast.uri("/status"));
    let (code, joined) = cast
        .device(
            guest,
            "POST",
            &cast.uri("/join"),
            json!({ "display_name": "Guest Box" }),
        )
        .await;
    assert_eq!(code, StatusCode::OK, "{joined}");
    assert_eq!(token_name(&joined), "Guest Box");

    let (code, result) = cast
        .device(guest, "GET", &status("Alice%20CEO"), json!({}))
        .await;
    assert_eq!(code, StatusCode::OK, "{result}");
    assert_eq!(token_name(&result), "Guest Box", "the new name is ignored");
    let (_, result) = cast
        .device(guest, "GET", &status("%20Guest%20%20Box"), json!({}))
        .await;
    assert_eq!(token_name(&result), "Guest Box");
    assert_eq!(
        participant(&cast.pool, &cast.room, &guest.user_id)
            .await
            .display_name
            .as_deref(),
        Some("Guest Box")
    );

    // An invalid name from a device is still a 400.
    let (code, result) = cast
        .device(guest, "GET", &status("%3Cscript%3E"), json!({}))
        .await;
    assert_eq!(code, StatusCode::BAD_REQUEST);
    assert_eq!(result["code"], "INVALID_DISPLAY_NAME");

    cast.teardown().await;
}

/// A browser session never names its token on `/status`; the parameter is ignored, even
/// when it isn't a valid name, so a browser can't be broken by it either.
#[tokio::test]
#[serial]
async fn browser_session_cannot_rename_on_status() {
    let cast = Cast::new("b").await;
    open_with_named_host(&cast).await;
    let user = cast.stranger.user_id.as_str();
    let (code, _) = cast
        .browser(
            user,
            "POST",
            &cast.uri("/join"),
            json!({ "display_name": "Bob" }),
        )
        .await;
    assert_eq!(code, StatusCode::OK);

    for query in ["Alice%20CEO", "%3Cscript%3E"] {
        let uri = format!("{}?display_name={query}", cast.uri("/status"));
        let (code, result) = cast.browser(user, "GET", &uri, json!({})).await;
        assert_eq!(code, StatusCode::OK, "{query}: {result}");
        assert_eq!(token_name(&result), "Bob", "{query}");
    }
    // The host's browser can't either: the parameter is for terminals only.
    let uri = format!("{}?display_name=Someone%20Else", cast.uri("/status"));
    let (_, result) = cast
        .browser(&cast.owner.user_id, "GET", &uri, json!({}))
        .await;
    assert_eq!(token_name(&result), "The Host");

    cast.teardown().await;
}

/// The creator's terminal names its own token "José" without renaming the browser's row.
#[tokio::test]
#[serial]
async fn host_device_names_only_its_own_session() {
    let cast = Cast::new("h").await;
    open_with_named_host(&cast).await;
    let host = &cast.owner;
    let uri = format!("{}?display_name=Jos%C3%A9", cast.uri("/status"));
    let (code, result) = cast.device(host, "GET", &uri, json!({})).await;
    assert_eq!(code, StatusCode::OK, "{result}");
    assert_eq!(token_name(&result), "José");
    assert!(room_token_claims(&result).is_host);
    assert_eq!(
        participant(&cast.pool, &cast.room, &host.user_id)
            .await
            .display_name
            .as_deref(),
        Some("The Host")
    );
    let (_, result) = cast
        .browser(&host.user_id, "GET", &cast.uri("/status"), json!({}))
        .await;
    assert_eq!(token_name(&result), "The Host");

    cast.teardown().await;
}
