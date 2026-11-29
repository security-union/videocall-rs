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

//! Terminal UI for `videocall-cli meeting join`.
//!
//! [`run`] owns the terminal for the life of the call. It reads the
//! pipeline's slots ([`CallScreen`]) and answers with [`UiCommand`]s on an
//! `mpsc` channel. The loop never blocks on the pipeline: a draw reads each
//! slot once into a [`Scene`], clones one `Arc` per frame slot and reads
//! atomics, and commands go out with `try_send` from a small coalescing
//! queue.
//!
//! A draw happens when something on screen would change: any slot changed
//! (one shared `Notify`), a key, the clock or spinner moved, or a visible
//! tile has a newer frame. Nothing changed, nothing drawn.
//!
//! ```text
//! pipeline --slots + Notify--> run --Scene--> render --> terminal
//!    ^                          |
//!    +------ mpsc<UiCommand> (SetVisible, SetMic, SetCam, Leave)
//! ```

pub mod app;
pub mod caption;
pub mod chrome;
pub mod color;
pub mod host;
pub mod label;
pub mod layout;
pub mod pacing;
pub mod scene;
pub mod speaking;
pub mod text;
pub mod video_tile;

use std::collections::VecDeque;
use std::io::{self, Stdout, Write};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, TryLockError};
use std::time::{Duration, Instant};

use crossterm::event::{Event, EventStream};
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, BeginSynchronizedUpdate, EndSynchronizedUpdate,
    EnterAlternateScreen, LeaveAlternateScreen,
};
use crossterm::tty::IsTty;
use crossterm::{cursor, execute, queue};
use futures::StreamExt;
use ratatui::backend::CrosstermBackend;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::Terminal;
use tokio::sync::mpsc;
use tokio::sync::mpsc::error::TrySendError;
use tokio::time::{interval, Interval, MissedTickBehavior};

use self::app::{Action, App, LEAVE_TIMEOUT};
use self::color::Theme;
use self::pacing::{CountingWriter, Pacing};
use self::scene::{LabelCache, Scene};
use crate::call::screen::CallScreen;
use crate::call::state::UiCommand;
use videocall_core::view::Phase;

