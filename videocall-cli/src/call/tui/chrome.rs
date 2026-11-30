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

//! Header, footer, roster, help overlay and the centred one-liners.
//!
//! Everything here is drawn with the terminal's default colours plus DIM and
//! BOLD; the semantic colours come from [`Theme`]. Strings that came from the
//! network are sanitized by the caller before they get here.

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::widgets::{Clear, Widget};

use super::caption::{Caption, Glyphs};
use super::color::Theme;
use super::label::Label;
use super::text;

/// A styled run of text.
#[derive(Clone, Debug, PartialEq)]
pub struct Span {
    pub text: String,
    pub style: Style,
}

impl Span {
    pub fn new(text: impl Into<String>, style: Style) -> Self {
        Span {
            text: text.into(),
            style,
        }
    }

    fn width(&self) -> usize {
        text::width(&self.text)
    }
}

/// Write spans left to right from `x`, two columns apart, clipped at `max_x`.
/// Returns the column after the last span.
fn put_spans(buf: &mut Buffer, mut x: u16, y: u16, max_x: u16, spans: &[Span], sep: u16) -> u16 {
    for (i, s) in spans.iter().enumerate() {
        if i > 0 {
            x = x.saturating_add(sep);
        }
        if x >= max_x {
            break;
        }
        let (t, w) = text::truncate(&s.text, (max_x - x) as usize, "");
        buf.set_stringn(x, y, &t, w, s.style);
        x = x.saturating_add(w as u16);
    }
    x
}

fn spans_width(spans: &[Span], sep: usize) -> usize {
    let w: usize = spans.iter().map(Span::width).sum();
    w + sep * spans.len().saturating_sub(1)
}

/// A header segment and how hard we try to keep it (higher stays longer).
pub struct Segment {
    pub span: Span,
    pub keep: u8,
}

/// ` videocall  <meeting-id>          <state>  <rtt>ms  <N> in call  [p/P]  <mm:ss> `
///
/// The right side is laid out first and never gives way to the left: when the
/// row is short the brand goes, then the meeting id is truncated, then right
/// segments drop in `keep` order.
pub fn header(
    buf: &mut Buffer,
    area: Rect,
    meeting_id: &str,
    mut right: Vec<Segment>,
    theme: &Theme,
    glyphs: &Glyphs,
) {
    if area.width < 3 || area.height == 0 {
        return;
    }
    let avail = (area.width - 2) as usize;
    let y = area.y;
    loop {
        let spans: Vec<Span> = right.iter().map(|s| s.span.clone()).collect();
        if spans_width(&spans, 2) <= avail || right.len() <= 1 {
            break;
        }
        if let Some(i) = right
            .iter()
            .enumerate()
            .min_by_key(|(_, s)| s.keep)
            .map(|(i, _)| i)
        {
            right.remove(i);
        }
    }
    let spans: Vec<Span> = right.into_iter().map(|s| s.span).collect();
    let rw = spans_width(&spans, 2).min(avail);
    let rx = area.right() - 1 - rw as u16;
    put_spans(buf, rx, y, area.right() - 1, &spans, 2);

    let left_budget = avail.saturating_sub(rw + if rw > 0 { 2 } else { 0 });
    let brand = "videocall";
    let id_w = text::width(meeting_id);
    let x = area.x + 1;
    if brand.len() + 2 + id_w <= left_budget {
        buf.set_stringn(x, y, brand, brand.len(), theme.bold());
        buf.set_stringn(
            x + brand.len() as u16 + 2,
            y,
            meeting_id,
            id_w,
            theme.plain(),
        );
    } else if left_budget > 0 {
        let (id, w) = text::truncate(meeting_id, left_budget, glyphs.ellipsis);
        buf.set_stringn(x, y, &id, w, theme.plain());
    }
}

/// Right half of the footer.
pub enum FooterRight {
    /// `(key, what)` pairs; the leftmost drop first when space is short,
    /// the last two (`? help`, `q leave`) stay.
    Hints(Vec<(&'static str, &'static str)>),
    Text(Span),
    None,
}

pub const HINTS_SHORT: &[(&str, &str)] = &[
    ("m", "mic"),
    ("c", "cam"),
    ("f", "focus"),
    ("?", "help"),
    ("q", "leave"),
];

pub const HINTS_LONG: &[(&str, &str)] = &[
    ("m", "mic"),
    ("c", "cam"),
    ("hjkl", "move"),
    ("f", "focus"),
    ("g", "layout"),
    ("[ ]", "page"),
    ("i", "stats"),
    ("?", "help"),
    ("q", "leave"),
];

