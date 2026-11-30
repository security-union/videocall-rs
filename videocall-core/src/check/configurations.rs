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

//! The exploration configurations, one per concern. Each is small enough to
//! explore exhaustively in seconds; together they cover the client.

use super::environment::{Actor, Budgets, Cast};
use super::Scenario;
use crate::model::{Candidate, Config, RelayIndex, SessionId, TransportKind, UserId, WaitingEntry};
use correcto_core::Options;

/// Our user id in every configuration.
pub const ME: &str = "me@example.com";

fn actor(
    nickname: &str,
    session: u64,
    user: &str,
    relay_name: Option<&str>,
    api_name: Option<&str>,
) -> Actor {
    Actor {
        nickname: nickname.to_string(),
        session: SessionId(session),
        user: UserId::new(user),
        relay_name: relay_name.map(str::to_string),
        api_name: api_name.map(str::to_string),
    }
}

/// Alice (named by the relay), Bob (named only by meeting-api), Mallory
/// (forges packets) and our own user on a phone, a peer like the others.
pub fn full_cast() -> Cast {
    Cast {
        me: UserId::new(ME),
        honest: vec![
            actor(
                "alice",
                21,
                "alice@example.com",
                Some("Alice"),
                Some("Alice A."),
            ),
            actor("bob", 22, "bob@example.com", None, Some("Bob B.")),
        ],
        other_device: Some(actor("our phone", 30, ME, Some("Me (phone)"), None)),
        forger: Some(actor(
            "mallory",
            66,
            "mallory@example.com",
            Some("Mallory"),
            None,
        )),
        rtt_values: vec![20],
        hosting: false,
        waiting: Vec::new(),
        token_lifetime_ms: None,
    }
}

/// Nobody else: for configurations about our own connection.
pub fn empty_cast() -> Cast {
    Cast {
        me: UserId::new(ME),
        honest: Vec::new(),
        other_device: None,
        forger: None,
        rtt_values: vec![20],
        hosting: false,
        waiting: Vec::new(),
        token_lifetime_ms: None,
    }
}

/// One relay, no devices. A lone candidate is elected when it opens, so
/// its deadline only ends an attempt that never opened: no extensions
/// here (they multiply every interleaving); the election configurations
/// keep the browser's.
fn config_without_devices() -> Config {
    let mut config = Config {
        microphone_available: false,
        camera_available: false,
        ..Config::single_relay()
    };
    config.reelection.max_election_extensions = 0;
    config
}

fn options() -> Options {
    Options {
        max_depth: 400,
        max_worlds: 3_000_000,
    }
}

/// Spent while scripting a prelude.
fn prelude_budgets() -> Budgets {
    Budgets {
        joins: 1,
        token_answers: 1,
        relay_joins: 4,
        heartbeats: 4,
        visibility_changes: 2,
        microphone_toggles: 2,
        camera_toggles: 2,
        ..Budgets::default()
    }
}

fn steps(labels: &[&str]) -> Vec<String> {
    labels.iter().map(|label| label.to_string()).collect()
}

/// Join, admitted: waiting for the first token.
const ADMITTED: &[&str] = &["user joins", "meeting-api Join answers Join(Admitted"];

/// Admitted, then the single relay connects and assigns session 100.
const CONNECTED: &[&str] = &[
    "user joins",
    "meeting-api Join answers Join(Admitted",
    "meeting-api FetchToken { request: 1 } answers Token { request: 1, outcome: Ok {",
    "connection #0 opens",
    "relay assigns session 100 on #0",
];

/// Joining, the waiting room, polls, transient failures, every refusal, and
/// leave; the camera turned on while waiting.
pub fn join_and_admission() -> Scenario {
    Scenario {
        name: "join and admission",
        config: Config {
            camera_available: true,
            ..config_without_devices()
        },
        cast: empty_cast(),
        prelude_budgets: Budgets::default(),
        prelude: Vec::new(),
        budgets: Budgets {
            joins: 1,
            leaves: 1,
            waits: 2,
            join_transients: 1,
            join_errors: true,
            camera_toggles: 1,
            ..Budgets::default()
        },
        options: options(),
    }
}

