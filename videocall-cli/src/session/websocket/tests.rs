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

//! The outbox's drop order, then the WebSocket link against an in-process
//! tungstenite server playing the relay's `/lobby`.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};
use tokio_tungstenite::tungstenite::http;
use videocall_core::model::{Candidate, RelayIndex, TransportKind};
use videocall_types::protos::media_packet::media_packet::MediaType;
use videocall_types::protos::media_packet::MediaPacket;

use super::*;
use crate::driver::{queue, Input};
use crate::producers::EncodedVideo;
use crate::relays::Relays;
use crate::session::{self, inbound_queue, mono_ms, InboundRx, Link};

const ME: &str = "me@example.com";
const ID: ConnectionId = ConnectionId(7);

// ---- the outbox ----------------------------------------------------------

fn bytes(tag: u8, len: usize) -> Vec<u8> {
    let mut out = vec![tag; len.max(1)];
    out[0] = tag;
    out
}

fn drain(outbox: &mut Outbox) -> Vec<(Class, u8)> {
    std::iter::from_fn(|| outbox.pop())
        .map(|(class, bytes)| (class, bytes[0]))
        .collect()
}

#[test]
fn the_writer_order_is_control_probes_audio_video() {
    let mut outbox = Outbox::new(WRITE_BUDGET);
    outbox.push_video(bytes(1, 10), true);
    outbox.push_audio(bytes(2, 10));
    outbox.push_probe(bytes(3, 10));
    outbox.push_control(bytes(4, 10)).expect("room");
    assert_eq!(
        drain(&mut outbox),
        vec![
            (Class::Control, 4),
            (Class::Probe, 3),
            (Class::Audio, 2),
            (Class::Video, 1)
        ]
    );
    assert_eq!(outbox.media_bytes(), 0);
}

#[test]
fn over_budget_the_oldest_video_goes_first_with_its_group() {
    let mut outbox = Outbox::new(100);
    assert!(!outbox.push_video(bytes(1, 30), true).need_keyframe);
    outbox.push_video(bytes(2, 30), false);
    outbox.push_video(bytes(3, 30), true);
    outbox.push_audio(bytes(9, 5));
    // 95 held; 30 more drops keyframe 1 and delta 2 (it needs 1), not 3.
    let pushed = outbox.push_video(bytes(4, 30), false);
    assert!(pushed.need_keyframe, "the stream has a hole");
    assert_eq!(outbox.dropped_video, 2);
    assert_eq!(outbox.dropped_audio, 0, "video goes before audio");
    assert_eq!(
        drain(&mut outbox),
        vec![(Class::Audio, 9), (Class::Video, 3), (Class::Video, 4)]
    );
}

#[test]
fn after_a_drop_deltas_are_skipped_until_a_keyframe() {
    let mut outbox = Outbox::new(50);
    outbox.push_video(bytes(1, 40), false);
    // Drops 1; nothing left, so the stream waits for a keyframe, and 2
    // (a delta on 1) goes too.
    assert!(outbox.push_video(bytes(2, 40), false).need_keyframe);
    assert_eq!(drain(&mut outbox), Vec::new(), "2 needs 1");
    outbox.push_video(bytes(3, 40), false);
    let _ = outbox.push_video(bytes(4, 40), false);
    assert_eq!(drain(&mut outbox), Vec::new(), "deltas after the hole");
    outbox.push_video(bytes(5, 40), true);
    outbox.push_video(bytes(6, 5), false);
    assert_eq!(
        drain(&mut outbox),
        vec![(Class::Video, 5), (Class::Video, 6)],
        "the keyframe restarts the stream"
    );
}

#[test]
fn audio_goes_only_when_no_video_is_left_and_control_never() {
    let mut outbox = Outbox::new(20);
    for tag in 0..10 {
        outbox.push_control(bytes(100 + tag, 50)).expect("room");
        outbox.push_probe(bytes(200 + tag, 50));
    }
    outbox.push_audio(bytes(1, 10));
    outbox.push_audio(bytes(2, 10));
    outbox.push_audio(bytes(3, 10));
    assert_eq!(outbox.dropped_audio, 1, "the oldest audio");
    let drained = drain(&mut outbox);
    assert_eq!(
        drained
            .iter()
            .filter(|(class, _)| *class == Class::Control)
            .count(),
        10
    );
    assert_eq!(
        drained
            .iter()
            .filter(|(class, _)| *class == Class::Probe)
            .count(),
        PROBE_LIMIT,
        "probes keep the newest few"
    );
    assert!(drained.ends_with(&[(Class::Audio, 2), (Class::Audio, 3)]));
}

