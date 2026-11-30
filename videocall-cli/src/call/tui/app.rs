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

//! UI state machine: keys to actions, a [`Scene`] (one read of the slots)
//! to screen.
//!
//! Nothing here touches the terminal. [`App::render`] draws into a ratatui
//! `Frame`, so tests drive it with `TestBackend`. Selection, focus and the
//! speaker are tracked by `session_id`; the page is whichever page holds the
//! selected peer, so joins and leaves never shuffle what you are looking at.

use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::widgets::{Clear, Widget};

use super::caption::{Caption, Glyphs};
use super::chrome::{self, FooterRight, RosterEntry, Segment, Span};
use super::color::Theme;
use super::host::{self, PanelKey, WaitingPanel};
use super::label::{self, Label};
use super::layout;
use super::scene::{Scene, Tile};
use super::speaking::{self, Speaking};
use super::text;
use super::video_tile::{self, Placeholder, PlaceholderTile, VideoTile};
use super::TuiOptions;
use crate::call::state::{FrameSlot, PeerStatus, TileFrame, UiCommand};
use crate::call::view::UNVERIFIED_NAME;
use crate::devices::DeviceEntry;
use videocall_core::model::{DeviceKind, HostAction, UserId};
use videocall_core::view::{HostView, Link, Phase, StreamState};

/// A second Ctrl-C within this window quits without waiting.
pub const DOUBLE_INTERRUPT: Duration = Duration::from_secs(2);
/// How long `run` waits for `Ended` after sending `Leave`.
pub const LEAVE_TIMEOUT: Duration = Duration::from_secs(3);
/// A notice replaces the key hints for this long.
pub const NOTICE_TTL: Duration = Duration::from_secs(5);
/// How long a sent mic or camera intent stands in for the `local` slot
/// before the slot is trusted again (the round trip normally takes
/// milliseconds; this only covers an intent the core dropped).
pub const INTENT_TTL: Duration = Duration::from_secs(2);

/// Longest search text, in characters.
pub const MAX_SEARCH: usize = 32;

const MIC_BARS: [&str; 8] = ["▁", "▂", "▃", "▄", "▅", "▆", "▇", "█"];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Layout {
    Grid,
    Speaker,
    List,
}

/// What the event loop should do after a key or signal.
#[derive(Clone, Debug, PartialEq)]
pub enum Action {
    None,
    Redraw,
    /// Ctrl-L: clear the terminal and repaint everything.
    Clear,
    Send(UiCommand),
    /// Send these, in order.
    SendAll(Vec<UiCommand>),
    /// Write these bytes to the terminal as they are (the bell, an OSC 52
    /// copy), then redraw. Only the screen's own escapes go here, never
    /// network text.
    Write(String),
    /// Send `Leave` and wait for `Ended` (up to [`LEAVE_TIMEOUT`]).
    Leave,
    /// Return from `run` now.
    Quit,
}

/// Navigation facts from the last render, used by the next key press.
#[derive(Clone, Debug, Default)]
struct Nav {
    cols: usize,
    per_page: usize,
    pages: usize,
}

/// Which pre-call or call state we are in, without its payload, so a change
/// of attempt number does not restart the clock.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StateKind {
    Joining,
    WaitingForMeeting,
    WaitingForHost,
    Connecting,
    Connected,
    Reconnecting,
    Ended,
}

fn kind(c: &Phase) -> StateKind {
    match c {
        Phase::Joining => StateKind::Joining,
        Phase::WaitingForMeeting => StateKind::WaitingForMeeting,
        Phase::WaitingForHost => StateKind::WaitingForHost,
        Phase::Connecting { .. } => StateKind::Connecting,
        Phase::Connected => StateKind::Connected,
        Phase::Reconnecting { .. } => StateKind::Reconnecting,
        Phase::Ended { .. } => StateKind::Ended,
    }
}

fn in_call(c: &Phase) -> bool {
    matches!(c, Phase::Connected | Phase::Reconnecting { .. })
}

/// `mm:ss`, or `h:mm:ss` past an hour.
pub fn clock(d: Duration) -> String {
    let s = d.as_secs();
    if s >= 3600 {
        format!("{}:{:02}:{:02}", s / 3600, (s / 60) % 60, s % 60)
    } else {
        format!("{:02}:{:02}", s / 60, s % 60)
    }
}

/// The round trip as the header shows it, if it shows one. The `link`
/// slot already holds it at this precision ([`Link::of`]).
pub fn rtt_label(link: &Link) -> Option<String> {
    link.rtt_ms.map(|rtt| format!("{rtt}ms"))
}

/// Which of the eight mic bars a level shows.
pub fn mic_bar(level: f32) -> usize {
    let level = if level.is_finite() {
        level.clamp(0.0, 1.0)
    } else {
        0.0
    };
    ((level * 8.0).ceil() as usize).clamp(1, 8) - 1
}

/// Lock a peer's camera frame slot just long enough to clone the Arc.
pub fn current_frame(peer: &Tile) -> Option<Arc<TileFrame>> {
    slot_frame(&peer.video)
}

/// Lock a frame slot just long enough to clone the Arc.
fn slot_frame(slot: &FrameSlot) -> Option<Arc<TileFrame>> {
    match slot.0.lock() {
        Ok(g) => g.clone(),
        Err(poisoned) => poisoned.into_inner().clone(),
    }
}

/// The device picker's sections, in order.
pub const PICKER_KINDS: [DeviceKind; 3] = [
    DeviceKind::Microphone,
    DeviceKind::Camera,
    DeviceKind::Speaker,
];

/// The open device picker: which section has the cursor, and the cursor
/// row in each.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Picker {
    section: usize,
    rows: [usize; 3],
    /// The cursors start on the devices in use, once the lists are in.
    placed: bool,
}

/// The listed devices of `kind`.
fn listed(snap: &Scene, kind: DeviceKind) -> &[DeviceEntry] {
    let lists = &snap.device_lists;
    match kind {
        DeviceKind::Microphone => &lists.microphones,
        DeviceKind::Camera => &lists.cameras,
        DeviceKind::Speaker => &lists.speakers,
    }
}

/// `entry` is the device of `kind` in use: the one picked or configured,
/// or the OS default when that is "default" or nothing.
fn in_use(snap: &Scene, kind: DeviceKind, entry: &DeviceEntry) -> bool {
    let current = match kind {
        DeviceKind::Microphone => &snap.choices.microphone,
        DeviceKind::Camera => &snap.choices.camera,
        DeviceKind::Speaker => &snap.choices.speaker,
    };
    match current.as_deref() {
        Some(id) if !id.eq_ignore_ascii_case("default") => entry.id == id,
        _ => entry.default,
    }
}

/// The `/` filter: rows whose sanitized name contains `query`, ignoring
/// case. `editing` while keys still type into it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Search {
    query: String,
    editing: bool,
}

/// `snap` with only the peers whose label name contains `query` (ignoring
/// case), or `snap` itself with no query. The name is the sanitized one the
/// screen shows, so a filter never matches text that is not drawn.
fn filtered<'a>(query: Option<&str>, snap: &'a Scene) -> Cow<'a, Scene> {
    let Some(query) = query.map(str::to_lowercase).filter(|q| !q.is_empty()) else {
        return Cow::Borrowed(snap);
    };
    let mut scene = snap.clone();
    scene
        .peers
        .retain(|p| p.label.name.to_lowercase().contains(&query));
    Cow::Owned(scene)
}

/// We are the meeting's host by user id, as meeting-api says.
fn we_host(snap: &Scene) -> bool {
    match (&snap.me, &snap.hosting.host_user) {
        (Some(me), Some(host)) => me == host,
        _ => host::we_host(&snap.hosting),
    }
}

/// The tag the app draws after a sharer's label on the stage. Drawn by
/// us, never taken from the network.
pub const SCREEN_TAG: &str = "screen";

/// The caption flag for a peer whose payload encryption we cannot read:
/// its mute state is not something we can know.
const ENCRYPTED_FLAG: &str = "encrypted";

/// A camera tile's caption flag.
fn peer_flag(peer: &Tile) -> Option<&'static str> {
    if peer.view.unreadable {
        Some(ENCRYPTED_FLAG)
    } else {
        (!peer.audio_enabled()).then_some("muted")
    }
}

/// Sanitized name with fallbacks: an unverified peer is always
/// [`UNVERIFIED_NAME`] (whatever it claims); a verified one its display
/// name (the user id when it has none), else "guest".
pub fn peer_name(peer: &Tile) -> String {
    if !peer.verified() {
        return UNVERIFIED_NAME.to_owned();
    }
    let name = text::sanitize(&peer.view.display_name, text::MAX_NAME_GRAPHEMES);
    if !name.is_empty() {
        return name;
    }
    "guest".to_owned()
}

pub struct App {
    theme: Theme,
    glyphs: Glyphs,
    ascii: bool,
    no_anim: bool,
    epoch: Instant,
    pub layout: Layout,
    focus: Option<u64>,
    selected: Option<u64>,
    /// Index of the selection last time we saw it, to land nearby when the
    /// selected peer leaves.
    selected_index: usize,
    stats: bool,
    help: bool,
    confirm_leave: bool,
    leaving_since: Option<Instant>,
    last_interrupt: Option<Instant>,
    speaking: HashMap<u64, Speaking>,
    speaker: Option<u64>,
    state_since: (StateKind, Instant),
    nav: Nav,
    /// Tiles on screen after the last render, as sent in `SetVisible`.
    visible: Vec<(u64, u16, u16)>,
    /// Frame seq drawn per visible tile.
    drawn_seqs: HashMap<u64, u64>,
    /// Peers sharing their screen, oldest share first. The newest is on
    /// stage, as in the browser.
    sharers: Vec<u64>,
    /// The share on stage after the last render and its pixel size, as
    /// sent in `SetStage`.
    stage: Option<(u64, u16, u16)>,
    /// Frame seq drawn on stage.
    drawn_stage_seq: Option<u64>,
    /// The last mic and camera intents sent and when, until the `local`
    /// slot shows them: a second press before the round trip negates the
    /// intent, not the stale slot.
    mic_intent: Option<(bool, Instant)>,
    cam_intent: Option<(bool, Instant)>,
    /// Show our own camera when it is on (`v`).
    self_view: bool,
    /// Frame seq of the self view last drawn.
    drawn_self_seq: Option<u64>,
    /// The caption row of the tile the user looks at (the focused, speaker,
    /// shared or selected one) in this render: the self view moves off it.
    focus_caption: Option<Rect>,
    picker: Option<Picker>,
    /// `--bell`: ring when someone starts waiting while we host.
    bell: bool,
    /// `--osc52`: `y` copies the invite link through the terminal.
    osc52: bool,
    /// `--insecure-skip-verify`: the header says so.
    insecure: bool,
    /// The name we joined under, when known (see [`TuiOptions::own_name`]).
    own_name: Option<Arc<str>>,
    /// The open waiting-room panel (`w`).
    waiting: Option<WaitingPanel>,
    /// Asking before ending the meeting for everyone (`E`).
    confirm_end: bool,
    /// Asking before admitting everyone waiting (`A` in the panel): who was
    /// listed when it was pressed. `y` admits exactly them, one by one,
    /// never the server's admit-all, which takes whoever waits when it
    /// lands.
    confirm_admit_all: Option<Vec<Arc<str>>>,
    search: Option<Search>,
    /// Peers in the call, before the filter, in the last render.
    roster_total: usize,
    /// The screen's own last notice (a key that does nothing, a copy).
    local_notice: Option<(Instant, String)>,
    /// How many waited at the last [`App::observe`], to ring once per
    /// newcomer.
    seen_waiting: u32,
}

/// The drawn cells of `row` (a caption): one rect per run of non-blank
/// cells, so a corner over the caption's empty middle covers nothing.
fn ink(buf: &Buffer, row: Rect) -> Vec<Rect> {
    let row = row.intersection(buf.area);
    let mut runs: Vec<Rect> = Vec::new();
    for y in row.y..row.bottom() {
        let mut run: Option<Rect> = None;
        for x in row.x..row.right() {
            if buf[(x, y)].symbol().trim().is_empty() {
                runs.extend(run.take());
            } else {
                let r = run.get_or_insert(Rect::new(x, y, 0, 1));
                r.width += 1;
            }
        }
        runs.extend(run);
    }
    runs
}

/// What a device is set to as far as the user is concerned: a recent
/// intent the slot has not caught up with yet, else the slot. Forgets the
/// intent once the slot shows it or it is too old.
fn intended(intent: &mut Option<(bool, Instant)>, shown: bool, now: Instant) -> bool {
    match *intent {
        Some((wanted, at)) if wanted != shown && now.saturating_duration_since(at) < INTENT_TTL => {
            wanted
        }
        _ => {
            *intent = None;
            shown
        }
    }
}

impl App {
    pub fn new(options: &TuiOptions, theme: Theme, now: Instant) -> Self {
        App {
            theme,
            glyphs: Glyphs::new(options.ascii),
            ascii: options.ascii,
            no_anim: options.no_anim,
            epoch: now,
            layout: Layout::Grid,
            focus: None,
            selected: None,
            selected_index: 0,
            stats: false,
            help: false,
            confirm_leave: false,
            leaving_since: None,
            last_interrupt: None,
            speaking: HashMap::new(),
            speaker: None,
            state_since: (StateKind::Joining, now),
            nav: Nav::default(),
            visible: Vec::new(),
            drawn_seqs: HashMap::new(),
            sharers: Vec::new(),
            stage: None,
            drawn_stage_seq: None,
            mic_intent: None,
            cam_intent: None,
            self_view: true,
            drawn_self_seq: None,
            focus_caption: None,
            picker: None,
            bell: options.bell,
            osc52: options.osc52,
            insecure: options.insecure,
            own_name: options.own_name.clone(),
            waiting: None,
            confirm_end: false,
            confirm_admit_all: None,
            search: None,
            roster_total: 0,
            local_notice: None,
            seen_waiting: 0,
        }
    }

