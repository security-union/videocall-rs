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

//! Guards on the participant routes: who gets a room token on `/status`, who may list
//! participants, and what a device leave writes.

mod test_helpers;

use axum::body::Body;
use axum::http::{request::Builder, StatusCode};
use meeting_api::db::{self, meetings as db_meetings, DbPool};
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

fn named(name: &str) -> Value {
    json!({ "display_name": name })
}

/// A room with a host (browser) and a guest who has a browser and a device.
struct Room {
    pool: DbPool,
    state: AppState,
    host: TestDevice,
    guest: TestDevice,
    room: String,
}

impl Room {
    /// The host's browser opens the room (as host, named "The Host"), then sets the waiting
    /// room.
    async fn open(tag: &str, waiting_room: bool) -> Self {
        let pool = get_test_pool().await;
        let host = insert_device(&pool, &unique_user(), Fixture::Live).await;
        let guest = insert_device(&pool, &unique_user(), Fixture::Live).await;
        let room = format!(
            "pg{tag}{}",
            &host.user_id.replace(['@', '.', '_', '-'], "")[..12]
        );
        cleanup_test_data(&pool, &room).await;
        let this = Room {
            state: build_state(pool.clone()),
            pool,
            host,
            guest,
            room,
        };
        let (status, result) = this
            .browser(&this.host.user_id, "POST", "/join", named("The Host"))
            .await;
        assert_eq!(status, StatusCode::OK, "host join: {result}");
        db_meetings::update_waiting_room_enabled(
            &this.pool,
            &this.room,
            &this.host.user_id,
            waiting_room,
        )
        .await
        .unwrap()
        .expect("meeting");
        this
    }

    fn uri(&self, suffix: &str) -> String {
        format!("/api/v1/meetings/{}{suffix}", self.room)
    }

    async fn device(
        &self,
        who: &TestDevice,
        method: &str,
        suffix: &str,
        body: Value,
    ) -> (StatusCode, Value) {
        let req = bearer(method, &self.uri(suffix), &who.token());
        call(&self.state, req, body).await
    }

    async fn browser(
        &self,
        user: &str,
        method: &str,
        suffix: &str,
        body: Value,
    ) -> (StatusCode, Value) {
        let req = request_with_cookie(method, &self.uri(suffix), user);
        call(&self.state, req, body).await
    }

    async fn row(&self, user: &str) -> db::ParticipantRow {
        let meeting = meeting(&self.pool, &self.room).await.expect("meeting");
        db::participants::get_status(&self.pool, meeting.id, user)
            .await
            .unwrap()
            .expect("participant row")
    }

    async fn teardown(self) {
        cleanup_test_data(&self.pool, &self.room).await;
        delete_device_data(&self.pool, &[&self.host.user_id, &self.guest.user_id]).await;
    }
}

/// Only admitted participants and the creator list participants.
#[tokio::test]
#[serial]
async fn listing_participants_needs_admission() {
    let room = Room::open("p", true).await;
    let guest = &room.guest;
    let refused = |result: &(StatusCode, Value)| {
        (result.0, result.1["code"].clone()) == (StatusCode::NOT_FOUND, json!("NOT_IN_MEETING"))
    };

    let (_, joined) = room.device(guest, "POST", "/join", named("Guest")).await;
    assert_eq!(joined["status"], "waiting");
    let waiting = room
        .browser(&guest.user_id, "GET", "/participants", json!({}))
        .await;
    assert!(refused(&waiting), "waiting: {waiting:?}");

    room.browser(
        &room.host.user_id,
        "POST",
        "/reject",
        json!({ "user_id": guest.user_id }),
    )
    .await;
    let rejected = room
        .browser(&guest.user_id, "GET", "/participants", json!({}))
        .await;
    assert!(refused(&rejected), "rejected: {rejected:?}");

    let left = unique_user();
    room.browser(&left, "POST", "/join", named("Leaver")).await;
    room.browser(
        &room.host.user_id,
        "POST",
        "/admit",
        json!({ "user_id": left }),
    )
    .await;
    let (status, list) = room.browser(&left, "GET", "/participants", json!({})).await;
    assert_eq!(status, StatusCode::OK, "admitted: {list}");
    assert_eq!(list.as_array().map(Vec::len), Some(2));
    room.browser(&left, "POST", "/leave", json!({})).await;
    let gone = room.browser(&left, "GET", "/participants", json!({})).await;
    assert!(refused(&gone), "left: {gone:?}");

    let (status, _) = room
        .browser(&room.host.user_id, "GET", "/participants", json!({}))
        .await;
    assert_eq!(status, StatusCode::OK, "creator");

    room.teardown().await;
}

