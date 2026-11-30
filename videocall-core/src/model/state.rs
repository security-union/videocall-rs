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

//! Everything the client's control logic knows. Plain data: no clock, no
//! handles, no floats. Cloned on every step, so it stays small.

use super::event::{StreamKind, WaitingEntry};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt;
use std::ops::{Deref, DerefMut};
use std::sync::Arc;

/// A relay session id. The relay assigns one per connection; `0` is the
/// relay's own (system) stamp and never names a participant.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Debug, Serialize, Deserialize)]
pub struct SessionId(pub u64);

/// A connection the model asked for. Assigned by the model, never reused.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Debug, Serialize, Deserialize)]
pub struct ConnectionId(pub u32);

/// A user id as meeting-api or the relay states it.
#[derive(Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Debug, Serialize, Deserialize)]
pub struct UserId(pub String);

impl UserId {
    /// A user id from text.
    pub fn new(text: &str) -> Self {
        UserId(text.to_string())
    }
}

/// Index into [`Config::candidates`]' relay list, as the driver configured it.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Debug, Serialize, Deserialize)]
pub struct RelayIndex(pub u8);

/// How a connection reaches the relay.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Debug, Serialize, Deserialize)]
pub enum TransportKind {
    /// Preferred: QUIC streams and datagrams.
    WebTransport,
    /// Fallback where QUIC is blocked.
    WebSocket,
}

/// One relay and transport the client may connect to. Every connection
/// attempt opens one connection per candidate.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Debug, Serialize, Deserialize)]
pub struct Candidate {
    /// Which relay.
    pub relay: RelayIndex,
    /// Over which transport.
    pub transport: TransportKind,
}

/// Size limits. Everything that grows with what the network sends is capped.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Serialize, Deserialize)]
pub struct Limits {
    /// Peers kept in the roster. New sessions past this are ignored.
    pub max_peers: u8,
    /// Video decoders running at once.
    pub max_decoders: u8,
    /// Sessions of ours remembered per call (see `ClientState::own_sessions`);
    /// past this the oldest is forgotten.
    pub max_own_sessions: u8,
    /// Waiting-room entries kept from one list; the total is kept apart.
    pub max_waiting: u8,
    /// Connection attempts in a row that elected nothing before the call
    /// gives up as unreachable (the browser's 10). Only an election starts
    /// the count again: a candidate that opens but never answers a probe
    /// is as unreachable as one that never opens.
    pub max_unreachable_attempts: u8,
}

/// Every duration the model arms, in milliseconds.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Serialize, Deserialize)]
pub struct Durations {
    /// Keepalive heartbeat period (the browser's 5 s).
    pub heartbeat_ms: u32,
    /// One liveness window. Stale after two empty windows, removed after three.
    pub liveness_window_ms: u32,
    /// How long an election with several candidates collects RTT samples
    /// before it decides (the browser's 2 s).
    pub election_ms: u32,
    /// How much the deadline moves when no candidate has
    /// `Reelection::min_samples` samples yet (the browser's 1 s).
    pub election_extension_ms: u32,
    /// RTT probe period while candidates are being probed.
    pub election_probe_ms: u32,
    /// RTT probe period on the elected connection.
    pub connected_probe_ms: u32,
    /// meeting-api poll and retry period while joining or waiting.
    pub join_poll_ms: u32,
    /// At most one outbound keyframe request per peer this often.
    pub keyframe_request_ms: u32,
    /// The longest that cooldown backs off to for a stream whose keyframes
    /// keep failing (`DecoderReport::Failing`).
    pub keyframe_request_max_ms: u32,
    /// At most one forced keyframe of our camera this often.
    pub keyframe_cooldown_ms: u32,
    /// How long leave waits for meeting-api before ending anyway.
    pub leave_timeout_ms: u32,
    /// Silence on the elected connection that counts as losing it: no RTT
    /// echo for this long, once one has arrived.
    pub relay_silence_ms: u32,
    /// The waiting-room list's safety-net poll while we host. The relay's
    /// WAITING_ROOM_UPDATED push triggers a list at once; this catches a
    /// push missed during a reconnect or from a relay that sends none.
    pub waiting_poll_ms: u32,
    /// The longest the poll backs off to after failures in a row.
    pub waiting_poll_max_ms: u32,
    /// The longest a room token is reused for later connection attempts
    /// after meeting-api handed it out, and the window when its lifetime is
    /// unknown. A token whose lifetime the driver read is reused for less:
    /// see [`token_reuse_window_ms`]. A relay's 401 ends it sooner.
    pub token_reuse_ms: u32,
}

/// When the elected connection's RTT is bad enough to look for another.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Serialize, Deserialize)]
pub struct Reelection {
    /// Degraded means above `baseline * multiplier_percent / 100` ...
    pub multiplier_percent: u32,
    /// ... and above this floor, so sub-millisecond localhost jitter is ignored.
    pub floor_ms: u32,
    /// Consecutive degraded samples before a re-election starts.
    pub consecutive_samples: u8,
    /// RTT samples that put a candidate in the first tier of an election;
    /// at the deadline, no candidate with this many extends it.
    pub min_samples: u8,
    /// Times an election deadline may be extended for lack of samples.
    pub max_election_extensions: u8,
}

/// What the driver configured. Never changed by `step`.
#[derive(Clone, PartialEq, Eq, Hash, Debug, Serialize, Deserialize)]
pub struct Config {
    /// One connection per candidate per attempt. One entry is the single-relay case.
    /// Two candidates with the same [`RelayIndex`] are one relay reached
    /// over two transports.
    pub candidates: Vec<Candidate>,
    /// Size limits.
    pub limits: Limits,
    /// Timer durations.
    pub durations: Durations,
    /// Re-election thresholds.
    pub reelection: Reelection,
    /// A microphone is configured.
    pub microphone_available: bool,
    /// A camera is configured.
    pub camera_available: bool,
    /// Start the call with the microphone on.
    pub start_with_microphone: bool,
    /// Start the call with the camera on.
    pub start_with_camera: bool,
}