    /// The waiting-room panel is open.
    pub fn waiting_open(&self) -> bool {
        self.waiting.is_some()
    }

    /// The `/` filter, if one is set.
    pub fn search_query(&self) -> Option<&str> {
        self.search.as_ref().map(|s| s.query.as_str())
    }

    fn say(&mut self, text: impl Into<String>, now: Instant) -> Action {
        self.local_notice = Some((now, text.into()));
        Action::Redraw
    }

    /// Reads a new scene for what is not drawn: when more people wait than
    /// last time and we host, a notice, and with `--bell` the bell (the
    /// bytes to write). Closes host panels when we stop hosting.
    pub fn observe(&mut self, snap: &Scene, now: Instant) -> Option<String> {
        let hosting = &snap.hosting;
        if !hosting.is_host() {
            self.waiting = None;
            self.confirm_end = false;
            self.confirm_admit_all = None;
            self.seen_waiting = 0;
            return None;
        }
        let total = hosting.total;
        let grew = total > self.seen_waiting;
        self.seen_waiting = total;
        if !grew {
            return None;
        }
        let who = hosting
            .waiting
            .last()
            .map(|w| host::waiter_label(w).name)
            .filter(|name| !name.is_empty());
        let text = match (total, who) {
            (1, Some(name)) => format!("{name} is waiting: w to let them in"),
            (n, _) => format!("{n} waiting: w to see"),
        };
        self.local_notice = Some((now, text));
        self.bell.then(|| "\x07".to_owned())
    }

    /// The device picker is open.
    pub fn picker_open(&self) -> bool {
        self.picker.is_some()
    }

    pub fn visible(&self) -> &[(u64, u16, u16)] {
        &self.visible
    }

    /// The share on stage after the last render and its pixel size.
    pub fn stage(&self) -> Option<(u64, u16, u16)> {
        self.stage
    }

    pub fn leaving_since(&self) -> Option<Instant> {
        self.leaving_since
    }

    pub fn set_stats(&mut self, on: bool) {
        self.stats = on;
    }

    fn is_speaking(&self, id: u64) -> bool {
        self.speaking.get(&id).is_some_and(Speaking::is_speaking)
    }

    // ---- input ------------------------------------------------------------

    /// Ctrl-C, SIGTERM, SIGHUP: leave at once; a second one within 2 s quits.
    pub fn interrupt(&mut self, now: Instant) -> Action {
        if self
            .last_interrupt
            .is_some_and(|t| now.saturating_duration_since(t) < DOUBLE_INTERRUPT)
        {
            return Action::Quit;
        }
        self.last_interrupt = Some(now);
        self.help = false;
        self.leave(now)
    }

    fn leave(&mut self, now: Instant) -> Action {
        self.confirm_leave = false;
        if self.leaving_since.is_some() {
            return Action::Redraw;
        }
        self.leaving_since = Some(now);
        Action::Leave
    }

    pub fn on_key(&mut self, key: KeyEvent, snap: &Scene, now: Instant) -> Action {
        if key.kind == KeyEventKind::Release {
            return Action::None;
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Char('c') if ctrl => return self.interrupt(now),
            KeyCode::Char('l') if ctrl => return Action::Clear,
            _ if ctrl => return Action::None,
            _ => {}
        }
        if self.leaving_since.is_some() {
            return Action::None;
        }
        if self.confirm_leave {
            self.confirm_leave = false;
            return match key.code {
                KeyCode::Char('y') | KeyCode::Char('Y') => self.leave(now),
                _ => Action::Redraw,
            };
        }
        if self.confirm_end {
            self.confirm_end = false;
            return match key.code {
                KeyCode::Char('y') | KeyCode::Char('Y') if snap.hosting.is_host() => {
                    Action::Send(UiCommand::Host(HostAction::EndMeeting))
                }
                _ => Action::Redraw,
            };
        }
        if let Some(shown) = self.confirm_admit_all.take() {
            return match key.code {
                KeyCode::Char('y') | KeyCode::Char('Y') if snap.hosting.is_host() => {
                    let listed = listed_waiting(&snap.hosting);
                    if listed != shown {
                        // Someone came or went since the prompt: nobody
                        // is admitted unseen, so ask again about who is
                        // listed now.
                        if !listed.is_empty() {
                            self.confirm_admit_all = Some(listed);
                        }
                        return Action::Redraw;
                    }
                    Action::SendAll(
                        shown
                            .iter()
                            .map(|user| {
                                UiCommand::Host(HostAction::Admit {
                                    user: UserId(user.to_string()),
                                })
                            })
                            .collect(),
                    )
                }
                _ => Action::Redraw,
            };
        }
        if self.help {
            return match key.code {
                KeyCode::Esc | KeyCode::Char('?') => {
                    self.help = false;
                    Action::Redraw
                }
                _ => Action::None,
            };
        }
        if !in_call(&snap.conn) {
            self.picker = None;
            return match key.code {
                KeyCode::Char('q') => self.leave(now),
                _ => Action::None,
            };
        }
        if let Some(picker) = self.picker {
            return self.on_picker_key(picker, key, snap);
        }
        if let Some(panel) = self.waiting.as_mut() {
            if let Some(why) = host::refusal(&snap.hosting) {
                self.waiting = None;
                return self.say(why, now);
            }
            return match panel.on_key(key, &snap.hosting) {
                PanelKey::Ignored => Action::None,
                PanelKey::Redraw => Action::Redraw,
                PanelKey::Close => {
                    self.waiting = None;
                    Action::Redraw
                }
                PanelKey::Act(HostAction::AdmitAll) => {
                    // Everyone in at once, like ending for all: asked first.
                    self.confirm_admit_all = Some(listed_waiting(&snap.hosting));
                    Action::Redraw
                }
                PanelKey::Act(action) => Action::Send(UiCommand::Host(action)),
                PanelKey::Notice(text) => self.say(text, now),
            };
        }
        if let Some(search) = self.search.as_mut().filter(|s| s.editing) {
            match key.code {
                KeyCode::Esc => self.search = None,
                KeyCode::Enter if search.query.is_empty() => self.search = None,
                KeyCode::Enter => search.editing = false,
                KeyCode::Backspace => {
                    search.query.pop();
                }
                KeyCode::Char(c)
                    if !c.is_control() && search.query.chars().count() < MAX_SEARCH =>
                {
                    search.query.push(c);
                }
                _ => return Action::None,
            }
            return Action::Redraw;
        }
        if key.code == KeyCode::Esc && self.search.is_some() {
            self.search = None;
            return Action::Redraw;
        }
        let view = filtered(self.search_query(), snap);
        let snap = view.as_ref();

        self.reconcile(snap);
        let cols = self.nav.cols.max(1) as isize;
        match key.code {
            // Intents: the opposite of what the `local` slot shows.
            KeyCode::Char('m') if snap.devices.mic.usable() => {
                let on = !intended(&mut self.mic_intent, snap.local.mic_wanted(), now);
                self.mic_intent = Some((on, now));
                Action::Send(UiCommand::SetMic(on))
            }
            KeyCode::Char('c') if snap.devices.cam.usable() => {
                let on = !intended(&mut self.cam_intent, snap.local.cam_wanted(), now);
                self.cam_intent = Some((on, now));
                Action::Send(UiCommand::SetCam(on))
            }
            KeyCode::Char('h') | KeyCode::Left => self.move_by(snap, -1),
            KeyCode::Char('l') | KeyCode::Right => self.move_by(snap, 1),
            KeyCode::Char('j') | KeyCode::Down => self.move_by(snap, cols),
            KeyCode::Char('k') | KeyCode::Up => self.move_by(snap, -cols),
            KeyCode::Char('f') if self.focus.is_some() => {
                self.focus = None;
                Action::Redraw
            }
            KeyCode::Char('f') | KeyCode::Enter => {
                self.focus = self.selected;
                Action::Redraw
            }
            KeyCode::Esc => {
                self.focus = None;
                Action::Redraw
            }
            KeyCode::Char('g') => {
                self.layout = match self.layout {
                    Layout::Grid => Layout::Speaker,
                    Layout::Speaker => Layout::List,
                    Layout::List => Layout::Grid,
                };
                self.focus = None;
                Action::Redraw
            }
            KeyCode::Char(']') => self.page_by(snap, 1),
            KeyCode::Char('[') => self.page_by(snap, -1),
            KeyCode::Char('i') => {
                self.stats = !self.stats;
                Action::Redraw
            }
            KeyCode::Char('v') => {
                self.self_view = !self.self_view;
                Action::Redraw
            }
            KeyCode::Char('d') => {
                self.picker = Some(Picker::default());
                Action::Send(UiCommand::RefreshDevices)
            }
            KeyCode::Char('?') => {
                self.help = true;
                Action::Redraw
            }
            KeyCode::Char('q') => {
                self.confirm_leave = true;
                Action::Redraw
            }
            KeyCode::Char('/') => {
                self.search = Some(Search {
                    query: self.search_query().unwrap_or_default().to_owned(),
                    editing: true,
                });
                Action::Redraw
            }
            KeyCode::Char('w') => match host::refusal(&snap.hosting) {
                Some(why) => self.say(why, now),
                None => {
                    self.waiting = Some(WaitingPanel::default());
                    Action::Redraw
                }
            },
            KeyCode::Char('E') => match host::refusal(&snap.hosting) {
                Some(why) => self.say(why, now),
                None if snap.hosting.end_pending => Action::None,
                None => {
                    self.confirm_end = true;
                    Action::Redraw
                }
            },
            KeyCode::Char('y') => self.invite(snap, now),
            _ => Action::None,
        }
    }

    /// Drops truecolour to the 256-colour palette (a full video tile writes
    /// about a fifth of the bytes). True if it changed anything.
    pub fn cheaper_colours(&mut self) -> bool {
        if self.theme.depth != super::color::Depth::TrueColor {
            return false;
        }
        self.theme.depth = super::color::Depth::Ansi256;
        true
    }

    /// With `--insecure-skip-verify`, the header's first word for the whole
    /// call: the relay's certificate is not checked, so anyone on the path
    /// could be the relay. Kept over everything else when space is short.
    fn insecure_segment(&self) -> Vec<Segment> {
        if !self.insecure {
            return Vec::new();
        }
        vec![Segment {
            span: Span::new("TLS NOT VERIFIED", self.theme.red()),
            keep: u8::MAX,
        }]
    }

    /// `y`: the invite link in a notice, and with `--osc52` on the
    /// clipboard too.
    fn invite(&mut self, snap: &Scene, now: Instant) -> Action {
        let Some(url) = snap.invite_url.as_deref() else {
            return self.say("no invite link: pass --app-url", now);
        };
        // Built by us from the configured origin and a percent-encoded id;
        // sanitized anyway, it is drawn.
        let shown = text::sanitize(url, text::MAX_NOTICE_GRAPHEMES);
        if !self.osc52 {
            return self.say(format!("invite: {shown}"), now);
        }
        self.local_notice = Some((now, format!("copied (OSC 52): {shown}")));
        Action::Write(host::osc52(url))
    }

    /// Keys while the picker is open: it swallows everything but its own.
    fn on_picker_key(&mut self, mut picker: Picker, key: KeyEvent, snap: &Scene) -> Action {
        let sections = PICKER_KINDS.len();
        let len = listed(snap, PICKER_KINDS[picker.section]).len();
        let row = &mut picker.rows[picker.section];
        match key.code {
            KeyCode::Esc | KeyCode::Char('d') | KeyCode::Char('q') => {
                self.picker = None;
                return Action::Redraw;
            }
            KeyCode::Char('j') | KeyCode::Down => *row = (*row + 1).min(len.saturating_sub(1)),
            KeyCode::Char('k') | KeyCode::Up => *row = row.saturating_sub(1),
            KeyCode::Char('l') | KeyCode::Right | KeyCode::Tab => {
                picker.section = (picker.section + 1) % sections;
            }
            KeyCode::Char('h') | KeyCode::Left | KeyCode::BackTab => {
                picker.section = (picker.section + sections - 1) % sections;
            }
            KeyCode::Enter => {
                let kind = PICKER_KINDS[picker.section];
                let Some(entry) = listed(snap, kind).get(*row) else {
                    return Action::None;
                };
                self.picker = None;
                if in_use(snap, kind, entry) {
                    return Action::Redraw;
                }
                return Action::Send(UiCommand::SelectDevice(kind, entry.id.clone()));
            }
            _ => return Action::None,
        }
        self.picker = Some(picker);
        Action::Redraw
    }

    fn select_index(&mut self, snap: &Scene, i: usize) -> Action {
        let Some(peer) = snap.peers.get(i) else {
            return Action::None;
        };
        self.selected = Some(peer.session_id);
        self.selected_index = i;
        if self.focus.is_some() {
            self.focus = self.selected;
        }
        Action::Redraw
    }

    fn move_by(&mut self, snap: &Scene, delta: isize) -> Action {
        let n = snap.peers.len();
        if n == 0 {
            return Action::None;
        }
        let cur = self.selected_index.min(n - 1) as isize;
        let next = (cur + delta).clamp(0, n as isize - 1) as usize;
        self.select_index(snap, next)
    }

    fn page_by(&mut self, snap: &Scene, delta: isize) -> Action {
        let n = snap.peers.len();
        let per = self.nav.per_page.max(1);
        if n == 0 || self.nav.pages <= 1 {
            return Action::None;
        }
        let page = (self.selected_index / per) as isize + delta;
        if page < 0 || page as usize >= self.nav.pages {
            return Action::None;
        }
        self.select_index(snap, (page as usize * per).min(n - 1))
    }

    // ---- scene ------------------------------------------------------------