/// A device in the waiting room has no admitted session to clobber, so its leave takes it
/// off the host's waiting list. An admitted device still writes nothing.
#[tokio::test]
#[serial]
async fn device_leave_from_the_waiting_room_marks_it_left() {
    let room = Room::open("l", true).await;
    let guest = &room.guest;
    let (_, joined) = room.device(guest, "POST", "/join", named("Guest")).await;
    assert_eq!(joined["status"], "waiting");

    let (status, result) = room.device(guest, "POST", "/leave", json!({})).await;
    assert_eq!(status, StatusCode::OK, "{result}");
    assert_eq!(result["status"], "left");
    assert_eq!(room.row(&guest.user_id).await.status, "left");
    let (_, waiting) = room
        .browser(&room.host.user_id, "GET", "/waiting", json!({}))
        .await;
    assert_eq!(waiting["waiting"], json!([]), "{waiting}");
    let row = meeting(&room.pool, &room.room).await.unwrap();
    assert_eq!(row.state.as_deref(), Some("active"));

    // Admitted: the row is the browser's too, so the device leave keeps it.
    room.device(guest, "POST", "/join", named("Guest")).await;
    room.browser(
        &room.host.user_id,
        "POST",
        "/admit",
        json!({ "user_id": guest.user_id }),
    )
    .await;
    let (status, result) = room.device(guest, "POST", "/leave", json!({})).await;
    assert_eq!(status, StatusCode::OK, "{result}");
    assert_eq!(result["status"], "admitted");
    assert_eq!(room.row(&guest.user_id).await.status, "admitted");

    room.teardown().await;
}

/// The participant row is one per (meeting, user), shared with the user's browser. The
/// host's terminal leaving writes nothing: it can't mark the browser session left or end
/// the meeting under it. Someone with no row gets `NOT_IN_MEETING` from either session,
/// and a revoked device gets 401.
#[tokio::test]
#[serial]
async fn device_leave_never_touches_the_shared_row() {
    let room = Room::open("s", false).await;
    let host = &room.host;
    let stranger = &room.guest;
    let browser = room
        .browser(&stranger.user_id, "POST", "/leave", json!({}))
        .await;
    let device = room.device(stranger, "POST", "/leave", json!({})).await;
    for (who, (status, result)) in [("browser", browser), ("device", device)] {
        assert_eq!(
            (status, &result["code"]),
            (StatusCode::NOT_FOUND, &json!("NOT_IN_MEETING")),
            "{who}: {result}"
        );
    }
    let revoked = insert_device(&room.pool, &host.user_id, Fixture::Revoked).await;
    let (status, result) = room.device(&revoked, "POST", "/leave", json!({})).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "revoked: {result}");

    // The host's terminal leaves while the host's browser stays.
    let (status, result) = room.device(host, "POST", "/leave", json!({})).await;
    assert_eq!(
        (status, &result["status"]),
        (StatusCode::OK, &json!("admitted"))
    );
    assert_eq!(room.row(&host.user_id).await.status, "admitted");
    let row = meeting(&room.pool, &room.room).await.unwrap();
    assert_eq!(row.state.as_deref(), Some("active"));
    let (_, result) = room
        .browser(&host.user_id, "GET", "/status", json!({}))
        .await;
    assert!(room_token_claims(&result).is_host, "browser keeps hosting");

    // The browser leaving still ends it.
    let (status, _) = room
        .browser(&host.user_id, "POST", "/leave", json!({}))
        .await;
    assert_eq!(status, StatusCode::OK);
    let row = meeting(&room.pool, &room.room).await.unwrap();
    assert_eq!(row.state.as_deref(), Some("ended"));

    room.teardown().await;
}

/// The host's waiting list hears about it: the leave publishes `WAITING_ROOM_UPDATED`, as
/// a join into the waiting room does. Needs `NATS_URL` (set by `make check-backend`).
#[tokio::test]
#[serial]
async fn device_leave_from_the_waiting_room_notifies_the_host() {
    use futures::StreamExt;
    use protobuf::Message;
    use videocall_types::protos::meeting_packet::meeting_packet::MeetingEventType;
    use videocall_types::protos::meeting_packet::MeetingPacket;
    use videocall_types::protos::packet_wrapper::PacketWrapper;

    let Ok(url) = std::env::var("NATS_URL") else {
        eprintln!("NATS_URL unset; skipping the NATS half of the waiting-room leave test");
        return;
    };
    let nats = async_nats::connect(url).await.expect("connect to NATS");
    let mut room = Room::open("n", true).await;
    room.state.nats = Some(nats.clone());
    let (_, joined) = room
        .device(&room.guest, "POST", "/join", named("Guest"))
        .await;
    assert_eq!(joined["status"], "waiting");

    let mut events = nats
        .subscribe(format!("room.{}.system", room.room))
        .await
        .unwrap();
    nats.flush().await.unwrap();
    let (status, _) = room.device(&room.guest, "POST", "/leave", json!({})).await;
    assert_eq!(status, StatusCode::OK);

    let message = tokio::time::timeout(std::time::Duration::from_secs(5), events.next())
        .await
        .expect("an event within 5 s")
        .expect("subscription open");
    let wrapper = PacketWrapper::parse_from_bytes(&message.payload).unwrap();
    let packet = MeetingPacket::parse_from_bytes(&wrapper.data).unwrap();
    assert_eq!(
        packet.event_type.enum_value(),
        Ok(MeetingEventType::WAITING_ROOM_UPDATED)
    );

    room.teardown().await;
}
