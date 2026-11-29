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

//! Everything that can happen to the client.

use super::effect::HostAction;
use super::state::{ConnectionId, DeviceId, SessionId, TimerId, UserId};
use serde::{Deserialize, Serialize};

/// One thing that happened.
#[derive(Clone, PartialEq, Eq, Hash, Debug, Serialize, Deserialize)]
pub enum Event {
    /// The user did something.
    Ui(UiCommand),
    /// meeting-api answered a call the model made.
    MeetingApi(ApiAnswer),
    /// A connection the model asked for changed.
    Transport {
        /// Which one.
        connection: ConnectionId,
        /// What happened.
        change: TransportChange,
    },
    /// One RTT measurement on a connection (the driver times the probe echo).
    RttSample {
        /// Which connection.
        connection: ConnectionId,
        /// Round trip, milliseconds.
        rtt_ms: u32,
    },
    /// A control packet from the relay connection, already classified.
    Relay {
        /// The connection it came in on.
        connection: ConnectionId,
        /// Who stamped it: the relay (session 0) or a participant.
        origin: Origin,
        /// What it says.
        message: RelayMessage,
    },
    /// Media of one kind arrived from a session during the current liveness
    /// window, on the connection `AcceptMedia` names. Coalesced: the driver
    /// reports it at most once per window per session per kind, never per
    /// packet.
    MediaSeen {
        /// Who sent it (the relay's stamp).
        session: SessionId,
        /// What it was.
        kind: MediaKind,
    },
    /// MEDIA that does not parse arrived from a session during the current
    /// liveness window, on the connection `AcceptMedia` names: what a
    /// peer's encrypted payloads look like here. Coalesced like
    /// [`Event::MediaSeen`], at most once per window per session. It counts
    /// as hearing from a peer already known to be unreadable
    /// (`Peer::unreadable`), and is nothing for any other session: garbage
    /// is no evidence of encryption and never adds or marks a peer.
    UnreadableMediaSeen {
        /// Who sent it (the relay's stamp).
        session: SessionId,
    },
    /// A video decoder reported.
    Decoder {
        /// Whose decoder.
        session: SessionId,
        /// Of which stream.
        stream: StreamKind,
        /// What it said.
        report: DecoderReport,
    },
    /// A capture device reported.
    Capture {
        /// Which device.
        device: CaptureDevice,
        /// The start it is about (from `StartMicrophone`/`StartCamera`).
        start: u32,
        /// What it said.
        report: CaptureReport,
    },
    /// The audio output answered a speaker switch.
    Speaker {
        /// The switch it is about (from `SelectSpeaker`).
        switch: u32,
        /// The new device plays. When false the old one still does.
        ok: bool,
    },
    /// The output device that plays remote audio is gone (unplugged, its
    /// stream died). Nothing plays until the user picks another speaker.
    SpeakerLost,
    /// The answer to `Effect::DrawBackoff`.
    BackoffDrawn {
        /// Uniform in `0..1000`; larger values clamp to 999.
        permille: u16,
    },
    /// A timer the model armed went off.
    TimerFired {
        /// Which timer.
        timer: TimerId,
        /// The generation it was armed with.
        generation: u32,
    },
}

/// User commands.
#[derive(Clone, PartialEq, Eq, Hash, Debug, Serialize, Deserialize)]
pub enum UiCommand {
    /// Join the meeting the driver was configured for.
    Join,
    /// Leave, from wherever the call is.
    Leave,
    /// Turn the microphone on or off. Idempotent: asking for what is
    /// already asked for does nothing.
    SetMicrophone(bool),
    /// Turn the camera on or off. Idempotent.
    SetCamera(bool),
    /// The sessions whose camera tile is now on screen, in screen order
    /// (first is most prominent). Duplicates and unknown sessions are dropped.
    SetVisible(Vec<SessionId>),
    /// The peer whose shared screen is now on stage, or none. Shown before
    /// every camera tile, so it gets a decoder first. An unknown session
    /// counts as none.
    SetStage(Option<SessionId>),
    /// Use this device from now on. A running microphone or camera moves
    /// to it at once (stopped, then started there under a new start id);
    /// one that is off only remembers it. Picking what is picked does
    /// nothing.
    SelectDevice {
        /// Which kind of device.
        kind: DeviceKind,
        /// Which one, as the driver listed it.
        id: DeviceId,
    },
    /// A host control: admit, reject, admit everyone, end the meeting for
    /// all, or turn the waiting room on or off. Honoured only while the
    /// model believes we are host; otherwise a notice says why not.
    Host(HostAction),
}