/// How the chrome and video pick colours.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, clap::ValueEnum)]
pub enum ColorMode {
    /// Truecolor when `COLORTERM` says so, else 256 or 16 colours;
    /// `NO_COLOR` turns chrome colours off.
    #[default]
    Auto,
    #[value(name = "truecolor")]
    TrueColor,
    #[value(name = "256")]
    Ansi256,
    /// Chrome in bold/dim/reverse only. Video still renders.
    Never,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TuiOptions {
    pub color: ColorMode,
    /// ASCII glyphs for markers, borders and the spinner. Video keeps `▀`.
    pub ascii: bool,
    /// Freeze the spinner and the mic level glyph.
    pub no_anim: bool,
    /// Ring the terminal bell when someone starts waiting while we host.
    pub bell: bool,
    /// Copy the invite link with an OSC 52 escape when asked.
    pub osc52: bool,
    /// `--insecure-skip-verify`: the header says so for the whole call.
    pub insecure: bool,
    /// The display name we joined under (`--display-name`), when known: a
    /// waiting guest whose name looks like it gets flagged.
    pub own_name: Option<Arc<str>>,
}

/// Terminal UI flags, meant for `#[command(flatten)]`.
#[derive(clap::Args, Clone, Debug, Default, PartialEq, Eq)]
pub struct TuiArgs {
    /// Colours: auto, truecolor, 256 or never.
    #[arg(long, value_enum, default_value_t = ColorMode::Auto)]
    pub color: ColorMode,
    /// ASCII-only markers, borders and spinner.
    #[arg(long)]
    pub ascii: bool,
    /// No spinner or mic level animation.
    #[arg(long)]
    pub no_anim: bool,
    /// Ring the terminal bell when someone joins the waiting room (host
    /// only).
    #[arg(long)]
    pub bell: bool,
    /// Let `y` copy the invite link to the clipboard through the terminal
    /// (an OSC 52 escape; some terminals ignore or ask about it).
    #[arg(long)]
    pub osc52: bool,
}

impl From<TuiArgs> for TuiOptions {
    fn from(a: TuiArgs) -> Self {
        TuiOptions {
            color: a.color,
            ascii: a.ascii,
            no_anim: a.no_anim,
            bell: a.bell,
            osc52: a.osc52,
            insecure: false,
            own_name: None,
        }
    }
}

/// Run the call screen until the connection slot reaches [`Phase::Ended`] or
/// the user leaves. Leaving sends [`UiCommand::Leave`] and waits up to 3 s
/// for `Ended`. The terminal is restored before this returns, also on panic.
pub async fn run(
    screen: CallScreen,
    commands: mpsc::Sender<UiCommand>,
    options: TuiOptions,
) -> anyhow::Result<()> {
    // Without a terminal, raw mode fails and crossterm's event reader panics
    // ("reader source not set"); say so plainly instead.
    if !io::stdout().is_tty() || !io::stdin().is_tty() {
        anyhow::bail!("the call screen needs an interactive terminal on stdin and stdout");
    }
    let theme = Theme::detect(options.color, |k| std::env::var(k).ok());
    let guard = TerminalGuard::enter()?;
    let writer = CountingWriter::new(io::stdout());
    let written = writer.counter();
    let mut terminal = Terminal::new(CrosstermBackend::new(writer))?;
    full_clear(&mut terminal)?;
    let result = event_loop(&mut terminal, &written, &screen, &commands, &options, theme).await;
    drop(terminal);
    drop(guard);
    // A pipeline panic can also end the loop through a closed channel.
    if result.is_ok() && PANICKED.load(Ordering::SeqCst) {
        anyhow::bail!("a thread panicked during the call; terminal restored");
    }
    result
}

async fn event_loop(
    terminal: &mut Terminal<CrosstermBackend<CountingWriter<Stdout>>>,
    written: &AtomicU64,
    screen: &CallScreen,
    commands: &mpsc::Sender<UiCommand>,
    options: &TuiOptions,
    theme: Theme,
) -> anyhow::Result<()> {
    let mut pacing = Pacing::from_env();
    let mut app = App::new(options, theme, Instant::now());
    let mut events = EventStream::new();
    let mut signals = signals::Signals::new();
    let mut outbox = Outbox::default();
    let mut labels = LabelCache::default();
    let mut snap = Scene::read(screen, Instant::now(), &mut labels);
    let mut tick = frame_timer(&pacing);
    let mut dirty = true;
    let mut drawn_anim = 0u64;
    let mut sent_visible: Option<Vec<(u64, u16, u16)>> = None;
    let mut sent_stage: Option<Option<(u64, u16, u16)>> = None;

    loop {
        let now = Instant::now();
        if PANICKED.load(Ordering::SeqCst) {
            anyhow::bail!("a thread panicked during the call; terminal restored");
        }
        if matches!(snap.conn, Phase::Ended { .. }) || screen.is_closed() {
            return Ok(());
        }
        if app
            .leaving_since()
            .is_some_and(|t| now.saturating_duration_since(t) >= LEAVE_TIMEOUT)
        {
            return Ok(());
        }

        if dirty && pacing.may_draw(now) {
            let started = Instant::now();
            let written_before = written.load(Ordering::Relaxed);
            {
                // Held for the whole draw so a panic on another thread
                // cannot restore the terminal halfway through a frame and
                // have the rest of the frame land on the normal screen.
                let _drawing = draw_lock();
                if PANICKED.load(Ordering::SeqCst) {
                    anyhow::bail!("a thread panicked during the call; terminal restored");
                }
                queue!(terminal.backend_mut(), BeginSynchronizedUpdate)?;
                terminal.draw(|f| app.render(f, &snap, started))?;
                execute!(terminal.backend_mut(), EndSynchronizedUpdate)?;
            }
            let bytes = written.load(Ordering::Relaxed) - written_before;
            if pacing.record(started, started.elapsed(), bytes) {
                tick = frame_timer(&pacing);
            }
            // Over the byte budget even at the floor rate: cheaper frames.
            if pacing.take_cheaper() && app.cheaper_colours() {
                tracing::info!(
                    "terminal link over budget at {} fps: 256 colours",
                    pacing.fps()
                );
            }
            dirty = false;
            drawn_anim = app.anim_key(&snap, started);
            // The stage first: it gets a decoder before any camera, so
            // sending it first spares a camera decoder started and stopped.
            if sent_stage != Some(app.stage()) {
                outbox.push(UiCommand::SetStage(app.stage()));
                sent_stage = Some(app.stage());
            }
            if sent_visible.as_deref() != Some(app.visible()) {
                let v = app.visible().to_vec();
                outbox.push(UiCommand::SetVisible(v.clone()));
                sent_visible = Some(v);
            }
        }
        outbox.flush(commands);

        let action = tokio::select! {
            ev = events.next() => match ev {
                Some(Ok(Event::Key(key))) => app.on_key(key, &snap, Instant::now()),
                Some(Ok(Event::Resize(..))) => Action::Redraw,
                Some(Ok(_)) => Action::None,
                Some(Err(e)) => return Err(e.into()),
                // Input closed: nothing can drive the UI any more.
                None => return Ok(()),
            },
            () = screen.changed() => {
                // The pipeline closes the screen when it ends, however it
                // ends; the loop checks that at the top.
                let now = Instant::now();
                snap = Scene::read(screen, now, &mut labels);
                match app.observe(&snap, now) {
                    Some(bytes) => Action::Write(bytes),
                    None => Action::Redraw,
                }
            },
            _ = tick.tick() => {
                let now = Instant::now();
                // Live values (levels, frames) are re-read; slot values
                // only change with a notification.
                snap.mic_level = screen.mic_level();
                let mut changed = app.sample(&snap, now);
                changed |= app.anim_key(&snap, now) != drawn_anim;
                changed |= app.frames_changed(&snap);
                if changed { Action::Redraw } else { Action::None }
            },
            _ = signals.recv() => app.interrupt(Instant::now()),
        };

        match action {
            Action::None => {}
            Action::Redraw => dirty = true,
            Action::Clear => {
                full_clear(terminal)?;
                dirty = true;
            }
            Action::Send(cmd) => {
                outbox.push(cmd);
                dirty = true;
            }
            Action::SendAll(cmds) => {
                for cmd in cmds {
                    outbox.push(cmd);
                }
                dirty = true;
            }
            Action::Write(bytes) => {
                // The bell or an OSC 52 copy: our own escapes, between
                // frames, so they never land inside a synchronized update.
                let _drawing = draw_lock();
                let out = terminal.backend_mut();
                out.write_all(bytes.as_bytes())?;
                out.flush()?;
                dirty = true;
            }
            Action::Leave => {
                outbox.push(UiCommand::Leave);
                outbox.flush(commands);
                dirty = true;
            }
            Action::Quit => return Ok(()),
        }
    }
}

/// Clear the screen and force a full repaint on the next draw.
///
/// `Terminal::clear` asks the terminal for the cursor position (`CSI 6n`)
/// and fails if no answer arrives within 2 s, which a slow SSH hop or a
/// terminal without DSR support can cause. A fullscreen `resize` clears
/// and resets the back buffer without that round trip.
fn full_clear(terminal: &mut Terminal<CrosstermBackend<CountingWriter<Stdout>>>) -> io::Result<()> {
    let size = terminal.size()?;
    terminal.resize(Rect::new(0, 0, size.width, size.height))
}

fn frame_timer(pacing: &Pacing) -> Interval {
    let mut t = interval(pacing.period());
    t.set_missed_tick_behavior(MissedTickBehavior::Skip);
    t
}

/// Commands waiting for room in the bounded channel. `SetVisible` and
/// `SetStage` are coalesced: only the newest of each matters.
#[derive(Default)]
struct Outbox {
    queue: VecDeque<UiCommand>,
}

/// Commands beyond this are dropped oldest first if the pipeline stalls.
const OUTBOX_CAP: usize = 32;

impl Outbox {
    fn push(&mut self, cmd: UiCommand) {
        let same = |c: &UiCommand| {
            std::mem::discriminant(c) == std::mem::discriminant(&cmd)
                && matches!(c, UiCommand::SetVisible(_) | UiCommand::SetStage(_))
        };
        self.queue.retain(|c| !same(c));
        self.queue.push_back(cmd);
        while self.queue.len() > OUTBOX_CAP {
            self.queue.pop_front();
        }
    }

