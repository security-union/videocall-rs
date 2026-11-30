# Meeting API Documentation

This document describes the Meeting Backend API endpoints for creating meetings, managing the waiting room, and issuing room access tokens.

> **See Also**: [Meeting Ownership & Architecture](MEETING_OWNERSHIP.md) for the system architecture, two-service model, token flow, and meeting lifecycle.

## Overview

The Meeting Backend is a **separate microservice** (its own binary, process, and port) that handles all meeting business logic. It issues signed JWT room access tokens that clients use to connect to the Media Server.

The meeting flow:

1. **Host** creates a meeting (or one is auto-created on first join)
2. **Host** joins the meeting, activating it and receiving a **room access token**
3. **Attendees** request to join and enter the waiting room
4. **Host** admits or rejects attendees
5. **Admitted attendees** receive a push notification via the media server connection, then fetch their **room access token** via `GET /status`
6. **Clients connect** to the Media Server using their room access token
7. The Media Server **rejects** any connection without a valid, signed token

## Shared Types Crate

All request types, response types, error types, and JWT claims are defined in the `videocall-meeting-types` crate. This crate is framework-agnostic (no actix-web, no database types) and serves as the single source of truth for the API contract.

Key types:

| Type | Location | Description |
|------|----------|-------------|
| `APIResponse<A>` | `responses.rs` | Envelope: `{ "success": bool, "result": A }` |
| `APIError` | `error.rs` | Error payload with `code`, `message`, `engineering_error` |
| `CreateMeetingRequest` | `requests.rs` | Request body for meeting creation |
| `JoinMeetingRequest` | `requests.rs` | Request body for joining a meeting |
| `AdmitRequest` | `requests.rs` | Request body for admit/reject |
| `ListMeetingsQuery` | `requests.rs` | Query parameters for listing meetings |
| `ParticipantStatusResponse` | `responses.rs` | Canonical participant shape (used across multiple endpoints) |
| `RoomAccessTokenClaims` | `token.rs` | JWT claims for room access tokens |

### Response Envelope

Every endpoint returns an `APIResponse<T>` envelope:

```json
{ "success": true,  "result": { ... } }
{ "success": false, "result": { "code": "MEETING_NOT_FOUND", "message": "..." } }
```

All success and error examples below show the full envelope.

## Authentication

