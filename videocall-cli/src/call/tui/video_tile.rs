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

//! Video and camera-off tiles.
//!
//! Video uses the upper half block `▀`: foreground is the top pixel,
//! background the bottom one, so a cell carries two pixels. Frames arrive
//! scaled to the size we announced with `SetVisible`; while a resize is in
//! flight the old frame is resampled nearest-neighbour.

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Style};
use ratatui::widgets::Widget;
use videocall_core::view::PeerStats;

use super::color::Theme;
use super::text;
use crate::call::state::TileFrame;

const HALF_BLOCK: &str = "▀";

/// True when `frame` describes as many bytes as it carries.
pub fn frame_is_valid(frame: &TileFrame) -> bool {
    let need = frame.w as usize * frame.h as usize * 3;
    frame.w > 0 && frame.h > 0 && frame.rgb.len() >= need
}

pub struct VideoTile<'a> {
    pub frame: &'a TileFrame,
    pub theme: &'a Theme,
}

/// The cells `frame` fills inside `area` at its own size, centred. The
/// decoder already fitted it inside the tile keeping its aspect ratio, so
/// drawing it here letterboxes it instead of stretching it. A frame larger
/// than `area` (one decoded before a resize) is clamped to it.
pub fn centred(area: Rect, frame: &TileFrame) -> Rect {
    let width = frame.w.min(area.width);
    let height = frame.h.div_ceil(2).min(area.height);
    Rect {
        x: area.x + (area.width - width) / 2,
        y: area.y + (area.height - height) / 2,
        width,
        height,
    }
}

impl Widget for VideoTile<'_> {
    fn render(self, area: Rect, buf: &mut Buffer) {
        let f = self.frame;
        if !frame_is_valid(f) || area.width == 0 || area.height == 0 {
            return;
        }
        let px_w = area.width as usize;
        let px_h = area.height as usize * 2;
        let (fw, fh) = (f.w as usize, f.h as usize);
        let exact = fw == px_w && fh == px_h;
        let pixel = |x: usize, y: usize| -> Color {
            let (sx, sy) = if exact {
                (x, y)
            } else {
                (x * fw / px_w, y * fh / px_h)
            };
            let i = (sy * fw + sx) * 3;
            self.theme.video(f.rgb[i], f.rgb[i + 1], f.rgb[i + 2])
        };
        for row in 0..area.height {
            for col in 0..area.width {
                let (x, y) = (col as usize, row as usize * 2);
                let top = pixel(x, y);
                let bottom = pixel(x, y + 1);
                if let Some(cell) = buf.cell_mut((area.x + col, area.y + row)) {
                    cell.set_symbol(HALF_BLOCK).set_fg(top).set_bg(bottom);
                }
            }
        }
    }
}

/// `24fps 610k 0.2%`, drawn in the tile's top-right corner on the terminal's
/// own background so it stays readable over any picture. The `stats` slot
/// already holds the values at this precision.
pub fn stats_label(stats: PeerStats) -> String {
    format!(
        "{}fps {}k {}.{}%",
        stats.fps,
        stats.kbps,
        stats.loss_permille / 10,
        stats.loss_permille % 10
    )
}

pub fn draw_stats(buf: &mut Buffer, area: Rect, stats: PeerStats, theme: &Theme) {
    draw_stats_text(buf, area, &stats_label(stats), theme);
}

/// The stats overlay's corner, saying `label` (a state in place of the
/// numbers, such as [`Placeholder::Encrypted`]'s).
pub fn draw_stats_text(buf: &mut Buffer, area: Rect, label: &str, theme: &Theme) {
    let w = text::width(label) as u16;
    if w + 1 >= area.width || area.height == 0 {
        return;
    }
    let style = theme.dim().fg(Color::Reset).bg(Color::Reset);
    buf.set_stringn(area.right() - w - 1, area.y, label, w as usize, style);
}

/// What a tile without a picture says under the initials.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Placeholder {
    CameraOff,
    WaitingForVideo,
    Unsupported,
    /// On screen but not decoded: more tiles than `--max-decoded-peers`.
    Paused,
    /// The peer has the browser's payload encryption on, which this
    /// client cannot read.
    Encrypted,
    /// The peer sends VP8, which this client has no decoder for.
    Vp8,
    /// The stream keeps failing to decode; keyframes are asked for less
    /// and less often.
    Retrying,
}

/// The stats corner of a tile whose decoder dropped frames to catch up.
pub const TOO_SLOW_LABEL: &str = "too slow to decode";

