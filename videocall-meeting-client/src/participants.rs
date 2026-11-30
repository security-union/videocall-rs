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

//! Participant action endpoints: join, leave, status, refresh token.

use videocall_meeting_types::{requests::JoinMeetingRequest, responses::ParticipantStatusResponse};

use crate::error::ApiError;
use crate::{parse_api_response, MeetingApiClient};

impl MeetingApiClient {
    /// Join a meeting. If the meeting does not exist, it is auto-created with
    /// the joining user as host.
    ///
    /// Calls `POST /api/v1/meetings/{meeting_id}/join`.
    ///
    /// - **Hosts** are auto-admitted and receive a `room_token` immediately.
    /// - **Attendees** enter the waiting room (`room_token` is `None`).
    /// - If the meeting is not yet active, `status` will be
    ///   `"waiting_for_meeting"` and `observer_token` will contain a JWT for
    ///   receiving push notifications.
    pub async fn join_meeting(
        &self,
        meeting_id: &str,
        display_name: Option<&str>,
    ) -> Result<ParticipantStatusResponse, ApiError> {
        let path = format!("/api/v1/meetings/{meeting_id}/join");
        let body = JoinMeetingRequest {
            display_name: display_name.map(|s| s.to_string()),
        };
        let response = self.post(&path).json(&body).send().await?;
        parse_api_response(response).await
    }

    /// Check your current status in a meeting. This is the primary polling
    /// endpoint for attendees in the waiting room.
    ///
    /// Calls `GET /api/v1/meetings/{meeting_id}/status`.
    ///
    /// When `status` is `"admitted"`, the response includes a `room_token`.
    pub async fn get_status(
        &self,
        meeting_id: &str,
    ) -> Result<ParticipantStatusResponse, ApiError> {
        let response = self.status_request(meeting_id, None).send().await?;
        parse_api_response(response).await
    }

    /// [`get_status`](Self::get_status) for a device session, with
    /// `display_name` sent as `?display_name=` to name this session's
    /// `room_token`. The stored participant row is not renamed, and the server
    /// honours the name only if the caller hosts or it equals the name the
    /// caller was admitted under.
    #[cfg(feature = "device-session")]
    pub async fn get_status_as(
        &self,
        meeting_id: &str,
        display_name: Option<&str>,
    ) -> Result<ParticipantStatusResponse, ApiError> {
        let response = self.status_request(meeting_id, display_name).send().await?;
        parse_api_response(response).await
    }

    /// The `GET /status` request, with `display_name` URL-encoded in the query.
    fn status_request(
        &self,
        meeting_id: &str,
        display_name: Option<&str>,
    ) -> reqwest::RequestBuilder {
        let request = self.get(&format!("/api/v1/meetings/{meeting_id}/status"));
        match display_name {
            Some(name) => request.query(&[("display_name", name)]),
            None => request,
        }
    }

    /// Fetch a fresh room access token for the given meeting.
    ///
    /// Convenience wrapper around [`get_status`](Self::get_status) that
    /// extracts and returns just the `room_token` string. Returns an error
    /// if the participant is not admitted or the token is missing.
    pub async fn refresh_room_token(&self, meeting_id: &str) -> Result<String, ApiError> {
        room_token(self.get_status(meeting_id).await?)
    }

    /// [`refresh_room_token`](Self::refresh_room_token) for a token that
    /// carries `display_name` (see [`get_status_as`](Self::get_status_as)).
    #[cfg(feature = "device-session")]
    pub async fn refresh_room_token_as(
        &self,
        meeting_id: &str,
        display_name: Option<&str>,
    ) -> Result<String, ApiError> {
        room_token(self.get_status_as(meeting_id, display_name).await?)
    }

    /// Leave a meeting. Updates participant status to `"left"`.
    ///
    /// Calls `POST /api/v1/meetings/{meeting_id}/leave`.
    ///
    /// The meeting ends automatically when the host leaves or when all
    /// admitted participants have left.
    pub async fn leave_meeting(
        &self,
        meeting_id: &str,
    ) -> Result<ParticipantStatusResponse, ApiError> {
        let path = format!("/api/v1/meetings/{meeting_id}/leave");
        let response = self.post(&path).send().await?;
        parse_api_response(response).await
    }

    /// List all admitted participants in a meeting.
    ///
    /// Calls `GET /api/v1/meetings/{meeting_id}/participants`.
    ///
    /// Only participants who are themselves in the meeting can call this.
    pub async fn list_participants(
        &self,
        meeting_id: &str,
    ) -> Result<Vec<ParticipantStatusResponse>, ApiError> {
        let path = format!("/api/v1/meetings/{meeting_id}/participants");
        let response = self.get(&path).send().await?;
        parse_api_response(response).await
    }
}

/// The `room_token` of an admitted status, or an error if there is none.
fn room_token(status: ParticipantStatusResponse) -> Result<String, ApiError> {
    status.room_token.ok_or_else(|| ApiError::ServerError {
        status: 200,
        body: "Admitted but no room token in response".to_string(),
    })
}

#[cfg(test)]
mod tests {
    use crate::{AuthMode, MeetingApiClient};

    /// The name is URL-encoded in `?display_name=`; without one there is no query.
    #[test]
    fn the_status_request_carries_the_session_name() {
        let client = MeetingApiClient::new("http://api.test", AuthMode::Cookie);
        let url = |name| {
            client
                .status_request("m-1", name)
                .build()
                .expect("builds")
                .url()
                .clone()
        };
        assert_eq!(
            url(None).as_str(),
            "http://api.test/api/v1/meetings/m-1/status"
        );
        let named = url(Some("José O'Neil & co"));
        let pairs: Vec<(String, String)> = named.query_pairs().into_owned().collect();
        assert_eq!(
            pairs,
            vec![("display_name".to_string(), "José O'Neil & co".to_string())],
            "{named}"
        );
    }
}