    fn flush(&mut self, tx: &mpsc::Sender<UiCommand>) {
        while let Some(cmd) = self.queue.pop_front() {
            match tx.try_send(cmd) {
                Ok(()) => {}
                Err(TrySendError::Full(cmd)) => {
                    self.queue.push_front(cmd);
                    break;
                }
                Err(TrySendError::Closed(_)) => {
                    self.queue.clear();
                    break;
                }
            }
        }
    }
}

type PanicHook = Box<dyn Fn(&std::panic::PanicHookInfo<'_>) + Sync + Send + 'static>;

/// Set by the panic hook. A panic on a pipeline thread restores the terminal
/// so its message is readable; the loop then stops instead of drawing over
/// the restored screen.
static PANICKED: AtomicBool = AtomicBool::new(false);

/// Serializes drawing with the panic hook's terminal restore.
static DRAW_LOCK: Mutex<()> = Mutex::new(());

fn draw_lock() -> MutexGuard<'static, ()> {
    DRAW_LOCK.lock().unwrap_or_else(|p| p.into_inner())
}

/// Raw mode, alternate screen, hidden cursor, and a panic hook that undoes
/// all of it before the panic message prints. Dropping the guard restores
/// the terminal and the previous hook.
struct TerminalGuard {
    previous_hook: Arc<PanicHook>,
}

impl TerminalGuard {
    fn enter() -> anyhow::Result<Self> {
        let previous_hook: Arc<PanicHook> = Arc::new(std::panic::take_hook());
        let chained = previous_hook.clone();
        PANICKED.store(false, Ordering::SeqCst);
        std::panic::set_hook(Box::new(move |info| {
            // Wait for a draw in flight on another thread to finish. If the
            // panic is inside our own draw the lock never frees, so give up
            // after a moment and restore anyway.
            let mut drawing = None;
            for _ in 0..50 {
                match DRAW_LOCK.try_lock() {
                    Ok(g) => drawing = Some(g),
                    Err(TryLockError::Poisoned(p)) => drawing = Some(p.into_inner()),
                    Err(TryLockError::WouldBlock) => {
                        std::thread::sleep(Duration::from_millis(5));
                        continue;
                    }
                }
                break;
            }
            PANICKED.store(true, Ordering::SeqCst);
            restore_terminal();
            drop(drawing);
            chained(info);
        }));
        // From here on Drop cleans up, also if entering fails half way.
        let guard = TerminalGuard { previous_hook };
        enable_raw_mode()?;
        execute!(io::stdout(), EnterAlternateScreen, cursor::Hide)?;
        Ok(guard)
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        restore_terminal();
        // Changing the hook while unwinding would abort the process.
        if !std::thread::panicking() {
            let _ = std::panic::take_hook();
            let previous = self.previous_hook.clone();
            std::panic::set_hook(Box::new(move |info| previous(info)));
        }
    }
}

/// Best effort; every step runs even if an earlier one fails.
fn restore_terminal() {
    let mut out = io::stdout();
    let _ = execute!(out, LeaveAlternateScreen);
    let _ = disable_raw_mode();
    let _ = execute!(out, cursor::Show, EndSynchronizedUpdate);
}

/// A buffer as plain text, one string per row. Cells covered by a wide
/// character are skipped so CJK and emoji line up as on a terminal.
pub fn buffer_text(buf: &Buffer) -> Vec<String> {
    let a = buf.area;
    (a.y..a.bottom())
        .map(|y| {
            let mut line = String::new();
            let mut skip = 0;
            for x in a.x..a.right() {
                if skip > 0 {
                    skip -= 1;
                    continue;
                }
                let sym = buf[(x, y)].symbol();
                line.push_str(sym);
                skip = text::width(sym).saturating_sub(1);
            }
            line
        })
        .collect()
}

#[cfg(unix)]
mod signals {
    use tokio::signal::unix::{signal, Signal, SignalKind};