impl Placeholder {
    /// What the tile says.
    pub fn label(self) -> &'static str {
        match self {
            Placeholder::CameraOff => "camera off",
            Placeholder::WaitingForVideo => "waiting for video",
            Placeholder::Unsupported => "video not supported yet",
            Placeholder::Paused => "video paused",
            Placeholder::Encrypted => "encrypted, can't show",
            Placeholder::Vp8 => "VP8 video, can't show",
            Placeholder::Retrying => "video failing, retrying",
        }
    }
}

/// Same footprint as a video tile: a dim rounded border (the only box in the
/// UI), bold initials in the middle, the reason underneath.
pub struct PlaceholderTile<'a> {
    pub initials: &'a str,
    pub kind: Placeholder,
    pub theme: &'a Theme,
    pub ascii: bool,
}

impl Widget for PlaceholderTile<'_> {
    fn render(self, area: Rect, buf: &mut Buffer) {
        if area.width == 0 || area.height == 0 {
            return;
        }
        let dim = self.theme.dim();
        let bordered = area.width >= 4 && area.height >= 3;
        if bordered {
            draw_border(buf, area, dim, self.ascii);
        }
        let inner = if bordered {
            Rect::new(area.x + 1, area.y + 1, area.width - 2, area.height - 2)
        } else {
            area
        };
        let center = inner.y + inner.height / 2;
        // Under 5 rows there is only room for the initials.
        if area.height < 5 {
            centered(buf, inner, center, self.initials, self.theme.bold());
        } else {
            centered(buf, inner, center - 1, self.initials, self.theme.bold());
            centered(buf, inner, center, self.kind.label(), dim);
        }
    }
}

fn centered(buf: &mut Buffer, area: Rect, y: u16, s: &str, style: Style) {
    if y < area.y || y >= area.bottom() {
        return;
    }
    let (s, w) = text::truncate(s, area.width as usize, "");
    let x = area.x + (area.width - w as u16) / 2;
    buf.set_stringn(x, y, s, w, style);
}