/// One relay, one transport: token, open, connect, lose it, back off,
/// reconnect, fatal ends, late timers and late transport events, leave.
/// Room tokens live 60 s, as on the dev stack: shorter than the longest
/// reuse window.
pub fn single_relay_connect() -> Scenario {
    let mut cast = empty_cast();
    cast.token_lifetime_ms = Some(60_000);
    Scenario {
        name: "single relay connect, reconnect, leave",
        config: config_without_devices(),
        cast,
        prelude_budgets: prelude_budgets(),
        prelude: steps(ADMITTED),
        budgets: Budgets {
            leaves: 1,
            token_answers: 3,
            token_transients: 1,
            token_fatal: true,
            link_drops: 2,
            fatal_link_failures: 1,
            backoff_fires: 2,
            rtt_probe_fires: 1,
            heartbeat_fires: 1,
            relay_meeting_ended: 1,
            late_fires: 1,
            late_transport: 1,
            ..Budgets::default()
        },
        options: options(),
    }
}

fn candidate(relay: u8, transport: TransportKind) -> Candidate {
    Candidate {
        relay: RelayIndex(relay),
        transport,
    }
}

fn wt(relay: u8) -> Candidate {
    candidate(relay, TransportKind::WebTransport)
}

fn ws(relay: u8) -> Candidate {
    candidate(relay, TransportKind::WebSocket)
}

fn config_with(candidates: Vec<Candidate>) -> Config {
    let mut config = Config {
        candidates,
        ..config_without_devices()
    };
    config.reelection.max_election_extensions = 1;
    config
}

fn two_relay_config() -> Config {
    let mut config = config_with(vec![wt(0), ws(1)]);
    config.reelection.consecutive_samples = 1;
    config.reelection.min_samples = 1;
    config
}

fn two_relay_cast() -> Cast {
    let mut cast = empty_cast();
    cast.rtt_values = vec![20, 200];
    cast
}

/// Two relays (WebTransport and WebSocket), first election: by RTT
/// preferring WebTransport, losers closed, a candidate failing, the
/// deadline, and a 200 ms sample degrading whichever was elected. An
/// attempt that fails waits out its backoff here; the attempt after it is
/// [`two_relay_election_retry`]'s: explored together they made 271k
/// worlds, against 58k and 22k apart.
pub fn two_relay_election() -> Scenario {
    Scenario {
        name: "two-relay election",
        config: two_relay_config(),
        cast: two_relay_cast(),
        prelude_budgets: prelude_budgets(),
        prelude: steps(ADMITTED),
        budgets: Budgets {
            leaves: 1,
            token_answers: 2,
            link_drops: 1,
            rtt_samples: 3,
            ..Budgets::default()
        },
        options: options(),
    }
}

/// [`two_relay_election`] with its backoff fired once: a failed election
/// (a candidate lost, or no sample by the deadline) is followed by a second
/// attempt and election. The network reports one RTT value: between these
/// two candidates the transport decides an election before RTT does, so a
/// second value only matters for re-election, which
/// [`two_relay_election`] and [`two_relay_reelection`] explore.
pub fn two_relay_election_retry() -> Scenario {
    let mut scenario = two_relay_election();
    scenario.name = "two-relay election, retried";
    scenario.cast.rtt_values = vec![20];
    scenario.budgets.backoff_fires = 1;
    scenario
}

/// Two relays, connected on WebTransport at 20 ms: re-election on degraded
/// RTT with the old connection kept until the new one is elected, the old
/// connection lost mid re-election, and our sibling or old session coming
/// back at us.
pub fn two_relay_reelection() -> Scenario {
    let mut prelude = steps(ADMITTED);
    prelude.extend(steps(&[
        "meeting-api FetchToken { request: 1 } answers Token { request: 1, outcome: Ok {",
        "connection #0 opens",
        "connection #1 opens",
        "rtt on #0 = 20 ms",
        "rtt on #1 = 20 ms",
        "relay assigns session 100 on #0",
        "timer Election",
    ]));
    Scenario {
        name: "two-relay re-election",
        config: two_relay_config(),
        cast: two_relay_cast(),
        prelude_budgets: Budgets {
            rtt_samples: 2,
            ..prelude_budgets()
        },
        prelude,
        budgets: Budgets {
            leaves: 1,
            token_answers: 1,
            link_drops: 1,
            rtt_samples: 3,
            own_session_echoes: 1,
            backoff_fires: 1,
            ..Budgets::default()
        },
        options: options(),
    }
}