fn report(owner: u64, stream: videocall_core::model::StreamKind, fps: f32) -> Vec<u8> {
    crate::driver::outbound::diagnostics(
        ME,
        videocall_core::model::SessionId(owner),
        stream,
        crate::driver::outbound::Reception { fps, kbps: 100.0 },
        None,
        0,
    )
}

/// Reports coalesce to the newest per stream; heartbeats and other
/// control are never dropped, and go first.
#[test]
fn diagnostics_keep_the_newest_per_stream_and_control_is_kept() {
    use videocall_core::model::StreamKind::{Camera, Screen};
    let mut outbox = Outbox::new(WRITE_BUDGET);
    for fps in [1.0, 2.0, 3.0] {
        outbox.push_control(report(5, Camera, fps)).expect("room");
    }
    outbox.push_control(report(5, Screen, 9.0)).expect("room");
    outbox.push_control(report(6, Camera, 4.0)).expect("room");
    let heartbeat = packets::heartbeat(ME, true, false, false, 0.0);
    outbox.push_control(heartbeat.clone()).expect("room");
    assert_eq!(outbox.replaced_diagnostics, 2);
    let drained: Vec<(Class, Vec<u8>)> = std::iter::from_fn(|| outbox.pop()).collect();
    assert_eq!(drained[0], (Class::Control, heartbeat), "control first");
    assert_eq!(
        drained[1..]
            .iter()
            .map(|(_, b)| b.clone())
            .collect::<Vec<_>>(),
        vec![
            report(5, Camera, 3.0),
            report(5, Screen, 9.0),
            report(6, Camera, 4.0)
        ],
        "the newest camera report, in first-queued order"
    );
}

/// Control that must go is never dropped; past the limit the link is
/// overloaded (the writer then closes it). Probes keep the newest few.
#[test]
fn a_control_backlog_past_the_limit_is_overload_and_probes_are_capped() {
    let mut outbox = Outbox::new(WRITE_BUDGET);
    for index in 0..CONTROL_LIMIT {
        let heartbeat = packets::heartbeat(ME, false, false, false, index as f64);
        assert_eq!(outbox.push_control(heartbeat), Ok(()));
    }
    let one_more = packets::heartbeat(ME, false, false, false, 0.0);
    assert_eq!(outbox.push_control(one_more), Err(Overloaded));
    // Reports still coalesce: they never count towards overload.
    assert_eq!(
        outbox.push_control(report(1, videocall_core::model::StreamKind::Camera, 1.0)),
        Ok(())
    );
    for tag in 0..20 {
        outbox.push_probe(bytes(tag, 4));
    }
    assert_eq!(outbox.dropped_probes, 20 - PROBE_LIMIT as u64);
    let probes: Vec<u8> = std::iter::from_fn(|| outbox.pop())
        .filter(|(class, _)| *class == Class::Probe)
        .map(|(_, bytes)| bytes[0])
        .collect();
    assert_eq!(probes, (20 - PROBE_LIMIT as u8..20).collect::<Vec<_>>());
}

#[test]
fn a_frame_larger_than_the_budget_still_goes_alone() {
    let mut outbox = Outbox::new(1_000);
    outbox.push_video(bytes(1, 500), true);
    outbox.push_video(bytes(2, 4_000), true);
    assert_eq!(drain(&mut outbox), vec![(Class::Video, 2)]);
}

// ---- an in-process relay -------------------------------------------------

/// How the fake relay behaves.
#[derive(Clone, Default)]
struct Relay {
    /// Answer the upgrade with this status instead of 101.
    refuse: Option<u16>,
    /// Send this many pings, one at a time, each only after the pong for
    /// the one before; hang up if a pong does not come within
    /// [`PONG_PATIENCE`]. Counted, not timed, so a loaded machine cannot
    /// make it flake.
    pings: Option<usize>,
    /// Do not read anything until this is notified.
    stall: Option<Arc<tokio::sync::Notify>>,
}