impl Config {
    /// One relay over WebTransport, the browser's timings: what the first
    /// native driver uses.
    pub fn single_relay() -> Self {
        Config {
            candidates: vec![Candidate {
                relay: RelayIndex(0),
                transport: TransportKind::WebTransport,
            }],
            limits: Limits {
                max_peers: 255,
                max_decoders: 4,
                max_own_sessions: 16,
                max_waiting: 128,
                max_unreachable_attempts: 10,
            },
            durations: Durations {
                heartbeat_ms: 5_000,
                liveness_window_ms: 5_000,
                election_ms: 2_000,
                election_extension_ms: 1_000,
                election_probe_ms: 200,
                connected_probe_ms: 1_000,
                join_poll_ms: 3_000,
                keyframe_request_ms: 2_000,
                keyframe_request_max_ms: 32_000,
                keyframe_cooldown_ms: 1_000,
                leave_timeout_ms: 3_000,
                relay_silence_ms: 15_000,
                waiting_poll_ms: 10_000,
                waiting_poll_max_ms: 60_000,
                token_reuse_ms: 240_000,
            },
            reelection: Reelection {
                multiplier_percent: 300,
                floor_ms: 50,
                consecutive_samples: 5,
                min_samples: 2,
                max_election_extensions: 2,
            },
            microphone_available: true,
            camera_available: true,
            start_with_microphone: false,
            start_with_camera: false,
        }
    }

    /// [`Config::single_relay`]'s limits and timings over `candidates`, in
    /// the order given (an election tie goes to the earlier one).
    pub fn with_candidates(candidates: Vec<Candidate>) -> Self {
        Config {
            candidates,
            ..Config::single_relay()
        }
    }

    /// The configured candidates over this many distinct relays.
    pub fn relay_count(&self) -> usize {
        let relays: std::collections::BTreeSet<RelayIndex> = self
            .candidates
            .iter()
            .map(|candidate| candidate.relay)
            .collect();
        relays.len()
    }
}

/// How long a room token that lives `lifetime_ms` from now is reused:
/// four fifths of its life (the margin at most a minute, so a 300 s token
/// is reused for 240 s), never past `longest_ms`. `None` (the driver could
/// not read the lifetime) is `longest_ms`.
pub fn token_reuse_window_ms(longest_ms: u32, lifetime_ms: Option<u32>) -> u32 {
    match lifetime_ms {
        None => longest_ms,
        Some(lifetime) => {
            let margin = (lifetime / 5).min(60_000);
            (lifetime - margin).min(longest_ms)
        }
    }
}

/// The delay before the first reconnect attempt (the browser's 500 ms, no jitter).
pub const BACKOFF_FIRST_MS: u32 = 500;

/// The longest delay after attempt `failed` (1-based) failed: 2 s after
/// attempts 1..=5, 10 s after 6..=15, 30 s after that (the browser's
/// `next_backoff_delay` caps).
pub fn backoff_cap_ms(failed: u32) -> u32 {
    match failed {
        0..=5 => 2_000,
        6..=15 => 10_000,
        _ => 30_000,
    }
}

/// The delay after attempt `failed` failed, from the delay before it: the
/// browser's decorrelated backoff, `min(2 x previous + jitter, cap)` with
/// the jitter in `[0, previous)`, so the uncapped delay is in
/// `[base, 1.5 x base)`. `draw_permille` is the random draw, `0..1000`,
/// supplied from outside (`Event::BackoffDrawn`): the model stays pure and
/// the checker tries both ends.
pub fn next_backoff_ms(previous_ms: u32, failed: u32, draw_permille: u16) -> u32 {
    let base = u64::from(previous_ms.max(1)).saturating_mul(2);
    let draw = u64::from(draw_permille.min(999));
    let jitter = base * draw / 2_000;
    let delay = (base + jitter).min(u64::from(backoff_cap_ms(failed)));
    u32::try_from(delay).unwrap_or(u32::MAX)
}

/// Why the call ended.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Serialize, Deserialize)]
pub enum EndReason {
    /// We left.
    Left,
    /// The relay said the meeting ended.
    MeetingEnded,
    /// The host declined us.
    Rejected,
    /// meeting-api does not know the meeting, or we are not in it.
    MeetingNotFound,
    /// The meeting is over (meeting-api).
    MeetingNotActive,
    /// meeting-api failed in a way retrying will not fix.
    JoinFailed,
    /// meeting-api refused a room token.
    TokenRefused,
    /// Every candidate failed in a way retrying will not fix (local TLS
    /// setup, the relay refusing us for good).
    ConnectFailed,
    /// `Limits::max_unreachable_attempts` connection attempts in a row
    /// opened no connection at all.
    RelayUnreachable,
    /// The relay refused to start our session ("Session rejected: ..."); its
    /// text is in [`ClientState::end_message`].
    SessionRejected,
    /// We hosted and ended the meeting for everyone; meeting-api confirmed.
    EndedForAll,
}

impl EndReason {
    /// True when the end is an error for the user (exit code, stderr).
    pub fn is_error(self) -> bool {
        !matches!(
            self,
            EndReason::Left | EndReason::MeetingEnded | EndReason::EndedForAll
        )
    }
}

/// Whether we may use host controls.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Default, Serialize, Deserialize)]
pub enum HostRole {
    /// Not the host, or not known to be.
    #[default]
    Guest,
    /// meeting-api says we host this meeting.
    Host,
    /// We host, but this server refuses host controls from a device (an
    /// older server). Nothing is polled or sent; a notice says so.
    ControlsUnavailable,
}

/// A per-person host action in flight.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Serialize, Deserialize)]
pub enum PendingAction {
    /// Admitting.
    Admit,
    /// Rejecting.
    Reject,
}

/// Host-ness and the waiting room, as meeting-api tells us.
#[derive(Clone, PartialEq, Eq, Hash, Debug, Default, Serialize, Deserialize)]
pub struct Hosting {
    /// The meeting host's user id (for the host badge).
    pub host_user: Option<UserId>,
    /// Whether we may use host controls.
    pub role: HostRole,
    /// The waiting room setting, if known.
    pub waiting_room: Option<bool>,
    /// The waiting room as last listed, at most `Limits::max_waiting`.
    /// A person leaves it only on a new list or a confirmed action. Shared:
    /// every step clones the state, and the list changes far less often.
    pub waiting: std::sync::Arc<[WaitingEntry]>,
    /// How many were waiting in that list, in all.
    pub waiting_total: u32,
    /// A `ListWaiting` is in flight.
    pub list_in_flight: bool,
    /// A push arrived while listing: list once more when it answers.
    pub list_again: bool,
    /// List failures in a row; picks the poll backoff.
    pub poll_failures: u8,
    /// Admit or reject in flight, per person. At most one per person.
    pub pending: BTreeMap<UserId, PendingAction>,
    /// Admit-all in flight.
    pub admit_all_pending: bool,
    /// End-for-all in flight.
    pub end_pending: bool,
    /// A waiting-room toggle in flight, to this setting.
    pub toggle_pending: Option<bool>,
}

