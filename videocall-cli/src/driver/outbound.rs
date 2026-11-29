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

//! The core's outbound packets as protobuf bytes. The core never sees
//! protobuf; the driver builds it here.

use protobuf::Message;
use videocall_core::model::{Outbound, SessionId, StreamKind};
use videocall_rate_control::client::wire::write_report;
use videocall_rate_control::Report;
use videocall_types::protos::{
    diagnostics_packet::{DiagnosticsPacket, VideoMetrics},
    media_packet::media_packet::MediaType,
    packet_wrapper::{packet_wrapper::PacketType, PacketWrapper},
};

use crate::session::{self, packets};

/// What we measured of one stream of a peer, for its diagnostics.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Reception {
    /// Frames per second received.
    pub fps: f32,
    /// Kilobits per second received.
    pub kbps: f32,
}

/// The DIAGNOSTICS packet `user_id` (the viewer) sends about one video
/// stream of `stream_owner`: the browser's `diagnostics_packet`
/// (`videocall-client` `diagnostics_manager.rs`), wrapped as its
/// `send_diagnostic_packet` wraps it. VIDEO for the camera, which carries
/// the rate-control `report`; SCREEN for the share, which never does (only
/// the camera is rate controlled).
pub fn diagnostics(
    user_id: &str,
    stream_owner: SessionId,
    stream: StreamKind,
    reception: Reception,
    report: Option<Report>,
    timestamp_ms: u64,
) -> Vec<u8> {
    let mut packet = DiagnosticsPacket::new();
    packet.target_id = user_id.to_string();
    packet.sender_id = stream_owner.0.to_string();
    packet.timestamp_ms = timestamp_ms;
    let (media_type, report) = match stream {
        StreamKind::Camera => (MediaType::VIDEO, report),
        StreamKind::Screen => (MediaType::SCREEN, None),
    };
    packet.media_type = media_type.into();
    let mut metrics = VideoMetrics::new();
    metrics.fps_received = reception.fps;
    metrics.bitrate_kbps = reception.kbps as u32;
    write_report(&mut metrics, report);
    packet.video_metrics = protobuf::MessageField::some(metrics);
    PacketWrapper {
        packet_type: PacketType::DIAGNOSTICS.into(),
        user_id: user_id.as_bytes().to_vec(),
        data: packet.write_to_bytes().unwrap_or_default(),
        ..Default::default()
    }
    .write_to_bytes()
    .unwrap_or_default()
}

/// The bytes for `packet`, sent as `user_id` in `meeting_id`.
pub fn build(packet: &Outbound, user_id: &str, meeting_id: &str) -> Vec<u8> {
    match packet {
        Outbound::Connection => packets::connection(user_id, meeting_id),
        // The core does not track whether we are speaking; the browser's
        // flag stays false.
        Outbound::Heartbeat { audio, video } => {
            packets::heartbeat(user_id, *audio, *video, false, session::wall_ms())
        }
        Outbound::RttProbe => packets::rtt_probe(user_id, session::mono_ms()),
        // The browser's words for the two streams (videocall-client
        // `send_keyframe_request`): `VIDEO` for the camera, `SCREEN` for
        // the share.
        Outbound::KeyframeRequest {
            target_user,
            stream,
            ..
        } => {
            let which = match stream {
                StreamKind::Camera => "VIDEO",
                StreamKind::Screen => "SCREEN",
            };
            packets::keyframe_request(user_id, &target_user.0, which)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use protobuf::Message;
    use videocall_core::model::{SessionId, StreamKind, UserId};
    use videocall_types::protos::{
        connection_packet::ConnectionPacket,
        media_packet::{media_packet::MediaType, MediaPacket},
        packet_wrapper::{packet_wrapper::PacketType, PacketWrapper},
    };

    fn media(bytes: &[u8]) -> (PacketWrapper, MediaPacket) {
        let wrapper = PacketWrapper::parse_from_bytes(bytes).expect("wrapper");
        let media = MediaPacket::parse_from_bytes(&wrapper.data).expect("media");
        (wrapper, media)
    }

    #[test]
    fn every_outbound_packet_builds() {
        let connection = build(&Outbound::Connection, "me@x", "standup");
        let wrapper = PacketWrapper::parse_from_bytes(&connection).expect("wrapper");
        assert_eq!(wrapper.packet_type.enum_value(), Ok(PacketType::CONNECTION));
        assert_eq!(wrapper.user_id, b"me@x");
        let inner = ConnectionPacket::parse_from_bytes(&wrapper.data).expect("connection");
        assert_eq!(inner.meeting_id, "standup");

        let (_, heartbeat) = media(&build(
            &Outbound::Heartbeat {
                audio: true,
                video: false,
            },
            "me@x",
            "standup",
        ));
        let meta = heartbeat.heartbeat_metadata.into_option().expect("meta");
        assert!(meta.audio_enabled && !meta.video_enabled && !meta.is_speaking);

        let probe = build(&Outbound::RttProbe, "me@x", "standup");
        assert!(packets::rtt_echo_sent_ms(&probe, "me@x").is_some());

        for (stream, data) in [
            (StreamKind::Camera, &b"VIDEO"[..]),
            (StreamKind::Screen, &b"SCREEN"[..]),
        ] {
            let (wrapper, request) = media(&build(
                &Outbound::KeyframeRequest {
                    session: SessionId(7),
                    target_user: UserId::new("peer@x"),
                    stream,
                },
                "me@x",
                "standup",
            ));
            assert_eq!(wrapper.user_id, b"me@x");
            assert_eq!(
                request.media_type.enum_value(),
                Ok(MediaType::KEYFRAME_REQUEST)
            );
            assert_eq!(request.user_id, b"peer@x");
            assert_eq!(request.data, data, "{stream:?}");
            // What the browser's classifier reads back.
            let classified = videocall_core::classify::classify(&wrapper, Some("peer@x"));
            assert!(
                matches!(
                    classified,
                    videocall_core::classify::Classified::Control {
                        message: videocall_core::model::RelayMessage::KeyframeRequest {
                            stream: read,
                            ..
                        },
                        ..
                    } if read == stream
                ),
                "{classified:?}"
            );
        }
    }
}