/// Generous: a pong is a reply on an idle loopback socket.
const PONG_PATIENCE: Duration = Duration::from_secs(10);

#[derive(Default)]
struct Seen {
    pongs: AtomicUsize,
    hung_up: AtomicBool,
    /// All the pings are answered.
    pinged: tokio::sync::Notify,
}

/// Binds a relay on localhost; returns its `ws://` URL and what it saw.
async fn relay(behaviour: Relay) -> (url::Url, Arc<Seen>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let seen = Arc::new(Seen::default());
    let seen_by_server = seen.clone();
    tokio::spawn(async move {
        let Ok((tcp, _)) = listener.accept().await else {
            return;
        };
        let refuse = behaviour.refuse;
        // The signature is tungstenite's handshake callback.
        #[allow(clippy::result_large_err)]
        let check = move |request: &Request, response: Response| {
            assert_eq!(request.uri().path(), "/lobby");
            assert!(request
                .uri()
                .query()
                .is_some_and(|query| query.starts_with("token=")));
            match refuse {
                Some(status) => {
                    let mut error = ErrorResponse::new(Some("no".into()));
                    *error.status_mut() = http::StatusCode::from_u16(status).expect("status");
                    Err(error)
                }
                None => Ok(response),
            }
        };
        let Ok(mut ws) = tokio_tungstenite::accept_hdr_async(tcp, check).await else {
            return;
        };
        if let Some(stall) = behaviour.stall {
            stall.notified().await;
        }
        if let Some(pings) = behaviour.pings {
            for _ in 0..pings {
                if ws.send(Message::Ping(Vec::new())).await.is_err() {
                    return;
                }
                let pong = tokio::time::timeout(PONG_PATIENCE, async {
                    loop {
                        match ws.next().await {
                            Some(Ok(Message::Pong(_))) => return true,
                            Some(Ok(_)) => {}
                            _ => return false,
                        }
                    }
                })
                .await;
                if pong != Ok(true) {
                    seen_by_server.hung_up.store(true, Ordering::SeqCst);
                    return;
                }
                seen_by_server.pongs.fetch_add(1, Ordering::SeqCst);
            }
            seen_by_server.pinged.notify_one();
        }
        loop {
            tokio::select! {
                message = ws.next() => match message {
                    // The relay echoes RTT probes; echo everything here.
                    Some(Ok(Message::Binary(data))) => {
                        if ws.send(Message::Binary(data)).await.is_err() {
                            return;
                        }
                    }
                    Some(Ok(_)) => {}
                    _ => return,
                },
            }
        }
    });
    let url = url::Url::parse(&format!("ws://127.0.0.1:{port}")).expect("url");
    (url, seen)
}

struct Client {
    link: Link,
    events: mpsc::Receiver<Input>,
    inbound: InboundRx,
    keyframes: Arc<AtomicUsize>,
}

fn connect(url: url::Url) -> Client {
    let (events, rx) = queue();
    let (inbound_tx, inbound) = inbound_queue();
    let keyframes = Arc::new(AtomicUsize::new(0));
    let asked = keyframes.clone();
    let link = session::open(
        ID,
        TransportKind::WebSocket,
        LinkConfig {
            relay_url: url,
            keyframe: Some(Arc::new(move || {
                asked.fetch_add(1, Ordering::SeqCst);
            })),
            user_id: ME.into(),
            insecure_skip_verify: false,
            keylog: false,
        },
        SecretString::from("a-room-token"),
        events,
        inbound_tx,
    );
    Client {
        link,
        events: rx,
        inbound,
        keyframes,
    }
}

async fn next_event(client: &mut Client) -> Option<Event> {
    loop {
        match tokio::time::timeout(Duration::from_secs(10), client.events.recv()).await {
            Ok(Some(Input::Event(event))) => return Some(event),
            Ok(Some(_)) => continue,
            _ => return None,
        }
    }
}

fn change(change: TransportChange) -> Option<Event> {
    Some(transport(ID, change))
}

