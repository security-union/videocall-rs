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

//! Host controls on screen: the waiting-room panel, and the invite link
//! copied through the terminal.
//!
//! Everything here reads the `hosting` slot ([`HostView`]); nothing decides
//! who hosts. The core sends a host action only while meeting-api says we
//! host, and a waiting person leaves the list only when meeting-api
//! confirms it, so the panel shows what is in flight (`admitting`) instead
//! of guessing. The panel is paged: 50 or 500 waiting draws one page.

use std::sync::Arc;

use crossterm::event::{KeyCode, KeyEvent};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::widgets::{Clear, Widget};
use videocall_core::model::{HostAction, HostRole, PendingAction, UserId};
use videocall_core::view::{HostView, Waiter};

use super::caption::{Caption, Glyphs};
use super::color::Theme;
use super::label::{self, Label};
use super::text;

/// Said when a host key is pressed by someone who does not host.
pub const NOT_HOST: &str = "only the host can do that";
/// Said when we host but this server takes no host controls from a device.
pub const CONTROLS_UNAVAILABLE: &str = "this server takes host controls from a browser only";

/// Why a host key does nothing, or `None` when it may act.
pub fn refusal(hosting: &HostView) -> Option<&'static str> {
    match hosting.role {
        HostRole::Host => None,
        HostRole::Guest => Some(NOT_HOST),
        HostRole::ControlsUnavailable => Some(CONTROLS_UNAVAILABLE),
    }
}

/// meeting-api says we host (whether or not it takes controls from us).
pub fn we_host(hosting: &HostView) -> bool {
    hosting.role != HostRole::Guest
}

/// What the waiting room would be switched to by `t`. An unknown setting
/// is treated as on: the core lists the room unless it knows it is off.
pub fn toggle_target(hosting: &HostView) -> bool {
    !hosting.waiting_room.unwrap_or(true)
}

/// A waiting person's name as the panel shows it: sanitized, the user id
/// when it has none.
fn waiter_name(waiter: &Waiter) -> String {
    let name = text::sanitize(&waiter.display_name, text::MAX_NAME_GRAPHEMES);
    if name.is_empty() {
        text::sanitize(&waiter.user_id, text::MAX_NAME_GRAPHEMES)
    } else {
        name
    }
}

/// A waiting person's row: sanitized name (the user id when it has none)
/// and always the whole user id, which is who they are.
pub fn waiter_label(waiter: &Waiter) -> Label {
    Label::waiting(&waiter_name(waiter), &waiter.user_id)
}

/// Who is already in the call, for telling a waiter from a lookalike
/// ([`label::label_waiters`]).
#[derive(Clone, Copy, Debug, Default)]
pub struct Known<'a> {
    /// The call's peers, verified or not.
    pub roster: &'a [label::PeerName<'a>],
    /// Our verified user id.
    pub me: Option<&'a str>,
    /// The display name we joined under, when known.
    pub my_name: Option<&'a str>,
}

/// What a key in the panel asks for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PanelKey {
    /// Not the panel's key: nothing changes.
    Ignored,
    /// The panel changed (cursor, page).
    Redraw,
    /// Close the panel.
    Close,
    /// Send this host action.
    Act(HostAction),
    /// Say this and do nothing.
    Notice(&'static str),
}

/// The open waiting-room panel. The cursor follows a person by user id, so
/// a list update never moves it onto someone else.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WaitingPanel {
    cursor: Option<Arc<str>>,
    index: usize,
    /// Rows per page in the last render.
    per_page: usize,
}

impl WaitingPanel {
    /// Re-anchors the cursor on the list as it is now: the same person if
    /// still listed, else the row where they were.
    pub fn reconcile(&mut self, waiting: &[Waiter]) {
        if waiting.is_empty() {
            self.cursor = None;
            self.index = 0;
            return;
        }
        let found = self
            .cursor
            .as_ref()
            .and_then(|id| waiting.iter().position(|w| &w.user_id == id));
        let index = found.unwrap_or_else(|| self.index.min(waiting.len() - 1));
        self.index = index;
        self.cursor = Some(waiting[index].user_id.clone());
    }