impl Hosting {
    /// Empties the waiting list.
    pub(crate) fn clear_waiting(&mut self) {
        self.waiting = std::sync::Arc::default();
    }

    /// Takes `user` off the waiting list; whether they were on it.
    pub(crate) fn remove_waiter(&mut self, user: &UserId) -> bool {
        if !self.waiting.iter().any(|entry| entry.user_id == *user) {
            return false;
        }
        self.waiting = self
            .waiting
            .iter()
            .filter(|entry| entry.user_id != *user)
            .cloned()
            .collect();
        true
    }
}

impl Hosting {
    /// We may use host controls now.
    pub fn is_host(&self) -> bool {
        self.role == HostRole::Host
    }

    /// Some host action is in flight.
    pub fn any_pending(&self) -> bool {
        !self.pending.is_empty()
            || self.admit_all_pending
            || self.end_pending
            || self.toggle_pending.is_some()
    }
}

/// Where the call is.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Serialize, Deserialize)]
pub enum CallPhase {
    /// Not started.
    Idle,
    /// Asking meeting-api to join (or retrying after a transient failure).
    Joining,
    /// The meeting exists but its host has not started it.
    WaitingForMeeting,
    /// In the waiting room.
    WaitingForHost,
    /// Admitted; first connection attempt (token, open, elect).
    Connecting,
    /// An elected, activated connection carries the call.
    Connected,
    /// The elected connection was lost; attempts continue with backoff.
    Reconnecting,
    /// Torn down locally; waiting (bounded) for meeting-api's leave.
    Leaving {
        /// Why we are leaving.
        reason: EndReason,
    },
    /// Terminal.
    Ended {
        /// Why.
        reason: EndReason,
        /// Whether that is an error for the user.
        error: bool,
    },
}

impl CallPhase {
    /// Leaving or ended.
    pub fn is_finishing(self) -> bool {
        matches!(self, CallPhase::Leaving { .. } | CallPhase::Ended { .. })
    }

    /// Admitted and not finishing: a call that has (or wants) a relay connection.
    pub fn is_in_call(self) -> bool {
        matches!(
            self,
            CallPhase::Connecting | CallPhase::Connected | CallPhase::Reconnecting
        )
    }
}

/// Progress of the current connection attempt.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Serialize, Deserialize)]
pub enum Attempt {
    /// None in progress (connected and not re-electing, or not in a call).
    Idle,
    /// A room token was requested; `request` names the answer we accept.
    AwaitingToken {
        /// The request id the answer must carry.
        request: u32,
    },
    /// The attempt failed; waiting for the random draw that sets the next
    /// reconnect delay (`Effect::DrawBackoff`).
    AwaitingDraw,
    /// Waiting out the reconnect delay.
    Backoff,
    /// Candidates opened with a usable token; the election decides.
    Electing,
}

/// A connection's life as the model saw it. Closed connections are removed.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Serialize, Deserialize)]
pub enum ConnectionPhase {
    /// Asked for; the transport handshake is under way.
    Connecting,
    /// Transport open, a candidate: only RTT probes go out.
    Probing,
    /// Elected. Activated by our CONNECTION packet, carries the call.
    Open,
}

/// RTT samples an average is taken over (the browser's 10).
pub const RTT_WINDOW: usize = 10;

/// Round-trip time over the last [`RTT_WINDOW`] samples, integer
/// milliseconds: the browser's window average.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Default, Serialize, Deserialize)]
pub struct RttSummary {
    /// The window, oldest first; only the first `samples` entries count.
    pub recent: [u32; RTT_WINDOW],
    /// Samples in the window, at most [`RTT_WINDOW`].
    pub samples: u8,
    /// The mean of the window (0 while it is empty).
    pub average_ms: u32,
}

impl RttSummary {
    /// Adds one sample; past [`RTT_WINDOW`] the oldest leaves.
    pub fn record(&mut self, rtt_ms: u32) {
        let len = usize::from(self.samples);
        if len == RTT_WINDOW {
            self.recent.copy_within(1.., 0);
            self.recent[RTT_WINDOW - 1] = rtt_ms;
        } else {
            self.recent[len] = rtt_ms;
            self.samples += 1;
        }
        let window = &self.recent[..usize::from(self.samples)];
        let total: u64 = window.iter().map(|sample| u64::from(*sample)).sum();
        self.average_ms = u32::try_from(total / window.len() as u64).unwrap_or(u32::MAX);
    }
}

/// One connection.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Serialize, Deserialize)]
pub struct Connection {
    /// Which relay.
    pub relay: RelayIndex,
    /// Which transport.
    pub transport: TransportKind,
    /// Where it is.
    pub phase: ConnectionPhase,
    /// True once our CONNECTION packet was sent on it, which activates the
    /// relay session. Media and heartbeats need it.
    pub activated: bool,
    /// True from open until the first SESSION_ASSIGNED on it. The relay sends
    /// exactly one, first; later ones are forwarded from participants.
    pub awaiting_session: bool,
    /// The session the relay assigned on this connection.
    pub session: Option<SessionId>,
    /// RTT so far.
    pub rtt: RttSummary,
}

impl Connection {
    /// How an election ranks this connection; lower wins. Candidates with
    /// `min_samples` RTT samples first, then those with fewer; within a
    /// tier WebTransport before WebSocket, then the lower average RTT (the
    /// browser's `find_best_connection`). `None` without a sample: such a
    /// connection never wins an election between candidates.
    pub fn election_rank(&self, min_samples: u8) -> Option<(u8, u8, u32)> {
        if self.rtt.samples == 0 {
            return None;
        }
        let tier = u8::from(self.rtt.samples < min_samples);
        let transport = match self.transport {
            TransportKind::WebTransport => 0,
            TransportKind::WebSocket => 1,
        };
        Some((tier, transport, self.rtt.average_ms))
    }