fn draw_border(buf: &mut Buffer, r: Rect, style: Style, ascii: bool) {
    let (tl, tr, bl, br, h, v) = if ascii {
        ("+", "+", "+", "+", "-", "|")
    } else {
        ("╭", "╮", "╰", "╯", "─", "│")
    };
    let (right, bottom) = (r.right() - 1, r.bottom() - 1);
    let mut put = |x: u16, y: u16, s: &str| {
        if let Some(c) = buf.cell_mut((x, y)) {
            c.set_symbol(s).set_style(style);
        }
    };
    put(r.x, r.y, tl);
    put(right, r.y, tr);
    put(r.x, bottom, bl);
    put(right, bottom, br);
    for x in r.x + 1..right {
        put(x, r.y, h);
        put(x, bottom, h);
    }
    for y in r.y + 1..bottom {
        put(r.x, y, v);
        put(right, y, v);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What a full video tile costs on the wire at `depth`: the escapes a
    /// crossterm backend writes for it.
    fn terminal_bytes(depth: crate::call::tui::color::Depth) -> usize {
        use ratatui::backend::{Backend, CrosstermBackend};
        let (w, h) = (80u16, 48u16);
        let rgb: Vec<u8> = (0..u32::from(w) * u32::from(h))
            .flat_map(|i| {
                let (x, y) = (i % u32::from(w), i / u32::from(w));
                [(x * 3) as u8, (y * 5) as u8, ((x + y) * 2) as u8]
            })
            .collect();
        let frame = TileFrame {
            w,
            h,
            rgb: rgb.into_boxed_slice(),
            seq: 1,
            decoded_at: std::time::Instant::now(),
        };
        let area = Rect::new(0, 0, w, h / 2);
        let mut buf = Buffer::empty(area);
        let theme = Theme {
            depth,
            chrome_color: true,
        };
        VideoTile {
            frame: &frame,
            theme: &theme,
        }
        .render(area, &mut buf);
        let writer = crate::call::tui::pacing::CountingWriter::new(std::io::sink());
        let written = writer.counter();
        let mut backend = CrosstermBackend::new(writer);
        let cells = buf.content.iter().enumerate().map(|(i, cell)| {
            let (x, y) = buf.pos_of(i);
            (x, y, cell)
        });
        backend.draw(cells).expect("draw");
        Backend::flush(&mut backend).expect("flush");
        written.load(std::sync::atomic::Ordering::Relaxed) as usize
    }

    /// Measured: a full 80x24 gradient tile in 256 colours writes well
    /// under the truecolour bytes, so dropping to it is a real saving.
    #[test]
    fn a_256_colour_tile_costs_far_fewer_bytes() {
        use crate::call::tui::color::Depth;
        let truecolor = terminal_bytes(Depth::TrueColor);
        let indexed = terminal_bytes(Depth::Ansi256);
        assert!(
            indexed * 10 < truecolor * 7,
            "256 colours {indexed} B vs truecolour {truecolor} B"
        );
        eprintln!("80x24 tile: truecolour {truecolor} B, 256 colours {indexed} B");
    }

    #[test]
    fn the_stats_label_matches_the_old_rounding() {
        assert_eq!(
            stats_label(PeerStats::of(24.2, 610.4, 0.24)),
            "24fps 610k 0.2%"
        );
        assert_eq!(
            stats_label(PeerStats::of(f32::NAN, -1.0, 250.0)),
            "0fps 0k 100.0%"
        );
    }
    use crate::call::tui::color::Depth;
    use std::time::Instant;

    fn theme() -> Theme {
        Theme {
            depth: Depth::TrueColor,
            chrome_color: true,
        }
    }

    fn frame(w: u16, h: u16, f: impl Fn(usize, usize) -> [u8; 3]) -> TileFrame {
        let mut rgb = Vec::with_capacity(w as usize * h as usize * 3);
        for y in 0..h as usize {
            for x in 0..w as usize {
                rgb.extend_from_slice(&f(x, y));
            }
        }
        TileFrame {
            w,
            h,
            rgb: rgb.into_boxed_slice(),
            seq: 1,
            decoded_at: Instant::now(),
        }
    }

    #[test]
    fn half_block_carries_top_and_bottom_pixel() {
        let f = frame(2, 2, |_, y| if y == 0 { [255, 0, 0] } else { [0, 0, 255] });
        let mut buf = Buffer::empty(Rect::new(0, 0, 2, 1));
        VideoTile {
            frame: &f,
            theme: &theme(),
        }
        .render(Rect::new(0, 0, 2, 1), &mut buf);
        let c = &buf[(0, 0)];
        assert_eq!(c.symbol(), "▀");
        assert_eq!(c.fg, Color::Rgb(252, 0, 0));
        assert_eq!(c.bg, Color::Rgb(0, 0, 252));
    }

    #[test]
    fn mismatched_size_is_resampled() {
        // 4x4 frame into a 2x1 tile (2x2 pixels): picks pixels (0,0),(2,0),(0,2),(2,2).
        let f = frame(4, 4, |x, y| [(x * 60) as u8, (y * 60) as u8, 0]);
        let mut buf = Buffer::empty(Rect::new(0, 0, 2, 1));
        VideoTile {
            frame: &f,
            theme: &theme(),
        }
        .render(Rect::new(0, 0, 2, 1), &mut buf);
        assert_eq!(buf[(1, 0)].fg, Color::Rgb(120, 0, 0));
        assert_eq!(buf[(1, 0)].bg, Color::Rgb(120, 120, 0));
    }

    #[test]
    fn short_buffer_is_ignored() {
        let f = TileFrame {
            w: 100,
            h: 100,
            rgb: vec![0u8; 10].into_boxed_slice(),
            seq: 1,
            decoded_at: Instant::now(),
        };
        assert!(!frame_is_valid(&f));
        let mut buf = Buffer::empty(Rect::new(0, 0, 4, 2));
        VideoTile {
            frame: &f,
            theme: &theme(),
        }
        .render(Rect::new(0, 0, 4, 2), &mut buf);
        assert_eq!(buf[(0, 0)].symbol(), " ");
    }

    #[test]
    fn placeholder_shows_initials_and_label() {
        let area = Rect::new(0, 0, 32, 9);
        let mut buf = Buffer::empty(area);
        PlaceholderTile {
            initials: "BM",
            kind: Placeholder::CameraOff,
            theme: &theme(),
            ascii: false,
        }
        .render(area, &mut buf);
        let row =
            |y: u16| -> String { (0..32).map(|x| buf[(x, y)].symbol().to_string()).collect() };
        assert_eq!(row(0), format!("╭{}╮", "─".repeat(30)));
        assert_eq!(row(3), format!("│{}BM{}│", " ".repeat(14), " ".repeat(14)));
        assert_eq!(
            row(4),
            format!("│{}camera off{}│", " ".repeat(10), " ".repeat(10))
        );
        assert_eq!(row(8), format!("╰{}╯", "─".repeat(30)));
    }

    #[test]
    fn small_placeholder_shows_initials_only() {
        let area = Rect::new(0, 0, 10, 4);
        let mut buf = Buffer::empty(area);
        PlaceholderTile {
            initials: "BM",
            kind: Placeholder::CameraOff,
            theme: &theme(),
            ascii: true,
        }
        .render(area, &mut buf);
        let all: String = buf.content().iter().map(|c| c.symbol()).collect();
        assert!(all.contains("BM"));
        assert!(!all.contains("camera"));
        assert_eq!(buf[(0, 0)].symbol(), "+");
    }
}