fn hints_width(h: &[(&str, &str)]) -> usize {
    h.iter().map(|(k, w)| k.len() + 1 + w.len()).sum::<usize>() + 2 * h.len().saturating_sub(1)
}

/// ` mic on ▅  cam on                    m mic  c cam  f focus  ? help  q leave `
pub fn footer(
    buf: &mut Buffer,
    area: Rect,
    mut left: Vec<Span>,
    right: FooterRight,
    theme: &Theme,
) {
    if area.width < 3 || area.height == 0 {
        return;
    }
    let avail = (area.width - 2) as usize;
    let y = area.y;
    let x0 = area.x + 1;
    let right_edge = area.right() - 1;

    match right {
        FooterRight::Hints(mut hints) => {
            let fits = |l: &[Span], h: &[(&str, &str)]| {
                let lw = spans_width(l, 2);
                lw + if lw > 0 { 2 } else { 0 } + hints_width(h) <= avail
            };
            while !fits(&left, &hints) && hints.len() > 2 {
                hints.remove(0);
            }
            while !fits(&left, &hints) && left.len() > 1 {
                left.pop();
            }
            if !fits(&left, &hints) {
                hints.clear();
            }
            put_spans(buf, x0, y, right_edge, &left, 2);
            let hw = hints_width(&hints);
            let mut x = right_edge.saturating_sub(hw as u16);
            for (i, (k, w)) in hints.iter().enumerate() {
                if i > 0 {
                    x += 2;
                }
                buf.set_stringn(x, y, k, k.len(), theme.bold());
                x += k.len() as u16 + 1;
                buf.set_stringn(x, y, w, w.len(), theme.dim());
                x += w.len() as u16;
            }
        }
        FooterRight::Text(span) => {
            let lw = spans_width(&left, 2);
            let end = put_spans(buf, x0, y, right_edge, &left, 2);
            let start = if lw > 0 { end + 2 } else { x0 };
            if start < right_edge {
                let room = (right_edge - start) as usize;
                let (t, w) = text::truncate(&span.text, room, "…");
                buf.set_stringn(right_edge - w as u16, y, &t, w, span.style);
            }
        }
        FooterRight::None => {
            put_spans(buf, x0, y, right_edge, &left, 2);
        }
    }
}

/// Centre lines vertically and horizontally in `area`; `None` is a blank line.
pub fn centered_lines(buf: &mut Buffer, area: Rect, lines: &[Option<Span>]) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let n = lines.len() as u16;
    let y0 = area.y + area.height.saturating_sub(n) / 2;
    for (i, line) in lines.iter().enumerate() {
        let y = y0 + i as u16;
        if y >= area.bottom() {
            break;
        }
        if let Some(span) = line {
            let (t, w) = text::truncate(&span.text, area.width as usize, "…");
            let x = area.x + (area.width - w as u16) / 2;
            buf.set_stringn(x, y, &t, w, span.style);
        }
    }
}

/// One roster row.
pub struct RosterEntry<'a> {
    pub label: &'a Label,
    pub speaking: bool,
    pub flag: Option<&'static str>,
}

