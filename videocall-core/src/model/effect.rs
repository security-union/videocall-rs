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

//! Everything the client asks the driver to do.

use super::event::StreamKind;
use super::state::{ConnectionId, DeviceId, RelayIndex, SessionId, TimerId, TransportKind, UserId};
use serde::{Deserialize, Serialize};

/// One request to the outside world.
#[derive(Clone, PartialEq, Eq, Hash, Debug, Serialize, Deserialize)]
pub enum Effect {
    /// Call meeting-api; the answer comes back as [`crate::model::Event::MeetingApi`].
    MeetingApi(ApiCall),
    /// Open a connection with the token fetched for `token_request`.
    OpenConnection {
        /// The id every later event and effect about it carries.
        connection: ConnectionId,
        /// Which relay.
        relay: RelayIndex,
        /// Which transport.
        transport: TransportKind,
        /// The token request whose token to present.
        token_request: u32,
    },
    /// Close a connection. No further events are expected for it; any that arrive are ignored.
    CloseConnection {
        /// Which one.
        connection: ConnectionId,
    },
    /// Send one control packet.
    Send {
        /// On which connection.
        connection: ConnectionId,
        /// What.
        packet: Outbound,
        /// Reliable stream or datagram.
        delivery: Delivery,
    },
    /// Where captured audio and video go: the activated elected connection, or nowhere.
    RouteMedia {
        /// The connection, or `None` to drop captured media.
        connection: Option<ConnectionId>,
    },
    /// Which connection's inbound media counts: hand media packets from it
    /// to voices and decoders and report them as `MediaSeen`; drop media
    /// from every other connection. `None` drops all inbound media. It moves
    /// with `RouteMedia`, in the same step.
    AcceptMedia {
        /// The connection, or `None`.
        connection: Option<ConnectionId>,
    },
    /// Arm a timer. Replaces any armed timer with the same id. When it goes
    /// off, deliver `TimerFired { timer, generation }`. The duration is
    /// exact: the reconnect backoff's jitter is the model's, from
    /// [`Effect::DrawBackoff`].
    ArmTimer {
        /// Which timer.
        timer: TimerId,
        /// Its generation; echoed back.
        generation: u32,
        /// After how long.
        duration_ms: u32,
    },
    /// Draw a random number for the next reconnect delay; answer with
    /// `Event::BackoffDrawn`, uniform in `0..1000`. Nothing else happens
    /// until it is answered.
    DrawBackoff,
    /// Cancel a timer. A fire already on its way is answered as stale.
    CancelTimer {
        /// Which timer.
        timer: TimerId,
    },
    /// Start a video decoder for one of a peer's streams. Its reports
    /// come back as `Event::Decoder` with the same session and stream.
    StartVideoDecoder {
        /// Whose.
        session: SessionId,
        /// Camera or screen share.
        stream: StreamKind,
    },
    /// Stop it.
    StopVideoDecoder {
        /// Whose.
        session: SessionId,
        /// Camera or screen share.
        stream: StreamKind,
    },
    /// Drop what it has buffered; it will want a keyframe.
    FlushVideoDecoder {
        /// Whose.
        session: SessionId,
        /// Camera or screen share.
        stream: StreamKind,
    },
    /// Play a peer's audio.
    AddVoice {
        /// Whose.
        session: SessionId,
        /// Starts muted: its mic is off as far as we know.
        muted: bool,
    },
    /// Drop what a voice has buffered (media resumed after a reconnect).
    FlushVoice {
        /// Whose.
        session: SessionId,
    },
    /// Stop playing it and free it.
    RemoveVoice {
        /// Whose.
        session: SessionId,
    },
    /// Mute or unmute a peer's voice (it said its mic is off or on).
    MuteVoice {
        /// Whose.
        session: SessionId,
        /// Muted.
        muted: bool,
    },
    /// Start the microphone; answer with `Capture` carrying `start`.
    StartMicrophone {
        /// This start's id: every report about it carries it, so a report
        /// about an older start is told apart (like a timer generation).
        start: u32,
        /// Which device, or `None` for the one configured at launch.
        device: Option<DeviceId>,
    },
    /// Stop it. Final: cancels a start in progress.
    StopMicrophone,
    /// Start the camera; answer with `Capture` carrying `start`.
    StartCamera {
        /// This start's id; see `StartMicrophone`.
        start: u32,
        /// Which camera, or `None` for the one configured at launch.
        device: Option<DeviceId>,
    },
    /// Stop it. Final: cancels a start in progress.
    StopCamera,
    /// Make the camera encoder send a keyframe next.
    ForceKeyframe,
    /// Play through this output device from now on; answer with
    /// `Event::Speaker` carrying `switch`. Remote audio keeps playing on the
    /// old device until the new one opens, and stays there if it fails.
    SelectSpeaker {
        /// This switch's id.
        switch: u32,
        /// Which device.
        device: DeviceId,
    },
    /// Tell the UI what changed; it reads the rest from the state's getters.
    Ui(UiDelta),
}