fn video_packet(len: usize, key: bool) -> Vec<u8> {
    let media = MediaPacket {
        media_type: MediaType::VIDEO.into(),
        frame_type: if key { "key" } else { "delta" }.into(),
        data: vec![7; len],
        ..Default::default()
    };
    PacketWrapper {
        packet_type: PacketType::MEDIA.into(),
        user_id: b"me@example.com".to_vec(),
        data: media.write_to_bytes().expect("media"),
        ..Default::default()
    }
    .write_to_bytes()
    .expect("wrapper")
}

#[tokio::test]
async fn a_probe_is_echoed_and_timed_as_an_rtt_sample() {
    let (url, _) = relay(Relay::default()).await;
    let mut client = connect(url);
    assert_eq!(
        next_event(&mut client).await,
        change(TransportChange::Opened)
    );
    assert!(client
        .link
        .queues
        .send_datagram(packets::rtt_probe(ME, mono_ms())));
    match next_event(&mut client).await {
        Some(Event::RttSample { connection, rtt_ms }) => {
            assert_eq!(connection, ID);
            assert!(rtt_ms < 1_000, "{rtt_ms}");
        }
        other => panic!("no sample: {other:?}"),
    }
    let Client {
        link, mut events, ..
    } = client;
    link.closed().await;
    let closed = loop {
        match events.recv().await {
            Some(Input::Event(event)) => break Some(event),
            Some(_) => continue,
            None => break None,
        }
    };
    assert_eq!(closed, change(TransportChange::Closed));
}

#[tokio::test]
async fn a_near_four_megabyte_frame_goes_through() {
    let (url, _) = relay(Relay::default()).await;
    let mut client = connect(url);
    assert_eq!(
        next_event(&mut client).await,
        change(TransportChange::Opened)
    );
    let frame = video_packet(3_900_000, true);
    let sent = frame.len();
    assert!(sent < MAX_MESSAGE);
    client
        .link
        .queues
        .video
        .try_send(EncodedVideo {
            bytes: frame,
            key: true,
        })
        .expect("queued");
    let (connection, echoed) = tokio::time::timeout(Duration::from_secs(10), client.inbound.recv())
        .await
        .expect("echoed in time")
        .expect("a packet");
    assert_eq!(connection, ID);
    assert_eq!(echoed.write_to_bytes().expect("bytes").len(), sent);
    assert_eq!(
        client.keyframes.load(Ordering::SeqCst),
        0,
        "nothing dropped"
    );
}

#[tokio::test]
async fn the_upgrade_status_maps_onto_the_core_split() {
    for (status, expected) in [
        (401, TransportChange::TokenExpired),
        (403, TransportChange::Failed { fatal: true }),
        (500, TransportChange::Failed { fatal: false }),
    ] {
        let (url, _) = relay(Relay {
            refuse: Some(status),
            ..Relay::default()
        })
        .await;
        let mut client = connect(url);
        assert_eq!(next_event(&mut client).await, change(expected), "{status}");
    }
}

#[tokio::test]
async fn nothing_listening_is_a_failure_worth_retrying() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let port = listener.local_addr().expect("addr").port();
    drop(listener);
    let mut client = connect(url::Url::parse(&format!("ws://127.0.0.1:{port}")).expect("url"));
    assert_eq!(
        next_event(&mut client).await,
        change(TransportChange::Failed { fatal: false })
    );
}

/// The relay pings every 5 s and hangs up after 30 s without an answer.
/// Here it pings ten times, each after the last pong: real sockets do not
/// run on tokio's paused clock, so the test counts answers instead of
/// timing them, and the mechanism is the same.
#[tokio::test]
async fn an_idle_call_stays_up_on_pongs() {
    let (url, seen) = relay(Relay {
        pings: Some(10),
        ..Relay::default()
    })
    .await;
    let mut client = connect(url);
    assert_eq!(
        next_event(&mut client).await,
        change(TransportChange::Opened)
    );
    tokio::time::timeout(PONG_PATIENCE * 2, seen.pinged.notified())
        .await
        .expect("every ping answered");
    assert!(!seen.hung_up.load(Ordering::SeqCst), "the relay hung up");
    assert_eq!(seen.pongs.load(Ordering::SeqCst), 10);
    assert!(client.events.try_recv().is_err(), "no Closed while idle");
    // And it still carries traffic.
    client
        .link
        .queues
        .send_datagram(packets::rtt_probe(ME, mono_ms()));
    assert!(matches!(
        next_event(&mut client).await,
        Some(Event::RttSample { .. })
    ));
}