    /// The person under the cursor.
    pub fn selected<'a>(&self, waiting: &'a [Waiter]) -> Option<&'a Waiter> {
        self.cursor
            .as_ref()
            .and_then(|id| waiting.iter().find(|w| &w.user_id == id))
    }

    fn move_to(&mut self, waiting: &[Waiter], index: usize) -> PanelKey {
        let Some(w) = waiting.get(index) else {
            return PanelKey::Ignored;
        };
        self.index = index;
        self.cursor = Some(w.user_id.clone());
        PanelKey::Redraw
    }

    /// A key while the panel is open. Assumes we host
    /// ([`refusal`] is `None`); the caller checks that first.
    pub fn on_key(&mut self, key: KeyEvent, hosting: &HostView) -> PanelKey {
        let waiting = &hosting.waiting;
        self.reconcile(waiting);
        let last = waiting.len().saturating_sub(1);
        let per = self.per_page.max(1);
        match key.code {
            KeyCode::Esc | KeyCode::Char('w') | KeyCode::Char('q') => PanelKey::Close,
            KeyCode::Char('j') | KeyCode::Down => self.move_to(waiting, (self.index + 1).min(last)),
            KeyCode::Char('k') | KeyCode::Up => self.move_to(waiting, self.index.saturating_sub(1)),
            KeyCode::Char(']') | KeyCode::PageDown => self.move_to(
                waiting,
                (self.index / per + 1).saturating_mul(per).min(last),
            ),
            KeyCode::Char('[') | KeyCode::PageUp => {
                self.move_to(waiting, (self.index / per).saturating_sub(1) * per)
            }
            KeyCode::Char('a') | KeyCode::Enter => self.on_person(hosting, true),
            KeyCode::Char('x') => self.on_person(hosting, false),
            KeyCode::Char('A') if hosting.admit_all_pending => PanelKey::Ignored,
            KeyCode::Char('A') if waiting.is_empty() => PanelKey::Notice("nobody is waiting"),
            KeyCode::Char('A') => PanelKey::Act(HostAction::AdmitAll),
            KeyCode::Char('t') if hosting.toggle_pending.is_some() => PanelKey::Ignored,
            KeyCode::Char('t') => PanelKey::Act(HostAction::SetWaitingRoom(toggle_target(hosting))),
            _ => PanelKey::Ignored,
        }
    }

    fn on_person(&self, hosting: &HostView, admit: bool) -> PanelKey {
        let Some(waiter) = self.selected(&hosting.waiting) else {
            return PanelKey::Notice("nobody is waiting");
        };
        if waiter.pending.is_some() || hosting.admit_all_pending {
            return PanelKey::Ignored;
        }
        let user = UserId::new(&waiter.user_id);
        PanelKey::Act(if admit {
            HostAction::Admit { user }
        } else {
            HostAction::Reject { user }
        })
    }

    /// Draws the panel over `stage` on a cleared rectangle:
    ///
    /// ```text
    ///  waiting room on · 3 waiting                1/1
    ///
    ///  > Dave [dave@x]                     admitting
    ///    Erin [erin@x]
    ///
    ///  a admit  x reject  A all  t off  esc close
    /// ```
    pub fn render(
        &mut self,
        buf: &mut Buffer,
        stage: Rect,
        hosting: &HostView,
        known: Known<'_>,
        theme: &Theme,
        glyphs: &Glyphs,
    ) {
        let w = stage.width.min(72);
        let h = stage.height;
        if w < 20 || h < 6 {
            return;
        }
        let area = Rect::new(stage.x + (stage.width - w) / 2, stage.y, w, h);
        Clear.render(area, buf);
        self.reconcile(&hosting.waiting);
        let x = area.x + 2;
        let inner = (w - 4) as usize;
        let rows = (h - 5) as usize;
        self.per_page = rows.max(1);
        let waiting = &hosting.waiting;
        let pages = waiting.len().div_ceil(self.per_page).max(1);
        let page = (self.index / self.per_page).min(pages - 1);

        let room = match (hosting.toggle_pending, hosting.waiting_room) {
            (Some(true), _) => format!("waiting room turning on{}", glyphs.ellipsis),
            (Some(false), _) => format!("waiting room turning off{}", glyphs.ellipsis),
            (None, Some(false)) => "waiting room off".to_owned(),
            (None, _) => "waiting room on".to_owned(),
        };
        let count = if hosting.total as usize > waiting.len() {
            format!("{} of {} waiting", waiting.len(), hosting.total)
        } else {
            format!("{} waiting", waiting.len())
        };
        let title = format!("{room}  {count}");
        let (title, _) = text::truncate(&title, inner, glyphs.ellipsis);
        buf.set_stringn(x, area.y + 1, &title, inner, theme.bold());
        if pages > 1 {
            let label = format!("{}/{}", page + 1, pages);
            let lx = area.right().saturating_sub(2 + label.len() as u16);
            buf.set_stringn(lx, area.y + 1, &label, label.len(), theme.dim());
        }

        let first = area.y + 3;
        if waiting.is_empty() {
            let empty = if hosting.waiting_room == Some(false) {
                "the room is off: people join straight away"
            } else {
                "nobody is waiting"
            };
            buf.set_stringn(x + 1, first, empty, inner.saturating_sub(1), theme.dim());
        }
        let shown: Vec<(usize, &Waiter)> = waiting
            .iter()
            .enumerate()
            .skip(page * self.per_page)
            .take(self.per_page)
            .collect();
        let names: Vec<String> = shown
            .iter()
            .map(|(_, waiter)| waiter_name(waiter))
            .collect();
        let rows: Vec<(&str, &str)> = shown
            .iter()
            .zip(&names)
            .map(|((_, waiter), name)| (name.as_str(), &*waiter.user_id))
            .collect();
        let labels = label::label_waiters(&rows, known.roster, known.me, known.my_name);
        for ((i, waiter), label) in shown.into_iter().zip(labels) {
            let y = first + (i - page * self.per_page) as u16;
            let flag = match (waiter.pending, hosting.admit_all_pending) {
                (Some(PendingAction::Admit), _) | (None, true) => Some("admitting"),
                (Some(PendingAction::Reject), _) => Some("rejecting"),
                (None, false) => None,
            };
            Caption {
                label: &label,
                selected: i == self.index,
                speaking: false,
                flag,
                keep_flag: true,
                stale: false,
                theme,
                glyphs,
            }
            .render(Rect::new(x - 1, y, w - 2, 1), buf);
        }

        let toggle = if toggle_target(hosting) {
            "t on"
        } else {
            "t off"
        };
        let hints = format!("a admit  x reject  A all  {toggle}  [ ] page  esc close");
        let (hints, hw) = text::truncate(&hints, inner, glyphs.ellipsis);
        buf.set_stringn(x, area.bottom() - 1, &hints, hw, theme.dim());
    }
}