    /// The candidate this connection was opened for.
    pub fn candidate(&self) -> Candidate {
        Candidate {
            relay: self.relay,
            transport: self.transport,
        }
    }
}

/// Who a peer is.
#[derive(Clone, PartialEq, Eq, Hash, Debug, Serialize, Deserialize)]
pub enum Identity {
    /// Seen only through its own packets, whose user id it chooses itself.
    Unverified,
    /// Bound by the relay's PARTICIPANT_JOINED; the name may also come from meeting-api.
    Verified {
        /// The user id the relay announced for this session.
        user_id: UserId,
        /// The display name, if the relay or meeting-api gave one.
        display_name: Option<String>,
    },
}

/// What a peer says it sends (from its heartbeats).
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Default, Serialize, Deserialize)]
pub struct PeerMedia {
    /// Microphone on.
    pub audio: bool,
    /// Camera on.
    pub video: bool,
    /// Screen share on.
    pub screen: bool,
}

impl PeerMedia {
    /// The peer sends this video stream.
    pub fn sends(&self, stream: StreamKind) -> bool {
        match stream {
            StreamKind::Camera => self.video,
            StreamKind::Screen => self.screen,
        }
    }
}

/// One of a peer's video streams (camera or screen share) on our side.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Serialize, Deserialize)]
pub enum VideoSlot {
    /// Not decoded: not shown, or the stream is off.
    None,
    /// Decoder started, no frame yet.
    Wanted,
    /// Frames are decoding.
    Decoding,
    /// The decoder needs a keyframe.
    WaitingKeyframe,
    /// No decoder here can handle the stream. Stopped until the stream is
    /// turned off and on, or hidden and shown again.
    Undecodable,
    /// The stream is VP8, which no decoder here handles. Stopped like
    /// [`VideoSlot::Undecodable`], and said as such.
    Vp8,
    /// Wanted, but every decoder is in use.
    PausedOverBudget,
}

impl VideoSlot {
    /// No decoder here can handle the stream: it stays stopped.
    pub fn is_undecodable(self) -> bool {
        matches!(self, VideoSlot::Undecodable | VideoSlot::Vp8)
    }

    /// A decoder is running for this slot.
    pub fn is_running(self) -> bool {
        matches!(
            self,
            VideoSlot::Wanted | VideoSlot::Decoding | VideoSlot::WaitingKeyframe
        )
    }
}

/// Outbound keyframe requests to one peer, rate-limited by a timer.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Serialize, Deserialize)]
pub enum KeyframeAsk {
    /// May ask now.
    Idle,
    /// Asked recently; `again` if the decoder still needs one when the timer fires.
    Cooling {
        /// Ask again when the cooldown ends.
        again: bool,
    },
}

/// One video stream of a peer: its decoder slot and the keyframe requests
/// we send for it. The camera and the screen share each have one, with the
/// same lifecycle; a keyframe request names the stream it is for.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Serialize, Deserialize)]
pub struct VideoStream {
    /// The decoder slot.
    pub slot: VideoSlot,
    /// Outbound keyframe requests for this stream.
    pub keyframe_ask: KeyframeAsk,
    /// `Failing` reports in a row (since the decoder started, was flushed
    /// or last reported a plain `NeedKeyframe`), at most
    /// [`KEYFRAME_BACKOFF_STEPS`]. Each doubles the keyframe cooldown.
    pub backoff: u8,
}

/// The most doublings of the keyframe cooldown: 2 s up to 32 s.
pub const KEYFRAME_BACKOFF_STEPS: u8 = 4;

/// The cooldown after a keyframe request for a stream at back-off `level`:
/// `base` doubled `level` times, at most `max`.
pub fn keyframe_cooldown_ms(base: u32, max: u32, level: u8) -> u32 {
    let level = level.min(KEYFRAME_BACKOFF_STEPS);
    base.saturating_mul(1 << level).min(max.max(base))
}

impl Default for VideoStream {
    fn default() -> Self {
        VideoStream {
            slot: VideoSlot::None,
            keyframe_ask: KeyframeAsk::Idle,
            backoff: 0,
        }
    }
}

/// One remote participant, keyed by relay session id.
#[derive(Clone, PartialEq, Eq, Hash, Debug, Serialize, Deserialize)]
pub struct Peer {
    /// Who it is.
    pub identity: Identity,
    /// What it sends.
    pub media: PeerMedia,
    /// Speaking, per its heartbeat.
    pub speaking: bool,
    /// Liveness windows in a row with nothing from it.
    pub missed_windows: u8,
    /// Something arrived from it in the current window.
    pub seen_this_window: bool,
    /// A heartbeat from it arrived. Until then its media flags are what it
    /// was seen sending; from then on, what its last heartbeat said.
    pub heard_heartbeat: bool,
    /// Its camera stream on our side.
    pub camera: VideoStream,
    /// Its screen share on our side.
    pub screen: VideoStream,
    /// It uses the browser's optional payload encryption, which this
    /// client cannot read: a key-exchange packet (`RSA_PUB_KEY` or
    /// `AES_KEY`) came from its session. Its media is opaque, so it gets
    /// no voice, no decoder and no keyframe request; its unreadable media
    /// still counts as hearing from it. Set only by a key packet, never
    /// by media that fails to parse (a buggy or hostile peer can send
    /// garbage); cleared only when the peer goes.
    pub unreadable: bool,
}

impl Peer {
    /// A peer that just appeared, sending `media` as far as we know.
    pub fn new(identity: Identity, media: PeerMedia) -> Self {
        Peer {
            identity,
            media,
            speaking: false,
            missed_windows: 0,
            seen_this_window: true,
            heard_heartbeat: false,
            camera: VideoStream::default(),
            screen: VideoStream::default(),
            unreadable: false,
        }
    }

    /// One of its video streams.
    pub fn stream(&self, stream: StreamKind) -> &VideoStream {
        match stream {
            StreamKind::Camera => &self.camera,
            StreamKind::Screen => &self.screen,
        }
    }

    /// One of its video streams, to change.
    pub fn stream_mut(&mut self, stream: StreamKind) -> &mut VideoStream {
        match stream {
            StreamKind::Camera => &mut self.camera,
            StreamKind::Screen => &mut self.screen,
        }
    }

