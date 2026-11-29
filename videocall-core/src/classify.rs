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

//! Sorts one inbound packet into what the model acts on, what the driver
//! routes as media, and what nobody needs.
//!
//! Pure and context-free on purpose: it parses and tags by origin, and every
//! trust decision (whose MEETING counts, which SESSION_ASSIGNED, which
//! keyframe request) is made by the model, where the checker sees it.
//! Everything here is untrusted network input; nothing panics on it.
//!
//! The camera's rate control is not the model's: the relay's CONGESTION and
//! the viewers' DIAGNOSTICS reports go to the driver's fast path
//! ([`Classified::Congestion`], [`Classified::Diagnostics`]), which hands
//! them to `videocall-rate-control` like the browser does. No model
//! decision depends on either.

use crate::model::{Origin, RelayMessage, SessionId, StreamKind, UserId};
use protobuf::Message;
use videocall_types::protos::{
    diagnostics_packet::DiagnosticsPacket,
    media_packet::{media_packet::MediaType, MediaPacket},
    meeting_packet::{meeting_packet::MeetingEventType, MeetingPacket},
    packet_wrapper::{packet_wrapper::PacketType, PacketWrapper},
};

/// Longest user id kept, in bytes. Real ones are emails or UUIDs.
pub const MAX_USER_ID_BYTES: usize = 256;
/// Longest display name kept, in characters.
pub const MAX_DISPLAY_NAME_CHARS: usize = 128;

/// Longest MEETING_ENDED text kept, in characters.
pub const MAX_END_MESSAGE_CHARS: usize = 256;

/// How the relay's MEETING_ENDED text starts when it refused to start our
/// session (`actix-api` transports, "Session rejected: {error}").
pub const SESSION_REJECTED_PREFIX: &str = "Session rejected";

pub use crate::model::MediaKind;