/// Dim separator, `N in call`, then one row per person.
pub fn roster(
    buf: &mut Buffer,
    area: Rect,
    title: &str,
    entries: &[RosterEntry<'_>],
    theme: &Theme,
    glyphs: &Glyphs,
) {
    if area.width < 4 || area.height == 0 {
        return;
    }
    for y in area.y..area.bottom() {
        buf.set_stringn(area.x, y, "│", 1, theme.dim());
    }
    let x = area.x + 1;
    let w = area.width - 2;
    if area.height < 2 {
        return;
    }
    buf.set_stringn(x + 1, area.y + 1, title, (w - 1) as usize, theme.bold());
    let first = area.y + 3;
    if first >= area.bottom() {
        return;
    }
    let rows = (area.bottom() - first) as usize;
    let overflow = entries.len() > rows;
    let shown = if overflow {
        rows.saturating_sub(1)
    } else {
        entries.len()
    };
    for (i, e) in entries.iter().take(shown).enumerate() {
        Caption {
            label: e.label,
            selected: false,
            speaking: e.speaking,
            flag: e.flag,
            keep_flag: true,
            stale: false,
            theme,
            glyphs,
        }
        .render(Rect::new(x, first + i as u16, w, 1), buf);
    }
    if overflow {
        let more = format!("+{} more", entries.len() - shown);
        buf.set_stringn(
            x + 3,
            first + shown as u16,
            &more,
            (w - 3) as usize,
            theme.dim(),
        );
    }
}

const HELP: &[(&str, &str)] = &[
    ("m", "mic on / off"),
    ("c", "camera on / off"),
    ("h j k l", "move selection (arrows too)"),
    ("f  enter", "focus the selected peer"),
    ("esc  f", "back to the grid"),
    ("g", "grid, speaker, list"),
    ("[  ]", "previous / next page"),
    ("i", "stats on video"),
    ("v", "your camera on / off screen"),
    ("d", "pick mic, camera, speaker"),
    ("/", "find by name: filters tiles and rows, esc clears"),
    ("y", "invite link (copies with --osc52)"),
    ("ctrl-l", "redraw"),
    ("q", "leave (asks first)"),
    ("ctrl-c", "leave now, twice to quit"),
];

/// Shown to the host only, after [`HELP`].
const HOST_HELP: &[(&str, &str)] = &[
    ("w", "waiting room: j k, a admit, x reject"),
    ("A  t", "in it: admit all (asks), room on / off"),
    ("E", "end the meeting for everyone (asks)"),
];

/// Key reference over the stage, on a cleared rectangle. Esc closes it.
/// The host's keys are listed only to the host.
pub fn help(buf: &mut Buffer, stage: Rect, host: bool, theme: &Theme) {
    let lines: Vec<(&str, &str)> = HELP
        .iter()
        .chain(if host { HOST_HELP } else { &[] })
        .copied()
        .collect();
    let key_w = lines.iter().map(|(k, _)| k.len()).max().unwrap_or(0);
    let what_w = lines.iter().map(|(_, w)| w.len()).max().unwrap_or(0);
    let inner_w = (key_w + 3 + what_w) as u16;
    let w = (inner_w + 4).min(stage.width);
    let h = (lines.len() as u16 + 4).min(stage.height);
    if w < 10 || h < 3 {
        return;
    }
    let area = Rect::new(
        stage.x + (stage.width - w) / 2,
        stage.y + (stage.height - h) / 2,
        w,
        h,
    );
    Clear.render(area, buf);
    let x = area.x + 2;
    let max = area.right().saturating_sub(2);
    buf.set_stringn(x, area.y + 1, "keys", 4, theme.bold());
    for (i, (k, what)) in lines.iter().enumerate() {
        let y = area.y + 3 + i as u16;
        if y >= area.bottom() {
            break;
        }
        buf.set_stringn(x, y, k, (max - x) as usize, theme.bold());
        let wx = x + key_w as u16 + 3;
        if wx < max {
            buf.set_stringn(wx, y, what, (max - wx) as usize, theme.dim());
        }
    }
}

/// One section of the device picker.
pub struct PickerSection<'a> {
    pub title: &'a str,
    /// Names, already sanitized, and whether each is the one in use.
    pub rows: Vec<(String, bool)>,
    /// The row the cursor is on (or would be, if this section had focus).
    pub cursor: usize,
    /// Shown when `rows` is empty.
    pub empty: &'a str,
}

/// Rows a picker section shows at once; the window follows the cursor.
pub const PICKER_ROWS: usize = 4;
const PICKER_W: u16 = 56;