    /// Two empty windows: shown as stale.
    pub fn is_stale(&self) -> bool {
        self.missed_windows >= 2
    }

    /// The verified user id, if any.
    pub fn verified_user(&self) -> Option<&UserId> {
        match &self.identity {
            Identity::Verified { user_id, .. } => Some(user_id),
            Identity::Unverified => None,
        }
    }
}

/// A device the driver listed: an OS device name, or a camera index as
/// text. Opaque to the core, which only compares it.
#[derive(Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Debug, Serialize, Deserialize)]
pub struct DeviceId(pub String);

impl DeviceId {
    /// A device id from text.
    pub fn new(text: &str) -> Self {
        DeviceId(text.to_string())
    }
}

/// A capture device's state as the model knows it.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Serialize, Deserialize)]
pub enum Capture {
    /// Not capturing.
    Off,
    /// Asked to start; not confirmed.
    Starting,
    /// Capturing.
    On,
}

/// A microphone or camera: what the user wants and what is happening.
#[derive(Clone, PartialEq, Eq, Hash, Debug, Serialize, Deserialize)]
pub struct Device {
    /// Configured at launch, or picked since.
    pub available: bool,
    /// The device the user picked, or `None` for the one configured at
    /// launch. Every start opens this one; picking another while the
    /// device runs restarts it there under a new start id.
    pub selected: Option<DeviceId>,
    /// The user wants it on.
    pub wanted: bool,
    /// The id of the last start issued (0: none yet). Reports about any
    /// other start are about a capture already stopped or replaced.
    pub start: u32,
    /// What the capture is doing.
    pub capture: Capture,
    /// The device to go back to if the one being opened fails: the one
    /// that was capturing when the user picked another (`Some(None)`: the
    /// one configured at launch). Cleared once the new one captures, when
    /// the user turns it off, and when it is used.
    pub fallback: Option<Option<DeviceId>>,
}

/// The speaker, and the switches to another one. A switch is answered by
/// `Event::Speaker` carrying its id, like a capture start: an answer about
/// an older switch is ignored.
#[derive(Clone, PartialEq, Eq, Hash, Debug, Default, Serialize, Deserialize)]
pub struct Speaker {
    /// What the user picked, or `None` for the one configured at launch.
    pub selected: Option<DeviceId>,
    /// What plays, as far as the last answered switch says. `None` also
    /// once the output device was lost (`Event::SpeakerLost`).
    pub playing: Option<DeviceId>,
    /// The output device was lost and nothing plays until another is picked.
    pub lost: bool,
    /// The id of the last switch asked for (0: none yet).
    pub switch: u32,
}

/// The two flags a heartbeat advertises.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Serialize, Deserialize)]
pub struct MediaFlags {
    /// Microphone actually capturing.
    pub audio: bool,
    /// Camera actually capturing.
    pub video: bool,
}

/// Our own microphone and camera, and the keyframe cooldown of the camera
/// encoder. The encoder's bitrate is not here: the driver's rate control
/// (`videocall-rate-control`) sets it, outside the model.
#[derive(Clone, PartialEq, Eq, Hash, Debug, Serialize, Deserialize)]
pub struct LocalMedia {
    /// The microphone.
    pub microphone: Device,
    /// The camera.
    pub camera: Device,
    /// The speaker.
    pub speaker: Speaker,
    /// A keyframe was forced recently; further requests wait.
    pub keyframe_cooldown: bool,
}

impl LocalMedia {
    /// What a heartbeat says right now: actual capture, not wishes.
    pub fn flags(&self) -> MediaFlags {
        MediaFlags {
            audio: self.microphone.capture == Capture::On,
            video: self.camera.capture == Capture::On,
        }
    }
}

/// Timers the model arms. One of each id at a time; arming replaces.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Debug, Serialize, Deserialize)]
pub enum TimerId {
    /// meeting-api poll or retry while joining or waiting.
    JoinPoll,
    /// Reconnect delay.
    Backoff,
    /// Election deadline.
    Election,
    /// RTT probe period.
    RttProbe,
    /// Keepalive heartbeat.
    Heartbeat,
    /// End of a liveness window.
    Liveness,
    /// Cooldown on keyframe requests for one peer's stream.
    KeyframeRequest(SessionId, StreamKind),
    /// Cooldown on forcing our own keyframe.
    KeyframeCooldown,
    /// Bound on leave.
    LeaveTimeout,
    /// No RTT echo on the elected connection for `relay_silence_ms`: the
    /// relay is treated as gone.
    RelayWatchdog,
    /// List the waiting room again (host only).
    WaitingPoll,
    /// The held room token's reuse window ended (`Durations::token_reuse_ms`).
    TokenReuse,
}

/// The model's record of which generation of each timer is live. Generations
/// come from one counter, so a generation is never reused for any timer.
#[derive(Clone, PartialEq, Eq, Hash, Debug, Default, Serialize, Deserialize)]
pub struct TimerBook {
    /// Live timers and their generations.
    pub armed: BTreeMap<TimerId, u32>,
    /// The last generation handed out.
    pub last_generation: u32,
}

impl TimerBook {
    /// True when `timer` is armed.
    pub fn is_armed(&self, timer: TimerId) -> bool {
        self.armed.contains_key(&timer)
    }

    /// True when `generation` is the live one for `timer`.
    pub fn is_live(&self, timer: TimerId, generation: u32) -> bool {
        self.armed.get(&timer) == Some(&generation)
    }
}

/// The whole client: [`ClientFields`] behind a shared, copy-on-write
/// pointer. Read its fields as if they were its own (`state.phase`);
/// writing one (`state.phase = ...`) copies the fields first if another
/// clone still shares them, so a clone behaves exactly like a deep copy.
///
/// Why: a clone is one reference count. The checker keeps every world it
/// visits several times over (visited set, parent links, trace steps,
/// queue), and its map of machines reserves eleven slots per node, so a
/// state held by value cost about 10 KB per copy there; shared, the copies
/// of one world hold one state between them. A step still copies the
/// fields once, on its first write.
#[derive(Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ClientState(Arc<ClientFields>);

impl Deref for ClientState {
    type Target = ClientFields;

    fn deref(&self) -> &ClientFields {
        &self.0
    }
}