    /// SIGTERM, SIGHUP and SIGINT, handled like Ctrl-C. In raw mode the Ctrl-C
    /// key is not a signal, but `kill -INT` still is; without a handler it
    /// would end the process with the terminal left raw.
    pub struct Signals {
        term: Option<Signal>,
        hup: Option<Signal>,
        int: Option<Signal>,
    }

    async fn next(s: &mut Option<Signal>) -> Option<()> {
        match s {
            Some(s) => s.recv().await,
            None => std::future::pending().await,
        }
    }

    impl Signals {
        pub fn new() -> Self {
            Signals {
                term: signal(SignalKind::terminate()).ok(),
                hup: signal(SignalKind::hangup()).ok(),
                int: signal(SignalKind::interrupt()).ok(),
            }
        }

        pub async fn recv(&mut self) {
            loop {
                tokio::select! {
                    r = next(&mut self.term) => match r {
                        Some(()) => return,
                        None => self.term = None,
                    },
                    r = next(&mut self.hup) => match r {
                        Some(()) => return,
                        None => self.hup = None,
                    },
                    r = next(&mut self.int) => match r {
                        Some(()) => return,
                        None => self.int = None,
                    },
                }
            }
        }
    }
}

#[cfg(not(unix))]
mod signals {
    /// No SIGTERM/SIGHUP outside unix; Ctrl-C arrives as a key in raw mode.
    pub struct Signals;