/// The device picker over the stage, on a cleared rectangle: one section
/// per kind, the in-use device marked with a dot, the cursor in section
/// `focus`. `status` is the last line (a hint, or why a list is missing).
pub fn picker(
    buf: &mut Buffer,
    stage: Rect,
    sections: &[PickerSection<'_>],
    focus: usize,
    status: &str,
    theme: &Theme,
    glyphs: &Glyphs,
) {
    let body: u16 = sections
        .iter()
        .map(|s| 2 + s.rows.len().clamp(1, PICKER_ROWS) as u16)
        .sum();
    let w = PICKER_W.min(stage.width);
    let h = (body + 5).min(stage.height);
    if w < 16 || h < 5 {
        return;
    }
    let area = Rect::new(
        stage.x + (stage.width - w) / 2,
        stage.y + (stage.height - h) / 2,
        w,
        h,
    );
    Clear.render(area, buf);
    let x = area.x + 2;
    let max = area.right().saturating_sub(2);
    let room = |from: u16| max.saturating_sub(from) as usize;
    // The last row holds the status line.
    let last = area.bottom().saturating_sub(2);
    buf.set_stringn(x, area.y + 1, "devices", 7, theme.bold());
    let mut y = area.y + 3;
    for (i, section) in sections.iter().enumerate() {
        if y >= last {
            break;
        }
        let focused = i == focus;
        let title_style = if focused { theme.bold() } else { theme.dim() };
        buf.set_stringn(x, y, section.title, room(x), title_style);
        y += 1;
        if section.rows.is_empty() {
            if y < last {
                buf.set_stringn(x + 4, y, section.empty, room(x + 4), theme.dim());
            }
            y += 2;
            continue;
        }
        let cursor = section.cursor.min(section.rows.len() - 1);
        let start = (cursor + 1).saturating_sub(PICKER_ROWS);
        for (row, (name, in_use)) in section
            .rows
            .iter()
            .enumerate()
            .skip(start)
            .take(PICKER_ROWS)
        {
            if y >= last {
                break;
            }
            if focused && row == cursor {
                buf.set_stringn(x, y, glyphs.selected, 1, theme.bold());
            }
            if *in_use {
                buf.set_stringn(x + 2, y, glyphs.dot, 1, theme.accent());
            }
            let style = if focused && row == cursor {
                theme.bold()
            } else {
                theme.plain()
            };
            buf.set_stringn(x + 4, y, name, room(x + 4), style);
            y += 1;
        }
        y += 1;
    }
    buf.set_stringn(x, last, status, room(x), theme.dim());
}

/// Shown below 20x4.
pub fn too_small(buf: &mut Buffer, area: Rect) {
    buf.set_stringn(
        area.x,
        area.y,
        "terminal too small (20x4 min)",
        area.width as usize,
        Style::new(),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::call::tui::color::Depth;

    const THEME: Theme = Theme {
        depth: Depth::Ansi256,
        chrome_color: true,
    };

    fn line(buf: &Buffer, y: u16) -> String {
        let a = buf.area;
        (a.x..a.right())
            .map(|x| buf[(x, y)].symbol().to_string())
            .collect()
    }

    fn seg(t: &str, keep: u8) -> Segment {
        Segment {
            span: Span::new(t, Style::new()),
            keep,
        }
    }

    fn right() -> Vec<Segment> {
        vec![
            seg("connected", 4),
            seg("48ms", 0),
            seg("2 in call", 3),
            seg("04:12", 1),
        ]
    }

    #[test]
    fn header_matches_mock_at_80() {
        let area = Rect::new(0, 0, 80, 1);
        let mut buf = Buffer::empty(area);
        header(
            &mut buf,
            area,
            "standup-42",
            right(),
            &THEME,
            &Glyphs::UNICODE,
        );
        assert_eq!(
            line(&buf, 0),
            " videocall  standup-42                        connected  48ms  2 in call  04:12 "
        );
    }

    #[test]
    fn header_right_side_wins() {
        let area = Rect::new(0, 0, 40, 1);
        let mut buf = Buffer::empty(area);
        header(
            &mut buf,
            area,
            "standup-42",
            right(),
            &THEME,
            &Glyphs::UNICODE,
        );
        assert_eq!(line(&buf, 0), " st…  connected  48ms  2 in call  04:12 ");

        let area = Rect::new(0, 0, 24, 1);
        let mut buf = Buffer::empty(area);
        header(
            &mut buf,
            area,
            "standup-42",
            right(),
            &THEME,
            &Glyphs::UNICODE,
        );
        // rtt, then the clock, go before the count and the state.
        assert_eq!(line(&buf, 0), "   connected  2 in call ");
    }

    #[test]
    fn footer_short_and_long_hints() {
        let left = || {
            vec![
                Span::new("mic on ▅", Style::new()),
                Span::new("cam on", Style::new()),
            ]
        };
        let area = Rect::new(0, 0, 80, 1);
        let mut buf = Buffer::empty(area);
        footer(
            &mut buf,
            area,
            left(),
            FooterRight::Hints(HINTS_SHORT.to_vec()),
            &THEME,
        );
        assert_eq!(
            line(&buf, 0),
            " mic on ▅  cam on                        m mic  c cam  f focus  ? help  q leave "
        );

        let area = Rect::new(0, 0, 50, 1);
        let mut buf = Buffer::empty(area);
        footer(
            &mut buf,
            area,
            left(),
            FooterRight::Hints(HINTS_SHORT.to_vec()),
            &THEME,
        );
        // The leftmost hints drop first.
        assert_eq!(
            line(&buf, 0),
            " mic on ▅  cam on        f focus  ? help  q leave "
        );
    }

    #[test]
    fn centered_lines_land_mid_stage() {
        let area = Rect::new(0, 1, 80, 22);
        let mut buf = Buffer::empty(Rect::new(0, 0, 80, 24));
        centered_lines(
            &mut buf,
            area,
            &[Some(Span::new(
                "⠹ waiting for the host to let you in",
                Style::new(),
            ))],
        );
        assert_eq!(
            line(&buf, 11).trim_end(),
            "                      ⠹ waiting for the host to let you in"
        );
    }
}