/// The OSC 52 escape that asks the terminal to put `text` on the system
/// clipboard. The text travels base64-encoded, so nothing in it can end
/// the escape early or be read as another one.
pub fn osc52(text: &str) -> String {
    format!("\x1b]52;c;{}\x07", base64(text.as_bytes()))
}

/// Standard base64 with padding (RFC 4648 section 4).
fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b = [
            chunk[0],
            chunk.get(1).copied().unwrap_or(0),
            chunk.get(2).copied().unwrap_or(0),
        ];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        for (i, shift) in [18, 12, 6, 0].into_iter().enumerate() {
            if i <= chunk.len() {
                out.push(char::from(ALPHABET[((n >> shift) & 63) as usize]));
            } else {
                out.push('=');
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::KeyModifiers;

    fn key(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE)
    }

    fn waiter(id: &str, name: &str) -> Waiter {
        Waiter {
            user_id: Arc::from(id),
            display_name: Arc::from(name),
            pending: None,
        }
    }

    fn hosting(waiting: Vec<Waiter>) -> HostView {
        HostView {
            host_user: Some(Arc::from("me@x")),
            role: HostRole::Host,
            waiting_room: Some(true),
            total: waiting.len() as u32,
            waiting: waiting.into(),
            ..HostView::default()
        }
    }

    #[test]
    fn base64_matches_the_rfc_vectors() {
        for (input, output) in [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foob", "Zm9vYg=="),
            ("fooba", "Zm9vYmE="),
            ("foobar", "Zm9vYmFy"),
        ] {
            assert_eq!(base64(input.as_bytes()), output);
        }
        assert_eq!(osc52("hi"), "\x1b]52;c;aGk=\x07");
        assert!(!osc52("a\x07\x1b]52;c;evil\x07").contains("evil"));
    }

    #[test]
    fn keys_act_on_the_selected_row_and_never_twice() {
        let mut view = hosting(vec![waiter("dave@x", "Dave"), waiter("erin@x", "Erin")]);
        let mut panel = WaitingPanel::default();
        assert_eq!(panel.on_key(key('j'), &view), PanelKey::Redraw);
        assert_eq!(
            panel.on_key(key('a'), &view),
            PanelKey::Act(HostAction::Admit {
                user: UserId::new("erin@x")
            })
        );
        // Erin is pending: a second press does nothing.
        let mut list = view.waiting.to_vec();
        list[1].pending = Some(PendingAction::Admit);
        view.waiting = list.into();
        assert_eq!(panel.on_key(key('a'), &view), PanelKey::Ignored);
        assert_eq!(panel.on_key(key('x'), &view), PanelKey::Ignored);
        // A list update that drops Dave keeps the cursor on Erin.
        view.waiting = vec![view.waiting[1].clone()].into();
        panel.reconcile(&view.waiting);
        assert_eq!(
            panel.selected(&view.waiting).map(|w| &*w.user_id),
            Some("erin@x")
        );
        assert_eq!(
            panel.on_key(key('t'), &view),
            PanelKey::Act(HostAction::SetWaitingRoom(false))
        );
        assert_eq!(
            panel.on_key(key('A'), &view),
            PanelKey::Act(HostAction::AdmitAll)
        );
        view.waiting = Vec::new().into();
        assert_eq!(
            panel.on_key(key('a'), &view),
            PanelKey::Notice("nobody is waiting")
        );
        assert_eq!(panel.on_key(key('w'), &view), PanelKey::Close);
    }

    #[test]
    fn fifty_waiting_draw_one_page_with_ids() {
        let list: Vec<Waiter> = (0..50)
            .map(|i| waiter(&format!("user{i}@x"), &format!("Guest {i}\u{1b}[31m")))
            .collect();
        let mut view = hosting(list);
        view.total = 300;
        let mut panel = WaitingPanel::default();
        let area = Rect::new(0, 0, 80, 20);
        let mut buf = Buffer::empty(area);
        let theme = Theme::detect(super::super::ColorMode::Never, |_| None);
        panel.render(
            &mut buf,
            area,
            &view,
            Known::default(),
            &theme,
            &Glyphs::new(false),
        );
        let screen: String = (0..area.height)
            .map(|y| {
                (0..area.width)
                    .map(|x| buf[(x, y)].symbol().to_owned())
                    .collect::<String>()
                    + "\n"
            })
            .collect();
        assert!(screen.contains("50 of 300 waiting"), "{screen}");
        assert!(screen.contains("1/4"), "{screen}");
        assert!(screen.contains("Guest 0 [user0@x]"), "{screen}");
        assert!(!screen.contains("Guest 15"), "one page only:\n{screen}");
        assert!(!screen.contains('\u{1b}'));
        assert_eq!(panel.on_key(key(']'), &view), PanelKey::Redraw);
        assert_eq!(panel.selected(&view.waiting).map(|w| w.user_id.clone()), {
            Some(Arc::from("user15@x"))
        });
    }

    #[test]
    fn only_the_host_may_act() {
        let mut view = hosting(Vec::new());
        assert_eq!(refusal(&view), None);
        view.role = HostRole::Guest;
        assert_eq!(refusal(&view), Some(NOT_HOST));
        assert!(!we_host(&view));
        view.role = HostRole::ControlsUnavailable;
        assert_eq!(refusal(&view), Some(CONTROLS_UNAVAILABLE));
        assert!(we_host(&view));
    }
}