/// Two relays, each over WebTransport and WebSocket: four candidates
/// opened in parallel, with their own sessions, a loss, and the deadline.
pub fn two_relays_two_transports() -> Scenario {
    let mut config = config_with(vec![wt(0), ws(0), wt(1), ws(1)]);
    config.reelection.min_samples = 1;
    config.reelection.max_election_extensions = 1;
    Scenario {
        name: "two relays over two transports",
        config,
        cast: two_relay_cast(),
        prelude_budgets: prelude_budgets(),
        prelude: steps(ADMITTED),
        budgets: Budgets {
            leaves: 1,
            token_answers: 1,
            rtt_samples: 2,
            link_drops: 1,
            ..Budgets::default()
        },
        options: options(),
    }
}

/// UDP blocked: the relay's WebTransport candidate never opens, its
/// WebSocket one does and wins once it has samples (or after the
/// extensions without them); a drop and a reconnect around it.
pub fn udp_blocked() -> Scenario {
    let mut cast = empty_cast();
    cast.rtt_values = vec![30];
    Scenario {
        name: "UDP blocked: WebSocket fallback",
        config: {
            let mut config = config_with(vec![wt(0), ws(0)]);
            config.reelection.max_election_extensions = 2;
            config
        },
        cast,
        prelude_budgets: prelude_budgets(),
        prelude: steps(ADMITTED),
        budgets: Budgets {
            leaves: 1,
            token_answers: 1,
            rtt_samples: 3,
            link_drops: 1,
            backoff_fires: 1,
            udp_blocked: true,
            ..Budgets::default()
        },
        options: options(),
    }
}

/// Two candidates on two relays, each of which may fail fatally (a TLS
/// setup error, a relay's 403): the other carries the call, the dead one
/// is never tried again, and only both failing ends the call.
pub fn fatal_candidate() -> Scenario {
    let mut config = config_with(vec![wt(0), ws(1)]);
    config.reelection.min_samples = 1;
    Scenario {
        name: "one candidate fails fatally",
        config,
        cast: empty_cast(),
        prelude_budgets: prelude_budgets(),
        prelude: steps(ADMITTED),
        budgets: Budgets {
            leaves: 1,
            token_answers: 1,
            fatal_link_failures: 2,
            rtt_samples: 2,
            link_drops: 1,
            backoff_fires: 2,
            ..Budgets::default()
        },
        options: options(),
    }
}

/// Connected on one relay: the link drops and the call reconnects with
/// the held token (no meeting-api call); a relay refuses it as expired
/// (401) and the next attempt fetches a new one; the reuse window ends.
pub fn token_reuse_and_expiry() -> Scenario {
    Scenario {
        name: "token reuse, expiry and 401",
        config: config_without_devices(),
        cast: empty_cast(),
        prelude_budgets: prelude_budgets(),
        prelude: steps(CONNECTED),
        budgets: Budgets {
            leaves: 1,
            link_drops: 2,
            token_expiries: 1,
            token_window_ends: 1,
            token_answers: 1,
            backoff_fires: 3,
            ..Budgets::default()
        },
        options: options(),
    }
}

/// Admitted, one relay that never opens: three attempts in a row with
/// nothing open end the call as unreachable (the browser gives up after
/// ten; three here keeps it small), with the drawn backoff in between.
pub fn unreachable_relay() -> Scenario {
    let mut config = config_without_devices();
    config.limits.max_unreachable_attempts = 3;
    Scenario {
        name: "unreachable relay gives up",
        config,
        cast: empty_cast(),
        prelude_budgets: prelude_budgets(),
        prelude: steps(ADMITTED),
        budgets: Budgets {
            leaves: 1,
            token_answers: 1,
            link_drops: 3,
            backoff_fires: 3,
            ..Budgets::default()
        },
        options: options(),
    }
}