/// What one packet is.
#[derive(Clone, Debug, PartialEq)]
pub enum Classified {
    /// For the model, as `Event::Relay { connection, origin, message }`.
    Control {
        /// Who stamped it.
        origin: Origin,
        /// What it says.
        message: RelayMessage,
    },
    /// Media for the driver's decoders and audio. Drop it unless it came on
    /// the connection the last `Effect::AcceptMedia` named, or when
    /// `ClientState::is_own_session` says it is ours. Otherwise report it to
    /// the model as `Event::MediaSeen { session, kind }` at most once per
    /// liveness window per kind.
    Media {
        /// The sender (the relay's stamp).
        session: SessionId,
        /// What kind.
        kind: MediaKind,
        /// The parsed packet, so the driver does not parse it twice.
        media: MediaPacket,
    },
    /// The relay's CONGESTION signal, for the driver's rate control. It
    /// counts only when `session` is ours (`ClientState::session`).
    Congestion {
        /// The session whose media the relay drops (the wrapper's session).
        session: SessionId,
        /// The congested receiver's user id, as the relay wrote it (the
        /// wrapper's `user_id`); `None` when empty or oversized.
        receiver: Option<UserId>,
    },
    /// A viewer's DIAGNOSTICS packet, for the driver's rate control. Most
    /// are about other participants' streams; the driver keeps only reports
    /// about our camera from peers it knows.
    Diagnostics {
        /// The viewer that sent it (the relay's stamp, not the packet's
        /// own `target_id`).
        viewer: SessionId,
        /// The parsed packet.
        packet: DiagnosticsPacket,
    },
    /// MEDIA whose payload does not parse: from a peer with payload
    /// encryption on, or garbage. Never parsed further and never logged.
    /// Like [`Classified::Media`], it counts only from the accepted
    /// connection and a session that is not ours; the driver reports it
    /// as `Event::UnreadableMediaSeen { session }` at most once per
    /// liveness window per session.
    Unreadable {
        /// The sender (the relay's stamp).
        session: SessionId,
    },
    /// An echo of our own RTT probe: the driver turns it into `Event::RttSample`.
    RttEcho {
        /// The timestamp the driver wrote on the probe.
        sent_ms: f64,
    },
    /// Nothing to do; the reason is for debug logs.
    Ignored(&'static str),
}

fn lossy(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

fn user_id(bytes: &[u8]) -> Option<UserId> {
    (!bytes.is_empty() && bytes.len() <= MAX_USER_ID_BYTES).then(|| UserId(lossy(bytes)))
}

fn display_name(bytes: &[u8]) -> Option<String> {
    if bytes.is_empty() {
        return None;
    }
    let name: String = lossy(bytes).chars().take(MAX_DISPLAY_NAME_CHARS).collect();
    Some(name)
}

fn control(packet: &PacketWrapper, message: RelayMessage) -> Classified {
    Classified::Control {
        origin: Origin::of_wrapper_session(packet.session_id),
        message,
    }
}

/// Classifies one inbound packet. `own_user_id` recognises echoes of our RTT probes.
pub fn classify(packet: &PacketWrapper, own_user_id: Option<&str>) -> Classified {
    let Ok(packet_type) = packet.packet_type.enum_value() else {
        return Classified::Ignored("unknown packet type");
    };
    match packet_type {
        PacketType::SESSION_ASSIGNED if packet.session_id == 0 => {
            Classified::Ignored("session assignment without a session")
        }
        // The model trusts only the first one after each connection opens.
        PacketType::SESSION_ASSIGNED => control(
            packet,
            RelayMessage::SessionAssigned {
                session: SessionId(packet.session_id),
            },
        ),
        PacketType::CONGESTION if packet.session_id == 0 => {
            Classified::Ignored("congestion without a session")
        }
        // Addressed with the session whose media the relay drops; the
        // driver's rate control acts only when that is ours.
        PacketType::CONGESTION => Classified::Congestion {
            session: SessionId(packet.session_id),
            receiver: user_id(&packet.user_id),
        },
        PacketType::MEETING => meeting(packet),
        PacketType::MEDIA => media(packet, own_user_id),
        PacketType::AES_KEY | PacketType::RSA_PUB_KEY if packet.session_id == 0 => {
            Classified::Ignored("payload-encryption key without a session")
        }
        // The payload (a key) is never read, and nothing is sent back: the
        // model only learns that the sender encrypts what we cannot read.
        PacketType::AES_KEY | PacketType::RSA_PUB_KEY => {
            control(packet, RelayMessage::PayloadKeyExchange)
        }
        PacketType::DIAGNOSTICS if packet.session_id == 0 => {
            Classified::Ignored("diagnostics without a session")
        }
        PacketType::DIAGNOSTICS => match DiagnosticsPacket::parse_from_bytes(&packet.data) {
            Ok(diagnostics) => Classified::Diagnostics {
                viewer: SessionId(packet.session_id),
                packet: diagnostics,
            },
            Err(_) => Classified::Ignored("malformed diagnostics packet"),
        },
        PacketType::HEALTH => Classified::Ignored("health"),
        PacketType::CONNECTION => Classified::Ignored("connection"),
        PacketType::PACKET_TYPE_UNKNOWN => Classified::Ignored("unknown packet type"),
    }
}

/// MEETING packets are tagged by origin, never dropped here: the relay's own
/// carry session 0, and one forwarded from a participant carries its sender.
fn meeting(packet: &PacketWrapper) -> Classified {
    let Ok(meeting) = MeetingPacket::parse_from_bytes(&packet.data) else {
        return Classified::Ignored("malformed meeting packet");
    };
    let message = match meeting.event_type.enum_value() {
        Ok(MeetingEventType::MEETING_STARTED) => RelayMessage::MeetingStarted,
        Ok(MeetingEventType::MEETING_ENDED) => {
            let message: String = meeting
                .message
                .chars()
                .take(MAX_END_MESSAGE_CHARS)
                .collect();
            if message.starts_with(SESSION_REJECTED_PREFIX) {
                RelayMessage::SessionRejected { message }
            } else {
                RelayMessage::MeetingEnded { message }
            }
        }
        Ok(MeetingEventType::PARTICIPANT_JOINED) => {
            let Some(user_id) = user_id(&meeting.target_user_id) else {
                return Classified::Ignored("participant joined without a usable user id");
            };
            if meeting.session_id == 0 {
                return Classified::Ignored("participant joined without a session");
            }
            RelayMessage::ParticipantJoined {
                session: SessionId(meeting.session_id),
                user_id,
                display_name: display_name(&meeting.display_name),
            }
        }
        Ok(MeetingEventType::PARTICIPANT_LEFT) => {
            if meeting.session_id == 0 {
                return Classified::Ignored("participant left without a session");
            }
            RelayMessage::ParticipantLeft {
                session: SessionId(meeting.session_id),
            }
        }
        // meeting-api's hint that the waiting room changed; carries no list.
        Ok(MeetingEventType::WAITING_ROOM_UPDATED) => RelayMessage::WaitingRoomUpdated,
        _ => return Classified::Ignored("meeting event the call does not use"),
    };
    control(packet, message)
}

fn media(packet: &PacketWrapper, own_user_id: Option<&str>) -> Classified {
    let Ok(media) = MediaPacket::parse_from_bytes(&packet.data) else {
        if packet.session_id == 0 {
            return Classified::Ignored("malformed media packet without a session");
        }
        return Classified::Unreadable {
            session: SessionId(packet.session_id),
        };
    };
    let Ok(media_type) = media.media_type.enum_value() else {
        return Classified::Ignored("unknown media type");
    };
    let kind = match media_type {
        MediaType::KEYFRAME_REQUEST => {
            // MediaPacket.user_id names the publisher being asked.
            let Some(target_user) = user_id(&media.user_id) else {
                return Classified::Ignored("keyframe request without a target");
            };
            let stream = if media.data.as_slice() == b"SCREEN" {
                StreamKind::Screen
            } else {
                StreamKind::Camera
            };
            return control(
                packet,
                RelayMessage::KeyframeRequest {
                    target_user,
                    stream,
                },
            );
        }
        MediaType::RTT => {
            // The relay echoes an RTT probe to its sender only, byte for
            // byte, and never forwards one to the room (actix-api
            // `classify_packet` → `InboundAction::Echo`), so our user on
            // another device cannot reach us with its probes. The user id
            // check only drops garbage.
            let ours = own_user_id.is_some_and(|own| packet.user_id == own.as_bytes());
            return if ours {
                Classified::RttEcho {
                    sent_ms: media.timestamp,
                }
            } else {
                Classified::Ignored("rtt probe that is not ours")
            };
        }
        MediaType::HEARTBEAT => {
            if packet.session_id == 0 {
                return Classified::Ignored("heartbeat without a session id");
            }
            let metadata = media.heartbeat_metadata.clone().unwrap_or_default();
            return control(
                packet,
                RelayMessage::Heartbeat {
                    claimed_user: user_id(&packet.user_id).unwrap_or_else(|| UserId::new("")),
                    audio: metadata.audio_enabled,
                    video: metadata.video_enabled,
                    screen: metadata.screen_enabled,
                    speaking: metadata.is_speaking,
                },
            );
        }
        MediaType::AUDIO => MediaKind::Audio,
        MediaType::VIDEO => MediaKind::Video,
        MediaType::SCREEN => MediaKind::Screen,
        MediaType::MEDIA_TYPE_UNKNOWN => return Classified::Ignored("unknown media type"),
    };
    if packet.session_id == 0 {
        return Classified::Ignored("media without a session id");
    }
    Classified::Media {
        session: SessionId(packet.session_id),
        kind,
        media,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use videocall_types::protos::media_packet::HeartbeatMetadata;

    fn wrap(
        packet_type: PacketType,
        user_id: &str,
        session_id: u64,
        data: Vec<u8>,
    ) -> PacketWrapper {
        PacketWrapper {
            packet_type: packet_type.into(),
            user_id: user_id.as_bytes().to_vec(),
            data,
            session_id,
            ..Default::default()
        }
    }

    fn media_bytes(media_type: MediaType, user_id: &str, data: &[u8]) -> Vec<u8> {
        MediaPacket {
            media_type: media_type.into(),
            user_id: user_id.as_bytes().to_vec(),
            data: data.to_vec(),
            ..Default::default()
        }
        .write_to_bytes()
        .expect("media packet encodes")
    }

    fn meeting_bytes(
        event: MeetingEventType,
        user_id: &str,
        session_id: u64,
        name: &str,
    ) -> Vec<u8> {
        MeetingPacket {
            event_type: event.into(),
            target_user_id: user_id.as_bytes().to_vec(),
            session_id,
            display_name: name.as_bytes().to_vec(),
            message: "bye".into(),
            ..Default::default()
        }
        .write_to_bytes()
        .expect("meeting packet encodes")
    }

    fn origin_of(classified: &Classified) -> Option<Origin> {
        match classified {
            Classified::Control { origin, .. } => Some(*origin),
            _ => None,
        }
    }

    #[test]
    fn meeting_packets_from_clients_are_tagged_as_participant_sent() {
        // The relay stamps every client packet with the sender's session;
        // its own meeting events carry 0. A peer forging MEETING_ENDED,
        // PARTICIPANT_JOINED or PARTICIPANT_LEFT is therefore visible, and
        // the model (not this function) refuses it.
        for event in [
            MeetingEventType::MEETING_ENDED,
            MeetingEventType::PARTICIPANT_JOINED,
            MeetingEventType::PARTICIPANT_LEFT,
        ] {
            let forged = meeting_bytes(event, "bob", 9, "Bob");
            let classified = classify(
                &wrap(PacketType::MEETING, "system", 9, forged),
                Some("me@x"),
            );
            assert_eq!(
                origin_of(&classified),
                Some(Origin::FromParticipant(SessionId(9))),
                "{event:?}"
            );
        }
    }

    /// The waiting-room push is a control message tagged by origin like the
    /// others: from meeting-api through the relay it is session 0.
    #[test]
    fn waiting_room_updates_are_classified_by_origin() {
        let push = meeting_bytes(MeetingEventType::WAITING_ROOM_UPDATED, "", 0, "");
        let classified = classify(
            &wrap(PacketType::MEETING, "system", 0, push.clone()),
            Some("me@x"),
        );
        assert!(matches!(
            classified,
            Classified::Control {
                origin: Origin::FromRelay,
                message: RelayMessage::WaitingRoomUpdated,
                ..
            }
        ));
        let forged = classify(&wrap(PacketType::MEETING, "bob", 9, push), Some("me@x"));
        assert_eq!(
            origin_of(&forged),
            Some(Origin::FromParticipant(SessionId(9)))
        );
    }

    #[test]
    fn relay_meeting_events() {
        let joined = meeting_bytes(MeetingEventType::PARTICIPANT_JOINED, "bob@x", 9, "Bob");
        assert_eq!(
            classify(&wrap(PacketType::MEETING, "system", 0, joined), None),
            Classified::Control {
                origin: Origin::FromRelay,
                message: RelayMessage::ParticipantJoined {
                    session: SessionId(9),
                    user_id: UserId::new("bob@x"),
                    display_name: Some("Bob".into()),
                },
            }
        );
        let nameless = meeting_bytes(MeetingEventType::PARTICIPANT_JOINED, "bob@x", 9, "");
        assert!(matches!(
            classify(&wrap(PacketType::MEETING, "system", 0, nameless), None),
            Classified::Control {
                message: RelayMessage::ParticipantJoined {
                    display_name: None,
                    ..
                },
                ..
            }
        ));
        let anonymous = meeting_bytes(MeetingEventType::PARTICIPANT_JOINED, "", 9, "Bob");
        assert!(matches!(
            classify(&wrap(PacketType::MEETING, "system", 0, anonymous), None),
            Classified::Ignored(_)
        ));
        let sessionless = meeting_bytes(MeetingEventType::PARTICIPANT_JOINED, "bob@x", 0, "Bob");
        assert!(matches!(
            classify(&wrap(PacketType::MEETING, "system", 0, sessionless), None),
            Classified::Ignored(_)
        ));
        let left = meeting_bytes(MeetingEventType::PARTICIPANT_LEFT, "bob@x", 9, "");
        assert_eq!(
            classify(&wrap(PacketType::MEETING, "system", 0, left), None),
            Classified::Control {
                origin: Origin::FromRelay,
                message: RelayMessage::ParticipantLeft {
                    session: SessionId(9)
                },
            }
        );
        let ended = meeting_bytes(MeetingEventType::MEETING_ENDED, "", 0, "");
        assert_eq!(
            classify(&wrap(PacketType::MEETING, "system", 0, ended), None),
            Classified::Control {
                origin: Origin::FromRelay,
                message: RelayMessage::MeetingEnded {
                    message: "bye".into()
                },
            }
        );
    }

    fn ended_with_text(text: &str) -> Vec<u8> {
        MeetingPacket {
            event_type: MeetingEventType::MEETING_ENDED.into(),
            message: text.into(),
            ..Default::default()
        }
        .write_to_bytes()
        .expect("meeting packet encodes")
    }

    #[test]
    fn the_relays_two_endings_are_told_apart_and_bounded() {
        // The texts actix-api sends: chat_server.rs when the host leaves,
        // wt_chat_session.rs and ws_chat_session.rs when starting the
        // session fails.
        let host = ended_with_text("The host has ended the meeting");
        assert_eq!(
            classify(&wrap(PacketType::MEETING, "system", 0, host), None),
            Classified::Control {
                origin: Origin::FromRelay,
                message: RelayMessage::MeetingEnded {
                    message: "The host has ended the meeting".into()
                },
            }
        );
        let rejected = ended_with_text("Session rejected: meeting is not active");
        assert_eq!(
            classify(&wrap(PacketType::MEETING, "system", 0, rejected), None),
            Classified::Control {
                origin: Origin::FromRelay,
                message: RelayMessage::SessionRejected {
                    message: "Session rejected: meeting is not active".into()
                },
            }
        );
        let flood = format!(
            "Session rejected: {}",
            "x".repeat(10 * MAX_END_MESSAGE_CHARS)
        );
        match classify(
            &wrap(PacketType::MEETING, "system", 0, ended_with_text(&flood)),
            None,
        ) {
            Classified::Control {
                message: RelayMessage::SessionRejected { message },
                ..
            } => assert_eq!(message.chars().count(), MAX_END_MESSAGE_CHARS),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn oversized_identities_are_cut_or_dropped() {
        let long_user = "u".repeat(MAX_USER_ID_BYTES + 1);
        let joined = meeting_bytes(MeetingEventType::PARTICIPANT_JOINED, &long_user, 9, "Bob");
        assert!(matches!(
            classify(&wrap(PacketType::MEETING, "system", 0, joined), None),
            Classified::Ignored(_)
        ));
        let long_name = "n".repeat(MAX_DISPLAY_NAME_CHARS * 3);
        let joined = meeting_bytes(MeetingEventType::PARTICIPANT_JOINED, "bob@x", 9, &long_name);
        match classify(&wrap(PacketType::MEETING, "system", 0, joined), None) {
            Classified::Control {
                message:
                    RelayMessage::ParticipantJoined {
                        display_name: Some(name),
                        ..
                    },
                ..
            } => assert_eq!(name.chars().count(), MAX_DISPLAY_NAME_CHARS),
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn session_assigned() {
        let assigned = wrap(PacketType::SESSION_ASSIGNED, "system", 42, vec![]);
        assert!(matches!(
            classify(&assigned, None),
            Classified::Control {
                message: RelayMessage::SessionAssigned {
                    session: SessionId(42)
                },
                ..
            }
        ));
        let zero = wrap(PacketType::SESSION_ASSIGNED, "system", 0, vec![]);
        assert!(matches!(classify(&zero, None), Classified::Ignored(_)));
    }

    #[test]
    fn congestion_names_the_addressed_session_and_the_receiver() {
        let addressed = wrap(PacketType::CONGESTION, "bob@x", 7, vec![]);
        assert_eq!(
            classify(&addressed, None),
            Classified::Congestion {
                session: SessionId(7),
                receiver: Some(UserId::new("bob@x")),
            }
        );
        let anonymous = wrap(PacketType::CONGESTION, "", 7, vec![]);
        assert_eq!(
            classify(&anonymous, None),
            Classified::Congestion {
                session: SessionId(7),
                receiver: None,
            }
        );
        let nobody = wrap(PacketType::CONGESTION, "system", 0, vec![]);
        assert!(matches!(classify(&nobody, None), Classified::Ignored(_)));
    }

    #[test]
    fn diagnostics_are_tagged_with_the_stamped_viewer() {
        let mut report = DiagnosticsPacket::new();
        report.sender_id = "7".into();
        report.target_id = "forged".into();
        let bytes = report.write_to_bytes().expect("diagnostics encode");
        assert_eq!(
            classify(
                &wrap(PacketType::DIAGNOSTICS, "bob@x", 9, bytes.clone()),
                None
            ),
            Classified::Diagnostics {
                viewer: SessionId(9),
                packet: report,
            }
        );
        assert!(matches!(
            classify(&wrap(PacketType::DIAGNOSTICS, "bob@x", 0, bytes), None),
            Classified::Ignored(_)
        ));
        assert!(matches!(
            classify(
                &wrap(PacketType::DIAGNOSTICS, "bob@x", 9, vec![0xff; 9]),
                None
            ),
            Classified::Ignored(_)
        ));
    }

    #[test]
    fn claiming_our_user_id_does_not_hide_a_peer() {
        // `user_id` on media is chosen by the sender. Only the session decides.
        let audio = media_bytes(MediaType::AUDIO, "me@x", b"opus");
        assert!(matches!(
            classify(&wrap(PacketType::MEDIA, "me@x", 9, audio), Some("me@x")),
            Classified::Media {
                session: SessionId(9),
                kind: MediaKind::Audio,
                ..
            }
        ));
    }

    #[test]
    fn media_without_a_session_is_ignored() {
        let audio = media_bytes(MediaType::VIDEO, "bob@x", b"vp9");
        assert!(matches!(
            classify(&wrap(PacketType::MEDIA, "bob@x", 0, audio), None),
            Classified::Ignored(_)
        ));
    }

    #[test]
    fn keyframe_requests_name_their_target() {
        let camera = media_bytes(MediaType::KEYFRAME_REQUEST, "me@x", b"VIDEO");
        assert_eq!(
            classify(&wrap(PacketType::MEDIA, "bob@x", 9, camera), None),
            Classified::Control {
                origin: Origin::FromParticipant(SessionId(9)),
                message: RelayMessage::KeyframeRequest {
                    target_user: UserId::new("me@x"),
                    stream: StreamKind::Camera,
                },
            }
        );
        let screen = media_bytes(MediaType::KEYFRAME_REQUEST, "me@x", b"SCREEN");
        assert!(matches!(
            classify(&wrap(PacketType::MEDIA, "bob@x", 9, screen), None),
            Classified::Control {
                message: RelayMessage::KeyframeRequest {
                    stream: StreamKind::Screen,
                    ..
                },
                ..
            }
        ));
    }

    #[test]
    fn heartbeats_carry_flags_and_an_untrusted_claim() {
        let media = MediaPacket {
            media_type: MediaType::HEARTBEAT.into(),
            heartbeat_metadata: Some(HeartbeatMetadata {
                audio_enabled: true,
                video_enabled: false,
                screen_enabled: false,
                is_speaking: true,
                ..Default::default()
            })
            .into(),
            ..Default::default()
        }
        .write_to_bytes()
        .expect("heartbeat encodes");
        assert_eq!(
            classify(
                &wrap(PacketType::MEDIA, "me@x", 9, media.clone()),
                Some("me@x")
            ),
            Classified::Control {
                origin: Origin::FromParticipant(SessionId(9)),
                message: RelayMessage::Heartbeat {
                    claimed_user: UserId::new("me@x"),
                    audio: true,
                    video: false,
                    screen: false,
                    speaking: true,
                },
            }
        );
        assert!(matches!(
            classify(&wrap(PacketType::MEDIA, "bob@x", 0, media), None),
            Classified::Ignored(_)
        ));
    }

    #[test]
    fn only_our_rtt_echoes_are_reported() {
        let probe = MediaPacket {
            media_type: MediaType::RTT.into(),
            timestamp: 1234.5,
            ..Default::default()
        }
        .write_to_bytes()
        .expect("probe encodes");
        assert_eq!(
            classify(
                &wrap(PacketType::MEDIA, "me@x", 0, probe.clone()),
                Some("me@x")
            ),
            Classified::RttEcho { sent_ms: 1234.5 }
        );
        assert!(matches!(
            classify(
                &wrap(PacketType::MEDIA, "other@x", 0, probe.clone()),
                Some("me@x")
            ),
            Classified::Ignored(_)
        ));
        assert!(matches!(
            classify(&wrap(PacketType::MEDIA, "me@x", 0, probe), None),
            Classified::Ignored(_)
        ));
    }

    #[test]
    fn key_packets_say_who_encrypts_and_nothing_else() {
        for packet_type in [PacketType::RSA_PUB_KEY, PacketType::AES_KEY] {
            assert_eq!(
                classify(&wrap(packet_type, "bob@x", 9, vec![1, 2, 3]), None),
                Classified::Control {
                    origin: Origin::FromParticipant(SessionId(9)),
                    message: RelayMessage::PayloadKeyExchange,
                }
            );
            assert!(matches!(
                classify(&wrap(packet_type, "bob@x", 0, vec![1, 2, 3]), None),
                Classified::Ignored(_)
            ));
        }
    }

    #[test]
    fn unparseable_media_is_unreadable_from_its_sender() {
        let opaque = wrap(PacketType::MEDIA, "bob@x", 9, vec![0xff; 17]);
        assert_eq!(
            classify(&opaque, None),
            Classified::Unreadable {
                session: SessionId(9)
            }
        );
        let sessionless = wrap(PacketType::MEDIA, "bob@x", 0, vec![0xff; 17]);
        assert!(matches!(
            classify(&sessionless, None),
            Classified::Ignored(_)
        ));
    }

    #[test]
    fn garbage_is_ignored() {
        let packet = wrap(PacketType::MEETING, "bob@x", 9, vec![0xff; 17]);
        assert!(matches!(classify(&packet, None), Classified::Ignored(_)));
        let mut unknown = wrap(PacketType::MEDIA, "bob@x", 9, vec![]);
        unknown.packet_type = protobuf::EnumOrUnknown::from_i32(99);
        assert!(matches!(classify(&unknown, None), Classified::Ignored(_)));
        let unknown_media = MediaPacket {
            media_type: protobuf::EnumOrUnknown::from_i32(77),
            ..Default::default()
        }
        .write_to_bytes()
        .expect("media encodes");
        assert!(matches!(
            classify(&wrap(PacketType::MEDIA, "bob@x", 9, unknown_media), None),
            Classified::Ignored(_)
        ));
        for packet_type in [
            PacketType::HEALTH,
            PacketType::CONNECTION,
            PacketType::PACKET_TYPE_UNKNOWN,
        ] {
            assert!(matches!(
                classify(&wrap(packet_type, "bob@x", 9, vec![1, 2, 3]), None),
                Classified::Ignored(_)
            ));
        }
    }
}