    /// Re-anchor selection, focus and speaker on peers that still exist.
    fn reconcile(&mut self, snap: &Scene) {
        let peers = &snap.peers;
        // Linear in the roster: there are few sharers.
        self.sharers
            .retain(|id| peers.iter().any(|p| p.session_id == *id && p.sharing()));
        for p in peers.iter().filter(|p| p.sharing()) {
            if !self.sharers.contains(&p.session_id) {
                self.sharers.push(p.session_id);
            }
        }
        if peers.is_empty() {
            self.selected = None;
            self.focus = None;
            self.speaker = None;
            return;
        }
        let pos = |id: Option<u64>| id.and_then(|id| peers.iter().position(|p| p.session_id == id));
        match pos(self.selected) {
            Some(i) => self.selected_index = i,
            None => {
                let i = self.selected_index.min(peers.len() - 1);
                self.selected = Some(peers[i].session_id);
                self.selected_index = i;
            }
        }
        if pos(self.focus).is_none() {
            self.focus = None;
        }
        if pos(self.speaker).is_none() {
            self.speaker = None;
        }
    }

    /// Sample audio levels (atomics only) and update speaking state.
    /// Returns true when anything on screen would change.
    pub fn sample(&mut self, snap: &Scene, now: Instant) -> bool {
        let view = filtered(self.search_query(), snap);
        let snap = view.as_ref();
        let kind_now = kind(&snap.conn);
        let mut changed = false;
        if self.state_since.0 != kind_now {
            self.state_since = (kind_now, now);
            changed = true;
        }
        self.speaking
            .retain(|id, _| snap.peers.iter().any(|p| p.session_id == *id));
        for p in &snap.peers {
            let level = speaking::level_from_bits(p.level.load(Ordering::Relaxed));
            let entry = self.speaking.entry(p.session_id).or_default();
            let before = entry.is_speaking();
            let after = entry.update(speaking::is_active(p.is_speaking, level), level, now);
            changed |= before != after;
        }

        // Speaker layout: move the big tile only after 2 s of speech, and
        // never away from someone who is still talking.
        self.reconcile(snap);
        let current_talking = self.speaker.is_some_and(|id| self.is_speaking(id));
        if !current_talking {
            let candidate = snap
                .peers
                .iter()
                .filter_map(|p| self.speaking.get(&p.session_id).map(|s| (p.session_id, s)))
                .filter(|(_, s)| s.sustained(now) >= speaking::SPEAKER_SWITCH)
                .max_by(|a, b| a.1.level.total_cmp(&b.1.level))
                .map(|(id, _)| id);
            if let Some(id) = candidate {
                if self.speaker != Some(id) {
                    self.speaker = Some(id);
                    changed |= self.layout == Layout::Speaker;
                }
            }
        }
        if self.speaker.is_none() {
            self.speaker = snap.peers.first().map(|p| p.session_id);
        }
        changed
    }

    /// Changes over time that are not in the slots: spinner, clock,
    /// notice expiry, the mic level bar.
    pub fn anim_key(&self, snap: &Scene, now: Instant) -> u64 {
        let spinner = if in_call(&snap.conn) || self.no_anim {
            0
        } else {
            (now.saturating_duration_since(self.epoch).as_millis() / 100) as u64
        };
        let secs = now.saturating_duration_since(self.epoch).as_secs();
        let notice = self.notice(snap, now).is_some() as u64;
        let bar = if self.no_anim || !snap.local.mic_on {
            0
        } else {
            mic_bar(snap.mic_level) as u64 + 1
        };
        spinner.wrapping_mul(31).wrapping_add(secs) ^ (bar << 59) ^ (notice << 63)
    }

    /// True when a visible tile has a frame newer than the one drawn.
    pub fn frames_changed(&self, snap: &Scene) -> bool {
        let own = self.drawn_self_seq.is_some()
            && snap
                .self_view
                .as_ref()
                .and_then(|preview| slot_frame(preview.slot()))
                .map(|f| f.seq)
                != self.drawn_self_seq;
        let stage = self.stage.is_some_and(|(id, ..)| {
            snap.peers.iter().any(|p| {
                p.session_id == id && slot_frame(&p.screen).map(|f| f.seq) != self.drawn_stage_seq
            })
        });
        own || stage
            || snap.peers.iter().any(|p| {
                p.video_enabled()
                    && self.visible.iter().any(|(id, ..)| *id == p.session_id)
                    && current_frame(p).map(|f| f.seq)
                        != self.drawn_seqs.get(&p.session_id).copied()
            })
    }

    /// The newest live notice: the core's or the screen's own.
    fn notice(&self, snap: &Scene, now: Instant) -> Option<String> {
        let core = snap.notice.as_ref().map(|(at, msg)| (*at, &**msg));
        let local = self
            .local_notice
            .as_ref()
            .map(|(at, msg)| (*at, msg.as_str()));
        let (at, msg) = match (core, local) {
            (Some(c), Some(l)) => {
                if l.0 >= c.0 {
                    l
                } else {
                    c
                }
            }
            (c, l) => c.or(l)?,
        };
        if now.saturating_duration_since(at) >= NOTICE_TTL {
            return None;
        }
        let clean = text::sanitize(msg, text::MAX_NOTICE_GRAPHEMES);
        (!clean.is_empty()).then_some(clean)
    }

    // ---- drawing ----------------------------------------------------------

    pub fn render(&mut self, frame: &mut ratatui::Frame<'_>, snap: &Scene, now: Instant) {
        let area = frame.area();
        self.render_buf(frame.buffer_mut(), area, snap, now);
    }

    pub fn render_buf(&mut self, buf: &mut Buffer, area: Rect, snap: &Scene, now: Instant) {
        self.visible.clear();
        self.drawn_seqs.clear();
        self.stage = None;
        self.drawn_stage_seq = None;
        self.focus_caption = None;
        self.roster_total = snap.peers.len();
        let view = filtered(self.search_query(), snap);
        // Placed below, if it is shown at all.
        let self_spot = self.render_inner(buf, area, view.as_ref(), now);
        if let Some(preview) = &snap.self_view {
            match self_spot {
                Some(video) => preview.set_shown(true, video.width, video.height * 2),
                None => preview.set_shown(false, 0, 0),
            }
        }
    }

    /// Draws everything; returns the self view's video rect if it is on
    /// screen.
    fn render_inner(
        &mut self,
        buf: &mut Buffer,
        area: Rect,
        snap: &Scene,
        now: Instant,
    ) -> Option<Rect> {
        self.drawn_self_seq = None;
        if area.width < layout::MIN_COLS || area.height < layout::MIN_ROWS {
            chrome::too_small(buf, area);
            return None;
        }
        if self.state_since.0 != kind(&snap.conn) {
            self.state_since = (kind(&snap.conn), now);
        }
        self.reconcile(snap);
        let meeting = text::sanitize(&snap.meeting_id, text::MAX_NAME_GRAPHEMES);

        if !in_call(&snap.conn) {
            self.picker = None;
            self.waiting = None;
            self.confirm_end = false;
            self.confirm_admit_all = None;
            self.render_precall(buf, area, snap, &meeting, now);
            return None;
        }
        if !snap.hosting.is_host() {
            self.waiting = None;
            self.confirm_end = false;
            self.confirm_admit_all = None;
        }

        let in_count = self.roster_total.max(snap.peers.len()) + 1;
        let fr = layout::frame(area, true);
        let mut page_label = None;
        let mut list_mode = false;

        if snap.peers.is_empty() {
            // The three centred lines: the invite link only when the app
            // origin is known (`--app-url`), never a guessed one.
            let (first, second) = match self.search_query() {
                Some(query) if in_count > 1 => (
                    format!("nobody matches \"{}\"", text::sanitize(query, MAX_SEARCH)),
                    Some(Span::new("esc clears the filter", self.theme.dim())),
                ),
                _ => (
                    "you're the only one here".to_owned(),
                    snap.invite_url.as_deref().map(|url| {
                        Span::new(
                            text::sanitize(url, text::MAX_NOTICE_GRAPHEMES),
                            self.theme.dim(),
                        )
                    }),
                ),
            };
            chrome::centered_lines(
                buf,
                fr.stage,
                &[Some(Span::new(first, self.theme.plain())), None, second],
            );
            self.nav = Nav::default();
        } else if let Some(id) = self.focus {
            match layout::fit(1, fr.stage) {
                Some(g) => {
                    let rect = layout::place(&g, 1, fr.stage)[0];
                    if let Some(p) = snap.peers.iter().find(|p| p.session_id == id) {
                        self.focus_caption = Some(self.draw_tile(buf, p, rect, g.video_h));
                    }
                    self.nav = Nav {
                        cols: 1,
                        per_page: 1,
                        pages: 1,
                    };
                }
                None => list_mode = true,
            }
        } else if let Some(sharer) = self
            .sharers
            .last()
            .and_then(|id| snap.peers.iter().find(|p| p.session_id == *id))
            .filter(|_| self.layout != Layout::List)
        {
            // A share takes the stage; every camera goes to the strip.
            match layout::speaker(snap.peers.len(), fr.stage) {
                Some(l) => {
                    let vh = l.big.height - 1;
                    self.focus_caption = Some(self.draw_screen(buf, sharer, l.big, vh));
                    let slots = l.strip.len();
                    let sel = self.selected_index.min(snap.peers.len() - 1);
                    let start = (sel + 1).saturating_sub(slots);
                    for (p, r) in snap.peers.iter().skip(start).zip(l.strip.iter()) {
                        self.draw_tile(buf, p, *r, layout::MIN_TILE_H);
                    }
                    self.nav = Nav {
                        cols: 1,
                        per_page: snap.peers.len(),
                        pages: 1,
                    };
                }
                None => list_mode = true,
            }
        } else {
            match self.layout {
                Layout::Grid => match layout::fit(snap.peers.len(), fr.stage) {
                    Some(g) => {
                        let pages = g.pages(snap.peers.len());
                        let page = (self.selected_index / g.per_page.max(1)).min(pages - 1);
                        let start = page * g.per_page;
                        let ids: Vec<&Tile> =
                            snap.peers.iter().skip(start).take(g.per_page).collect();
                        let rects = layout::place(&g, ids.len(), fr.stage);
                        let only = ids.len() == 1;
                        for (p, r) in ids.iter().zip(rects) {
                            let caption = self.draw_tile(buf, p, r, g.video_h);
                            if only || self.selected == Some(p.session_id) {
                                self.focus_caption = Some(caption);
                            }
                        }
                        if pages > 1 {
                            page_label = Some(format!("{}/{}", page + 1, pages));
                        }
                        self.nav = Nav {
                            cols: g.cols as usize,
                            per_page: g.per_page,
                            pages,
                        };
                    }
                    None => list_mode = true,
                },
                Layout::Speaker => {
                    let speaker_id = self.speaker.or(snap.peers.first().map(|p| p.session_id));
                    let big = snap.peers.iter().find(|p| Some(p.session_id) == speaker_id);
                    let others: Vec<&Tile> = snap
                        .peers
                        .iter()
                        .filter(|p| Some(p.session_id) != speaker_id)
                        .collect();
                    match (big, layout::speaker(others.len(), fr.stage)) {
                        (Some(big), Some(l)) => {
                            let vh = l.big.height - 1;
                            self.focus_caption = Some(self.draw_tile(buf, big, l.big, vh));
                            // Keep the selected peer inside the strip window.
                            let slots = l.strip.len();
                            let sel = others
                                .iter()
                                .position(|p| Some(p.session_id) == self.selected)
                                .unwrap_or(0);
                            let start = (sel + 1).saturating_sub(slots);
                            for (p, r) in others.iter().skip(start).zip(l.strip.iter()) {
                                self.draw_tile(buf, p, *r, layout::MIN_TILE_H);
                            }
                            self.nav = Nav {
                                cols: 1,
                                per_page: snap.peers.len(),
                                pages: 1,
                            };
                        }
                        _ => list_mode = true,
                    }
                }
                Layout::List => list_mode = true,
            }
        }

        if list_mode {
            self.visible.clear();
            self.drawn_seqs.clear();
            self.stage = None;
            self.drawn_stage_seq = None;
            self.focus_caption = None;
            self.render_list(buf, fr.stage, snap);
        }

        if let Some(r) = fr.roster {
            self.render_roster(buf, r, snap, in_count);
        }
        let self_spot = self.draw_self_view(buf, fr.stage, snap);

        // Header.
        let (state, state_style) = match snap.conn {
            Phase::Reconnecting { attempt } => {
                (format!("reconnecting ({attempt})"), self.theme.yellow())
            }
            _ => ("connected".to_owned(), self.theme.plain()),
        };
        let mut right = self.insecure_segment();
        right.push(Segment {
            span: Span::new(state, state_style),
            keep: 4,
        });
        if let Some(rtt) = rtt_label(&Link {
            rtt_ms: snap.rtt_ms,
            route: None,
        }) {
            right.push(Segment {
                span: Span::new(rtt, self.theme.dim()),
                keep: 0,
            });
        }
        // The stats overlay names the link: "WS websocket-us-east...".
        if let (true, Some(route)) = (self.stats, &snap.route) {
            right.push(Segment {
                span: Span::new(
                    format!("{} {}", route.transport_label(), route.host),
                    self.theme.dim(),
                ),
                keep: 0,
            });
        }
        right.push(Segment {
            span: Span::new(format!("{in_count} in call"), self.theme.dim()),
            keep: 3,
        });
        if snap.hosting.is_host() && snap.hosting.total > 0 {
            right.push(Segment {
                span: Span::new(
                    format!("{} waiting", snap.hosting.total),
                    self.theme.yellow(),
                ),
                keep: 5,
            });
        }
        if let Some(p) = page_label {
            right.push(Segment {
                span: Span::new(p, self.theme.dim()),
                keep: 2,
            });
        }
        if let Some(at) = snap.connected_at {
            right.push(Segment {
                span: Span::new(clock(now.saturating_duration_since(at)), self.theme.dim()),
                keep: 1,
            });
        }
        chrome::header(buf, fr.header, &meeting, right, &self.theme, &self.glyphs);

        // Footer.
        let left = self.footer_left(snap);
        let right = self.footer_right(snap, &meeting, now, area.width);
        chrome::footer(buf, fr.footer, left, right, &self.theme);

        if self.picker.is_some() {
            self.render_picker(buf, fr.stage, snap);
        }
        if self.waiting.is_some() {
            let names: Vec<String> = snap.peers.iter().map(peer_name).collect();
            let roster: Vec<label::PeerName<'_>> = snap
                .peers
                .iter()
                .zip(&names)
                .map(|(tile, name)| label::PeerName {
                    user_id: tile.user_id(),
                    name,
                })
                .collect();
            let known = host::Known {
                roster: &roster,
                me: snap.me.as_deref(),
                my_name: self.own_name.as_deref(),
            };
            if let Some(panel) = self.waiting.as_mut() {
                panel.render(
                    buf,
                    fr.stage,
                    &snap.hosting,
                    known,
                    &self.theme,
                    &self.glyphs,
                );
            }
        }
        if self.help {
            chrome::help(buf, fr.stage, snap.hosting.is_host(), &self.theme);
        }
        self_spot
    }