/// The devices a user can pick.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Debug, Serialize, Deserialize)]
pub enum DeviceKind {
    /// An audio input.
    Microphone,
    /// A camera.
    Camera,
    /// An audio output.
    Speaker,
}

/// Answers from meeting-api, one per [`crate::model::ApiCall`].
#[derive(Clone, PartialEq, Eq, Hash, Debug, Serialize, Deserialize)]
pub enum ApiAnswer {
    /// To `Join`.
    Join(JoinAnswer),
    /// To `PollMeeting`.
    MeetingPolled(MeetingPoll),
    /// To `PollAdmission`.
    AdmissionPolled(AdmissionPoll),
    /// To `FetchToken { request }`.
    Token {
        /// The request this answers.
        request: u32,
        /// How it went. The token itself stays with the driver.
        outcome: TokenOutcome,
    },
    /// To `ListParticipants`: user ids and the names meeting-api has for them.
    Participants(Vec<ParticipantEntry>),
    /// `ListParticipants` failed.
    ParticipantsFailed,
    /// To `Leave`, whatever the result.
    Left,
    /// To `ListWaiting`.
    Waiting(WaitingAnswer),
    /// To `Host(action)`.
    Host {
        /// The action this answers.
        action: HostAction,
        /// How it went.
        outcome: HostOutcome,
    },
}

/// What meeting-api says about the host when it admits us: from the
/// participant status of the join or the admission poll.
#[derive(Clone, PartialEq, Eq, Hash, Debug, Default, Serialize, Deserialize)]
pub struct HostFacts {
    /// We are this meeting's host.
    pub is_host: bool,
    /// The host's user id, for the host badge. Matched only against
    /// relay-verified user ids, never against a name.
    pub host_user: Option<UserId>,
    /// The meeting's waiting room setting, when the server says.
    pub waiting_room: Option<bool>,
}

/// One person in the waiting room as meeting-api lists them.
#[derive(Clone, PartialEq, Eq, Hash, Debug, Serialize, Deserialize)]
pub struct WaitingEntry {
    /// Their user id.
    pub user_id: UserId,
    /// Their display name: untrusted text, bounded by the driver.
    pub display_name: String,
}

/// meeting-api's answer to `ListWaiting`.
#[derive(Clone, PartialEq, Eq, Hash, Debug, Serialize, Deserialize)]
pub enum WaitingAnswer {
    /// The waiting room now, at most `Limits::max_waiting` entries.
    Listed {
        /// Who is waiting, in the server's order.
        waiting: Vec<WaitingEntry>,
        /// How many are waiting in all (may exceed `waiting.len()`).
        total: u32,
    },
    /// The server refused.
    Refused(Refusal),
    /// Network trouble, 5xx or 429: try again later.
    Transient,
}

/// How a host action went.
#[derive(Clone, PartialEq, Eq, Hash, Debug, Serialize, Deserialize)]
pub enum HostOutcome {
    /// Done. For `SetWaitingRoom`, the setting the server now has.
    Done,
    /// The person is no longer waiting (admitted elsewhere, left), or the
    /// meeting is already over: nothing left to do.
    Gone,
    /// The server refused.
    Refused(Refusal),
    /// Network trouble, 5xx or 429. Not retried: the user may press again.
    Transient,
}

/// Why meeting-api refused a host call.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Serialize, Deserialize)]
pub enum Refusal {
    /// NOT_HOST: we are not (or no longer) the host.
    NotHost,
    /// NOT_OWNER: we are host but only the meeting's owner may do this.
    NotOwner,
    /// The server does not let a device do this (an older server:
    /// BROWSER_SESSION_REQUIRED, 401, or no such route).
    Unsupported,
}