/// Admitted, two relays whose candidates open but never answer an RTT
/// probe: every attempt opens something and elects nothing, so the call
/// must still give up as unreachable (two attempts here; the browser's
/// ten). Nothing else happens, so every world that cannot move on must
/// have ended.
pub fn opens_but_never_answers() -> Scenario {
    let mut config = config_with(vec![wt(0), ws(1)]);
    config.reelection.max_election_extensions = 0;
    config.limits.max_unreachable_attempts = 2;
    Scenario {
        name: "candidates open but never answer",
        config,
        cast: empty_cast(),
        prelude_budgets: prelude_budgets(),
        prelude: steps(ADMITTED),
        budgets: Budgets {
            token_answers: 1,
            backoff_fires: 2,
            ..Budgets::default()
        },
        options: options(),
    }
}

/// Connected, with Alice, Bob and our phone, one seat in the roster:
/// joins and leaves from the relay, our user on the phone as an ordinary
/// peer, our own session announced back to us, unverified peers from
/// heartbeats and media, liveness windows, names from meeting-api.
pub fn roster_lifecycle() -> Scenario {
    let mut config = config_without_devices();
    config.limits.max_peers = 1;
    let mut cast = full_cast();
    cast.forger = None;
    Scenario {
        name: "roster lifecycle and identity",
        config,
        cast,
        prelude_budgets: prelude_budgets(),
        prelude: steps(CONNECTED),
        budgets: Budgets {
            leaves: 1,
            relay_joins: 2,
            relay_lefts: 1,
            heartbeats: 1,
            media_seen: 1,
            liveness_fires: 4,
            own_session_echoes: 1,
            ..Budgets::default()
        },
        options: options(),
    }
}

/// Connected, Alice announced, our phone and Mallory around: three forged
/// packets of every kind (meeting events, session assignment, identity
/// claims, heartbeats under our user id, keyframe requests),
/// mixed with honest relay announcements.
pub fn forgery() -> Scenario {
    let mut prelude = steps(CONNECTED);
    prelude.push("relay on #0: alice joined".to_string());
    let mut cast = full_cast();
    cast.honest.truncate(1);
    Scenario {
        name: "forgery",
        config: config_without_devices(),
        cast,
        prelude_budgets: prelude_budgets(),
        prelude,
        budgets: Budgets {
            leaves: 1,
            relay_joins: 2,
            relay_lefts: 1,
            heartbeats: 1,
            forgeries: 3,
            ..Budgets::default()
        },
        options: options(),
    }
}

/// Connected with Alice and Bob on camera and both visible, one decoder:
/// visibility changes, camera flips, decoder reports, keyframe requests and
/// their cooldown, a peer leaving.
pub fn video_slots() -> Scenario {
    let mut config = config_without_devices();
    config.limits.max_decoders = 1;
    let mut cast = full_cast();
    cast.forger = None;
    cast.other_device = None;
    let mut prelude = steps(CONNECTED);
    prelude.extend(steps(&[
        "relay on #0: alice joined",
        "alice heartbeats on #0 with camera on",
        "relay on #0: bob joined",
        "bob heartbeats on #0 with camera on",
        "user shows everyone",
    ]));
    Scenario {
        name: "video slots and decoder budget",
        config,
        cast,
        prelude_budgets: prelude_budgets(),
        prelude,
        budgets: Budgets {
            leaves: 1,
            visibility_changes: 2,
            decoder_reports: 3,
            heartbeats: 1,
            relay_lefts: 1,
            ..Budgets::default()
        },
        options: options(),
    }
}

/// Connected with microphone and camera configured: toggles, capture
/// starting, failing and stopping, immediate and keepalive heartbeats, and a
/// link loss and reconnect in the middle of it.
pub fn local_media_and_heartbeat() -> Scenario {
    Scenario {
        name: "local media and heartbeat",
        config: Config::single_relay(),
        cast: empty_cast(),
        prelude_budgets: prelude_budgets(),
        prelude: steps(CONNECTED),
        budgets: Budgets {
            leaves: 1,
            microphone_toggles: 2,
            camera_toggles: 1,
            capture_failures: 1,
            heartbeat_fires: 1,
            link_drops: 1,
            token_answers: 1,
            backoff_fires: 1,
            ..Budgets::default()
        },
        options: options(),
    }
}