    /// Our camera, as the others see it, drawn over a corner of the stage
    /// (picture in picture) in every layout, off the focused tile's
    /// caption; `None` when it is off, hidden with `v`, or the stage is too
    /// small for it.
    fn draw_self_view(&mut self, buf: &mut Buffer, stage: Rect, snap: &Scene) -> Option<Rect> {
        let preview = snap.self_view.as_ref()?;
        if !self.self_view || !snap.local.cam_on {
            return None;
        }
        let ink = self
            .focus_caption
            .map(|row| ink(buf, row))
            .unwrap_or_default();
        let rect = layout::self_view(stage, &ink)?;
        let video = Rect {
            height: rect.height - 1,
            ..rect
        };
        let caption = Rect {
            y: video.bottom(),
            height: 1,
            ..rect
        };
        Clear.render(rect, buf);
        match slot_frame(preview.slot()).filter(|f| video_tile::frame_is_valid(f)) {
            Some(f) => {
                self.drawn_self_seq = Some(f.seq);
                preview.slot().mark_drawn(f.seq);
                VideoTile {
                    frame: &f,
                    theme: &self.theme,
                }
                .render(video_tile::centred(video, &f), buf);
            }
            None => {
                // `Some` so the first frame triggers a redraw.
                self.drawn_self_seq = Some(0);
                PlaceholderTile {
                    initials: "",
                    kind: Placeholder::WaitingForVideo,
                    theme: &self.theme,
                    ascii: self.ascii,
                }
                .render(video, buf);
            }
        }
        Caption {
            label: &Label::you_hosting(we_host(snap)),
            selected: false,
            speaking: false,
            flag: (!snap.local.mic_on).then_some("muted"),
            keep_flag: true,
            stale: false,
            theme: &self.theme,
            glyphs: &self.glyphs,
        }
        .render(caption, buf);
        Some(video)
    }

    fn render_picker(&mut self, buf: &mut Buffer, stage: Rect, snap: &Scene) {
        let Some(mut picker) = self.picker else {
            return;
        };
        let lists = &snap.device_lists;
        if lists.loaded && !picker.placed {
            for (i, kind) in PICKER_KINDS.into_iter().enumerate() {
                picker.rows[i] = listed(snap, kind)
                    .iter()
                    .position(|entry| in_use(snap, kind, entry))
                    .unwrap_or(0);
            }
            picker.placed = true;
        }
        self.picker = Some(picker);
        let empty = if lists.loaded {
            "none found"
        } else {
            "listing"
        };
        let sections: Vec<chrome::PickerSection<'_>> = PICKER_KINDS
            .into_iter()
            .enumerate()
            .map(|(i, kind)| chrome::PickerSection {
                title: match kind {
                    DeviceKind::Microphone => "microphone",
                    DeviceKind::Camera => "camera",
                    DeviceKind::Speaker => "speaker",
                },
                rows: listed(snap, kind)
                    .iter()
                    .map(|entry| {
                        (
                            text::sanitize(&entry.name, text::MAX_NAME_GRAPHEMES),
                            in_use(snap, kind, entry),
                        )
                    })
                    .collect(),
                cursor: picker.rows[i],
                empty,
            })
            .collect();
        // OS error text is not ours: sanitized like a notice.
        let status = match lists.errors.first() {
            Some(error) => text::sanitize(error, text::MAX_NOTICE_GRAPHEMES),
            None => "j k move  h l section  enter use  esc close".to_owned(),
        };
        chrome::picker(
            buf,
            stage,
            &sections,
            picker.section,
            &status,
            &self.theme,
            &self.glyphs,
        );
    }

    fn render_precall(
        &mut self,
        buf: &mut Buffer,
        area: Rect,
        snap: &Scene,
        meeting: &str,
        now: Instant,
    ) {
        let fr = layout::frame(area, false);
        let (label, line) = match &snap.conn {
            Phase::Joining => ("joining", format!("joining {meeting}")),
            Phase::WaitingForMeeting => (
                "waiting",
                format!("waiting for the host to start {meeting}"),
            ),
            Phase::WaitingForHost => (
                "waiting room",
                "waiting for the host to let you in".to_owned(),
            ),
            Phase::Connecting { attempt } if *attempt > 1 => {
                ("connecting", format!("connecting to relay ({attempt})"))
            }
            Phase::Connecting { .. } => ("connecting", "connecting to relay".to_owned()),
            Phase::Ended { reason, .. } => {
                ("ended", text::sanitize(reason, text::MAX_NOTICE_GRAPHEMES))
            }
            Phase::Connected | Phase::Reconnecting { .. } => ("", String::new()),
        };
        let frames = self.glyphs.spinner;
        let i = if self.no_anim {
            0
        } else {
            (now.saturating_duration_since(self.epoch).as_millis() / 100) as usize % frames.len()
        };
        let spinner = Span::new(format!("{} {line}", frames[i]), self.theme.plain());
        chrome::centered_lines(buf, fr.stage, &[Some(spinner)]);

        let since = now.saturating_duration_since(self.state_since.1);
        let mut right = self.insecure_segment();
        right.extend([
            Segment {
                span: Span::new(label, self.theme.plain()),
                keep: 4,
            },
            Segment {
                span: Span::new(clock(since), self.theme.dim()),
                keep: 1,
            },
        ]);
        chrome::header(buf, fr.header, meeting, right, &self.theme, &self.glyphs);
        if self.leaving_since.is_some() {
            let leaving = Span::new(format!("leaving{}", self.glyphs.ellipsis), self.theme.dim());
            chrome::footer(
                buf,
                fr.footer,
                vec![leaving],
                FooterRight::None,
                &self.theme,
            );
        } else {
            // One hint, key and word one space apart like the call footer.
            let (x, y) = (fr.footer.x + 1, fr.footer.y);
            buf.set_stringn(x, y, "q", 1, self.theme.bold());
            buf.set_stringn(x + 2, y, "give up", 7, self.theme.dim());
        }
        self.nav = Nav::default();
    }

    fn footer_left(&self, snap: &Scene) -> Vec<Span> {
        let l = &snap.local;
        let mic = if !snap.devices.mic.usable() {
            Span::new("no mic", self.theme.dim())
        } else if l.mic_on {
            let bar = if self.no_anim {
                MIC_BARS[0]
            } else {
                MIC_BARS[mic_bar(snap.mic_level)]
            };
            Span::new(format!("mic on {bar}"), self.theme.plain())
        } else if self.theme.chrome_color {
            Span::new("mic off", self.theme.red())
        } else {
            Span::new("MIC OFF", self.theme.red())
        };
        let cam = if !snap.devices.cam.usable() {
            Span::new("no cam", self.theme.dim())
        } else if l.cam_on {
            Span::new("cam on", self.theme.plain())
        } else {
            Span::new("cam off", self.theme.plain())
        };
        vec![mic, cam]
    }

    fn footer_right(&self, snap: &Scene, meeting: &str, now: Instant, cols: u16) -> FooterRight {
        if self.leaving_since.is_some() {
            return FooterRight::Text(Span::new(
                format!("leaving{}", self.glyphs.ellipsis),
                self.theme.dim(),
            ));
        }
        if self.confirm_leave {
            // The host leaving does not end the meeting; say so.
            let prompt = if we_host(snap) {
                "leave? the meeting keeps running  y/n".to_owned()
            } else {
                format!("leave {meeting}? y/n")
            };
            return FooterRight::Text(Span::new(prompt, self.theme.bold()));
        }
        if self.confirm_end {
            return FooterRight::Text(Span::new(
                "end the meeting for everyone? y/n",
                self.theme.bold(),
            ));
        }
        if let Some(shown) = &self.confirm_admit_all {
            let total = snap.hosting.total as usize;
            let prompt = match shown.len() {
                1 if total <= 1 => "admit the 1 person waiting? y/n".to_owned(),
                n if total > n => format!("admit the {n} listed of {total} waiting? y/n"),
                n => format!("admit all {n} waiting? y/n"),
            };
            return FooterRight::Text(Span::new(prompt, self.theme.bold()));
        }
        if let Some(search) = self.search.as_ref().filter(|s| s.editing) {
            let query = text::sanitize(&search.query, MAX_SEARCH);
            return FooterRight::Text(Span::new(
                format!("find: {query}_  enter keep  esc clear"),
                self.theme.bold(),
            ));
        }
        if let Some(n) = self.notice(snap, now) {
            return FooterRight::Text(Span::new(n, self.theme.dim()));
        }
        if let Some(query) = self.search_query() {
            let query = text::sanitize(query, MAX_SEARCH);
            return FooterRight::Text(Span::new(
                format!(
                    "\"{query}\": {} of {}  esc clears",
                    snap.peers.len(),
                    self.roster_total
                ),
                self.theme.dim(),
            ));
        }
        let mut hints = if cols >= 100 {
            chrome::HINTS_LONG.to_vec()
        } else {
            chrome::HINTS_SHORT.to_vec()
        };
        if snap.hosting.is_host() {
            // Before `? help` and `q leave`, which stay longest.
            hints.insert(hints.len() - 2, ("w", "waiting"));
        }
        FooterRight::Hints(hints)
    }

    /// Draws `peer`'s camera tile; returns its caption row.
    fn draw_tile(&mut self, buf: &mut Buffer, peer: &Tile, rect: Rect, video_h: u16) -> Rect {
        let video = Rect {
            height: video_h.min(rect.height.saturating_sub(1)),
            ..rect
        };
        let caption = Rect {
            y: video.bottom(),
            height: 1,
            ..rect
        };
        let id = peer.session_id;
        self.visible.push((id, video.width, video.height * 2));

        let frame = if peer.video_enabled() {
            current_frame(peer)
        } else {
            None
        };
        if let Some(f) = &frame {
            self.drawn_seqs.insert(id, f.seq);
            peer.video.mark_drawn(f.seq);
        }
        let placeholder = match (peer.video_enabled(), peer.status(), &frame) {
            // First: nothing it sends can be shown, whatever it last said.
            _ if peer.view.unreadable => Some(Placeholder::Encrypted),
            (false, ..) => Some(Placeholder::CameraOff),
            (true, PeerStatus::Undecodable, _) => Some(Placeholder::Unsupported),
            (true, PeerStatus::Vp8, _) => Some(Placeholder::Vp8),
            (true, PeerStatus::Retrying, _) => Some(Placeholder::Retrying),
            // Before the frame check: a paused tile may still hold its last picture.
            (true, PeerStatus::Paused, _) => Some(Placeholder::Paused),
            (true, _, Some(f)) if video_tile::frame_is_valid(f) => None,
            (true, ..) => Some(Placeholder::WaitingForVideo),
        };
        match (placeholder, &frame) {
            (None, Some(f)) => {
                VideoTile {
                    frame: f,
                    theme: &self.theme,
                }
                .render(video, buf);
                if self.stats && peer.video.overloaded() {
                    let label = video_tile::TOO_SLOW_LABEL;
                    video_tile::draw_stats_text(buf, video, label, &self.theme);
                } else if self.stats {
                    video_tile::draw_stats(buf, video, peer.stats, &self.theme);
                }
            }
            (kind, _) => {
                let initials = text::initials(&peer_name(peer));
                PlaceholderTile {
                    initials: &initials,
                    kind: kind.unwrap_or(Placeholder::WaitingForVideo),
                    theme: &self.theme,
                    ascii: self.ascii,
                }
                .render(video, buf);
                // The overlay says the state where the numbers would be.
                let said = match kind {
                    Some(kind @ (Placeholder::Encrypted | Placeholder::Vp8)) => Some(kind.label()),
                    _ if peer.video.overloaded() => Some(video_tile::TOO_SLOW_LABEL),
                    _ => None,
                };
                if let (true, Some(label)) = (self.stats, said) {
                    video_tile::draw_stats_text(buf, video, label, &self.theme);
                }
            }
        }
        Caption {
            label: &peer.label,
            selected: self.selected == Some(id),
            speaking: self.is_speaking(id),
            flag: peer_flag(peer),
            keep_flag: false,
            stale: peer.status() == PeerStatus::Stale,
            theme: &self.theme,
            glyphs: &self.glyphs,
        }
        .render(caption, buf);
        caption
    }