impl DerefMut for ClientState {
    fn deref_mut(&mut self) -> &mut ClientFields {
        Arc::make_mut(&mut self.0)
    }
}

/// Everything [`ClientState`] holds. Reached through it.
#[derive(Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ClientFields {
    /// What the driver configured.
    pub config: Config,
    /// Where the call is.
    pub phase: CallPhase,
    /// A join-path meeting-api call (join, poll) is in flight.
    pub join_call_in_flight: bool,
    /// A participant list request to meeting-api is in flight.
    pub participant_list_in_flight: bool,
    /// Our user id, from meeting-api.
    pub own_user: Option<UserId>,
    /// Our relay session: the one assigned on the elected connection.
    pub session: Option<SessionId>,
    /// Connections we asked for and have not closed.
    pub connections: BTreeMap<ConnectionId, Connection>,
    /// The connection that carries the call.
    pub elected: Option<ConnectionId>,
    /// The current connection attempt.
    pub attempt: Attempt,
    /// The reconnect attempt waited for or under way, 1-based (0: the first
    /// connection, before any failure); picks the backoff cap.
    pub backoff_attempt: u32,
    /// The last reconnect delay; the next one doubles it.
    pub backoff_delay_ms: u32,
    /// Times the current election's deadline was extended.
    pub election_extensions: u8,
    /// Connection attempts in a row that elected nothing.
    pub unreachable_attempts: u8,
    /// Candidates that failed fatally in this call; never opened again.
    pub ruled_out: Vec<Candidate>,
    /// The token request whose room token the driver holds and later
    /// attempts reuse, while its reuse window is open and no relay has
    /// refused it.
    pub held_token: Option<u32>,
    /// The next connection id to hand out.
    pub next_connection: u32,
    /// The last token request id handed out.
    pub last_token_request: u32,
    /// The elected connection's RTT at election, for re-election.
    pub baseline_rtt_ms: Option<u32>,
    /// Consecutive degraded RTT samples on the elected connection.
    pub degraded_samples: u8,
    /// Everyone else, by relay session.
    pub roster: BTreeMap<SessionId, Peer>,
    /// Every session the relay assigned to one of our connections in this
    /// call, oldest first, the current one included. Our candidates each
    /// get one, and an old elected session can linger on the relay after a
    /// re-election or reconnect: its announcement and in-flight media are
    /// our own and must never become a peer. Bounded by
    /// `Limits::max_own_sessions`. Other sessions of our user (another
    /// device, a browser tab) are not here: they are ordinary peers.
    pub own_sessions: Vec<SessionId>,
    /// Sessions whose camera tile the UI shows, in screen order, without
    /// duplicates.
    pub visible: Vec<SessionId>,
    /// The peer whose shared screen the UI shows on stage, if any. At most
    /// one, like the browser, which shows only the latest share. A known
    /// peer; its share may be off (then nothing is decoded for it).
    pub stage: Option<SessionId>,
    /// The relay's own words when it ended or rejected the call, bounded by
    /// [`crate::classify`].
    pub end_message: Option<String>,
    /// Our microphone and camera.
    pub local: LocalMedia,
    /// The flags in the last heartbeat we sent, if any.
    pub heartbeat_sent: Option<MediaFlags>,
    /// Host-ness and the waiting room.
    pub hosting: Hosting,
    /// The user was told once in this call that a peer's payload
    /// encryption is unreadable here; later ones only show on their tiles.
    pub unreadable_noticed: bool,
    /// The VP8 notice was shown (once per call).
    pub vp8_noticed: bool,
    /// Live timers.
    pub timers: TimerBook,
}

impl ClientState {
    /// A client that has not joined.
    pub fn new(config: Config) -> Self {
        let microphone = Device {
            available: config.microphone_available,
            selected: None,
            wanted: false,
            start: 0,
            capture: Capture::Off,
            fallback: None,
        };
        let camera = Device {
            available: config.camera_available,
            selected: None,
            wanted: false,
            start: 0,
            capture: Capture::Off,
            fallback: None,
        };
        ClientState(Arc::new(ClientFields {
            config,
            phase: CallPhase::Idle,
            join_call_in_flight: false,
            participant_list_in_flight: false,
            own_user: None,
            session: None,
            connections: BTreeMap::new(),
            elected: None,
            attempt: Attempt::Idle,
            backoff_attempt: 0,
            backoff_delay_ms: 0,
            election_extensions: 0,
            unreachable_attempts: 0,
            ruled_out: Vec::new(),
            held_token: None,
            next_connection: 0,
            last_token_request: 0,
            baseline_rtt_ms: None,
            degraded_samples: 0,
            roster: BTreeMap::new(),
            own_sessions: Vec::new(),
            visible: Vec::new(),
            stage: None,
            end_message: None,
            local: LocalMedia {
                microphone,
                camera,
                speaker: Speaker::default(),
                keyframe_cooldown: false,
            },
            heartbeat_sent: None,
            hosting: Hosting::default(),
            unreadable_noticed: false,
            vp8_noticed: false,
            timers: TimerBook::default(),
        }))
    }

    // Borrowing getters for the UI. Deltas say what changed; these say what it is now.

    /// Where the call is.
    pub fn phase(&self) -> CallPhase {
        self.phase
    }

    /// One peer.
    pub fn peer(&self, session: SessionId) -> Option<&Peer> {
        self.roster.get(&session)
    }

    /// This peer has an audio voice: it is in the roster and its media is
    /// readable (see [`Peer::unreadable`]). The driver plays audio only
    /// for these.
    pub fn voiced(&self, session: SessionId) -> bool {
        self.roster
            .get(&session)
            .is_some_and(|peer| !peer.unreadable)
    }

    /// Every peer, in session order.
    pub fn peers(&self) -> impl Iterator<Item = (SessionId, &Peer)> {
        self.roster.iter().map(|(session, peer)| (*session, peer))
    }

    /// Our microphone and camera.
    pub fn local(&self) -> &LocalMedia {
        &self.local
    }

    /// The elected connection and its state.
    pub fn elected_connection(&self) -> Option<(ConnectionId, &Connection)> {
        let id = self.elected?;
        self.connections.get(&id).map(|connection| (id, connection))
    }