/// Connected with the camera on: keyframe requests for us and (forged) for
/// someone else, their cooldown, the camera going off in between. The
/// encoder's bitrate is not the model's (the driver's rate control sets it),
/// so there is nothing else of the encoder's to explore.
pub fn camera_keyframe_requests() -> Scenario {
    let mut cast = full_cast();
    cast.other_device = None;
    cast.honest.truncate(1);
    let mut prelude = steps(CONNECTED);
    prelude.extend(steps(&[
        "user toggles the camera",
        "Camera starts",
        "Camera reports Started",
    ]));
    Scenario {
        name: "camera keyframe requests",
        config: Config::single_relay(),
        cast,
        prelude_budgets: prelude_budgets(),
        prelude,
        budgets: Budgets {
            leaves: 1,
            camera_toggles: 1,
            keyframe_requests: 2,
            forgeries: 1,
            ..Budgets::default()
        },
        options: options(),
    }
}

/// Connected with the microphone on: its reports (`Started`, a failure)
/// reach the core late, after the user has turned it off and on again, so
/// a report about an older start meets a newer one.
pub fn capture_reports_race_the_user() -> Scenario {
    let mut prelude = steps(CONNECTED);
    prelude.extend(steps(&[
        "user toggles the microphone",
        "Microphone starts",
        "Microphone reports Started",
    ]));
    Scenario {
        name: "capture reports race the user",
        config: Config {
            camera_available: false,
            ..Config::single_relay()
        },
        cast: empty_cast(),
        prelude_budgets: prelude_budgets(),
        prelude,
        budgets: Budgets {
            leaves: 1,
            microphone_toggles: 3,
            capture_failures: 1,
            ..Budgets::default()
        },
        options: options(),
    }
}

/// Connected with the microphone on and no camera configured at launch:
/// the user picks other devices (the microphone while it runs, a camera
/// although none was configured) and toggles them, while every capture
/// report, the old device's included, reaches the core late.
pub fn device_switches_race_capture_reports() -> Scenario {
    let mut prelude = steps(CONNECTED);
    prelude.extend(steps(&[
        "user toggles the microphone",
        "Microphone starts",
        "Microphone reports Started",
    ]));
    Scenario {
        name: "device switches race capture reports",
        config: Config {
            camera_available: false,
            ..Config::single_relay()
        },
        cast: empty_cast(),
        prelude_budgets: prelude_budgets(),
        prelude,
        budgets: Budgets {
            leaves: 1,
            microphone_toggles: 2,
            camera_toggles: 1,
            device_switches: 3,
            capture_failures: 1,
            ..Budgets::default()
        },
        options: options(),
    }
}

/// Connected on one relay that answers RTT probes, then goes silent: the
/// watchdog is armed by the first echo, fed by the next, and its firing
/// reconnects. A link drop and a late fire race it.
pub fn dead_relay_watchdog() -> Scenario {
    Scenario {
        name: "dead relay watchdog",
        config: config_without_devices(),
        cast: empty_cast(),
        prelude_budgets: prelude_budgets(),
        prelude: steps(CONNECTED),
        budgets: Budgets {
            leaves: 1,
            rtt_samples: 2,
            watchdog_fires: 1,
            token_answers: 1,
            link_drops: 1,
            late_fires: 1,
            backoff_fires: 1,
            ..Budgets::default()
        },
        options: options(),
    }
}

/// Admitted, connection #0 open: the relay refuses the session in its own
/// words, or assigns it and later ends the meeting in its own words.
pub fn relay_endings() -> Scenario {
    let mut prelude = steps(ADMITTED);
    prelude.extend(steps(&[
        "meeting-api FetchToken { request: 1 } answers Token { request: 1, outcome: Ok {",
        "connection #0 opens",
    ]));
    Scenario {
        name: "relay endings",
        config: config_without_devices(),
        cast: empty_cast(),
        prelude_budgets: prelude_budgets(),
        prelude,
        budgets: Budgets {
            leaves: 1,
            relay_rejections: 1,
            relay_meeting_ended: 1,
            ..Budgets::default()
        },
        options: options(),
    }
}

