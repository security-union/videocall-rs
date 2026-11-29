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

//! The `videocall-cli meeting join` terminal UI against a fake pipeline. No network.
//!
//! ```text
//! cargo run -p videocall-cli --example call_tui_demo -- --peers 6
//! cargo run -p videocall-cli --example call_tui_demo -- --peers 4 --reconnect-every 20
//! cargo run -p videocall-cli --example call_tui_demo -- --peers 12 --dump 80x24
//! ```
//!
//! The fake walks joining -> waiting room -> connecting -> connected, lets
//! peers trickle in, paints a moving test pattern per peer at whatever size the
//! UI asked for with `SetVisible`, rotates who is talking, flips one camera on
//! and off, has the first peer share a 16:10 screen for 15 s out of every 30
//! (painted at the size `SetStage` asked for), and honours SetMic, SetCam
//! and Leave. It writes the same slots
//! the real pipeline writes ([`CallScreen`]), so the screen cannot tell.

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use clap::Parser;
use ratatui::backend::TestBackend;
use ratatui::Terminal;
use tokio::sync::mpsc;
use videocall_cli::call::screen::{CallScreen, PeerMeters};
use videocall_cli::call::state::{FrameSlot, TileFrame, UiCommand};
use videocall_cli::call::tui::scene::{LabelCache, Scene};
use videocall_cli::call::tui::{self, app::App, color::Theme, TuiArgs, TuiOptions};
use videocall_cli::call::video::fit_inside;
use videocall_cli::devices::{DeviceEntry, DeviceLists};
use videocall_cli::session;
use videocall_core::model::{DeviceKind, SessionId};
use videocall_core::view::{
    Connection, DeviceState, Devices, Link, Local, Notices, PeerIdentity, PeerStats, PeerView,
    Phase, Slot, StreamState,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
enum DumpState {
    Joining,
    WaitingForMeeting,
    WaitingRoom,
    Connecting,
    Connected,
    Reconnecting,
}

#[derive(Parser, Debug)]
#[command(about = "Terminal call UI against a fake pipeline")]
struct Args {
    /// Peers in the fake meeting (not counting you).
    #[arg(long, default_value_t = 4)]
    peers: usize,
    /// Drop the connection for 2 s every this many seconds.
    #[arg(long)]
    reconnect_every: Option<u64>,
    /// Render one frame at COLSxROWS to stdout as plain text and exit.
    #[arg(long, value_parser = parse_size)]
    dump: Option<(u16, u16)>,
    /// Connection state for --dump.
    #[arg(long, value_enum, default_value_t = DumpState::Connected)]
    dump_state: DumpState,
    /// Show per-tile stats in --dump (the `i` key when live).
    #[arg(long)]
    stats: bool,
    /// The first peer shares its screen in --dump.
    #[arg(long)]
    share: bool,
    #[arg(long, default_value = "standup-42")]
    meeting: String,
    /// Panic in the fake pipeline after this many seconds, to check that the
    /// terminal comes back and the panic message is readable.
    #[arg(long)]
    panic_after: Option<f32>,
    #[command(flatten)]
    tui: TuiArgs,
}

fn parse_size(s: &str) -> Result<(u16, u16), String> {
    let (c, r) = s
        .split_once('x')
        .ok_or_else(|| format!("expected COLSxROWS, got {s:?}"))?;
    let c = c.parse().map_err(|e| format!("cols: {e}"))?;
    let r = r.parse().map_err(|e| format!("rows: {e}"))?;
    Ok((c, r))
}

/// Names cover the cases the UI must handle: CJK, emoji, a very long name,
/// and one that tries to inject escape sequences.
const NAMES: &[&str] = &[
    "Alice Chen",
    "Bob Martinez",
    "佐藤 花子",
    "Priya Raman",
    "🦀 Ferris the Crab",
    "Maximiliana Alexandra von Habsburg-Lothringen of Somewhere Far Away",
    "Jonas Berg",
    "Mei Tanaka",
    "Omar Haddad",
    "Lena Vogel",
    "Tom Okafor",
    "\x1b]0;pwned\x07Mallory\x1b[2J\u{202e}",
];

struct FakePeer {
    id: u64,
    name: String,
    mic: bool,
    cam: bool,
    pattern: usize,
    level: Arc<AtomicU32>,
    video: Arc<FrameSlot>,
    seq: u64,
    stats: PeerStats,
    sharing: bool,
    screen: Arc<FrameSlot>,
    screen_seq: u64,
}

impl FakePeer {
    fn new(i: usize) -> Self {
        let name = NAMES
            .get(i)
            .map(|s| s.to_string())
            .unwrap_or_else(|| format!("Guest {}", i + 1));
        FakePeer {
            id: 1000 + i as u64,
            name,
            mic: !matches!(i % 6, 3),
            cam: !matches!(i % 6, 1 | 5),
            pattern: i % 4,
            level: Arc::new(AtomicU32::new(0)),
            video: Arc::new(FrameSlot::default()),
            seq: 0,
            sharing: false,
            screen: Arc::new(FrameSlot::default()),
            screen_seq: 0,
            stats: PeerStats::of(
                [24.0, 30.0, 12.0, 15.0][i % 4],
                [610.0, 880.0, 240.0, 420.0][i % 4],
                [0.2, 0.0, 4.1, 0.7][i % 4],
            ),
        }
    }

    fn view(&self) -> PeerView {
        PeerView {
            identity: PeerIdentity::Verified {
                user_id: Arc::from(format!("user-{}", self.id)),
            },
            display_name: Arc::from(self.name.as_str()),
            audio: self.mic,
            camera: match (self.cam, self.seq) {
                (false, _) => StreamState::Off,
                (true, 0) => StreamState::WaitingKeyframe,
                (true, _) => StreamState::Live,
            },
            screen: match (self.sharing, self.screen_seq) {
                (false, _) => StreamState::Off,
                (true, 0) => StreamState::WaitingKeyframe,
                (true, _) => StreamState::Live,
            },
            stale: false,
            unreadable: false,
        }
    }

    fn meters(&self) -> PeerMeters {
        PeerMeters {
            level: self.level.clone(),
            video: self.video.clone(),
            screen: self.screen.clone(),
        }
    }

    /// Paint the next camera frame at `w`x`h` pixels.
    fn paint(&mut self, w: u16, h: u16, t: f32) {
        self.seq += 1;
        draw_frame(&self.video, self.pattern, self.seq, w, h, t);
    }

    /// Paint the next screen frame: a 16:10 desktop fitted inside `w`x`h`,
    /// as the screen decoder would.
    fn paint_screen(&mut self, w: u16, h: u16, t: f32) {
        let (w, h) = fit_inside(1440, 900, w, h);
        self.screen_seq += 1;
        draw_frame(&self.screen, 1, self.screen_seq, w, h, t);
    }
}

fn draw_frame(slot: &FrameSlot, kind: usize, seq: u64, w: u16, h: u16, t: f32) {
    if w == 0 || h == 0 {
        return;
    }
    let mut rgb = Vec::with_capacity(w as usize * h as usize * 3);
    for y in 0..h {
        for x in 0..w {
            let u = x as f32 / w as f32;
            let v = y as f32 / h as f32;
            rgb.extend_from_slice(&pattern(kind, u, v, t));
        }
    }
    let frame = TileFrame {
        w,
        h,
        rgb: rgb.into_boxed_slice(),
        seq,
        decoded_at: Instant::now(),
    };
    if let Ok(mut slot) = slot.0.lock() {
        *slot = Some(Arc::new(frame));
    }
}

fn hue(h: f32) -> [u8; 3] {
    let h = h.rem_euclid(1.0) * 6.0;
    let x = 1.0 - (h % 2.0 - 1.0).abs();
    let (r, g, b) = match h as u32 {
        0 => (1.0, x, 0.0),
        1 => (x, 1.0, 0.0),
        2 => (0.0, 1.0, x),
        3 => (0.0, x, 1.0),
        4 => (x, 0.0, 1.0),
        _ => (1.0, 0.0, x),
    };
    [(r * 255.0) as u8, (g * 255.0) as u8, (b * 255.0) as u8]
}

fn pattern(kind: usize, u: f32, v: f32, t: f32) -> [u8; 3] {
    match kind {
        // Diagonal rainbow drifting right.
        0 => hue(u * 0.7 + v * 0.3 - t * 0.1),
        // Colour bars with a sweeping white line.
        1 => {
            let sweep = (t * 0.25).rem_euclid(1.0);
            if (u - sweep).abs() < 0.02 {
                [255, 255, 255]
            } else {
                const BARS: [[u8; 3]; 7] = [
                    [192, 192, 192],
                    [192, 192, 0],
                    [0, 192, 192],
                    [0, 192, 0],
                    [192, 0, 192],
                    [192, 0, 0],
                    [0, 0, 192],
                ];
                BARS[((u * 7.0) as usize).min(6)]
            }
        }
        // Plasma.
        2 => {
            let a = (u * 10.0 + t).sin() + (v * 8.0 - t * 1.3).sin() + ((u + v) * 6.0 + t).sin();
            hue(a / 6.0 + 0.5)
        }
        // Scrolling checkerboard over a slow gradient.
        _ => {
            let cx = ((u * 8.0 + t * 0.5).floor() as i32 + (v * 4.5).floor() as i32) & 1;
            let base = hue(v * 0.5 + t * 0.05);
            if cx == 0 {
                base
            } else {
                [base[0] / 3, base[1] / 3, base[2] / 3]
            }
        }
    }
}

struct Fake {
    screen: CallScreen,
    peers: Vec<FakePeer>,
    joined: usize,
    local: Local,
    mic_level: f32,
    conn: Phase,
    connected_at_ms: Option<u64>,
    notices: Notices,
    visible: Vec<(u64, u16, u16)>,
    stage: Option<(u64, u16, u16)>,
    rtt: f32,
}

impl Fake {
    fn new(screen: CallScreen, n: usize) -> Self {
        Fake {
            screen,
            peers: (0..n).map(FakePeer::new).collect(),
            joined: 0,
            local: Local {
                mic_on: true,
                cam_on: true,
                ..Local::default()
            },
            mic_level: 0.0,
            conn: Phase::Joining,
            connected_at_ms: None,
            notices: Notices::default(),
            visible: Vec::new(),
            stage: None,
            rtt: 48.0,
        }
    }

    /// Writes everything into the slots; unchanged values notify nobody.
    fn publish(&self) {
        let slots = &self.screen.slots;
        slots.connection.set(Connection {
            phase: self.conn.clone(),
            connected_at_ms: self.connected_at_ms,
        });
        slots.link.set(Link::of(
            matches!(self.conn, Phase::Connected).then_some(self.rtt),
        ));
        slots.local.set(self.local);
        slots.notices.set(self.notices.clone());
        let level = if self.local.mic_on {
            self.mic_level
        } else {
            0.0
        };
        self.screen
            .mic_level
            .store(level.to_bits(), Ordering::Relaxed);
        for (i, p) in self.peers.iter().enumerate() {
            if i < self.joined {
                let speaking = false;
                self.screen
                    .put_peer(SessionId(p.id), p.view(), speaking, p.stats, p.meters());
            } else if slots.peer(SessionId(p.id)).is_some() {
                self.screen.remove_peer(SessionId(p.id));
            }
        }
    }

    /// Rotate the talker every 4 s among peers with mics on.
    fn drive_audio(&mut self, t: f32) {
        let talkers: Vec<usize> = (0..self.joined).filter(|&i| self.peers[i].mic).collect();
        let current = (!talkers.is_empty()).then(|| talkers[(t / 4.0) as usize % talkers.len()]);
        for (i, p) in self.peers.iter().enumerate() {
            let level = if Some(i) == current && (t % 4.0) < 3.2 {
                0.3 + 0.3 * (t * 7.0).sin().abs()
            } else {
                0.02
            };
            p.level.store(level.to_bits(), Ordering::Relaxed);
        }
        self.mic_level = if self.local.mic_on {
            (0.5 + 0.5 * (t * 3.0).sin()).abs()
        } else {
            0.0
        };
        self.rtt = 48.0 + 6.0 * (t * 0.7).sin();
    }

    fn paint(&mut self, t: f32) {
        let visible = self.visible.clone();
        for (id, w, h) in visible {
            if let Some(p) = self.peers[..self.joined].iter_mut().find(|p| p.id == id) {
                if p.cam {
                    p.paint(w, h, t + p.pattern as f32);
                }
            }
        }
        if let Some((id, w, h)) = self.stage {
            if let Some(p) = self.peers[..self.joined].iter_mut().find(|p| p.id == id) {
                if p.sharing {
                    p.paint_screen(w, h, t);
                }
            }
        }
    }
}

/// Closes the screen when the fake pipeline ends, also on its panic.
struct CloseOnDrop(CallScreen);

impl Drop for CloseOnDrop {
    fn drop(&mut self) {
        self.0.close();
    }
}

/// A fake camera: a 64x36 I420 frame with a bright bar sweeping right, so
/// the self view's mirror shows it sweeping left.
fn self_frame(t: f32) -> Vec<u8> {
    let (w, h) = (64usize, 36usize);
    let mut frame = vec![128u8; w * h + 2 * (w / 2) * (h / 2)];
    let bar = ((t * 20.0) as usize) % w;
    for y in 0..h {
        for x in 0..w {
            frame[y * w + x] = if x.abs_diff(bar) < 4 {
                230
            } else {
                40 + (y * 3) as u8
            };
        }
    }
    frame
}

/// What the demo's device picker lists.
fn demo_devices() -> DeviceLists {
    let entry = |id: &str, name: &str, default: bool| DeviceEntry {
        id: id.into(),
        name: name.into(),
        default,
    };
    DeviceLists {
        microphones: vec![
            entry("MacBook Pro Microphone", "MacBook Pro Microphone", true),
            entry("USB Audio", "USB Audio", false),
        ],
        cameras: vec![
            entry("0", "FaceTime HD Camera", false),
            entry("1", "USB Camera", false),
        ],
        speakers: vec![
            entry("MacBook Pro Speakers", "MacBook Pro Speakers", true),
            entry("AirPods", "AirPods", false),
        ],
        errors: Vec::new(),
        loaded: true,
    }
}

async fn pipeline(
    screen: CallScreen,
    mut rx: mpsc::Receiver<UiCommand>,
    n: usize,
    reconnect_every: Option<u64>,
    panic_after: Option<f32>,
) {
    let start = Instant::now();
    let _close = CloseOnDrop(screen.clone());
    // The fake camera starts on.
    screen.preview.begin(1);
    let mut fake = Fake::new(screen, n);
    let mut publish = tokio::time::interval(Duration::from_millis(100));
    let mut video = tokio::time::interval(Duration::from_millis(33));
    let mut leaving: Option<Instant> = None;
    let connect_at = 3.0f32;
    let mut up_since = connect_at;

    loop {
        tokio::select! {
            cmd = rx.recv() => match cmd {
                None => return,
                Some(UiCommand::SetMic(on)) => fake.local.mic_on = on,
                Some(UiCommand::SetCam(on)) => {
                    fake.local.cam_on = on;
                    if on {
                        fake.screen.preview.begin(1);
                    } else {
                        fake.screen.preview.end();
                    }
                }
                Some(UiCommand::RefreshDevices) => {
                    fake.screen.device_lists.set(demo_devices());
                }
                Some(UiCommand::SelectDevice(kind, id)) => {
                    let mut choices = fake.screen.slots.choices.get();
                    let id = Some(Arc::from(id.as_str()));
                    match kind {
                        DeviceKind::Microphone => choices.microphone = id,
                        DeviceKind::Camera => choices.camera = id,
                        DeviceKind::Speaker => choices.speaker = id,
                    }
                    fake.screen.slots.choices.set(choices);
                }
                Some(UiCommand::SetVisible(v)) => fake.visible = v,
                Some(UiCommand::SetStage(stage)) => fake.stage = stage,
                // The demo is a guest: the screen sends no host action.
                Some(UiCommand::Host(_)) => {}
                Some(UiCommand::Leave) => {
                    leaving.get_or_insert_with(Instant::now);
                }
            },
            _ = video.tick() => {
                if matches!(fake.conn, Phase::Connected) {
                    fake.paint(start.elapsed().as_secs_f32());
                }
                if fake.local.cam_on {
                    fake.screen.preview.offer(1, &self_frame(start.elapsed().as_secs_f32()), 64, 36);
                }
            },
            _ = publish.tick() => {
                let t = start.elapsed().as_secs_f32();
                if panic_after.is_some_and(|p| t >= p) {
                    panic!("demo: simulated pipeline panic at {t:.1}s");
                }
                if let Some(at) = leaving {
                    if at.elapsed() >= Duration::from_millis(300) {
                        fake.conn = Phase::Ended { reason: Arc::from("left"), error: false };
                        fake.publish();
                        return;
                    }
                }
                fake.conn = if t < 1.0 {
                    Phase::Joining
                } else if t < 2.5 {
                    Phase::WaitingForHost
                } else if t < connect_at {
                    Phase::Connecting { attempt: 1 }
                } else {
                    // Up for `every` seconds, then down for 2 s.
                    let up_for = t - up_since;
                    match reconnect_every.map(|e| e as f32) {
                        Some(every) if up_for >= every && up_for - every < 2.0 => {
                            let attempt = 1 + ((up_for - every) / 0.7) as u32;
                            Phase::Reconnecting { attempt }
                        }
                        Some(every) if up_for >= every => {
                            up_since = t;
                            fake.notices = fake.notices.with(
                                Arc::from("reconnected after 2 s"),
                                session::mono_ms_at(Instant::now()),
                            );
                            Phase::Connected
                        }
                        _ => Phase::Connected,
                    }
                };
                if matches!(fake.conn, Phase::Connected) {
                    fake.connected_at_ms
                        .get_or_insert_with(|| session::mono_ms_at(Instant::now()));
                    // Peers trickle in after we connect, one every 400 ms.
                    fake.joined = (((t - connect_at) / 0.4) as usize + 1).min(n);
                    // Peer 2 turns its camera off for 4 s out of every 12.
                    if let Some(p) = fake.peers.get_mut(2) {
                        p.cam = (t % 12.0) < 8.0;
                    }
                    // Peer 0 shares its screen for 15 s out of every 30.
                    if let Some(p) = fake.peers.get_mut(0) {
                        p.sharing = ((t - connect_at) % 30.0) >= 5.0
                            && ((t - connect_at) % 30.0) < 20.0;
                    }
                }
                fake.drive_audio(t);
                fake.publish();
            },
        }
    }
}

/// Render one frame into a `TestBackend` and print it.
fn dump(args: &Args, cols: u16, rows: u16) -> anyhow::Result<()> {
    let now = Instant::now();
    let options: TuiOptions = args.tui.clone().into();
    let devices = Devices {
        mic: DeviceState::Available,
        cam: DeviceState::Available,
    };
    let screen = CallScreen::new(&args.meeting, devices);
    let mut fake = Fake::new(screen.clone(), args.peers);
    fake.joined = args.peers;
    fake.conn = match args.dump_state {
        DumpState::Joining => Phase::Joining,
        DumpState::WaitingForMeeting => Phase::WaitingForMeeting,
        DumpState::WaitingRoom => Phase::WaitingForHost,
        DumpState::Connecting => Phase::Connecting { attempt: 1 },
        DumpState::Connected => Phase::Connected,
        DumpState::Reconnecting => Phase::Reconnecting { attempt: 3 },
    };
    fake.connected_at_ms = Some(0);
    fake.mic_level = 0.6;
    if let Some(p) = fake.peers.first_mut().filter(|_| args.share) {
        p.sharing = true;
    }
    // Second peer is talking, for the speaking dot.
    for (i, p) in fake.peers.iter().enumerate() {
        let level: f32 = if i == 1 { 0.5 } else { 0.0 };
        p.level.store(level.to_bits(), Ordering::Relaxed);
    }
    fake.publish();
    // The slots' clock started with this process; show a call 4:12 in.
    let read = |fake: &Fake| Scene {
        connected_at: now.checked_sub(Duration::from_secs(252)),
        ..Scene::read(&fake.screen, now, &mut LabelCache::default())
    };
    let snap = read(&fake);

    let theme = Theme::detect(options.color, |k| std::env::var(k).ok());
    let epoch = now.checked_sub(Duration::from_secs(3)).unwrap_or(now);
    let mut app = App::new(&options, theme, epoch);
    app.set_stats(args.stats);
    // Feed a second of audio so the speaking debounce settles.
    for step in 0..=10u32 {
        let t = now
            .checked_sub(Duration::from_millis(100) * (10 - step))
            .unwrap_or(now);
        app.sample(&snap, t);
    }

    let mut term = Terminal::new(TestBackend::new(cols, rows))?;
    term.draw(|f| app.render(f, &snap, now))?;
    // The UI announced tile sizes; deliver frames at those sizes.
    fake.visible = app.visible().to_vec();
    fake.stage = app.stage();
    fake.paint(1.0);
    fake.publish();
    let snap = read(&fake);
    term.draw(|f| app.render(f, &snap, now))?;
    for line in tui::buffer_text(term.backend().buffer()) {
        println!("{line}");
    }
    Ok(())
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args = Args::parse();
    if let Some((cols, rows)) = args.dump {
        return dump(&args, cols, rows);
    }

    let devices = Devices {
        mic: DeviceState::Available,
        cam: DeviceState::Available,
    };
    let screen = CallScreen::new(&args.meeting, devices);
    let (cmd_tx, cmd_rx) = mpsc::channel(16);
    let started = Instant::now();
    let pipe = tokio::spawn(pipeline(
        screen.clone(),
        cmd_rx,
        args.peers,
        args.reconnect_every,
        args.panic_after,
    ));
    let result = tui::run(screen, cmd_tx, args.tui.clone().into()).await;
    pipe.abort();
    result?;
    let secs = started.elapsed().as_secs();
    println!(
        "left {} after {:02}:{:02}",
        args.meeting,
        secs / 60,
        secs % 60
    );
    Ok(())
}