All meeting-api endpoints (except the [sign-in routes](#sign-in-routes) and logout, and the CLI device endpoints in [CLI Device Authentication](#cli-device-authentication)) require a valid **signed session JWT**.

### How to authenticate

Pass the session JWT in the `Authorization` header:

```bash
-H "Authorization: Bearer <session_jwt>"
```

The session JWT is obtained after a successful OAuth login via `GET /login`. The OAuth callback issues the token, and all subsequent API calls must include it in the `Authorization: Bearer` header.

The callback only signs in a verified ID token, and it refuses a login with 403 `EMAIL_NOT_VERIFIED`, `EMAIL_MISSING`, `EMAIL_INVALID`, `ACCOUNT_EXISTS_UNLINKED` or `USERINFO_SUBJECT_MISMATCH` when the issuer's email can't be trusted for that account. The rules are in [OAuth configuration: accounts and email verification](OAUTH_HELM_CONFIGURATION.md#accounts-and-email-verification).

### Sign-in routes

These need no session. The paths are constants in `videocall_meeting_types::login`.

| Route | What it does |
|---|---|
| `GET /login/providers` | The configured sign-in providers, in order. Cacheable (`Cache-Control: public, max-age=300`). |
| `GET /login?provider=<name>&returnTo=<url>` | Starts a sign-in with that provider and redirects to it. Without `provider`, the first one is used. An unknown name is **400** `UNKNOWN_PROVIDER`, or for a browser navigation a 303 to the app's plain `/login`. `returnTo` is a relative path or an absolute URL on an allowed origin; anything else is dropped. |
| `GET /login/callback` | Where the provider sends the browser back. Not called directly. |

`GET /login/providers` is served as is, without the `APIResponse` envelope:

```json
{
  "providers": [
    { "name": "google", "display_name": "Google", "kind": "google" },
    { "name": "okta", "display_name": "Acme SSO", "kind": "oidc" }
  ],
  "email_login": false
}
```

`kind` is `google` when the provider's issuer is Google's and `oidc` otherwise; pick the provider's mark from it, not from `name`, which the operator chooses. A response without `kind` (an older server) reads as `oidc`.

With OAuth off the list is empty. `videocall-meeting-client` has `MeetingApiClient::login_providers()` for it.

The callback answers with the provider the login started with, as stored at `/login`; a `provider` in the callback's query is ignored. If the provider sends an `iss` parameter (RFC 9207) it must be that provider's issuer, or the callback fails with 400.

When a browser's sign-in is refused, the callback doesn't show the 403 JSON. It redirects (**303**) to the app's `/login/refused` page instead (the constant `APP_LOGIN_REFUSED_PATH`), on the origin the login would have returned to (the validated `returnTo`'s, else `AFTER_LOGIN_URL`'s):

```
{app origin}/login/refused?error=EMAIL_NOT_VERIFIED&provider=okta
```

`error` is one of the five codes above and nothing else; `provider` is the provider's name. No address or detail is in the URL. A request that doesn't look like a browser navigation (no `Accept: text/html`, no `Sec-Fetch-Mode: navigate`) still gets the 403 JSON, and server errors are never redirected.

`videocall-cli` authenticates with a **device JWT** instead (see [CLI Device Authentication](#cli-device-authentication)), sent as `Authorization: Bearer <device_jwt>`. It is accepted on every meeting, participant and waiting-room endpoint, including update meeting (`PATCH /api/v1/meetings/{meeting_id}`) and end meeting (`POST /api/v1/meetings/{meeting_id}/end`). A device acts with exactly its user's authority: the owner, host and participant checks run against the device's user, and another user's device gets that user's refusal. The account, OAuth and device-management endpoints (`/session`, `/profile`, `GET /api/v1/devices`, `POST /api/v1/devices/authorizations`, `DELETE /api/v1/devices/{id}`) return **403** `BROWSER_SESSION_REQUIRED` for a device JWT.

If a request carries both a session cookie and a device JWT, the cookie decides who is calling.

> **Browser note**: The web UI (`dioxus-ui`) uses an `HttpOnly` session cookie that the browser sends automatically. This is an implementation detail of the browser client -- for API testing, CLI tools, mobile apps, and all documentation examples, always use the `Authorization: Bearer` header.

### Session JWT Claims

The session JWT contains these claims:

| Claim | Description |
|-------|-------------|
| `sub` | User id: the account's email address (identity principal) |
| `name` | Display name |
| `exp` | Expiration (Unix timestamp) |
| `iat` | Issued-at (Unix timestamp) |
| `iss` | `"videocall-meeting-backend"` |

> **Note**: The session JWT authenticates requests to the Meeting Backend only. To connect to the Media Server, clients must present a separate **room access token** (JWT) issued by the Meeting Backend when a participant is admitted to a meeting.

### CORS

The Meeting Backend supports cross-origin requests with credentials. Set `CORS_ALLOWED_ORIGIN` to the exact frontend origin in production (e.g. `https://app.videocall.rs`). When unset, the server mirrors the request `Origin` for development convenience. See [Meeting Ownership & Architecture](MEETING_OWNERSHIP.md#cors-and-deployment-topology) for deployment recommendations.

## Room Access Token

The room access token is a signed JWT (HMAC-SHA256) that authorizes a client to connect to the Media Server for a specific room. See [Meeting Ownership & Architecture](MEETING_OWNERSHIP.md#room-access-token) for the full token specification.

Key points:
- Issued when a participant's status becomes `admitted`
- Scoped to a specific room and participant
- Contains identity, room, host status, and display name
- **Single-burner design**: tokens have a short TTL (default: 60 seconds, configurable via `TOKEN_TTL_SECS`). They are intended as one-time admission tickets, not long-lived credentials
- Delivered in the `room_token` field of API responses
- A fresh token is generated on every call to `GET /api/v1/meetings/{id}/status` when the participant is admitted

### Token Lifecycle and Auto-Refresh

The following diagram shows the complete lifecycle of a room access token, including the automatic refresh flow when a media server connection is lost:

```mermaid
sequenceDiagram
    participant UI as dioxus-ui
    participant API as meeting-api :8081
    participant MS as media-server :8080

    rect rgb(40, 40, 60)
    note right of UI: Initial Connection
    UI->>API: POST /api/v1/meetings/{id}/join
    API-->>UI: 200 OK + room_token (60s TTL)
    UI->>MS: WebSocket /lobby?token=<JWT>
    MS->>MS: Validate JWT signature + expiry
    MS-->>UI: 101 Switching Protocols
    note over UI, MS: Video call in progress...
    end

    rect rgb(60, 40, 40)
    note right of UI: Connection Lost (network drop, server restart, etc.)
    MS--xUI: Connection closed
    end

    rect rgb(40, 60, 40)
    note right of UI: Auto-Refresh and Reconnect
    UI->>API: GET /api/v1/meetings/{id}/status
    API-->>UI: 200 OK + new room_token (60s TTL)
    UI->>MS: WebSocket /lobby?token=<newJWT>
    MS->>MS: Validate JWT signature + expiry
    MS-->>UI: 101 Switching Protocols
    note over UI, MS: Video call resumed
    end
```

**Why single-burner tokens?**

- **Security**: Even if a token is intercepted, it expires in 60 seconds and cannot be reused for long
- **Revocation**: No need for a token revocation list; expired tokens are automatically invalid
- **Simplicity**: The media server only needs to validate the JWT signature and expiry, with no database lookup required

**Error handling on the media server:**

| Token Error | HTTP Response | Description |
|-------------|---------------|-------------|
| Expired | `401 Unauthorized` | Token was valid but has expired. Client should fetch a fresh token. |
| Invalid signature | `403 Forbidden` | Token has been tampered with. This incident is logged. |
| Missing | `400 Bad Request` | No token provided. Use `/lobby?token=<JWT>`. |
| Room join denied | `403 Forbidden` | Token does not grant room join permission. |

## Meeting States

| State | Description |
|-------|-------------|
| `idle` | Meeting created but host hasn't joined yet |
| `active` | Host has joined, room access token issued, meeting is in progress |
| `ended` | Meeting has ended (host left or all participants left) |

> **Note:** A meeting automatically transitions to `ended` when:
> - The host leaves the meeting, OR
> - All admitted participants have left the meeting

## Participant Status

| Status | Description |
|--------|-------------|
| `waiting_for_meeting` | Meeting exists but is not yet active (host hasn't joined). Observer token provided for push notifications. |
| `waiting` | In waiting room, pending approval. No room token issued. Observer token provided for push notifications. |
| `admitted` | Approved by host. Room access token available. |
| `rejected` | Denied entry by host. |
| `left` | Previously in meeting, now left. |

## Timestamps

All timestamps in API responses are **Unix seconds** (not milliseconds). This applies to `created_at`, `started_at`, `ended_at`, `joined_at`, and `admitted_at`.

---

## API Endpoints

All endpoints are served by the **meeting-api on port 8081** (both local development and production).

The UI's `apiBaseUrl` should point to `http://localhost:8081` for local development (this is the default in `docker-compose.yaml`). The media server (WebSocket/WebTransport) runs separately on port 8080.

### List Meetings (My Meetings)

Lists all meetings **owned by the authenticated user** (excludes deleted meetings, includes ended meetings).

A CLI device JWT gets the same response as its user's browser session.

```
GET /api/v1/meetings
```

**Query Parameters:**

| Parameter | Type | Default | Description |
|-----------|------|---------|-------------|
| `limit` | integer | 20 | Maximum number of meetings to return (1-100) |
| `offset` | integer | 0 | Number of meetings to skip for pagination |

**Response (200 OK):**
```json
{
  "success": true,
  "result": {
    "meetings": [
      {
        "meeting_id": "standup-2024",
        "host": "host@example.com",
        "state": "active",
        "has_password": false,
        "created_at": 1706918400,
        "participant_count": 3,
        "started_at": 1706918400,
        "ended_at": null,
        "waiting_count": 1
      }
    ],
    "total": 1,
    "limit": 20,
    "offset": 0
  }
}
```

> **Rust type**: `APIResponse<ListMeetingsResponse>` (each entry is a `MeetingSummary`)

> **Note**: Ended meetings remain in the list until the owner explicitly deletes them. This allows owners to rejoin or restart meetings with the same ID.

**Errors:**

| Status | Code | Description |
|--------|------|-------------|
| 401 | `UNAUTHORIZED` | Invalid or missing session or device JWT |

**Error example (401):**
```json
{
  "success": false,
  "result": {
    "code": "UNAUTHORIZED",
    "message": "Authentication required."
  }
}
```

---

### Create Meeting

Creates a new meeting. The authenticated user becomes the host. The meeting starts in `idle` state.

A CLI device JWT may call this too. The device's user owns the meeting and hosts it when they join it from the CLI.

- Setting a `password` (even an empty one) or a non-empty `attendees` list gets 400 `DEVICE_OPTION_NOT_ALLOWED`. `waiting_room_enabled` may be set either way and defaults to on.
- A user with 25 meetings that are not ended and not deleted gets 409 `TOO_MANY_OPEN_MEETINGS`. Browser creates don't check this.
- A meeting started from the CLI stays `active`, and counts toward the 25, until the owner ends it.

```
POST /api/v1/meetings
```

**Request Body:**
```json
{
  "meeting_id": "my-meeting",
  "attendees": ["user@example.com"],
  "password": "secret123"
}
```

| Field | Type | Required | Description |
|-------|------|----------|-------------|
| `meeting_id` | string | No | Meeting identifier. Auto-generated (12 chars) if omitted. |
| `attendees` | string[] | No | Pre-registered attendee emails (max 100). |
| `password` | string | No | Meeting password (hashed with Argon2 before storage). |

**Response (201 Created):**
```json
{
  "success": true,
  "result": {
    "meeting_id": "my-meeting",
    "host": "host@example.com",
    "created_at": 1706918400,
    "state": "idle",
    "attendees": ["user@example.com"],
    "has_password": true
  }
}
```

> **Rust type**: `APIResponse<CreateMeetingResponse>`

**Errors:**

| Status | Code | Description |
|--------|------|-------------|
| 401 | `UNAUTHORIZED` | Invalid or missing session or device JWT |
| 400 | `INVALID_MEETING_ID` | Invalid ID format |
| 400 | `TOO_MANY_ATTENDEES` | More than 100 attendees |
| 400 | `DEVICE_OPTION_NOT_ALLOWED` | CLI device set `password` or `attendees` |
| 409 | `MEETING_EXISTS` | Meeting ID already taken |
| 409 | `TOO_MANY_OPEN_MEETINGS` | CLI device, and the user already has 25 meetings that haven't ended |

**Error example (409):**
```json
{
  "success": false,
  "result": {
    "code": "MEETING_EXISTS",
    "message": "Meeting with ID 'my-meeting' already exists"
  }
}
```

---

### Get Meeting Info

Retrieves meeting information and your participation status.

```
GET /api/v1/meetings/{meeting_id}
```

**Response (200 OK):**
```json
{
  "success": true,
  "result": {
    "meeting_id": "my-meeting",
    "state": "active",
    "host": "host@example.com",
    "host_display_name": "Alice",
    "has_password": false,
    "your_status": {
      "email": "attendee@example.com",
      "display_name": "Bob",
      "status": "waiting",
      "is_host": false,
      "joined_at": 1706918500,
      "admitted_at": null,
      "room_token": null
    }
  }
}
```

> **Rust type**: `APIResponse<MeetingInfoResponse>` (with nested `ParticipantStatusResponse`)

**Errors:**

| Status | Code | Description |
|--------|------|-------------|
| 401 | `UNAUTHORIZED` | Invalid or missing session |
| 404 | `MEETING_NOT_FOUND` | Meeting does not exist |

---

### Delete Meeting (Owner Only)

Soft-deletes a meeting. Only the meeting owner can delete their meetings.

- Sets `deleted_at` timestamp (soft delete)
- Meeting no longer appears in "My Meetings" list
- The meeting ID can be reused by any user after deletion

```
DELETE /api/v1/meetings/{meeting_id}
```

**Response (200 OK):**
```json
{
  "success": true,
  "result": {
    "message": "Meeting 'my-meeting' has been deleted"
  }
}
```

> **Rust type**: `APIResponse<DeleteMeetingResponse>`

**Errors:**

| Status | Code | Description |
|--------|------|-------------|
| 401 | `UNAUTHORIZED` | Invalid or missing session or device JWT, or a revoked device |
| 403 | `NOT_OWNER` | Not the meeting owner |
| 404 | `MEETING_NOT_FOUND` | Meeting does not exist |

---

### Join Meeting

Request to join a meeting. If the meeting doesn't exist, it will be **automatically created** with the joining user as the owner/host.

- **First user to join** becomes the host; the meeting is created and activated
- **Hosts** are auto-admitted and receive a `room_token` immediately
- **Attendees** (non-hosts) enter the waiting room (no `room_token` until admitted)
- **CLI devices** never create a meeting: a missing one returns 404. The creator joining from the CLI hosts like a browser creator: their idle meeting is activated, they are admitted with `is_host: true` and a host `room_token`, and the name signed into it becomes the host display name. An ended meeting is never reactivated from the CLI. Anyone else's device goes through the waiting room like a browser. A CLI `room_token` lasts at most 300 seconds.
- **One row per user.** A user's browser and CLI sessions share one participant row. A CLI join keeps the row's stored display name if one is set, and puts its requested `display_name` only in its own `room_token`.

```
POST /api/v1/meetings/{meeting_id}/join
```

**Request Body (optional):**
```json
{
  "display_name": "Alice"
}
```

**Response for hosts (200 OK):**
```json
{
  "success": true,
  "result": {
    "email": "host@example.com",
    "display_name": "Alice",
    "status": "admitted",
    "is_host": true,
    "joined_at": 1706918400,
    "admitted_at": 1706918400,
    "room_token": "eyJhbGciOiJIUzI1NiIs..."
  }
}
```

**Response for attendees in waiting room (200 OK):**
```json
{
  "success": true,
  "result": {
    "email": "attendee@example.com",
    "display_name": "Bob",
    "status": "waiting",
    "is_host": false,
    "joined_at": 1706918500,
    "admitted_at": null,
    "room_token": null,
    "observer_token": "eyJhbGciOiJIUzI1NiIs..."
  }
}
```

**Response when meeting is not yet active (200 OK):**
```json
{
  "success": true,
  "result": {
    "email": "attendee@example.com",
    "display_name": "Bob",
    "status": "waiting_for_meeting",
    "is_host": false,
    "joined_at": 1706918500,
    "admitted_at": null,
    "room_token": null,
    "observer_token": "eyJhbGciOiJIUzI1NiIs...",
    "waiting_room_enabled": true,
    "host_display_name": null
  }
}
```

> **Rust type**: `APIResponse<ParticipantStatusResponse>`

**Display names.** The server checks `display_name` with the same rule the clients use (`videocall_types::validation::parse_display_name`) and stores and signs the normalised form. Names can be in any script: "José", "李明", "Олена", "محمد" and "नेहा" all work. A name may hold letters, combining accents, digits, spaces and the punctuation `' ’ - ‐ . _ · ・ ׳ ״ ֊`, up to 50 characters. Spaces are trimmed and collapsed, and fullwidth or styled letters are folded to plain ones, so "Ａｌｉｃｅ" is stored as "Alice". Emoji, symbols, other punctuation such as `( ) @ :`, invisible and text-direction control characters, and words that mix scripts (a Cyrillic "А" inside "Alice") are refused with `INVALID_DISPLAY_NAME`; the message names each refused character as `U+XXXX`. Someone who is not the meeting's creator also can't take a name that looks like the host's ("ALICE" or "A1ice" when the host is "Alice"); that answers `DISPLAY_NAME_LOOKALIKE`, and the name stays usable in other meetings. Without a `display_name`, the token carries a name derived from the account, cleaned by the same rule.

The `room_token` is only present when `status` is `"admitted"`. Attendees receive push notifications via their media server connection (using the `observer_token`) when their status changes. The `observer_token` allows waiting participants to connect to the media server in observer mode to receive these notifications.

> **Note:** When the meeting exists but the host hasn't joined yet, a `waiting_for_meeting` status is returned instead of an error. The client can use the `observer_token` to listen for a `MEETING_ACTIVATED` push notification.

**Errors:**

| Status | Code | Description |
|--------|------|-------------|
| 400 | `INVALID_MEETING_ID` | Browser join would create a meeting whose id isn't letters, digits, `-` and `_` (at most 255). Existing meetings join whatever their id. |
| 400 | `INVALID_DISPLAY_NAME` | `display_name` breaks the name rule above; `message` says why |
| 400 | `DISPLAY_NAME_LOOKALIKE` | `display_name` looks like the host's name and the caller is not the creator |
| 401 | `UNAUTHORIZED` | Invalid or missing session |

> **Note:** If the meeting doesn't exist, it is created automatically with the joining user as the host.

---

### Get Waiting Room

Lists all participants waiting to be admitted. Any admitted participant can view the waiting room.

```
GET /api/v1/meetings/{meeting_id}/waiting
```

**Response (200 OK):**
```json
{
  "success": true,
  "result": {
    "meeting_id": "my-meeting",
    "waiting": [
      {
        "email": "attendee1@example.com",
        "display_name": "Bob",
        "status": "waiting",
        "is_host": false,
        "joined_at": 1706918500,
        "admitted_at": null,
        "room_token": null
      },
      {
        "email": "attendee2@example.com",
        "display_name": "Charlie",
        "status": "waiting",
        "is_host": false,
        "joined_at": 1706918510,
        "admitted_at": null,
        "room_token": null
      }
    ]
  }
}
```

> **Rust type**: `APIResponse<WaitingRoomResponse>` (each entry is a `ParticipantStatusResponse`)

**Errors:**

| Status | Code | Description |
|--------|------|-------------|
| 401 | `UNAUTHORIZED` | Invalid or missing session or device JWT, or a revoked device |
| 403 | `NOT_HOST` | Requester is not an admitted participant |
| 404 | `MEETING_NOT_FOUND` | Meeting does not exist |

---

### Admit Participant

Admits a participant from the waiting room. Any admitted participant can admit others. A room access token is generated for the admitted participant.

```
POST /api/v1/meetings/{meeting_id}/admit
```

**Request Body:**
```json
{
  "email": "attendee@example.com"
}
```

**Response (200 OK):**
```json
{
  "success": true,
  "result": {
    "email": "attendee@example.com",
    "display_name": "Bob",
    "status": "admitted",
    "is_host": false,
    "joined_at": 1706918500,
    "admitted_at": 1706918600,
    "room_token": null
  }
}
```

> **Rust type**: `APIResponse<ParticipantStatusResponse>`

The admitted participant receives a `PARTICIPANT_ADMITTED` push notification via their media server connection and then fetches their `room_token` via `GET /status`. The `room_token` is `null` in the admit response because the token is delivered to the participant, not to the admitter.

**Errors:**

| Status | Code | Description |
|--------|------|-------------|
| 401 | `UNAUTHORIZED` | Invalid or missing session or device JWT, or a revoked device |
| 403 | `NOT_HOST` | Requester is not an admitted participant |
| 404 | `PARTICIPANT_NOT_FOUND` | Participant not in waiting room |
| 404 | `MEETING_NOT_FOUND` | Meeting does not exist |

---

### Admit All Participants

Admits all participants currently in the waiting room at once. Room access tokens are generated for each admitted participant.

```
POST /api/v1/meetings/{meeting_id}/admit-all
```

**Response (200 OK):**
```json
{
  "success": true,
  "result": {
    "admitted_count": 2,
    "admitted": [
      {
        "email": "attendee1@example.com",
        "display_name": "Bob",
        "status": "admitted",
        "is_host": false,
        "joined_at": 1706918500,
        "admitted_at": 1706918600,
        "room_token": null
      },
      {
        "email": "attendee2@example.com",
        "display_name": "Charlie",
        "status": "admitted",
        "is_host": false,
        "joined_at": 1706918510,
        "admitted_at": 1706918600,
        "room_token": null
      }
    ]
  }
}
```

> **Rust type**: `APIResponse<AdmitAllResponse>` (each entry is a `ParticipantStatusResponse`)

**Errors:**

| Status | Code | Description |
|--------|------|-------------|
| 401 | `UNAUTHORIZED` | Invalid or missing session or device JWT, or a revoked device |
| 403 | `NOT_HOST` | Requester is not an admitted participant |
| 404 | `MEETING_NOT_FOUND` | Meeting does not exist |

---

### Reject Participant

Rejects a participant from the waiting room.

```
POST /api/v1/meetings/{meeting_id}/reject
```

**Request Body:**
```json
{
  "email": "attendee@example.com"
}
```

**Response (200 OK):**
```json
{
  "success": true,
  "result": {
    "email": "attendee@example.com",
    "display_name": "Bob",
    "status": "rejected",
    "is_host": false,
    "joined_at": 1706918500,
    "admitted_at": null,
    "room_token": null
  }
}
```

> **Rust type**: `APIResponse<ParticipantStatusResponse>`

**Errors:**

| Status | Code | Description |
|--------|------|-------------|
| 401 | `UNAUTHORIZED` | Invalid or missing session or device JWT, or a revoked device |
| 403 | `NOT_HOST` | Requester is not an admitted participant |
| 404 | `PARTICIPANT_NOT_FOUND` | Participant not in waiting room |

---

### Get My Status

Check your current status in a meeting. While clients can poll this endpoint, the primary notification mechanism is push via NATS events through the media server connection. When status becomes `admitted`, the response includes the `room_token` needed to connect to the Media Server.

```
GET /api/v1/meetings/{meeting_id}/status
GET /api/v1/meetings/{meeting_id}/status?display_name=Terminal%20Dario
```

`display_name` is optional, for CLI devices only, and names this session's `room_token` only; the stored row is never renamed. Without it the token carries the row's display name, which may be another session's of the same user. The CLI fetches every room token here, so it should send the name it joined with.

The host admitted a name, so the parameter can't be used to come back under a new one. It is honoured only when the caller uses a device JWT and either hosts or created the meeting, or sends the name stored on its row. Otherwise it is ignored and the token carries the stored name. A browser session's parameter is always ignored. A device's name must follow the [display-name rules of Join Meeting](#join-meeting), or the request gets 400 `INVALID_DISPLAY_NAME`. Waiting, rejected and left callers get no `room_token` with or without it.

**Response when waiting (200 OK):**
```json
{
  "success": true,
  "result": {
    "email": "attendee@example.com",
    "display_name": "Bob",
    "status": "waiting",
    "is_host": false,
    "joined_at": 1706918500,
    "admitted_at": null,
    "room_token": null
  }
}
```

**Response when admitted (200 OK):**
```json
{
  "success": true,
  "result": {
    "email": "attendee@example.com",
    "display_name": "Bob",
    "status": "admitted",
    "is_host": false,
    "joined_at": 1706918500,
    "admitted_at": 1706918600,
    "room_token": "eyJhbGciOiJIUzI1NiIs..."
  }
}
```

> **Rust type**: `APIResponse<ParticipantStatusResponse>`

The client should use the `room_token` to connect to the Media Server immediately upon receiving it.

**Errors:**

| Status | Code | Description |
|--------|------|-------------|
| 400 | `INVALID_DISPLAY_NAME` | A device sent a `display_name` that breaks the name rule |
| 401 | `UNAUTHORIZED` | Invalid or missing session or device JWT, or a revoked device |
| 404 | `NOT_IN_MEETING` | Haven't requested to join |

---

### Leave Meeting

Leave a meeting. From a browser session, the user's row is marked `left` and the meeting automatically ends when:
- The host leaves, OR
- All admitted participants have left

From a CLI device JWT, leave never ends the meeting:
- **Waiting:** the row is marked `left` and a `WAITING_ROOM_UPDATED` event goes out, so the host's waiting list updates.
- **Admitted:** nothing changes. The row is shared with the user's browser sessions, and a terminal leaving must not remove them.

```
POST /api/v1/meetings/{meeting_id}/leave
```

**Response (200 OK):**
```json
{
  "success": true,
  "result": {
    "email": "attendee@example.com",
    "display_name": "Bob",
    "status": "left",
    "is_host": false,
    "joined_at": 1706918500,
    "admitted_at": 1706918600,
    "room_token": null
  }
}
```

> **Rust type**: `APIResponse<ParticipantStatusResponse>`

**Errors:**

| Status | Code | Description |
|--------|------|-------------|
| 401 | `UNAUTHORIZED` | Invalid or missing session or device JWT, or a revoked device |
| 404 | `NOT_IN_MEETING` | Not a participant in this meeting |

---

### Get Participants

Lists all admitted participants currently in the meeting. Only the meeting's creator and admitted participants can call it. Someone waiting, rejected or gone gets `NOT_IN_MEETING`, the same as someone who never joined.

```
GET /api/v1/meetings/{meeting_id}/participants
```

**Response (200 OK):**
```json
{
  "success": true,
  "result": [
    {
      "email": "host@example.com",
      "display_name": "Alice",
      "status": "admitted",
      "is_host": true,
      "joined_at": 1706918400,
      "admitted_at": 1706918400,
      "room_token": null
    },
    {
      "email": "attendee@example.com",
      "display_name": "Bob",
      "status": "admitted",
      "is_host": false,
      "joined_at": 1706918500,
      "admitted_at": 1706918600,
      "room_token": null
    }
  ]
}
```

> **Rust type**: `APIResponse<Vec<ParticipantStatusResponse>>`
>
> **Note**: The `room_token` field is `null` in participant listings. Tokens are only delivered to the participant themselves via `POST /join` or `GET /status`.

**Errors:**

| Status | Code | Description |
|--------|------|-------------|
| 401 | `UNAUTHORIZED` | Invalid or missing session or device JWT, or a revoked device |
| 404 | `MEETING_NOT_FOUND` | Meeting does not exist |
| 404 | `NOT_IN_MEETING` | The caller isn't the creator and isn't admitted |

---

## CLI Device Authentication

`videocall-cli` logs in with a per-machine Ed25519 key, approved once by a signed-in user in the web app:

1. The CLI makes a key pair and opens `GET /cli/authorize` with a PKCE challenge, `state`, the public key and a device name.
2. meeting-api answers `302` to `{AFTER_LOGIN_URL origin}/devices/authorize?request=<base64url (no padding) of the raw query>`. It validates and stores nothing.
3. The app shows the device name and the key fingerprint; on approve it calls `POST /api/v1/devices/authorizations`. A loopback login is sent to `http://127.0.0.1:{port}/callback?code=…&state=…`; a remote login shows the code to paste into the terminal.
4. The CLI exchanges the code at `POST /api/v1/devices`.

The server stores only the public key. After that the CLI signs a 120 s device JWT for every request (`alg: EdDSA`, `kid` = device id, `aud` = `DEVICE_TOKEN_AUDIENCE`). Devices are listed and revoked at `{app}/devices`. A revoked device gets 401 on its next request; revoking stops new joins within five minutes (the longest a CLI room token lives) but does not cut a relay session that is already connected.

Browser-only routes (account, profile, OAuth/session and device management) use the standard envelope and refuse device JWTs with 403 `BROWSER_SESSION_REQUIRED`. State-changing browser routes also need an `Origin` in `CORS_ALLOWED_ORIGIN` or the `AFTER_LOGIN_URL` origin. CLI routes return `{"error": …, "error_description": …}`.

> **Rust types**: `videocall-meeting-types/src/device.rs`

| Method | Path | Auth | Success |
|--------|------|------|---------|
| GET | `/cli/authorize` | none | 302 to the app's `/devices/authorize` |
| POST | `/api/v1/devices/authorizations` | browser session | 200 `{redirect_to}` (loopback) or `{code, expires_in}` (remote) |
| POST | `/api/v1/devices` | none (code + PKCE verifier + registration JWS) | 201 device |
| GET | `/api/v1/devices` | browser session | 200 `[{id, name, fingerprint, created_at, last_used_at, expires_at}]` |
| DELETE | `/api/v1/devices/{id}` | browser session | 204 |
| GET, DELETE | `/api/v1/devices/me` | device JWT | 200 device, 204 |

`POST /api/v1/devices/authorizations` body: `{redirect_uri, code_challenge, code_challenge_method: "S256", state, public_key, device_name, confirm}`. `redirect_uri` is `http://127.0.0.1:{port}/callback` (port 1024-65535) or `urn:ietf:wg:oauth:2.0:oob` for a remote login, which also needs `confirm: true`. The code lasts 60 s (loopback) or 300 s (remote), works once, and replaces any earlier unused code of the same user.

**Errors, browser routes:**

| Status | Code | Description |
|--------|------|-------------|
| 400 | `INVALID_REQUEST` | Malformed body or field, or `/cli/authorize` query over 2048 bytes |
| 400 | `CONFIRMATION_REQUIRED` | Remote login without `confirm: true` |
| 403 | `ORIGIN_NOT_ALLOWED` | Missing, `null` or unlisted `Origin` |
| 404 | `DEVICE_NOT_FOUND` | Unknown device, or another user's |
| 409 | `KEY_ALREADY_REGISTERED` | Public key is already a device |
| 409 | `TOO_MANY_DEVICES` | Account already has 10 live devices |
| 415 | `UNSUPPORTED_MEDIA_TYPE` | POST without `Content-Type: application/json` |
| 503 | `NOT_CONFIGURED` | `DEVICE_TOKEN_AUDIENCE` unset, or `AFTER_LOGIN_URL` not an absolute URL |

**Errors, CLI routes:** `invalid_request` (400, 413, 415), `invalid_grant` (400: code unknown, expired or used, or verifier, `redirect_uri`, key or name mismatch), `key_already_registered` (409), `too_many_devices` (409), `not_configured` (503), `server_error` (500). `/api/v1/devices/me` answers 401 with `WWW-Authenticate: Bearer error="invalid_token"` for any rejected device JWT.

**Configuration:** `DEVICE_TOKEN_AUDIENCE` is meeting-api's public origin, e.g. `https://api.videocall.rs`; unset disables device login. A device expires after 90 days unused or 365 days after approval, and an account can have at most 10 live devices.

---

## Connecting to the Media Server

After receiving a `room_token`, the client connects to the Media Server using the **token-based endpoint**:

```
GET /lobby?token=<room_access_token>
```

- **WebSocket**: `ws://host:8080/lobby?token=<JWT>`
- **WebTransport**: `https://host:4433/lobby?token=<JWT>`

The identity (email) and room are extracted from the JWT claims (`sub` and `room`). There are no email or room parameters in the URL -- the **token is the sole source of truth**.

The Media Server:
1. Validates the JWT signature using the shared `JWT_SECRET`
2. Checks the `exp` claim (rejects expired tokens)
3. Verifies `room_join == true`
4. Extracts `sub` (identity), `room` (room ID), `is_host`, and `display_name`
5. Establishes the WebSocket or WebTransport connection
6. **Rejects the connection** if the token is missing, invalid, or expired

---

## Usage Flows

### Ad-hoc Meeting Flow

The simplest way to start a meeting -- just join any meeting ID. If it doesn't exist, you become the host and receive a token immediately.

```mermaid
sequenceDiagram
    participant U as FirstUser
    participant MB as MeetingBackend
    participant MS as MediaServer

    U->>MB: POST /api/v1/meetings/my-room/join
    Note over MB: Meeting not found, create with user as host
    MB-->>U: success: true, result.status: admitted, result.room_token: "ey..."

    U->>MS: GET /lobby?token=ey...
    Note over MS: Decode JWT, extract room + identity from claims
    MS-->>U: WebSocket connection established
```

### Scheduled Meeting Flow

For scheduled meetings, explicitly create the meeting first.

```mermaid
sequenceDiagram
    participant H as Host
    participant MB as MeetingBackend
    participant MS as MediaServer
    participant A as Attendee

    H->>MB: POST /api/v1/meetings
    MB-->>H: success: true, result.state: idle

    H->>MB: POST /api/v1/meetings/{id}/join
    MB-->>H: success: true, result.status: admitted, result.room_token: "ey..."

    H->>MS: GET /lobby?token=ey...
    MS-->>H: Connection established

    A->>MB: POST /api/v1/meetings/{id}/join
    MB-->>A: success: true, result.status: waiting, result.observer_token: "ey..."

    A->>MS: GET /lobby?token=observer_token (observer mode)
    Note over A,MS: Waiting for push notification...

    H->>MB: POST /api/v1/meetings/{id}/admit
    Note over MB: Generate room token, publish NATS event
    MB->>MS: NATS: PARTICIPANT_ADMITTED
    MS-->>A: Push notification: admitted

    A->>MB: GET /api/v1/meetings/{id}/status
    MB-->>A: success: true, result.status: admitted, result.room_token: "ey..."

    A->>MS: GET /lobby?token=room_token
    MS-->>A: Connection established
```

### Rejected Attendee Flow

A rejected attendee never receives a token and cannot connect to the Media Server.

```mermaid
sequenceDiagram
    participant A as Attendee
    participant MB as MeetingBackend
    participant MS as MediaServer

    A->>MB: POST /api/v1/meetings/{id}/join
    MB-->>A: success: true, result.status: waiting

    Note over MB: Host rejects attendee

    A->>MB: GET /api/v1/meetings/{id}/status
    MB-->>A: success: true, result.status: rejected, result.room_token: null

    Note over A,MS: No token = no connection possible
```

---

## Example: Complete Meeting Session

```bash
# Meeting API runs on port 8081 (both local dev and production).
# Media Server (WebSocket/WebTransport) runs on port 8080.
#
# Replace $HOST_TOKEN and $ATTENDEE_TOKEN with session JWTs obtained after OAuth login.

# 1. Host creates meeting
curl -X POST http://localhost:8081/api/v1/meetings \
  -H "Content-Type: application/json" \
  -H "Authorization: Bearer $HOST_TOKEN" \
  -d '{"meeting_id": "standup-2024"}'

# Response:
# {"success":true,"result":{"meeting_id":"standup-2024","host":"host@example.com",
#   "created_at":1706918400,"state":"idle","attendees":[],"has_password":false}}

# 2. Host joins meeting (activates it, receives room token)
curl -X POST http://localhost:8081/api/v1/meetings/standup-2024/join \
  -H "Authorization: Bearer $HOST_TOKEN"

# Response:
# {"success":true,"result":{"email":"host@example.com","display_name":null,
#   "status":"admitted","is_host":true,"joined_at":1706918400,
#   "admitted_at":1706918400,"room_token":"eyJhbGciOiJIUzI1NiIs..."}}

# 3. Host connects to Media Server with the room token
#    (In practice, the client UI does this automatically)
#    WebSocket: ws://localhost:8080/lobby?token=eyJhbGciOiJIUzI1NiIs...

# 4. Attendee tries to join
curl -X POST http://localhost:8081/api/v1/meetings/standup-2024/join \
  -H "Authorization: Bearer $ATTENDEE_TOKEN" \
  -H "Content-Type: application/json" \
  -d '{"display_name": "Alice"}'

# Response:
# {"success":true,"result":{"email":"alice@example.com","display_name":"Alice",
#   "status":"waiting","is_host":false,"joined_at":1706918500,
#   "admitted_at":null,"room_token":null}}

# 5. Host checks waiting room
curl http://localhost:8081/api/v1/meetings/standup-2024/waiting \
  -H "Authorization: Bearer $HOST_TOKEN"

# Response:
# {"success":true,"result":{"meeting_id":"standup-2024",
#   "waiting":[{"email":"alice@example.com","display_name":"Alice",...}]}}

# 6. Host admits Alice
curl -X POST http://localhost:8081/api/v1/meetings/standup-2024/admit \
  -H "Content-Type: application/json" \
  -H "Authorization: Bearer $HOST_TOKEN" \
  -d '{"email": "alice@example.com"}'

# 7. Alice receives a push notification and fetches her room token
curl http://localhost:8081/api/v1/meetings/standup-2024/status \
  -H "Authorization: Bearer $ATTENDEE_TOKEN"

# Response:
# {"success":true,"result":{"email":"alice@example.com","display_name":"Alice",
#   "status":"admitted","is_host":false,"joined_at":1706918500,
#   "admitted_at":1706918600,"room_token":"eyJhbGciOiJIUzI1NiIs..."}}

# 8. Alice connects to Media Server with her room token
#    WebSocket: ws://localhost:8080/lobby?token=eyJhbGciOiJIUzI1NiIs...

# 9. When done, participants leave
curl -X POST http://localhost:8081/api/v1/meetings/standup-2024/leave \
  -H "Authorization: Bearer $ATTENDEE_TOKEN"

# 10. Host leaves (ends the meeting)
curl -X POST http://localhost:8081/api/v1/meetings/standup-2024/leave \
  -H "Authorization: Bearer $HOST_TOKEN"
```

---

## Database Schema

All tables are owned by the Meeting Backend. The Media Server does not access them.

### meetings table

| Column | Type | Description |
|--------|------|-------------|
| id | SERIAL | Primary key |
| room_id | VARCHAR(255) | Unique meeting identifier |
| creator_id | VARCHAR(255) | Host email |
| state | VARCHAR(50) | `idle`, `active`, `ended` |
| password_hash | VARCHAR(255) | Argon2 hashed password |
| attendees | JSONB | Pre-registered attendees |
| started_at | TIMESTAMPTZ | When meeting started |
| ended_at | TIMESTAMPTZ | When meeting ended |
| deleted_at | TIMESTAMPTZ | Soft delete timestamp |
| host_display_name | VARCHAR(255) | Cached host display name |

### meeting_participants table

Single source of truth for participant state. Replaces the legacy `session_participants` table.

| Column | Type | Description |
|--------|------|-------------|
| id | SERIAL | Primary key |
| meeting_id | INTEGER | Foreign key to meetings |
| email | VARCHAR(255) | Participant email |
| display_name | VARCHAR(255) | Participant's chosen display name |
| status | VARCHAR(50) | `waiting`, `admitted`, `rejected`, `left` |
| is_host | BOOLEAN | Whether this is the host |
| joined_at | TIMESTAMPTZ | When joined/entered waiting room |
| admitted_at | TIMESTAMPTZ | When admitted by host |
| left_at | TIMESTAMPTZ | When left the meeting |

---

## Testing

Both the Meeting Backend and the Media Server have comprehensive test suites. All tests run via a single entry point.

### Running Tests

```bash
# Run all backend tests (requires Docker for integration tests)
make tests_run

# Tear down test containers
make tests_down
```

`make tests_run` performs the following in order:
1. `cargo fmt --check` (workspace-wide)
2. `cargo clippy -- -D warnings` (workspace-wide)
3. `cargo machete` (unused dependency check)
4. Docker integration tests (both `meeting-api` and `videocall-api` against PostgreSQL)