/// Connected, Alice announced and shown, nothing heard from her yet: her
/// audio and video arrive before her first heartbeat, then the heartbeat
/// decides.
pub fn media_before_heartbeat() -> Scenario {
    let mut cast = full_cast();
    cast.honest.truncate(1);
    cast.forger = None;
    cast.other_device = None;
    let mut prelude = steps(CONNECTED);
    prelude.extend(steps(&["relay on #0: alice joined", "user shows everyone"]));
    Scenario {
        name: "media before the first heartbeat",
        config: config_without_devices(),
        cast,
        prelude_budgets: prelude_budgets(),
        prelude,
        budgets: Budgets {
            leaves: 1,
            media_seen: 2,
            heartbeats: 1,
            ..Budgets::default()
        },
        options: options(),
    }
}

/// Connected with Alice and Bob on camera, both shown, one decoder: the link
/// drops and the call reconnects with its voices and decoder, and our old
/// session may come back at us.
pub fn reconnect_with_peers() -> Scenario {
    let mut scenario = video_slots();
    scenario.name = "reconnect with peers";
    scenario.budgets = Budgets {
        leaves: 1,
        link_drops: 1,
        token_answers: 1,
        visibility_changes: 1,
        own_session_echoes: 1,
        backoff_fires: 1,
        ..Budgets::default()
    };
    scenario
}

/// Alice and Bob on camera, both shown, two decoders, nobody sharing yet.
fn two_cameras_shown(max_decoders: u8) -> (Config, Cast, Vec<String>) {
    let mut config = config_without_devices();
    config.limits.max_decoders = max_decoders;
    let mut cast = full_cast();
    cast.forger = None;
    cast.other_device = None;
    let mut prelude = steps(CONNECTED);
    prelude.extend(steps(&[
        "relay on #0: alice joined",
        "alice heartbeats on #0 with camera on",
        "relay on #0: bob joined",
        "bob heartbeats on #0 with camera on",
        "user shows everyone",
    ]));
    (config, cast, prelude)
}

/// Connected with Alice and Bob on camera and shown, two decoders: shares
/// start and stop, the user moves the stage (also to someone not sharing),
/// the share's decoder reports and asks for keyframes (named for the
/// screen, with their own cooldown), and the sharer leaves mid-share. The
/// share on stage takes a decoder before any camera, so a camera pauses.
pub fn screen_share() -> Scenario {
    let (config, cast, prelude) = two_cameras_shown(2);
    Scenario {
        name: "screen share start, stop and stage",
        config,
        cast,
        prelude_budgets: prelude_budgets(),
        prelude,
        budgets: Budgets {
            leaves: 1,
            share_flips: 2,
            stage_changes: 2,
            decoder_reports: 2,
            relay_lefts: 1,
            ..Budgets::default()
        },
        options: options(),
    }
}

/// Alice shares, her share on stage and decoding beside one camera: the
/// link drops and the call reconnects mid-share, the share stops or Alice
/// leaves around it, and her decoder reports late.
pub fn screen_share_reconnect() -> Scenario {
    let (config, cast, mut prelude) = two_cameras_shown(2);
    prelude.extend(steps(&[
        "alice heartbeats on #0 with screen share on",
        "user puts s21's share on stage",
    ]));
    Scenario {
        name: "screen share across a reconnect",
        config,
        cast,
        prelude_budgets: Budgets {
            share_flips: 1,
            stage_changes: 1,
            ..prelude_budgets()
        },
        prelude,
        budgets: Budgets {
            leaves: 1,
            link_drops: 1,
            token_answers: 1,
            backoff_fires: 1,
            share_flips: 1,
            decoder_reports: 2,
            relay_lefts: 1,
            ..Budgets::default()
        },
        options: options(),
    }
}

fn waiting(user: &str, name: &str) -> WaitingEntry {
    WaitingEntry {
        user_id: UserId::new(user),
        display_name: name.to_string(),
    }
}

/// We host; Dave and Erin wait.
fn host_cast() -> Cast {
    Cast {
        hosting: true,
        waiting: vec![
            waiting("dave@example.com", "Dave"),
            waiting("erin@example.com", "Erin"),
        ],
        ..empty_cast()
    }
}

/// Connected as host with the first waiting list in: Dave and Erin wait.
const HOSTING: &[&str] = &[
    "user joins",
    "meeting-api Join answers Join(Admitted",
    "meeting-api ListWaiting answers Waiting(Listed",
    "meeting-api FetchToken { request: 1 } answers Token { request: 1, outcome: Ok {",
    "connection #0 opens",
    "relay assigns session 100 on #0",
];