/// meeting-api's answer to a join.
#[derive(Clone, PartialEq, Eq, Hash, Debug, Serialize, Deserialize)]
pub enum JoinAnswer {
    /// In; this is our user id.
    Admitted {
        /// Our user id.
        user_id: UserId,
        /// Whether we host, and who does.
        host: HostFacts,
    },
    /// The host has not started the meeting.
    WaitingForMeeting,
    /// In the waiting room.
    WaitingForHost,
    /// The host declined.
    Rejected,
    /// No such meeting, or we are not in it.
    NotFound,
    /// The meeting is over.
    MeetingNotActive,
    /// Network trouble, 5xx or 429: try again.
    Transient,
    /// Anything else.
    Fatal,
}

/// meeting-api's answer to "has the meeting started?".
#[derive(Clone, PartialEq, Eq, Hash, Debug, Serialize, Deserialize)]
pub enum MeetingPoll {
    /// Started: join again.
    Active,
    /// Still not.
    NotStarted,
    /// Over.
    Ended,
    /// Try again.
    Transient,
    /// Give up.
    Fatal,
}

/// meeting-api's answer to "am I admitted?".
#[derive(Clone, PartialEq, Eq, Hash, Debug, Serialize, Deserialize)]
pub enum AdmissionPoll {
    /// Still waiting.
    Waiting,
    /// In.
    Admitted {
        /// Our user id.
        user_id: UserId,
        /// Whether we host, and who does.
        host: HostFacts,
    },
    /// Declined.
    Rejected,
    /// Try again.
    Transient,
    /// Give up.
    Fatal,
}

/// How a token request went.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Serialize, Deserialize)]
pub enum TokenOutcome {
    /// The driver holds a token for this request.
    Ok {
        /// How long the token lives from now, if the driver could read it
        /// (the JWT's `exp`). Sets the reuse window; see
        /// [`crate::model::token_reuse_window_ms`].
        lifetime_ms: Option<u32>,
    },
    /// Try again later.
    Transient,
    /// Refused.
    Fatal,
}

/// A participant as meeting-api lists it.
#[derive(Clone, PartialEq, Eq, Hash, Debug, Serialize, Deserialize)]
pub struct ParticipantEntry {
    /// Its user id.
    pub user_id: UserId,
    /// Its display name.
    pub display_name: String,
}

/// What happened to a connection.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Serialize, Deserialize)]
pub enum TransportChange {
    /// The transport is open.
    Opened,
    /// It closed (either side, any reason).
    Closed,
    /// It could not be opened or broke. `fatal` when retrying this
    /// candidate cannot help (local TLS setup, the relay refusing us for
    /// good): the candidate is not tried again, and the call ends only
    /// when every candidate failed so.
    Failed {
        /// Retrying this candidate cannot help.
        fatal: bool,
    },
    /// The relay refused the room token as expired before opening (an HTTP
    /// 401 at the WebSocket upgrade or the WebTransport CONNECT). The
    /// connection failed; a fresh token may work, so the held one is dropped.
    TokenExpired,
}

/// Who stamped a packet. The relay stamps every packet it forwards with the
/// sender's session; its own carry 0.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Serialize, Deserialize)]
pub enum Origin {
    /// Session 0: the relay itself.
    FromRelay,
    /// Forwarded from this participant session.
    FromParticipant(SessionId),
}

impl Origin {
    /// The origin a wrapper session id means.
    pub fn of_wrapper_session(session_id: u64) -> Self {
        if session_id == 0 {
            Origin::FromRelay
        } else {
            Origin::FromParticipant(SessionId(session_id))
        }
    }
}