    /// What the relay said when it ended or rejected the call, if it did.
    pub fn end_message(&self) -> Option<&str> {
        self.end_message.as_deref()
    }

    /// The connection whose inbound media counts: the elected one once it
    /// is activated, else none. The driver learns it from `AcceptMedia`.
    pub fn media_source(&self) -> Option<ConnectionId> {
        self.elected.filter(|_| self.has_activated_elected())
    }

    /// The streams the UI shows, most prominent first: the share on stage,
    /// then the camera tiles in screen order.
    pub fn shown_streams(&self) -> impl Iterator<Item = (SessionId, StreamKind)> + '_ {
        self.stage
            .map(|session| (session, StreamKind::Screen))
            .into_iter()
            .chain(
                self.visible
                    .iter()
                    .map(|session| (*session, StreamKind::Camera)),
            )
    }

    /// The UI shows this stream of this peer.
    pub fn shows(&self, session: SessionId, stream: StreamKind) -> bool {
        match stream {
            StreamKind::Camera => self.visible.contains(&session),
            StreamKind::Screen => self.stage == Some(session),
        }
    }

    /// The streams that get a decoder now: the first `max_decoders` shown
    /// streams (the share on stage first, then cameras in screen order)
    /// that their peer sends, that are not undecodable and whose peer is
    /// readable. One budget for both kinds: a share costs a decoder like a
    /// camera does.
    pub fn decoder_choice(&self) -> Vec<(SessionId, StreamKind)> {
        self.shown_streams()
            .filter(|(session, stream)| {
                self.roster.get(session).is_some_and(|peer| {
                    !peer.unreadable
                        && peer.media.sends(*stream)
                        && !peer.stream(*stream).slot.is_undecodable()
                })
            })
            .take(usize::from(self.config.limits.max_decoders))
            .collect()
    }

    /// The streams with a decoder running, as the model has them.
    pub fn running_streams(&self) -> impl Iterator<Item = (SessionId, StreamKind)> + '_ {
        self.roster.iter().flat_map(|(session, peer)| {
            STREAMS
                .into_iter()
                .filter(|stream| peer.stream(*stream).slot.is_running())
                .map(|stream| (*session, stream))
        })
    }

    /// Our relay session, once the elected connection has one.
    pub fn session(&self) -> Option<SessionId> {
        self.session
    }

    /// Our user id, once meeting-api admitted us.
    pub fn own_user(&self) -> Option<&UserId> {
        self.own_user.as_ref()
    }

    /// The elected connection is open and activated.
    pub fn has_activated_elected(&self) -> bool {
        self.elected_connection().is_some_and(|(_, connection)| {
            connection.phase == ConnectionPhase::Open && connection.activated
        })
    }

    /// A candidate (unelected) connection exists.
    pub fn has_candidates(&self) -> bool {
        self.connections.keys().any(|id| Some(*id) != self.elected)
    }

    /// Our session, or another one the relay assigned to us during this
    /// call: media from it is ours and is not played. Decided by session
    /// id only, never by user id: our user on another device is a peer.
    pub fn is_own_session(&self, session: SessionId) -> bool {
        self.session == Some(session) || self.own_sessions.contains(&session)
    }

    /// Control packets count from the elected connection, or during an
    /// election from any open candidate.
    pub fn accepts_control_from(&self, connection: ConnectionId) -> bool {
        match self.elected {
            Some(elected) => elected == connection,
            None => self
                .connections
                .get(&connection)
                .is_some_and(|entry| entry.phase == ConnectionPhase::Probing),
        }
    }

    /// The configured candidates that have not failed fatally in this
    /// call, in configuration order.
    pub fn live_candidates(&self) -> impl Iterator<Item = Candidate> + '_ {
        self.config
            .candidates
            .iter()
            .copied()
            .filter(|candidate| !self.ruled_out.contains(candidate))
    }

    /// Distinct relays among [`Self::live_candidates`].
    pub fn live_relay_count(&self) -> usize {
        let relays: std::collections::BTreeSet<RelayIndex> = self
            .live_candidates()
            .map(|candidate| candidate.relay)
            .collect();
        relays.len()
    }

    /// Host-ness and the waiting room.
    pub fn hosting(&self) -> &Hosting {
        &self.hosting
    }

    /// We host, are in the call, and the waiting room is not known to be
    /// off: the waiting list is kept fresh (pushed and polled).
    pub fn lists_waiting_room(&self) -> bool {
        self.hosting.is_host()
            && self.phase.is_in_call()
            && self.hosting.waiting_room != Some(false)
    }

    /// Running video decoders, cameras and screens together.
    pub fn running_decoders(&self) -> usize {
        self.running_streams().count()
    }
}

/// Both video streams, in the order a step handles them.
pub const STREAMS: [StreamKind; 2] = [StreamKind::Screen, StreamKind::Camera];