/// A relay that stops reading: the writer drops video (asking for a
/// keyframe), never control, and the link stays up.
#[tokio::test]
async fn a_slow_reader_costs_video_not_control() {
    // The relay reads again only when told, after everything is offered,
    // however long offering takes on this machine.
    let release = Arc::new(tokio::sync::Notify::new());
    let (url, _) = relay(Relay {
        stall: Some(release.clone()),
        ..Relay::default()
    })
    .await;
    let mut client = connect(url);
    assert_eq!(
        next_event(&mut client).await,
        change(TransportChange::Opened)
    );
    // Far more than the socket buffers, the tungstenite buffer and the
    // budget together hold while the relay is not reading.
    let mut offered = 0;
    for frame in 0..200 {
        let key = frame % 50 == 0;
        let video = EncodedVideo {
            bytes: video_packet(200_000, key),
            key,
        };
        if client.link.queues.video.try_send(video).is_ok() {
            offered += 1;
        }
        if frame % 10 == 0 {
            let heartbeat = packets::heartbeat(ME, false, true, false, f64::from(frame));
            assert!(client.link.queues.send_control(heartbeat));
        }
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    assert!(offered > 100, "the writer drained its queue: {offered}");
    assert!(
        client.keyframes.load(Ordering::SeqCst) > 0,
        "dropping video asks for a keyframe"
    );
    release.notify_one();
    // Every control packet arrives once the relay reads again.
    let mut control = 0;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    while control < 20 && tokio::time::Instant::now() < deadline {
        match tokio::time::timeout(Duration::from_secs(5), client.inbound.recv()).await {
            Ok(Some((_, packet))) if packet.data.len() < 1_000 => control += 1,
            Ok(Some(_)) => {}
            _ => break,
        }
    }
    assert_eq!(control, 20, "every heartbeat arrived");
    assert!(client.events.try_recv().is_err(), "the link stayed up");
}

/// UDP blocked: the WebTransport candidate never opens, the WebSocket one
/// does, through the transport actor exactly as the driver uses it.
#[tokio::test]
async fn websocket_opens_when_webtransport_cannot() {
    use crate::driver::transport::{TransportConfig, TransportHandle};
    let (ws_url, _) = relay(Relay::default()).await;
    // Nothing answers QUIC on this port.
    let socket = std::net::UdpSocket::bind("127.0.0.1:0").expect("udp");
    let dead = socket.local_addr().expect("addr").port();
    drop(socket);
    let wt_url = url::Url::parse(&format!("https://127.0.0.1:{dead}")).expect("url");
    let relays = Relays::parse(&[wt_url, ws_url]).expect("relays");
    let (events, mut rx) = queue();
    let (inbound, _inbound_rx) = inbound_queue();
    let actor = TransportHandle::spawn(
        TransportConfig {
            relays: relays.clone(),
            insecure_skip_verify: true,
            keylog: false,
            keyframe: None,
        },
        inbound,
        events,
    );
    actor.set_user(ME);
    actor.token(1, SecretString::from("a-room-token"));
    let [wt, ws] =
        [TransportKind::WebTransport, TransportKind::WebSocket].map(|transport| Candidate {
            relay: RelayIndex(0),
            transport,
        });
    assert_eq!(relays.candidates(), vec![wt, ws]);
    actor.open(
        ConnectionId(0),
        RelayIndex(0),
        TransportKind::WebTransport,
        1,
    );
    actor.open(ConnectionId(1), RelayIndex(0), TransportKind::WebSocket, 1);
    let mut opened = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < deadline {
        if let Ok(Some(Input::Event(Event::Transport {
            connection,
            change: TransportChange::Opened,
        }))) = tokio::time::timeout(Duration::from_millis(500), rx.recv()).await
        {
            opened.push(connection);
        }
    }
    assert_eq!(opened, vec![ConnectionId(1)], "only the WebSocket opened");
    actor.shutdown().await;
}