/// The control messages the model acts on. Media never appears here.
#[derive(Clone, PartialEq, Eq, Hash, Debug, Serialize, Deserialize)]
pub enum RelayMessage {
    /// SESSION_ASSIGNED: the wrapper's session id. Genuine ones carry our new
    /// (non-zero) id, so the origin says nothing; the model trusts only the
    /// first one after each connection opens.
    SessionAssigned {
        /// The assigned session.
        session: SessionId,
    },
    /// MEETING / MEETING_STARTED.
    MeetingStarted,
    /// MEETING / MEETING_ENDED: the meeting is over for everyone.
    MeetingEnded {
        /// The relay's text, bounded by [`crate::classify`].
        message: String,
    },
    /// MEETING / MEETING_ENDED whose text starts "Session rejected": the
    /// relay refused to start our session. An error for the user.
    SessionRejected {
        /// The relay's text, bounded by [`crate::classify`].
        message: String,
    },
    /// MEETING / PARTICIPANT_JOINED.
    ParticipantJoined {
        /// The joining session.
        session: SessionId,
        /// The user id the packet names.
        user_id: UserId,
        /// The display name it carries, if any.
        display_name: Option<String>,
    },
    /// MEETING / PARTICIPANT_LEFT.
    ParticipantLeft {
        /// The leaving session.
        session: SessionId,
    },
    /// MEETING / WAITING_ROOM_UPDATED: someone entered or left the waiting
    /// room. A hint to list it again; the list itself comes from
    /// meeting-api.
    WaitingRoomUpdated,
    /// MEDIA / KEYFRAME_REQUEST naming the publisher being asked.
    KeyframeRequest {
        /// The user id asked for a keyframe.
        target_user: UserId,
        /// Camera or screen.
        stream: StreamKind,
    },
    /// AES_KEY or RSA_PUB_KEY: the sender uses the browser's optional
    /// payload encryption. Its contents are never read, and nothing is
    /// ever sent back: this client does not take part in the exchange.
    PayloadKeyExchange,
    /// MEDIA / HEARTBEAT: what the sender says it sends.
    Heartbeat {
        /// The user id the sender wrote on it. Never trusted.
        claimed_user: UserId,
        /// Microphone on.
        audio: bool,
        /// Camera on.
        video: bool,
        /// Screen share on.
        screen: bool,
        /// Speaking.
        speaking: bool,
    },
}

/// Which of a publisher's video streams.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Debug, Serialize, Deserialize)]
pub enum StreamKind {
    /// The camera.
    Camera,
    /// The screen share.
    Screen,
}

/// The media kinds a peer sends. Their bytes never enter the model.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Debug, Serialize, Deserialize)]
pub enum MediaKind {
    /// Microphone audio.
    Audio,
    /// Camera video.
    Video,
    /// Screen share video.
    Screen,
}

/// What a video decoder says.
///
/// The driver's contract: `FirstFrame` follows the first picture decoded
/// after a start, a flush or a `NeedKeyframe`, so the slot always ends in
/// the state the pictures say. A decoder that is decoding pictures does not
/// report `NeedKeyframe` for a gap it already got past: the slot would sit
/// in `WaitingKeyframe` while pictures flow, and the stage (which only
/// shows a `Decoding` slot) would stay empty.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Serialize, Deserialize)]
pub enum DecoderReport {
    /// A picture decoded: the first since the decoder started, was flushed,
    /// or reported `NeedKeyframe`.
    FirstFrame,
    /// A gap with no picture after it: it needs a keyframe.
    NeedKeyframe,
    /// It cannot decode this stream.
    Undecodable,
    /// The stream is VP8, which this client has no decoder for.
    Vp8,
    /// It needs a keyframe, and the stream keeps failing: the frame was
    /// over the decoder's limits, the decoder panicked, or the stream broke
    /// again soon after a keyframe decoded. Like `NeedKeyframe`, but each
    /// one in a row doubles the keyframe cooldown (see
    /// [`ClientState::keyframe_cooldown_ms`](super::state::ClientState::keyframe_cooldown_ms)).
    Failing,
}

/// Which capture device.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Serialize, Deserialize)]
pub enum CaptureDevice {
    /// The microphone.
    Microphone,
    /// The camera.
    Camera,
}

/// What a capture device says.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Serialize, Deserialize)]
pub enum CaptureReport {
    /// Capturing, after a start.
    Started,
    /// It stopped on its own (unplugged, revoked).
    Stopped,
    /// It could not start or broke.
    Failed,
}