/// meeting-api calls.
#[derive(Clone, PartialEq, Eq, Hash, Debug, Serialize, Deserialize)]
pub enum ApiCall {
    /// Join the meeting.
    Join,
    /// Has the meeting started?
    PollMeeting,
    /// Am I admitted?
    PollAdmission,
    /// A room token, when none usable is held. The driver keeps it under
    /// `request`; every connection that names `request` presents it, for
    /// as long as the model keeps reusing it.
    FetchToken {
        /// Echoed in the answer.
        request: u32,
    },
    /// Who is in the meeting, with names.
    ListParticipants,
    /// Leave the meeting.
    Leave,
    /// Who is in the waiting room (host only).
    ListWaiting,
    /// A host action.
    Host(HostAction),
}

/// What a host can do. Each is one meeting-api call.
#[derive(Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Debug, Serialize, Deserialize)]
pub enum HostAction {
    /// Let one waiting person in.
    Admit {
        /// Whom.
        user: UserId,
    },
    /// Turn one waiting person away.
    Reject {
        /// Whom.
        user: UserId,
    },
    /// Let everyone waiting in.
    AdmitAll,
    /// End the meeting for everyone.
    EndMeeting,
    /// Turn the waiting room on or off. Off admits everyone waiting.
    SetWaitingRoom(bool),
}

impl HostAction {
    /// The waiting person it is about, if one.
    pub fn user(&self) -> Option<&UserId> {
        match self {
            HostAction::Admit { user } | HostAction::Reject { user } => Some(user),
            _ => None,
        }
    }
}

/// Control packets the client sends. The driver encodes them.
#[derive(Clone, PartialEq, Eq, Hash, Debug, Serialize, Deserialize)]
pub enum Outbound {
    /// CONNECTION: activates our relay session on this connection.
    Connection,
    /// HEARTBEAT advertising what we capture.
    Heartbeat {
        /// Microphone capturing.
        audio: bool,
        /// Camera capturing.
        video: bool,
    },
    /// An RTT probe; the driver stamps it and reports the echo as `RttSample`.
    RttProbe,
    /// KEYFRAME_REQUEST to a verified peer, for one of its streams (the
    /// packet's data says `VIDEO` or `SCREEN`, as the browser writes it).
    KeyframeRequest {
        /// The peer's session (for the driver's logs).
        session: SessionId,
        /// The user id the packet names.
        target_user: UserId,
        /// Camera or screen share.
        stream: StreamKind,
    },
}

/// How to send.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Serialize, Deserialize)]
pub enum Delivery {
    /// A reliable stream.
    Reliable,
    /// A datagram; may be lost.
    Datagram,
}

/// UI deltas. Each names what changed; read the new value from the state.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Serialize, Deserialize)]
pub enum UiDelta {
    /// `phase()` changed.
    Phase,
    /// `local()` changed.
    Local,
    /// A peer appeared.
    PeerAdded(SessionId),
    /// Something about a peer the UI shows changed.
    PeerChanged(SessionId),
    /// A peer is gone.
    PeerRemoved(SessionId),
    /// `hosting()` changed: host-ness, the waiting room or an action's state.
    Hosting,
    /// Something to tell the user.
    Notice(Notice),
}

/// Messages for the user.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Serialize, Deserialize)]
pub enum Notice {
    /// No microphone is configured.
    MicrophoneUnavailable,
    /// No camera is configured.
    CameraUnavailable,
    /// The microphone failed or stopped.
    MicrophoneFailed,
    /// The camera failed or stopped.
    CameraFailed,
    /// The speaker picked last could not be opened; the old one still plays.
    SpeakerFailed,
    /// The speaker that played is gone; pick another to hear the call.
    SpeakerLost,
    /// The microphone picked last could not be opened; the one before it
    /// is back on.
    MicrophoneSwitchFailed,
    /// The camera picked last could not be opened; the one before it is
    /// back on.
    CameraSwitchFailed,
    /// The relay connection was lost; reconnecting.
    ConnectionLost,
    /// A connection attempt failed; retrying after a delay.
    AttemptFailed,
    /// A re-election found nothing better; staying on the current connection.
    ReelectionAbandoned,
    /// A host control was asked for, but we are not the host.
    NotHost,
    /// meeting-api says we are no longer the host; host controls are off.
    HostLost,
    /// This server does not let a terminal use host controls (an older
    /// server); use a browser for them.
    HostControlsUnavailable,
    /// Only the meeting's owner may do that.
    OwnerOnly,
    /// A host action failed on the network; nothing changed.
    HostActionFailed,
    /// That person is no longer waiting.
    NoLongerWaiting,
    /// The waiting room list could not be fetched; retrying later.
    WaitingListFailed,
    /// This peer has payload encryption on and this client cannot read
    /// it. Said once per call, for the first such peer; the tiles say it
    /// for every one.
    PeerUnreadable(SessionId),
    /// This peer sends VP8 video, which this client cannot show. Said once
    /// per call, for the first such stream; the tiles say it for every one.
    PeerVp8(SessionId),
}