/// Connected as host, Dave and Erin waiting: the user admits, rejects,
/// admits everyone, toggles the waiting room and ends the meeting, pressing
/// twice; a list (asked for on a push) races the actions; a call fails on the
/// network or is refused as an older server refuses a device; meeting-api
/// stops counting us as host; the link drops mid-action and reconnects.
pub fn host_waiting_room() -> Scenario {
    Scenario {
        name: "host controls and the waiting room",
        config: config_without_devices(),
        cast: host_cast(),
        prelude_budgets: prelude_budgets(),
        prelude: steps(HOSTING),
        budgets: Budgets {
            leaves: 1,
            host_commands: 2,
            waiting_pushes: 1,
            host_transients: 1,
            host_unsupported: 1,
            host_revoked: true,
            link_drops: 1,
            token_answers: 1,
            backoff_fires: 1,
            ..Budgets::default()
        },
        options: options(),
    }
}

/// Connected as a guest: host keys only say we are not the host, and a
/// waiting-room push (or a forged one) lists nothing.
pub fn host_keys_as_guest() -> Scenario {
    Scenario {
        name: "host keys as a guest",
        config: config_without_devices(),
        cast: Cast {
            waiting: vec![waiting("dave@example.com", "Dave")],
            ..empty_cast()
        },
        prelude_budgets: prelude_budgets(),
        prelude: steps(CONNECTED),
        budgets: Budgets {
            leaves: 1,
            host_commands: 2,
            waiting_pushes: 1,
            ..Budgets::default()
        },
        options: options(),
    }
}

/// Connected with Alice and Bob on camera, both shown, one decoder (Alice
/// has it, Bob is paused): Alice, or Bob, turns out to use the browser's
/// payload encryption (a key packet, then encrypted media, the next key
/// packet), liveness windows pass with and without her unreadable media,
/// a decoder reports, and she leaves and comes back. A participant's
/// heartbeat is [`payload_encryption_heartbeat`]'s: explored together with
/// the decoder report they made 268k worlds, against 30k and 27k apart.
pub fn payload_encryption() -> Scenario {
    let mut scenario = video_slots();
    scenario.name = "payload encryption we cannot read";
    scenario.budgets = Budgets {
        leaves: 1,
        key_exchanges: 2,
        unreadable_media: 1,
        liveness_fires: 3,
        decoder_reports: 1,
        relay_lefts: 1,
        relay_joins: 1,
        ..Budgets::default()
    };
    scenario
}

/// [`payload_encryption`] with a participant's heartbeat in place of the
/// decoder report: a readable heartbeat from Alice after her key packet
/// (encryption turned off mid-call: she stays marked), or Bob's camera
/// going off or on while she is marked (the decoder it frees is not hers).
/// A decoder report racing a camera flip is [`video_slots`]' to explore.
pub fn payload_encryption_heartbeat() -> Scenario {
    let mut scenario = payload_encryption();
    scenario.name = "payload encryption we cannot read, with a heartbeat";
    scenario.budgets.decoder_reports = 0;
    scenario.budgets.heartbeats = 1;
    scenario
}

/// Every configuration the fixed client must pass.
pub fn all() -> Vec<Scenario> {
    vec![
        join_and_admission(),
        single_relay_connect(),
        two_relay_election(),
        two_relay_election_retry(),
        two_relay_reelection(),
        two_relays_two_transports(),
        udp_blocked(),
        fatal_candidate(),
        token_reuse_and_expiry(),
        unreachable_relay(),
        opens_but_never_answers(),
        roster_lifecycle(),
        forgery(),
        video_slots(),
        local_media_and_heartbeat(),
        camera_keyframe_requests(),
        capture_reports_race_the_user(),
        device_switches_race_capture_reports(),
        dead_relay_watchdog(),
        relay_endings(),
        media_before_heartbeat(),
        reconnect_with_peers(),
        screen_share(),
        screen_share_reconnect(),
        host_waiting_room(),
        host_keys_as_guest(),
        payload_encryption(),
        payload_encryption_heartbeat(),
    ]
}
