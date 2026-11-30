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

//! The camera's rate control as a leaf the driver calls, like the jitter
//! buffer and NetEq: `videocall-rate-control`'s `client` glue, wired the
//! way the browser wires it. The core never sees it and decides no bitrate.
//!
//! - Viewer side: one estimator per received camera stream
//!   ([`ReceivedVideo`]), fed at packet arrival on the fast path, before any
//!   decode gating, hidden tiles included. Its reports go out every
//!   [`DIAGNOSTICS_REPORT_INTERVAL_MS`], plus an early one when a backlog
//!   starts. A stream is reported on until its peer leaves the roster: a
//!   viewer that reported and then goes quiet makes the publisher cut.
//! - Publisher side: the shared [`CameraRate`] the encoder thread consults
//!   per frame. Reports about our camera from known peers and CONGESTION for
//!   our session go in here; a peer leaving removes its reports; losing the
//!   routed link is `on_link_lost`.

use std::sync::Arc;

use tracing::{debug, info, warn};
use videocall_core::model::{ClientState, ConnectionId, Identity, SessionId, UserId};
use videocall_rate_control::client::viewer::{ReceivedVideo, VideoArrival};
use videocall_rate_control::client::wire::camera_report_for;
use videocall_rate_control::Report;
use videocall_types::protos::diagnostics_packet::DiagnosticsPacket;
use videocall_types::protos::media_packet::MediaPacket;

pub use videocall_rate_control::client::DIAGNOSTICS_REPORT_INTERVAL_MS;

use crate::producers::camera_rate::CameraRate;

/// What the estimator needs from a camera packet; `None` without video
/// metadata (no sequence number to order it by). The browser's
/// `video_arrival`.
pub fn video_arrival(media: &MediaPacket) -> Option<VideoArrival> {
    let metadata = media.video_metadata.as_ref()?;
    Some(VideoArrival {
        seq: metadata.sequence,
        timestamp_us: media.timestamp,
        bytes: u32::try_from(media.data.len()).unwrap_or(u32::MAX),
    })
}

/// The one session `user` is in the meeting from, if exactly one: how the
/// browser maps CONGESTION's receiver to a viewer. Only relay-verified
/// identities count.
fn only_session_of(state: &ClientState, user: &UserId) -> Option<SessionId> {
    let mut sessions = state.peers().filter(
        |(_, peer)| matches!(&peer.identity, Identity::Verified { user_id, .. } if user_id == user),
    );
    let (session, _) = sessions.next()?;
    sessions.next().is_none().then_some(session)
}

/// Both sides of the camera's rate control.
pub struct RateControl {
    camera: Arc<CameraRate>,
    received: ReceivedVideo,
    /// The connection media was last routed to.
    route: Option<ConnectionId>,
    /// The relay round trip last handed to the controller.
    relay_rtt_ms: Option<f64>,
}

impl RateControl {
    /// Rate control around the capture side's `camera` controller.
    pub fn new(camera: Arc<CameraRate>) -> Self {
        Self {
            camera,
            received: ReceivedVideo::default(),
            route: None,
            relay_rtt_ms: None,
        }
    }

    /// The shared controller.
    pub fn camera(&self) -> &Arc<CameraRate> {
        &self.camera
    }

    /// The relay round trip (ms) the controller works with, as the browser
    /// sets it before every report and signal.
    pub fn set_relay_rtt(&mut self, rtt_ms: Option<f32>) {
        self.relay_rtt_ms = rtt_ms.map(f64::from);
    }

    /// A camera packet from roster peer `session` arrived. Returns the early
    /// report to send at once, if a backlog just started.
    pub fn on_video(&mut self, session: SessionId, media: &MediaPacket) -> Option<Report> {
        let arrival = video_arrival(media)?;
        let arrival_ms = self.camera.now_ms();
        self.received
            .on_frame(SessionKey::new(session).as_str(), arrival, arrival_ms)
    }

