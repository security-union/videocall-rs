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

//! The control packets a client sends: CONNECTION, HEARTBEAT, RTT probes and
//! KEYFRAME_REQUEST. All plain (unencrypted) `PacketWrapper` bytes.

use protobuf::Message;
use videocall_types::protos::{
    connection_packet::ConnectionPacket,
    media_packet::{media_packet::MediaType, HeartbeatMetadata, MediaPacket},
    packet_wrapper::{packet_wrapper::PacketType, PacketWrapper},
};

fn wrap_media(user_id: &str, media: &MediaPacket) -> Vec<u8> {
    let wrapper = PacketWrapper {
        packet_type: PacketType::MEDIA.into(),
        user_id: user_id.as_bytes().to_vec(),
        data: media.write_to_bytes().unwrap_or_default(),
        ..Default::default()
    };
    wrapper.write_to_bytes().unwrap_or_default()
}

/// The CONNECTION packet. Its arrival activates our relay session (the first
/// non-RTT packet does), which lets our media reach the room.
pub fn connection(user_id: &str, meeting_id: &str) -> Vec<u8> {
    let connection = ConnectionPacket {
        meeting_id: meeting_id.to_string(),
        ..Default::default()
    };
    let wrapper = PacketWrapper {
        packet_type: PacketType::CONNECTION.into(),
        user_id: user_id.as_bytes().to_vec(),
        data: connection.write_to_bytes().unwrap_or_default(),
        ..Default::default()
    };
    wrapper.write_to_bytes().unwrap_or_default()
}

/// A HEARTBEAT advertising what we send. `now_ms` is the wall clock.
pub fn heartbeat(user_id: &str, audio: bool, video: bool, speaking: bool, now_ms: f64) -> Vec<u8> {
    let media = MediaPacket {
        media_type: MediaType::HEARTBEAT.into(),
        user_id: user_id.as_bytes().to_vec(),
        timestamp: now_ms,
        heartbeat_metadata: Some(HeartbeatMetadata {
            video_enabled: video,
            audio_enabled: audio,
            screen_enabled: false,
            is_speaking: speaking,
            ..Default::default()
        })
        .into(),
        ..Default::default()
    };
    wrap_media(user_id, &media)
}

/// An RTT probe; the relay echoes it unchanged. `sent_ms` is our monotonic
/// clock, read back from the echo.
pub fn rtt_probe(user_id: &str, sent_ms: f64) -> Vec<u8> {
    let media = MediaPacket {
        media_type: MediaType::RTT.into(),
        user_id: user_id.as_bytes().to_vec(),
        timestamp: sent_ms,
        ..Default::default()
    };
    wrap_media(user_id, &media)
}

/// A KEYFRAME_REQUEST to `target_user_id` for its camera (`"VIDEO"`) or
/// screen (`"SCREEN"`). The relay broadcasts it to the room.
pub fn keyframe_request(user_id: &str, target_user_id: &str, stream: &str) -> Vec<u8> {
    let media = MediaPacket {
        media_type: MediaType::KEYFRAME_REQUEST.into(),
        user_id: target_user_id.as_bytes().to_vec(),
        data: stream.as_bytes().to_vec(),
        ..Default::default()
    };
    wrap_media(user_id, &media)
}

/// The `timestamp` of an RTT echo of one of our probes, if `data` is one.
/// Only small datagram payloads are checked, so this never parses video.
pub fn rtt_echo_sent_ms(data: &[u8], user_id: &str) -> Option<f64> {
    let wrapper = PacketWrapper::parse_from_bytes(data).ok()?;
    if wrapper.packet_type.enum_value() != Ok(PacketType::MEDIA)
        || wrapper.user_id != user_id.as_bytes()
    {
        return None;
    }
    let media = MediaPacket::parse_from_bytes(&wrapper.data).ok()?;
    (media.media_type.enum_value() == Ok(MediaType::RTT)).then_some(media.timestamp)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rtt_echo_round_trips_and_ignores_others() {
        let probe = rtt_probe("me@x", 1234.5);
        assert_eq!(rtt_echo_sent_ms(&probe, "me@x"), Some(1234.5));
        assert_eq!(rtt_echo_sent_ms(&probe, "other@x"), None);
        let hb = heartbeat("me@x", false, false, false, 1.0);
        assert_eq!(rtt_echo_sent_ms(&hb, "me@x"), None);
        assert_eq!(rtt_echo_sent_ms(b"garbage", "me@x"), None);
    }

    #[test]
    fn heartbeat_carries_the_flags() {
        let bytes = heartbeat("me@x", true, false, true, 1.0);
        let wrapper = PacketWrapper::parse_from_bytes(&bytes).unwrap();
        let media = MediaPacket::parse_from_bytes(&wrapper.data).unwrap();
        let meta = media.heartbeat_metadata.unwrap();
        assert!(meta.audio_enabled);
        assert!(!meta.video_enabled);
        assert!(meta.is_speaking);
    }

    #[test]
    fn keyframe_request_names_the_target() {
        let bytes = keyframe_request("me@x", "peer@x", "VIDEO");
        let wrapper = PacketWrapper::parse_from_bytes(&bytes).unwrap();
        assert_eq!(wrapper.user_id, b"me@x");
        let media = MediaPacket::parse_from_bytes(&wrapper.data).unwrap();
        assert_eq!(
            media.media_type.enum_value(),
            Ok(MediaType::KEYFRAME_REQUEST)
        );
        assert_eq!(media.user_id, b"peer@x");
        assert_eq!(media.data, b"VIDEO");
    }
}