    impl Signals {
        pub fn new() -> Self {
            Signals
        }

        pub async fn recv(&mut self) {
            std::future::pending::<()>().await
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[derive(Parser)]
    struct Cli {
        #[command(flatten)]
        tui: TuiArgs,
    }

    #[test]
    fn args_parse_and_convert() {
        let cli = Cli::parse_from([
            "x",
            "--color",
            "256",
            "--ascii",
            "--no-anim",
            "--bell",
            "--osc52",
        ]);
        let o: TuiOptions = cli.tui.into();
        assert_eq!(
            o,
            TuiOptions {
                color: ColorMode::Ansi256,
                ascii: true,
                no_anim: true,
                bell: true,
                osc52: true,
                ..TuiOptions::default()
            }
        );
        let cli = Cli::parse_from(["x"]);
        assert_eq!(TuiOptions::from(cli.tui), TuiOptions::default());
        assert!(Cli::try_parse_from(["x", "--color", "rainbow"]).is_err());
        let cli = Cli::parse_from(["x", "--color", "truecolor"]);
        assert_eq!(cli.tui.color, ColorMode::TrueColor);
    }

    #[test]
    fn outbox_coalesces_set_visible_and_survives_full_channel() {
        let (tx, mut rx) = mpsc::channel(2);
        let mut out = Outbox::default();
        out.push(UiCommand::SetVisible(vec![(1, 10, 10)]));
        out.push(UiCommand::SetMic(true));
        out.push(UiCommand::SetVisible(vec![(2, 20, 20)]));
        out.push(UiCommand::Leave);
        out.flush(&tx);
        assert_eq!(rx.try_recv().unwrap(), UiCommand::SetMic(true));
        assert_eq!(
            rx.try_recv().unwrap(),
            UiCommand::SetVisible(vec![(2, 20, 20)])
        );
        assert!(rx.try_recv().is_err());
        out.flush(&tx);
        assert_eq!(rx.try_recv().unwrap(), UiCommand::Leave);
    }
}