    /// The periodic reports, one per stream with something new to say.
    pub fn reports(
        &mut self,
        sessions: impl Iterator<Item = SessionId>,
    ) -> Vec<(SessionId, Report)> {
        let now_ms = self.camera.now_ms();
        sessions
            .filter_map(|session| {
                self.received
                    .report(SessionKey::new(session).as_str(), now_ms)
                    .map(|report| (session, report))
            })
            .collect()
    }

    /// A DIAGNOSTICS packet from `viewer`: counts if it is a report about
    /// our camera from a peer we know (the browser's `camera_report_from`).
    pub fn on_diagnostics(
        &mut self,
        state: &ClientState,
        viewer: SessionId,
        packet: &DiagnosticsPacket,
    ) {
        let Some(report) = camera_report_for(packet, state.session.map(|s| s.0)) else {
            return;
        };
        if state.peer(viewer).is_none() {
            return;
        }
        let rtt = self.relay_rtt_ms;
        let now_ms = self.camera.now_ms();
        if let Some(mut camera) = self.camera.lock() {
            camera.set_relay_rtt(rtt);
            if !camera.on_report(viewer.0, now_ms, report) {
                debug!("camera report from {} dropped (too soon)", viewer.0);
            }
        }
    }

    /// The relay's CONGESTION for `session`: counts only for ours. Returns
    /// whether the camera's limit was cut.
    pub fn on_congestion(
        &mut self,
        state: &ClientState,
        session: SessionId,
        receiver: Option<&UserId>,
    ) -> bool {
        if state.session != Some(session) {
            debug!(
                "ignoring CONGESTION for session {} (ours: {:?})",
                session.0, state.session
            );
            return false;
        }
        let viewer = receiver.and_then(|user| only_session_of(state, user));
        let rtt = self.relay_rtt_ms;
        let now_ms = self.camera.now_ms();
        let Some(mut camera) = self.camera.lock() else {
            return false;
        };
        camera.set_relay_rtt(rtt);
        let cut = camera.on_congestion_signal(now_ms, viewer.map(|s| s.0));
        warn!(
            "CONGESTION from the relay (receiver session {:?}, limit cut: {cut})",
            viewer.map(|s| s.0)
        );
        cut
    }

    /// Media is routed to `connection` now. Losing the routed link (to none
    /// or to another connection) is the controller's `on_link_lost`, as on
    /// the browser's connection failure: the rate held, the reports gone.
    pub fn on_route(&mut self, connection: Option<ConnectionId>) {
        let lost = self.route.is_some() && self.route != connection;
        self.route = connection;
        if lost {
            let now_ms = self.camera.now_ms();
            if let Some(mut camera) = self.camera.lock() {
                info!("camera rate control: link lost, rate held");
                camera.on_link_lost(now_ms);
            }
        }
    }

    /// The peer left the roster: its stream is no longer reported on and
    /// its reports about our camera no longer count.
    pub fn remove_peer(&mut self, session: SessionId) {
        self.received.remove(&session.0.to_string());
        if let Some(mut camera) = self.camera.lock() {
            camera.remove_viewer(session.0);
        }
    }
}

/// A session id in decimal, on the stack: the viewer estimators are keyed
/// by it (the browser's key), and a camera packet should not cost a heap
/// string to look one up.
struct SessionKey {
    digits: [u8; 20],
    start: usize,
}

impl SessionKey {
    fn new(session: SessionId) -> Self {
        let mut digits = [b'0'; 20];
        let mut start = digits.len();
        let mut value = session.0;
        loop {
            start -= 1;
            digits[start] = b'0' + (value % 10) as u8;
            value /= 10;
            if value == 0 {
                break;
            }
        }
        Self { digits, start }
    }

    fn as_str(&self) -> &str {
        // Only ASCII digits are ever written.
        std::str::from_utf8(&self.digits[self.start..]).unwrap_or("0")
    }
}

#[cfg(test)]
mod session_key_tests {
    use super::*;

    /// The stack key is the string the estimators were keyed with.
    #[test]
    fn the_stack_key_matches_to_string() {
        for id in [0, 7, 10, 4_294_967_296, u64::MAX] {
            assert_eq!(SessionKey::new(SessionId(id)).as_str(), id.to_string());
        }
    }
}