    /// The sharer's screen on stage: its frame letterboxed in `rect`, its
    /// label and our own tag under it. Returns the caption row.
    fn draw_screen(&mut self, buf: &mut Buffer, peer: &Tile, rect: Rect, video_h: u16) -> Rect {
        let video = Rect {
            height: video_h.min(rect.height.saturating_sub(1)),
            ..rect
        };
        let caption = Rect {
            y: video.bottom(),
            height: 1,
            ..rect
        };
        let id = peer.session_id;
        self.stage = Some((id, video.width, video.height * 2));
        // Only a live share shows a picture: a share that restarts must
        // not show the last one's final frame.
        let frame = match peer.view.screen {
            StreamState::Live => slot_frame(&peer.screen),
            _ => None,
        };
        if let Some(f) = &frame {
            self.drawn_stage_seq = Some(f.seq);
            peer.screen.mark_drawn(f.seq);
        }
        match frame.as_ref().filter(|f| video_tile::frame_is_valid(f)) {
            Some(f) => VideoTile {
                frame: f,
                theme: &self.theme,
            }
            .render(video_tile::centred(video, f), buf),
            None => {
                let kind = match peer.view.screen {
                    StreamState::Undecodable => Placeholder::Unsupported,
                    StreamState::Vp8 => Placeholder::Vp8,
                    StreamState::Retrying => Placeholder::Retrying,
                    StreamState::Paused => Placeholder::Paused,
                    _ => Placeholder::WaitingForVideo,
                };
                let initials = text::initials(&peer_name(peer));
                PlaceholderTile {
                    initials: &initials,
                    kind,
                    theme: &self.theme,
                    ascii: self.ascii,
                }
                .render(video, buf);
            }
        }
        if self.stats && peer.screen.overloaded() {
            video_tile::draw_stats_text(buf, video, video_tile::TOO_SLOW_LABEL, &self.theme);
        }
        Caption {
            label: &peer.label,
            selected: false,
            speaking: self.is_speaking(id),
            flag: Some(SCREEN_TAG),
            keep_flag: true,
            stale: peer.status() == PeerStatus::Stale,
            theme: &self.theme,
            glyphs: &self.glyphs,
        }
        .render(caption, buf);
        caption
    }

    fn render_list(&mut self, buf: &mut Buffer, stage: Rect, snap: &Scene) {
        if stage.height < 2 || stage.width < 4 {
            return;
        }
        let rows = (stage.height - 1 - layout::MARGIN_BOTTOM.min(stage.height - 1)).max(1) as usize;
        let sel = self.selected_index.min(snap.peers.len().saturating_sub(1));
        let start = (sel + 1).saturating_sub(rows);
        for (i, p) in snap.peers.iter().skip(start).take(rows).enumerate() {
            let speaking = self.is_speaking(p.session_id);
            let flag = if speaking {
                Some("speaking")
            } else if p.view.unreadable {
                Some(ENCRYPTED_FLAG)
            } else if !p.audio_enabled() {
                Some("muted")
            } else if !p.video_enabled() {
                Some("cam off")
            } else {
                None
            };
            let row = Rect::new(stage.x + 1, stage.y + 1 + i as u16, stage.width - 2, 1);
            if start + i == sel {
                self.focus_caption = Some(row);
            }
            Caption {
                label: &p.label,
                selected: self.selected == Some(p.session_id),
                speaking,
                flag,
                keep_flag: true,
                stale: p.status() == PeerStatus::Stale,
                theme: &self.theme,
                glyphs: &self.glyphs,
            }
            .render(row, buf);
        }
        self.nav = Nav {
            cols: 1,
            per_page: rows,
            pages: snap.peers.len().div_ceil(rows).max(1),
        };
    }

    fn render_roster(&self, buf: &mut Buffer, area: Rect, snap: &Scene, in_count: usize) {
        let you = Label::you_hosting(we_host(snap));
        let mut entries = Vec::with_capacity(snap.peers.len() + 1);
        entries.push(RosterEntry {
            label: &you,
            speaking: false,
            flag: (!snap.local.mic_on).then_some("muted"),
        });
        for p in &snap.peers {
            entries.push(RosterEntry {
                label: &p.label,
                speaking: self.is_speaking(p.session_id),
                flag: if p.view.unreadable {
                    Some(ENCRYPTED_FLAG)
                } else if !p.audio_enabled() {
                    Some("muted")
                } else if !p.video_enabled() {
                    Some("cam off")
                } else {
                    None
                },
            });
        }
        chrome::roster(
            buf,
            area,
            &format!("{in_count} in call"),
            &entries,
            &self.theme,
            &self.glyphs,
        );
    }
}