/// Compact, one-line-per-part form for traces.
impl fmt::Debug for ClientState {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{:?}", self.phase)?;
        if self.attempt != Attempt::Idle {
            write!(formatter, " attempt={:?}", self.attempt)?;
        }
        if let Some(session) = self.session {
            write!(formatter, " session={}", session.0)?;
        }
        if !self.connections.is_empty() {
            let connections: Vec<String> = self
                .connections
                .iter()
                .map(|(id, connection)| {
                    format!(
                        "#{}{}:{:?}{}{}",
                        id.0,
                        if Some(*id) == self.elected { "*" } else { "" },
                        connection.phase,
                        if connection.activated { "+act" } else { "" },
                        connection
                            .session
                            .map(|session| format!("/s{}", session.0))
                            .unwrap_or_default()
                    )
                })
                .collect();
            write!(formatter, " conns=[{}]", connections.join(" "))?;
        }
        if !self.roster.is_empty() {
            let peers: Vec<String> = self
                .roster
                .iter()
                .map(|(session, peer)| {
                    let who = match &peer.identity {
                        Identity::Verified { user_id, .. } => user_id.0.clone(),
                        Identity::Unverified => "?".to_string(),
                    };
                    format!(
                        "s{}={}{}{}{}{}{}{}",
                        session.0,
                        who,
                        if peer.unreadable { " encrypted" } else { "" },
                        if peer.media.video { " cam" } else { "" },
                        match peer.camera.slot {
                            VideoSlot::None => String::new(),
                            slot => format!(" {slot:?}"),
                        },
                        if peer.media.screen { " share" } else { "" },
                        match peer.screen.slot {
                            VideoSlot::None => String::new(),
                            slot => format!(" screen:{slot:?}"),
                        },
                        if peer.missed_windows > 0 {
                            format!(" missed{}", peer.missed_windows)
                        } else {
                            String::new()
                        }
                    )
                })
                .collect();
            write!(formatter, " roster=[{}]", peers.join(", "))?;
        }
        let flags = self.local.flags();
        write!(
            formatter,
            " mic={:?}{} cam={:?}{}",
            self.local.microphone.capture,
            if self.local.microphone.wanted {
                "(want)"
            } else {
                ""
            },
            self.local.camera.capture,
            if self.local.camera.wanted {
                "(want)"
            } else {
                ""
            },
        )?;
        if let Some(sent) = self.heartbeat_sent {
            if sent != flags {
                write!(formatter, " hb_sent={sent:?}")?;
            }
        }
        let hosting = &self.hosting;
        if hosting.role != HostRole::Guest || hosting.host_user.is_some() {
            write!(formatter, " host={:?}", hosting.role)?;
            if let Some(on) = hosting.waiting_room {
                write!(formatter, " wr={}", if on { "on" } else { "off" })?;
            }
            if !hosting.waiting.is_empty() {
                let waiting: Vec<&str> = hosting
                    .waiting
                    .iter()
                    .map(|entry| entry.user_id.0.as_str())
                    .collect();
                write!(formatter, " waiting=[{}]", waiting.join(" "))?;
            }
            if hosting.list_in_flight {
                write!(formatter, " listing")?;
            }
            if hosting.any_pending() {
                write!(
                    formatter,
                    " pending={:?}{}{}{}",
                    hosting.pending,
                    if hosting.admit_all_pending {
                        "+all"
                    } else {
                        ""
                    },
                    if hosting.end_pending { "+end" } else { "" },
                    hosting
                        .toggle_pending
                        .map(|on| format!("+wr:{on}"))
                        .unwrap_or_default()
                )?;
            }
        }
        if !self.timers.armed.is_empty() {
            let timers: Vec<String> = self
                .timers
                .armed
                .iter()
                .map(|(timer, generation)| format!("{timer:?}#{generation}"))
                .collect();
            write!(formatter, " timers=[{}]", timers.join(" "))?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The browser's `next_backoff_delay` sequence, at both ends of the
    /// draw: 500 ms first, then doubling from the last delay with jitter in
    /// `[0, base/2)`, capped by the attempt that just failed.
    #[test]
    fn backoff_matches_the_browser_schedule() {
        let schedule = |draw: u16| {
            let mut delays = vec![BACKOFF_FIRST_MS];
            for failed in 1..=17 {
                let previous = *delays.last().expect("one delay");
                delays.push(next_backoff_ms(previous, failed, draw));
            }
            delays
        };
        assert_eq!(
            schedule(0),
            [
                500, 1_000, 2_000, 2_000, 2_000, 2_000, 4_000, 8_000, 10_000, 10_000, 10_000,
                10_000, 10_000, 10_000, 10_000, 10_000, 20_000, 30_000
            ]
        );
        let high = schedule(999);
        assert_eq!(&high[..4], [500, 1_499, 2_000, 2_000]);
        assert_eq!(high[6], 5_998, "2 x 2000 plus just under half");
        assert_eq!(high[16], 29_990);
        assert_eq!(high[17], 30_000);
        assert_eq!(next_backoff_ms(1_000, 1, u16::MAX), 2_000, "draws clamp");
        assert_eq!(next_backoff_ms(u32::MAX, 20, 0), 30_000, "no overflow");
    }

    #[test]
    fn rtt_summary_is_the_mean_of_the_last_ten() {
        let mut summary = RttSummary::default();
        assert_eq!(summary.average_ms, 0);
        summary.record(100);
        assert_eq!((summary.samples, summary.average_ms), (1, 100));
        summary.record(200);
        assert_eq!((summary.samples, summary.average_ms), (2, 150));
        for _ in 0..10 {
            summary.record(10);
        }
        assert_eq!(
            (summary.samples, summary.average_ms),
            (10, 10),
            "old ones left"
        );
        for _ in 0..10 {
            summary.record(100);
        }
        assert_eq!(summary.average_ms, 100, "exactly, unlike a running mean");
        summary.record(u32::MAX);
        assert!(summary.average_ms > 100);
    }

    #[test]
    fn relays_are_counted_once_per_index() {
        let candidate = |relay, transport| Candidate {
            relay: RelayIndex(relay),
            transport,
        };
        let one_relay_two_ways = Config::with_candidates(vec![
            candidate(0, TransportKind::WebTransport),
            candidate(0, TransportKind::WebSocket),
        ]);
        assert_eq!(one_relay_two_ways.relay_count(), 1);
        let two = Config::with_candidates(vec![
            candidate(0, TransportKind::WebTransport),
            candidate(1, TransportKind::WebTransport),
        ]);
        assert_eq!(two.relay_count(), 2);
    }

    #[test]
    fn election_rank_prefers_samples_then_webtransport_then_rtt() {
        let connection = |transport, samples, average_ms| Connection {
            relay: RelayIndex(0),
            transport,
            phase: ConnectionPhase::Probing,
            activated: false,
            awaiting_session: false,
            session: None,
            rtt: RttSummary {
                recent: [average_ms; RTT_WINDOW],
                samples,
                average_ms,
            },
        };
        let sampled_websocket = connection(TransportKind::WebSocket, 2, 10);
        let thin_webtransport = connection(TransportKind::WebTransport, 1, 5);
        let fast_webtransport = connection(TransportKind::WebTransport, 2, 30);
        let slow_webtransport = connection(TransportKind::WebTransport, 2, 90);
        let silent_webtransport = connection(TransportKind::WebTransport, 0, 0);
        let rank = |connection: &Connection| connection.election_rank(2);
        assert!(rank(&fast_webtransport) < rank(&slow_webtransport));
        assert!(rank(&slow_webtransport) < rank(&sampled_websocket));
        assert!(rank(&sampled_websocket) < rank(&thin_webtransport));
        assert_eq!(rank(&silent_webtransport), None, "no sample, no rank");
    }
}