/// Who the waiting list shows, in its order: what an admit-all prompt
/// asks about.
fn listed_waiting(hosting: &HostView) -> Vec<Arc<str>> {
    hosting
        .waiting
        .iter()
        .map(|waiter| waiter.user_id.clone())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::call::state::FrameSlot;
    use crate::call::tui::color::Depth;
    use crate::call::tui::ColorMode;
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;
    use std::sync::atomic::AtomicU32;
    use videocall_core::view::{
        DeviceState, Devices, Local, PeerIdentity, PeerStats, PeerView, StreamState,
    };

    const THEME: Theme = Theme {
        depth: Depth::TrueColor,
        chrome_color: true,
    };

    fn opts() -> TuiOptions {
        TuiOptions {
            color: ColorMode::Never,
            ascii: false,
            no_anim: true,
            bell: false,
            osc52: false,
            ..TuiOptions::default()
        }
    }

    struct P {
        name: &'static str,
        cam: bool,
        mic: bool,
    }

    fn p(name: &'static str, cam: bool, mic: bool) -> P {
        P { name, cam, mic }
    }

    fn peer(i: usize, spec: &P) -> Tile {
        Tile {
            session_id: 100 + i as u64,
            label: Arc::new(Label::named(spec.name)),
            view: PeerView {
                identity: PeerIdentity::Verified {
                    user_id: Arc::from(format!("user{i}")),
                },
                display_name: Arc::from(spec.name),
                audio: spec.mic,
                camera: if spec.cam {
                    StreamState::Live
                } else {
                    StreamState::Off
                },
                screen: StreamState::Off,
                stale: false,
                unreadable: false,
            },
            is_speaking: false,
            level: Arc::new(AtomicU32::new(0)),
            video: Arc::new(FrameSlot::default()),
            screen: Arc::new(FrameSlot::default()),
            stats: PeerStats::of(24.0, 610.0, 0.2),
        }
    }

    fn snapshot(conn: Phase, peers: &[P], now: Instant) -> Scene {
        Scene {
            conn,
            meeting_id: Arc::from("standup-42"),
            rtt_ms: Some(48),
            route: None,
            connected_at: Some(now - Duration::from_secs(252)),
            local: Local {
                mic_on: true,
                cam_on: true,
                ..Local::default()
            },
            devices: Devices {
                mic: DeviceState::Available,
                cam: DeviceState::Available,
            },
            mic_level: 0.6,
            peers: labelled(peers.iter().enumerate().map(|(i, s)| peer(i, s)).collect()),
            notice: None,
            me: None,
            self_view: None,
            choices: Default::default(),
            device_lists: Default::default(),
            hosting: Default::default(),
            invite_url: Some(Arc::from("https://app.videocall.rs/meeting/standup-42")),
        }
    }

    fn labelled(mut tiles: Vec<Tile>) -> Vec<Tile> {
        crate::call::tui::scene::label_tiles(&mut tiles, None, None);
        tiles
    }

    fn fill_frames(app: &App, snap: &Scene) {
        for (id, w, h) in app.visible() {
            if let Some(peer) = snap.peers.iter().find(|p| p.session_id == *id) {
                let len = *w as usize * *h as usize * 3;
                *peer.video.0.lock().unwrap() = Some(Arc::new(TileFrame {
                    w: *w,
                    h: *h,
                    rgb: vec![128u8; len].into_boxed_slice(),
                    seq: 1,
                    decoded_at: Instant::now(),
                }));
            }
        }
    }

    /// Render twice (first pass announces sizes, then frames arrive) and
    /// return the screen as text, with `▀` cells shown as `▒` like the mocks.
    fn screen(app: &mut App, snap: &Scene, cols: u16, rows: u16, now: Instant) -> Vec<String> {
        let mut term = Terminal::new(TestBackend::new(cols, rows)).unwrap();
        term.draw(|f| app.render(f, snap, now)).unwrap();
        fill_frames(app, snap);
        term.draw(|f| app.render(f, snap, now)).unwrap();
        let buf = term.backend().buffer().clone();
        buffer_lines(&buf)
    }

    fn buffer_lines(buf: &Buffer) -> Vec<String> {
        let a = buf.area;
        (a.y..a.bottom())
            .map(|y| {
                let mut s = String::new();
                let mut skip = 0;
                for x in a.x..a.right() {
                    if skip > 0 {
                        skip -= 1;
                        continue;
                    }
                    let sym = buf[(x, y)].symbol();
                    s.push_str(if sym == "▀" { "▒" } else { sym });
                    skip = text::width(sym).saturating_sub(1);
                }
                s
            })
            .collect()
    }

    fn key(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE)
    }

    /// `i` names the elected link in the header: transport, then host.
    #[test]
    fn the_stats_overlay_names_the_transport_and_relay() {
        let now = Instant::now();
        let mut snap = snapshot(Phase::Connected, &[p("Alice Chen", true, true)], now);
        snap.route = Some(videocall_core::view::Route {
            transport: videocall_core::model::TransportKind::WebSocket,
            host: Arc::from("ws.example"),
        });
        let mut app = App::new(&opts(), THEME, now);
        let hidden = screen(&mut app, &snap, 120, 24, now);
        assert!(!hidden[0].contains("ws.example"), "{}", hidden[0]);
        app.set_stats(true);
        let shown = screen(&mut app, &snap, 120, 24, now);
        assert!(shown[0].contains("48ms  WS ws.example"), "{}", shown[0]);
    }

    #[test]
    fn mock_80x24_one_peer() {
        let now = Instant::now();
        let snap = snapshot(Phase::Connected, &[p("Alice Chen", true, true)], now);
        let mut app = App::new(&opts(), THEME, now);
        let lines = screen(&mut app, &snap, 80, 24, now);
        let video = format!("   {}   ", "▒".repeat(74));
        let mut want = vec![
            " videocall  standup-42                        connected  48ms  2 in call  04:12 "
                .to_owned(),
        ];
        want.extend(std::iter::repeat_n(video, 20));
        want.push(format!("   ›  Alice Chen{}", " ".repeat(64)));
        want.push(" ".repeat(80));
        want.push(
            " mic on ▁  cam on                        m mic  c cam  f focus  ? help  q leave "
                .to_owned(),
        );
        assert_eq!(lines, want);
        assert_eq!(app.visible(), &[(100, 74, 40)]);
    }

    /// A peer whose payload encryption we cannot read: the tile says so in
    /// the app's words (no brackets), over any picture it once had, and the
    /// stats overlay says the same where the fps would be.
    #[test]
    fn an_encrypted_peer_says_so_on_its_tile_and_in_the_stats() {
        let now = Instant::now();
        let mut snap = snapshot(Phase::Connected, &[p("Alice Chen", true, true)], now);
        snap.peers[0].view.unreadable = true;
        snap.peers[0].view.camera = StreamState::Off;
        let mut app = App::new(&opts(), THEME, now);
        let lines = screen(&mut app, &snap, 80, 24, now);
        let says = |lines: &[String]| {
            lines
                .iter()
                .filter(|l| l.contains("encrypted, can't show"))
                .count()
        };
        assert_eq!(says(&lines), 1, "{lines:#?}");
        assert!(!lines.iter().any(|l| l.contains("fps")));
        assert!(!lines.iter().any(|l| l.contains("camera off")));
        let caption = lines
            .iter()
            .find(|l| l.contains("Alice Chen"))
            .expect("a caption");
        assert!(caption.trim_end().ends_with("encrypted"), "{caption}");
        assert!(!lines.iter().any(|l| l.contains('[')), "{lines:#?}");
        app.set_stats(true);
        let lines = screen(&mut app, &snap, 80, 24, now);
        assert_eq!(says(&lines), 2, "tile and overlay: {lines:#?}");
        assert!(!lines.iter().any(|l| l.contains("fps")));
    }

    #[test]
    fn paused_tile_says_so_even_with_a_stale_picture() {
        let now = Instant::now();
        let mut snap = snapshot(Phase::Connected, &[p("Alice Chen", true, true)], now);
        snap.peers[0].view.camera = StreamState::Paused;
        let mut app = App::new(&opts(), THEME, now);
        // `screen` fills the slot with a picture; Paused must still win.
        let lines = screen(&mut app, &snap, 80, 24, now);
        assert!(
            lines.iter().any(|l| l.contains("video paused")),
            "{lines:#?}"
        );
        assert!(!lines.iter().any(|l| l.contains("▒")));
    }

    #[test]
    fn mock_80x24_four_peers_two_cameras_off() {
        let now = Instant::now();
        let snap = snapshot(
            Phase::Connected,
            &[
                p("Alice Chen", true, true),
                p("Bob Martinez", false, true),
                p("Priya Raman", true, false),
                p("Jonas Berg", false, false),
            ],
            now,
        );
        let mut app = App::new(&opts(), THEME, now);
        let lines = screen(&mut app, &snap, 80, 24, now);
        let v = "▒".repeat(35);
        let top = format!("╭{}╮", "─".repeat(33));
        let blank = format!("│{}│", " ".repeat(33));
        let bot = format!("╰{}╯", "─".repeat(33));
        let row = |l: &str, r: &str| format!("    {l}  {r}    ");
        let mut want = vec![
            " videocall  standup-42                        connected  48ms  5 in call  04:12 "
                .to_owned(),
            row(&v, &top),
            row(&v, &blank),
            row(&v, &blank),
            row(&v, &format!("│{}BM{}│", " ".repeat(15), " ".repeat(16))),
            row(
                &v,
                &format!("│{}camera off{}│", " ".repeat(11), " ".repeat(12)),
            ),
            row(&v, &blank),
            row(&v, &blank),
            row(&v, &blank),
            row(&v, &bot),
            format!(
                "    ›  Alice Chen{}Bob Martinez{}",
                " ".repeat(27),
                " ".repeat(24)
            ),
            " ".repeat(80),
            row(&v, &top),
            row(&v, &blank),
            row(&v, &blank),
            row(&v, &format!("│{}JB{}│", " ".repeat(15), " ".repeat(16))),
            row(
                &v,
                &format!("│{}camera off{}│", " ".repeat(11), " ".repeat(12)),
            ),
            row(&v, &blank),
            row(&v, &blank),
            row(&v, &blank),
            row(&v, &bot),
            format!(
                "       Priya Raman{}muted     Jonas Berg{}muted    ",
                " ".repeat(16),
                " ".repeat(17)
            ),
            " ".repeat(80),
            " mic on ▁  cam on                        m mic  c cam  f focus  ? help  q leave "
                .to_owned(),
        ];
        assert_eq!(lines.len(), want.len());
        for (i, (got, exp)) in lines.iter().zip(want.iter_mut()).enumerate() {
            assert_eq!(got, exp, "row {i}");
        }
        // Camera-off tiles are still announced: same footprint, no decode cost.
        assert_eq!(app.visible().len(), 4);
    }

    #[test]
    fn mock_list_mode_with_cjk_name() {
        let now = Instant::now();
        let snap = snapshot(
            Phase::Connected,
            &[
                p("Alice Chen", true, true),
                p("Bob Martinez", true, true),
                p("佐藤 花子", true, false),
                p("Omar Haddad the very long name indeed", false, true),
            ],
            now,
        );
        let mut app = App::new(&opts(), THEME, now);
        app.on_key(key('g'), &snap, now);
        app.on_key(key('g'), &snap, now);
        assert_eq!(app.layout, Layout::List);
        let lines = screen(&mut app, &snap, 60, 14, now);
        assert_eq!(lines[2], format!(" ›  Alice Chen{}", " ".repeat(46)));
        assert_eq!(lines[4], format!("    佐藤 花子{}muted ", " ".repeat(41)));
        assert_eq!(
            lines[5],
            format!(
                "    Omar Haddad the very long name indeed{}cam off ",
                " ".repeat(11)
            )
        );
        assert!(app.visible().is_empty());
    }

    #[test]
    fn mock_alone() {
        let now = Instant::now();
        let snap = snapshot(Phase::Connected, &[], now);
        let mut app = App::new(&opts(), THEME, now);
        let lines = screen(&mut app, &snap, 80, 24, now);
        assert_eq!(
            lines[0].trim_end(),
            " videocall  standup-42                        connected  48ms  1 in call  04:12"
        );
        assert_eq!(
            lines[10].trim_end(),
            format!("{}you're the only one here", " ".repeat(28))
        );
        assert_eq!(
            lines[12].trim_end(),
            format!(
                "{}https://app.videocall.rs/meeting/standup-42",
                " ".repeat(18)
            )
        );
        for (i, l) in lines.iter().enumerate() {
            if ![0, 10, 12, 23].contains(&i) {
                assert_eq!(l.trim(), "", "row {i}");
            }
        }
    }

    #[test]
    fn mock_waiting_room() {
        let now = Instant::now();
        let snap = snapshot(Phase::WaitingForHost, &[], now);
        let mut app = App::new(&opts(), THEME, now - Duration::from_secs(130));
        app.state_since = (StateKind::WaitingForHost, now - Duration::from_secs(130));
        let lines = screen(&mut app, &snap, 80, 24, now);
        assert_eq!(
            lines[0],
            " videocall  standup-42                                      waiting room  02:10 "
        );
        assert_eq!(
            lines[11].trim_end(),
            format!("{}⠋ waiting for the host to let you in", " ".repeat(22))
        );
        assert_eq!(lines[23].trim_end(), " q give up");
    }

    #[test]
    fn too_small() {
        let now = Instant::now();
        let snap = snapshot(Phase::Connected, &[p("A", true, true)], now);
        let mut app = App::new(&opts(), THEME, now);
        let lines = screen(&mut app, &snap, 19, 4, now);
        assert_eq!(lines[0], "terminal too small ");
    }

    /// End to end: our own roster row is a marker, so a peer
    /// named `You` shows as a name with its user id, not as us.
    #[test]
    fn a_peer_named_you_is_not_our_roster_row() {
        let now = Instant::now();
        let snap = snapshot(
            Phase::Connected,
            &[p("You", true, true), p("Ana", true, true)],
            now,
        );
        let mut app = App::new(&opts(), THEME, now);
        let lines = screen(&mut app, &snap, 160, 40, now);
        let text = lines.join("\n");
        assert!(text.contains("[you]"), "{text}");
        assert!(text.contains("You [user0]"), "{text}");
        assert!(!text.contains("[user1]"), "a unique name stays bare");
    }

    #[test]
    fn an_unverified_peer_never_shows_its_claimed_name() {
        let now = Instant::now();
        let mut snap = snapshot(Phase::Connected, &[p("Host Admin", true, true)], now);
        snap.peers[0].view.identity = PeerIdentity::Unverified;
        assert_eq!(peer_name(&snap.peers[0]), UNVERIFIED_NAME);
    }

    #[test]
    fn hostile_names_cannot_escape_their_cell_range() {
        let now = Instant::now();
        let snap = snapshot(
            Phase::Connected,
            &[p("\x1b[2J\x1b]0;owned\x07\u{202e}Eve\x1b[31m", true, true)],
            now,
        );
        let mut app = App::new(&opts(), THEME, now);
        let lines = screen(&mut app, &snap, 80, 24, now);
        assert_eq!(lines[21].trim_end(), "   ›  Eve");
        for l in &lines {
            assert!(!l.chars().any(|c| c.is_control()));
        }
    }

    #[test]
    fn selection_follows_session_id_across_joins_and_leaves() {
        let now = Instant::now();
        let (a, b, c) = (
            peer(0, &p("A", true, true)),
            peer(1, &p("B", true, true)),
            peer(2, &p("C", true, true)),
        );
        let with = |peers: Vec<Tile>| Scene {
            peers,
            ..snapshot(Phase::Connected, &[], now)
        };
        let snap = with(vec![a.clone(), b.clone(), c.clone()]);
        let mut app = App::new(&opts(), THEME, now);
        app.reconcile(&snap);
        app.on_key(key('l'), &snap, now);
        assert_eq!(app.selected, Some(101));
        // A leaves: B keeps the selection even though its index moved.
        app.reconcile(&with(vec![b.clone(), c.clone()]));
        assert_eq!(app.selected, Some(101));
        assert_eq!(app.selected_index, 0);
        // B leaves too: selection lands on the neighbour.
        app.reconcile(&with(vec![c.clone()]));
        assert_eq!(app.selected, Some(102));
    }

    #[test]
    fn paging_moves_selection_by_page() {
        let now = Instant::now();
        let specs: Vec<P> = (0..12).map(|_| p("X", true, true)).collect();
        let snap = snapshot(Phase::Connected, &specs, now);
        let mut app = App::new(&opts(), THEME, now);
        let lines = screen(&mut app, &snap, 80, 24, now);
        assert!(lines[0].contains("13 in call  1/3"));
        app.on_key(key(']'), &snap, now);
        assert_eq!(app.selected, Some(104));
        let lines = screen(&mut app, &snap, 80, 24, now);
        assert!(lines[0].contains("2/3"));
        app.on_key(key(']'), &snap, now);
        app.on_key(key(']'), &snap, now);
        assert_eq!(app.selected, Some(108));
        app.on_key(key('['), &snap, now);
        assert_eq!(app.selected, Some(104));
    }

    /// `snap` as the host would see it, with `waiting` in the room.
    fn hosting(mut snap: Scene, waiting: &[(&str, &str)]) -> Scene {
        use videocall_core::model::HostRole;
        use videocall_core::view::{HostView, Waiter};
        snap.me = Some(Arc::from("me@x"));
        snap.hosting = HostView {
            host_user: Some(Arc::from("me@x")),
            role: HostRole::Host,
            waiting_room: Some(true),
            total: waiting.len() as u32,
            waiting: waiting
                .iter()
                .map(|(id, name)| Waiter {
                    user_id: Arc::from(*id),
                    display_name: Arc::from(*name),
                    pending: None,
                })
                .collect(),
            ..HostView::default()
        };
        snap
    }

    #[test]
    fn the_host_sees_who_waits_and_lets_them_in() {
        let now = Instant::now();
        let base = snapshot(Phase::Connected, &[p("Ana", true, true)], now);
        let snap = hosting(base, &[("dave@x", "Dave\u{1b}[2J"), ("erin@x", "Erin")]);
        let mut app = App::new(&opts(), THEME, now);
        let lines = screen(&mut app, &snap, 80, 24, now);
        assert!(lines[0].contains("2 waiting"), "{}", lines[0]);
        assert!(lines[23].contains("w waiting"), "{}", lines[23]);
        assert!(lines[23].contains("q leave"), "fits at 80: {}", lines[23]);
        assert_eq!(app.on_key(key('w'), &snap, now), Action::Redraw);
        assert!(app.waiting_open());
        let lines = screen(&mut app, &snap, 80, 24, now);
        let text = lines.join("\n");
        assert!(text.contains("waiting room on  2 waiting"), "{text}");
        assert!(text.contains("Dave [dave@x]"), "{text}");
        assert!(!text.contains('\u{1b}'));
        assert_eq!(
            app.on_key(key('a'), &snap, now),
            Action::Send(UiCommand::Host(HostAction::Admit {
                user: videocall_core::model::UserId::new("dave@x")
            }))
        );
        assert_eq!(app.on_key(key('w'), &snap, now), Action::Redraw);
        assert!(!app.waiting_open());
        // The roster and self view say we host.
        let lines = screen(&mut app, &snap, 160, 30, now);
        assert!(lines.join("\n").contains("[you, host]"));
    }

    #[test]
    fn ending_for_all_asks_apart_from_leaving() {
        let now = Instant::now();
        let snap = hosting(snapshot(Phase::Connected, &[p("A", true, true)], now), &[]);
        let mut app = App::new(&opts(), THEME, now);
        app.on_key(key('q'), &snap, now);
        let lines = screen(&mut app, &snap, 80, 24, now);
        assert!(
            lines[23].ends_with("leave? the meeting keeps running  y/n "),
            "{}",
            lines[23]
        );
        assert_eq!(app.on_key(key('n'), &snap, now), Action::Redraw);
        assert_eq!(app.on_key(key('E'), &snap, now), Action::Redraw);
        let lines = screen(&mut app, &snap, 80, 24, now);
        assert!(lines[23].ends_with("end the meeting for everyone? y/n "));
        assert_eq!(
            app.on_key(key('y'), &snap, now),
            Action::Send(UiCommand::Host(HostAction::EndMeeting))
        );
        app.on_key(key('E'), &snap, now);
        assert_eq!(app.on_key(key('n'), &snap, now), Action::Redraw);
        assert_eq!(app.leaving_since(), None, "no is no");
    }

    /// `--insecure-skip-verify` is on the header for the whole call,
    /// before and after connecting, and outlasts everything else there.
    #[test]
    fn an_unverified_relay_is_on_the_header() {
        let now = Instant::now();
        let options = TuiOptions {
            insecure: true,
            ..opts()
        };
        for phase in [Phase::Connecting { attempt: 1 }, Phase::Connected] {
            let snap = snapshot(phase, &[p("A", true, true)], now);
            let mut app = App::new(&options, THEME, now);
            let lines = screen(&mut app, &snap, 40, 12, now);
            assert!(lines[0].contains("TLS NOT VERIFIED"), "{}", lines[0]);
        }
        let snap = snapshot(Phase::Connected, &[p("A", true, true)], now);
        let mut app = App::new(&opts(), THEME, now);
        let lines = screen(&mut app, &snap, 80, 12, now);
        assert!(!lines[0].contains("NOT VERIFIED"));
    }

    /// Admitting everyone asks first, like ending for all.
    #[test]
    fn admitting_everyone_asks_first() {
        let now = Instant::now();
        let snap = hosting(
            snapshot(Phase::Connected, &[p("A", true, true)], now),
            &[("dave@x", "Dave"), ("erin@x", "Erin")],
        );
        let mut app = App::new(&opts(), THEME, now);
        app.on_key(key('w'), &snap, now);
        assert_eq!(app.on_key(key('A'), &snap, now), Action::Redraw);
        let lines = screen(&mut app, &snap, 80, 24, now);
        assert!(
            lines[23].ends_with("admit all 2 waiting? y/n "),
            "{}",
            lines[23]
        );
        assert_eq!(app.on_key(key('n'), &snap, now), Action::Redraw, "no is no");
        assert_eq!(app.on_key(key('A'), &snap, now), Action::Redraw);
        assert_eq!(
            app.on_key(key('y'), &snap, now),
            admits(&["dave@x", "erin@x"]),
            "exactly the people shown, one admit each"
        );
    }

    fn admits(users: &[&str]) -> Action {
        Action::SendAll(
            users
                .iter()
                .map(|user| {
                    UiCommand::Host(HostAction::Admit {
                        user: videocall_core::model::UserId((*user).into()),
                    })
                })
                .collect(),
        )
    }

    /// Someone joins the waiting room between the prompt and `y`: nobody
    /// is admitted unseen; the prompt asks again with the new count.
    #[test]
    fn a_newcomer_after_the_prompt_is_not_admitted_unseen() {
        let now = Instant::now();
        let base = snapshot(Phase::Connected, &[p("A", true, true)], now);
        let two = hosting(base.clone(), &[("dave@x", "Dave"), ("erin@x", "Erin")]);
        let mut app = App::new(&opts(), THEME, now);
        app.on_key(key('w'), &two, now);
        assert_eq!(app.on_key(key('A'), &two, now), Action::Redraw);
        let three = hosting(
            base,
            &[("dave@x", "Dave"), ("erin@x", "Erin"), ("mal@x", "Mal")],
        );
        assert_eq!(
            app.on_key(key('y'), &three, now),
            Action::Redraw,
            "the list changed: no admits"
        );
        let lines = screen(&mut app, &three, 80, 24, now);
        assert!(
            lines[23].ends_with("admit all 3 waiting? y/n "),
            "{}",
            lines[23]
        );
        assert_eq!(
            app.on_key(key('y'), &three, now),
            admits(&["dave@x", "erin@x", "mal@x"])
        );
    }

    #[test]
    fn a_guest_sees_no_host_controls() {
        let now = Instant::now();
        let snap = snapshot(Phase::Connected, &[p("A", true, true)], now);
        let mut app = App::new(&opts(), THEME, now);
        for c in ['w', 'E'] {
            assert_eq!(app.on_key(key(c), &snap, now), Action::Redraw);
            assert!(!app.waiting_open() && !app.confirm_end);
            let lines = screen(&mut app, &snap, 80, 24, now);
            assert!(lines[23].contains(host::NOT_HOST), "{}", lines[23]);
        }
        let lines = screen(&mut app, &snap, 80, 24, now + NOTICE_TTL);
        assert!(!lines.join("\n").contains("waiting"));
        assert!(!lines[23].contains("w "));
        app.help = true;
        let lines = screen(&mut app, &snap, 80, 24, now + NOTICE_TTL);
        assert!(!lines.join("\n").contains("end the meeting"));
    }

    #[test]
    fn a_newcomer_rings_once_with_the_bell_on() {
        let now = Instant::now();
        let base = snapshot(Phase::Connected, &[], now);
        let mut app = App::new(
            &TuiOptions {
                bell: true,
                ..opts()
            },
            THEME,
            now,
        );
        assert_eq!(app.observe(&hosting(base.clone(), &[]), now), None);
        let one = hosting(base.clone(), &[("dave@x", "Dave")]);
        assert_eq!(app.observe(&one, now), Some("\x07".to_owned()));
        assert_eq!(app.observe(&one, now), None, "once per newcomer");
        let lines = screen(&mut app, &one, 80, 24, now);
        assert!(lines[23].contains("Dave is waiting"), "{}", lines[23]);
        // A guest never rings, and the bell is off by default.
        assert_eq!(app.observe(&base, now), None);
        let mut quiet = App::new(&opts(), THEME, now);
        assert_eq!(quiet.observe(&one, now), None);
    }

    #[test]
    fn slash_filters_by_name_and_esc_clears() {
        let now = Instant::now();
        let specs = [
            p("Ana", true, true),
            p("Bob", true, true),
            p("Anabel", true, true),
        ];
        let snap = snapshot(Phase::Connected, &specs, now);
        let mut app = App::new(&opts(), THEME, now);
        app.layout = Layout::List;
        app.on_key(key('/'), &snap, now);
        for c in "ANA".chars() {
            assert_eq!(app.on_key(key(c), &snap, now), Action::Redraw);
        }
        assert_eq!(app.search_query(), Some("ANA"));
        app.on_key(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &snap,
            now,
        );
        let lines = screen(&mut app, &snap, 80, 24, now).join("\n");
        assert!(
            lines.contains("Anabel") && !lines.contains("Bob"),
            "{lines}"
        );
        assert!(lines.contains("4 in call"), "the count stays whole");
        assert!(lines.contains("2 of 3"), "{lines}");
        // Keys work on the filtered rows.
        app.on_key(key('j'), &snap, now);
        assert_eq!(app.selected, Some(102));
        app.on_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &snap, now);
        assert_eq!(app.search_query(), None);
        let lines = screen(&mut app, &snap, 80, 24, now).join("\n");
        assert!(lines.contains("Bob"));
    }

    #[test]
    fn y_shows_the_invite_and_copies_only_when_asked() {
        let now = Instant::now();
        let snap = snapshot(Phase::Connected, &[p("A", true, true)], now);
        let mut app = App::new(&opts(), THEME, now);
        assert_eq!(app.on_key(key('y'), &snap, now), Action::Redraw);
        let lines = screen(&mut app, &snap, 80, 24, now);
        assert!(lines[23].contains("invite: https://app.videocall.rs/meeting/standup-42"));
        let mut app = App::new(
            &TuiOptions {
                osc52: true,
                ..opts()
            },
            THEME,
            now,
        );
        assert_eq!(
            app.on_key(key('y'), &snap, now),
            Action::Write(host::osc52("https://app.videocall.rs/meeting/standup-42"))
        );
        let lines = screen(&mut app, &snap, 80, 24, now);
        assert!(lines[23].contains("copied (OSC 52)"), "{}", lines[23]);
        let mut none = snap.clone();
        none.invite_url = None;
        app.on_key(key('y'), &none, now);
        let lines = screen(&mut app, &none, 80, 24, now);
        assert!(lines[23].contains("pass --app-url"));
    }

    #[test]
    fn leave_needs_y_and_ctrl_c_twice_quits() {
        let now = Instant::now();
        let snap = snapshot(Phase::Connected, &[p("A", true, true)], now);
        let mut app = App::new(&opts(), THEME, now);
        assert_eq!(app.on_key(key('q'), &snap, now), Action::Redraw);
        let lines = screen(&mut app, &snap, 80, 24, now);
        assert!(lines[23].ends_with("leave standup-42? y/n "));
        assert_eq!(app.on_key(key('n'), &snap, now), Action::Redraw);
        assert!(!app.confirm_leave);
        app.on_key(key('q'), &snap, now);
        assert_eq!(app.on_key(key('y'), &snap, now), Action::Leave);

        let mut app = App::new(&opts(), THEME, now);
        let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
        assert_eq!(app.on_key(ctrl_c, &snap, now), Action::Leave);
        assert_eq!(
            app.on_key(ctrl_c, &snap, now + Duration::from_millis(500)),
            Action::Quit
        );
        let mut app = App::new(&opts(), THEME, now);
        app.on_key(ctrl_c, &snap, now);
        assert_eq!(
            app.on_key(ctrl_c, &snap, now + Duration::from_secs(3)),
            Action::Redraw
        );
    }

    #[test]
    fn mic_and_cam_keys_send_intents_and_respect_devices() {
        let now = Instant::now();
        let mut snap = snapshot(Phase::Connected, &[p("A", true, true)], now);
        let mut app = App::new(&opts(), THEME, now);
        // Keys send the opposite of what the local slot shows.
        assert_eq!(
            app.on_key(key('m'), &snap, now),
            Action::Send(UiCommand::SetMic(false))
        );
        assert_eq!(
            app.on_key(key('c'), &snap, now),
            Action::Send(UiCommand::SetCam(false))
        );
        // The slot catches up with both intents.
        let mut app = App::new(&opts(), THEME, now);
        snap.local = Local {
            mic_pending: true,
            ..Local::default()
        };
        assert_eq!(
            app.on_key(key('m'), &snap, now),
            Action::Send(UiCommand::SetMic(false)),
            "starting counts as on"
        );
        assert_eq!(
            app.on_key(key('c'), &snap, now),
            Action::Send(UiCommand::SetCam(true))
        );
        snap.devices.mic = DeviceState::Unavailable;
        assert_eq!(app.on_key(key('m'), &snap, now), Action::None);
        snap.devices.cam = DeviceState::Failed;
        let mut app = App::new(&opts(), THEME, now);
        assert_eq!(
            app.on_key(key('c'), &snap, now),
            Action::Send(UiCommand::SetCam(true)),
            "a failed camera can be tried again"
        );
    }

    /// Two presses faster than the slot round trip are two intents, not
    /// the same one twice; once the slot catches up (or the intent is
    /// old) the slot rules again.
    #[test]
    fn a_fast_double_press_sends_on_then_off() {
        let now = Instant::now();
        let mut snap = snapshot(Phase::Connected, &[p("A", true, true)], now);
        snap.local = Local::default();
        let mut app = App::new(&opts(), THEME, now);
        let press = |app: &mut App, snap: &Scene, at| app.on_key(key('m'), snap, at);
        assert_eq!(
            press(&mut app, &snap, now),
            Action::Send(UiCommand::SetMic(true))
        );
        let soon = now + Duration::from_millis(50);
        assert_eq!(
            press(&mut app, &snap, soon),
            Action::Send(UiCommand::SetMic(false)),
            "the slot still says off; the intent says on"
        );
        // The slot shows on (the first intent landed), then off.
        snap.local.mic_on = true;
        let later = soon + Duration::from_millis(50);
        assert_eq!(
            press(&mut app, &snap, later),
            Action::Send(UiCommand::SetMic(true)),
            "the pending off is still ahead of the slot"
        );
        snap.local.mic_on = true;
        let stale = later + INTENT_TTL;
        assert_eq!(
            press(&mut app, &snap, stale),
            Action::Send(UiCommand::SetMic(false)),
            "an old intent gives way to the slot"
        );
    }

    #[test]
    fn focus_and_unfocus() {
        let now = Instant::now();
        let specs = [p("A", true, true), p("B", true, true), p("C", true, true)];
        let snap = snapshot(Phase::Connected, &specs, now);
        let mut app = App::new(&opts(), THEME, now);
        screen(&mut app, &snap, 120, 40, now);
        assert_eq!(app.visible().len(), 3);
        app.on_key(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &snap,
            now,
        );
        screen(&mut app, &snap, 120, 40, now);
        assert_eq!(app.visible(), &[(100, 116, 64)]);
        app.on_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &snap, now);
        screen(&mut app, &snap, 120, 40, now);
        assert_eq!(app.visible().len(), 3);
    }

    /// A 4:3 picture as the screen decoder would leave it for the stage:
    /// fitted inside `w`x`h` keeping its aspect ratio.
    fn share_frame(peer: &Tile, w: u16, h: u16) -> (u16, u16) {
        let (fw, fh) = crate::call::video::fit_inside(1024, 768, w, h);
        *peer.screen.0.lock().unwrap() = Some(Arc::new(TileFrame {
            w: fw,
            h: fh,
            rgb: vec![200u8; fw as usize * fh as usize * 3].into_boxed_slice(),
            seq: 1,
            decoded_at: Instant::now(),
        }));
        (fw, fh)
    }

    fn draw(app: &mut App, snap: &Scene, cols: u16, rows: u16, now: Instant) -> Vec<String> {
        let mut term = Terminal::new(TestBackend::new(cols, rows)).unwrap();
        term.draw(|f| app.render(f, snap, now)).unwrap();
        buffer_lines(term.backend().buffer())
    }

    /// Like the browser, a share takes the big tile; every camera moves
    /// to the strip, small. The picture keeps its 4:3 shape (letterboxed,
    /// not stretched) and the caption is the sharer's label plus our tag.
    #[test]
    fn a_share_takes_the_stage_and_keeps_its_shape() {
        let now = Instant::now();
        let mut snap = snapshot(
            Phase::Connected,
            &[p("Ana", true, true), p("Bo", true, true)],
            now,
        );
        snap.peers[1].view.screen = StreamState::Live;
        let mut app = App::new(&opts(), THEME, now);
        draw(&mut app, &snap, 120, 40, now);
        let (id, w, h) = app.stage().expect("the share is on stage");
        assert_eq!(id, 101);
        assert!(w > 2 * layout::MIN_TILE_W, "the largest tile: {w}");
        let cams: Vec<_> = app.visible().iter().map(|(id, w, _)| (*id, *w)).collect();
        assert_eq!(cams, [(100, layout::MIN_TILE_W), (101, layout::MIN_TILE_W)]);

        let (fw, _) = share_frame(&snap.peers[1], w, h);
        assert!(fw < w, "4:3 in a 16:9 tile is narrower");
        assert!(app.frames_changed(&snap), "a new share frame redraws");
        let lines = draw(&mut app, &snap, 120, 40, now);
        assert!(!app.frames_changed(&snap));
        let row = lines.iter().find(|l| l.contains('▒')).expect("a picture");
        assert_eq!(row.matches('▒').count(), fw as usize, "not stretched");
        let caption = lines
            .iter()
            .find(|l| l.contains(SCREEN_TAG))
            .expect("a tagged caption");
        assert!(caption.contains("Bo"), "{caption}");
    }

    /// The newest share is on stage; when it ends the one before comes
    /// back. Focus still shows one camera, and Esc gives the stage back.
    /// List mode has no stage.
    #[test]
    fn the_newest_share_is_on_stage_and_focus_still_wins() {
        let now = Instant::now();
        let specs = [p("Ana", true, true), p("Bo", true, true)];
        let mut snap = snapshot(Phase::Connected, &specs, now);
        let mut app = App::new(&opts(), THEME, now);
        draw(&mut app, &snap, 120, 40, now);
        assert_eq!(app.stage(), None, "nobody shares");

        snap.peers[0].view.screen = StreamState::WaitingKeyframe;
        draw(&mut app, &snap, 120, 40, now);
        assert_eq!(app.stage().map(|s| s.0), Some(100));
        let lines = draw(&mut app, &snap, 120, 40, now);
        assert!(lines.iter().any(|l| l.contains("waiting for video")));

        snap.peers[1].view.screen = StreamState::Live;
        draw(&mut app, &snap, 120, 40, now);
        assert_eq!(app.stage().map(|s| s.0), Some(101), "the newest share");
        snap.peers[1].view.screen = StreamState::Off;
        draw(&mut app, &snap, 120, 40, now);
        assert_eq!(app.stage().map(|s| s.0), Some(100), "back to the older one");

        app.on_key(key('f'), &snap, now);
        draw(&mut app, &snap, 120, 40, now);
        assert_eq!(app.stage(), None);
        assert_eq!(app.visible(), &[(100, 116, 64)]);
        app.on_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &snap, now);
        draw(&mut app, &snap, 120, 40, now);
        assert_eq!(app.stage().map(|s| s.0), Some(100));

        app.on_key(key('g'), &snap, now);
        app.on_key(key('g'), &snap, now);
        assert_eq!(app.layout, Layout::List);
        draw(&mut app, &snap, 120, 40, now);
        assert_eq!(app.stage(), None);
        assert!(app.visible().is_empty());
    }

    /// A share in a 50-peer call is one stage tile plus a strip: only the
    /// strip's cameras are visible, so the rest cost nothing.
    #[test]
    fn a_share_in_a_big_call_shows_only_a_strip_of_cameras() {
        let now = Instant::now();
        let specs: Vec<P> = (0..50).map(|_| p("X", true, true)).collect();
        let mut snap = snapshot(Phase::Connected, &specs, now);
        snap.peers[30].view.screen = StreamState::Live;
        let mut app = App::new(&opts(), THEME, now);
        draw(&mut app, &snap, 120, 40, now);
        assert_eq!(app.stage().map(|s| s.0), Some(130));
        assert_eq!(app.visible().len(), 3, "{:?}", app.visible());
    }

    #[test]
    fn speaking_dot_after_debounce_and_speaker_switch() {
        let now = Instant::now();
        let specs = [p("A", true, true), p("B", true, true)];
        let snap = snapshot(Phase::Connected, &specs, now);
        let mut app = App::new(&opts(), THEME, now);
        app.layout = Layout::Speaker;
        app.sample(&snap, now);
        assert_eq!(app.speaker, Some(100));
        snap.peers[1]
            .level
            .store(0.5f32.to_bits(), Ordering::Relaxed);
        let mut t = now;
        for _ in 0..30 {
            t += Duration::from_millis(100);
            app.sample(&snap, t);
        }
        assert!(app.is_speaking(101));
        assert_eq!(app.speaker, Some(101));
        let lines = screen(&mut app, &snap, 120, 40, t);
        assert!(lines.iter().any(|l| l.contains("● B")));
    }

    // ---- self view and device picker ------------------------------------

    use crate::devices::{DeviceEntry, DeviceLists};
    use crate::producers::preview::SelfPreview;

    /// A `w` x `h` I420 frame: the left half dark, the right half bright.
    fn bright_right(w: usize, h: usize) -> Vec<u8> {
        let mut frame = vec![128u8; w * h + 2 * (w / 2) * (h / 2)];
        for y in 0..h {
            for x in 0..w {
                frame[y * w + x] = if x >= w / 2 { 235 } else { 16 };
            }
        }
        frame
    }

    fn luma(color: ratatui::style::Color) -> u32 {
        match color {
            ratatui::style::Color::Rgb(r, g, b) => u32::from(r) + u32::from(g) + u32::from(b),
            other => panic!("not a video cell: {other:?}"),
        }
    }

    /// With the camera on, our own tile sits in the bottom-right corner,
    /// captioned by the app's `[you]` marker, and not mirrored (as in the
    /// browser): the camera's right stays on the right.
    #[test]
    fn the_self_view_is_a_small_unmirrored_tile_in_the_corner() {
        let now = Instant::now();
        let preview = Arc::new(SelfPreview::default());
        let mut snap = snapshot(Phase::Connected, &[], now);
        snap.self_view = Some(preview.clone());
        let mut app = App::new(&opts(), THEME, now);
        let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
        term.draw(|f| app.render(f, &snap, now)).unwrap();
        // The render told the preview the tile's size; a camera frame comes.
        preview.begin(1);
        preview.offer(1, &bright_right(64, 36), 64, 36);
        assert!(app.frames_changed(&snap), "a new self frame redraws");
        term.draw(|f| app.render(f, &snap, now)).unwrap();
        let buf = term.backend().buffer().clone();
        let lines = buffer_lines(&buf);
        let caption_y = lines
            .iter()
            .position(|l| l.contains("[you]"))
            .expect("our tile is captioned [you]");
        let x = lines[caption_y].find("[you]").unwrap() as u16;
        // A quarter of the 116 inner columns (29), right edge 2 columns in.
        assert_eq!(x, 120 - 2 - 29 + 3, "{}", lines[caption_y]);
        // Above the 1-row bottom margin and the footer.
        assert_eq!(caption_y, 40 - 1 - 1 - 1);
        let row = (caption_y - 3) as u16;
        let left = luma(buf[(120 - 2 - 29 + 1, row)].fg);
        let right = luma(buf[(120 - 2 - 2, row)].fg);
        assert!(
            right > left + 200,
            "not mirrored: left {left}, right {right}"
        );
        assert!(!app.frames_changed(&snap));
    }

    /// On by default, as in the browser. Camera off, `v` pressed, or a
    /// terminal under 68x13: no tile, and the encoder is told not to spend
    /// anything on it. A peer filling the stage still has it on top.
    #[test]
    fn the_self_view_is_hidden_when_off_toggled_or_too_small() {
        let now = Instant::now();
        let preview = Arc::new(SelfPreview::default());
        preview.begin(1);
        let shown = |preview: &SelfPreview| {
            preview.offer(1, &bright_right(64, 36), 64, 36);
            let frame = preview.slot().0.lock().unwrap().take();
            frame.is_some()
        };
        let mut snap = snapshot(Phase::Connected, &[], now);
        snap.self_view = Some(preview.clone());
        snap.local.cam_on = false;
        let mut app = App::new(&opts(), THEME, now);
        let lines = draw(&mut app, &snap, 120, 40, now);
        assert!(!lines.iter().any(|l| l.contains("[you]")));
        assert!(!shown(&preview), "camera off: no preview work");

        snap.local.cam_on = true;
        assert_eq!(app.on_key(key('v'), &snap, now), Action::Redraw);
        let lines = draw(&mut app, &snap, 120, 40, now);
        assert!(!lines.iter().any(|l| l.contains("[you]")), "v hides it");
        assert!(!shown(&preview));
        app.on_key(key('v'), &snap, now);
        let lines = draw(&mut app, &snap, 120, 40, now);
        assert!(
            lines.iter().any(|l| l.contains("[you]")),
            "v brings it back"
        );

        // One peer at 80x24 fills the stage: the self view is on top.
        let mut snap = snapshot(Phase::Connected, &[p("Alice Chen", true, true)], now);
        snap.self_view = Some(preview.clone());
        let lines = draw(&mut app, &snap, 80, 24, now);
        assert!(lines.iter().any(|l| l.contains("[you]")));
        assert!(lines.iter().any(|l| l.contains("Alice Chen")));
        assert!(shown(&preview));
        // Below 68x13 it hides.
        for (cols, rows) in [(67, 24), (80, 12)] {
            let lines = draw(&mut app, &snap, cols, rows, now);
            assert!(!lines.iter().any(|l| l.contains("[you]")), "{cols}x{rows}");
            assert!(!shown(&preview), "{cols}x{rows}");
        }
        let lines = draw(&mut app, &snap, 68, 13, now);
        assert!(lines.iter().any(|l| l.contains("[you]")), "68x13");
    }

    /// Where `[you]` is drawn: (column, row) of the marker.
    fn you_at(lines: &[String]) -> Option<(usize, usize)> {
        lines
            .iter()
            .enumerate()
            .find_map(|(y, l)| l.find("[you]").map(|byte| (l[..byte].chars().count(), y)))
    }

    /// The two-person call on 150x48, and the rest
    /// of the matrix: grid, speaker and list with 1, 2 and 12 peers, and a
    /// share on stage. The self view is always on top in a corner, at 16:9,
    /// and the peers keep exactly the tiles (and decoders) they had.
    #[test]
    fn the_self_view_is_on_top_in_every_layout() {
        let now = Instant::now();
        for layout in [Layout::Grid, Layout::Speaker, Layout::List] {
            for (n, share) in [(1, false), (2, false), (12, false), (2, true), (12, true)] {
                let specs: Vec<P> = (0..n).map(|_| p("Ana", true, true)).collect();
                let mut snap = snapshot(Phase::Connected, &specs, now);
                if share {
                    snap.peers[n - 1].view.screen = StreamState::Live;
                }
                let case = format!("{layout:?}, {n} peers, share {share}");
                let mut plain = App::new(&opts(), THEME, now);
                plain.layout = layout;
                draw(&mut plain, &snap, 150, 48, now);
                let preview = Arc::new(SelfPreview::default());
                snap.self_view = Some(preview.clone());
                let mut app = App::new(&opts(), THEME, now);
                app.layout = layout;
                let lines = draw(&mut app, &snap, 150, 48, now);
                let (x, y) = you_at(&lines).unwrap_or_else(|| panic!("{case}: no [you]"));
                assert_eq!(app.visible(), plain.visible(), "{case}: tiles kept");
                assert_eq!(app.stage(), plain.stage(), "{case}: stage kept");
                // A corner: the marker sits 3 columns into the tile.
                let stage = layout::frame(Rect::new(0, 0, 150, 48), true).stage;
                let spot = layout::self_view(stage, &[]).expect("room at 150x48");
                let columns = [stage.x + 2, stage.right() - 2 - spot.width];
                assert!(
                    columns.iter().any(|left| usize::from(*left) + 3 == x),
                    "{case}: [you] at column {x}"
                );
                assert!(
                    y == usize::from(spot.bottom() - 1)
                        || y == usize::from(stage.y + spot.height - 1),
                    "{case}: [you] on row {y}"
                );
                // 16:9: the frame the preview makes for its tile.
                preview.begin(1);
                preview.offer(1, &bright_right(64, 36), 64, 36);
                let frame = preview.slot().0.lock().unwrap().clone().expect("a frame");
                let (w, h) = (u32::from(frame.w), u32::from(frame.h));
                assert!((w * 9).abs_diff(h * 16) <= 16, "{case}: {w}x{h}");
            }
        }
    }

    /// Bottom right unless that covers the focused tile's caption: a muted
    /// peer's flag sits there, so it moves (its name is on the left, so to
    /// the top right).
    #[test]
    fn the_self_view_moves_off_the_focused_caption() {
        let now = Instant::now();
        let stage = layout::frame(Rect::new(0, 0, 150, 48), true).stage;
        let spot = layout::self_view(stage, &[]).expect("room");
        for (mic, want_bottom) in [(true, true), (false, false)] {
            let mut snap = snapshot(Phase::Connected, &[p("Alice Chen", true, mic)], now);
            snap.self_view = Some(Arc::new(SelfPreview::default()));
            let mut app = App::new(&opts(), THEME, now);
            let lines = draw(&mut app, &snap, 150, 48, now);
            let (x, y) = you_at(&lines).expect("[you]");
            assert_eq!(x, usize::from(spot.x) + 3, "right side, mic {mic}");
            let bottom = y == usize::from(spot.bottom() - 1);
            assert_eq!(bottom, want_bottom, "mic {mic}: row {y}");
            assert!(lines.iter().any(|l| l.contains("Alice Chen")), "name kept");
            if !mic {
                assert!(lines.iter().any(|l| l.contains("muted")), "flag kept");
            }
        }
    }

    fn lists() -> DeviceLists {
        let entry = |id: &str, name: &str, default: bool| DeviceEntry {
            id: id.into(),
            name: name.into(),
            default,
        };
        DeviceLists {
            microphones: vec![
                entry("Built-in", "Built-in", true),
                entry("USB", "USB \u{1b}[31mMic", false),
            ],
            cameras: vec![entry("0", "FaceTime", false)],
            speakers: vec![entry("Speakers", "Speakers", true)],
            errors: Vec::new(),
            loaded: true,
        }
    }

    /// `d` opens the picker and asks for fresh lists; the device in use is
    /// marked, OS names are sanitized, the cursor moves with j/k and h/l,
    /// Enter picks, Esc closes.
    #[test]
    fn the_device_picker_lists_marks_and_picks() {
        let now = Instant::now();
        let mut snap = snapshot(Phase::Connected, &[p("Ana", true, true)], now);
        let mut app = App::new(&opts(), THEME, now);
        assert_eq!(
            app.on_key(key('d'), &snap, now),
            Action::Send(UiCommand::RefreshDevices)
        );
        assert!(app.picker_open());
        let lines = draw(&mut app, &snap, 80, 24, now);
        assert!(
            lines.iter().any(|l| l.contains("listing")),
            "lists not in yet"
        );
        snap.device_lists = lists();
        let lines = draw(&mut app, &snap, 80, 24, now);
        let text = lines.join("\n");
        for want in ["devices", "microphone", "camera", "speaker", "FaceTime"] {
            assert!(text.contains(want), "{want}:\n{text}");
        }
        assert!(!text.contains('\u{1b}'), "no escape reaches the terminal");
        let built_in = lines.iter().find(|l| l.contains("Built-in")).unwrap();
        assert!(
            built_in.contains("› ● Built-in"),
            "cursor on the default: {built_in}"
        );
        // Keys go to the picker, not the grid.
        assert_eq!(app.on_key(key('j'), &snap, now), Action::Redraw);
        assert_eq!(app.on_key(key('m'), &snap, now), Action::None);
        assert_eq!(
            app.on_key(
                KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
                &snap,
                now
            ),
            Action::Send(UiCommand::SelectDevice(
                DeviceKind::Microphone,
                "USB".into()
            ))
        );
        assert!(!app.picker_open(), "picking closes it");

        // The speaker in use is the default: Enter on it sends nothing.
        app.on_key(key('d'), &snap, now);
        draw(&mut app, &snap, 80, 24, now);
        app.on_key(key('l'), &snap, now);
        app.on_key(key('l'), &snap, now);
        assert_eq!(
            app.on_key(
                KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
                &snap,
                now
            ),
            Action::Redraw
        );
        app.on_key(key('d'), &snap, now);
        assert_eq!(
            app.on_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &snap, now),
            Action::Redraw
        );
        assert!(!app.picker_open());
        // A picked camera is marked by its id.
        snap.choices.camera = Some(Arc::from("0"));
        app.on_key(key('d'), &snap, now);
        let lines = draw(&mut app, &snap, 80, 24, now);
        assert!(lines.iter().any(|l| l.contains("● FaceTime")));
    }
}
