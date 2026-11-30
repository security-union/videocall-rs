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

//! Tile geometry. Pure functions, no terminal.
//!
//! A tile is `w` columns of video by `floor(w * 9 / 32)` rows (each row is two
//! pixels, so that is 16:9) plus one caption row. Tiles sit 2 columns and 1
//! row apart, inside a 2-column side margin and a 1-row bottom margin that
//! keeps the last caption off the footer. [`fit`] tries every column count and
//! keeps the widest tile; when even the best tile is narrower than 32 columns
//! it puts fewer tiles on a page.

use ratatui::layout::Rect;

pub const MIN_TILE_W: u16 = 32;
pub const MIN_TILE_H: u16 = 9;
pub const GAP_X: u16 = 2;
pub const GAP_Y: u16 = 1;
pub const MARGIN_X: u16 = 2;
pub const MARGIN_BOTTOM: u16 = 1;
/// Roster sidebar width, not counting its separator column.
pub const ROSTER_W: u16 = 30;
/// Terminal width at which the roster appears.
pub const ROSTER_MIN_COLS: u16 = 160;
/// Smallest terminal we draw anything but the "too small" line on.
pub const MIN_COLS: u16 = 20;
pub const MIN_ROWS: u16 = 4;

/// Video rows for a tile `w` columns wide.
pub fn video_rows(w: u16) -> u16 {
    (w as u32 * 9 / 32) as u16
}

/// Widest tile whose video fits in `rows` rows.
pub fn max_width_for_rows(rows: u16) -> u16 {
    let w = (32 * (rows as u32 + 1)).saturating_sub(1) / 9;
    w.min(u16::MAX as u32) as u16
}

/// One page of the grid.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Grid {
    pub cols: u16,
    pub rows: u16,
    /// Tile width; video rows are `video_rows(tile_w)`.
    pub tile_w: u16,
    pub video_h: u16,
    /// Tiles per page.
    pub per_page: usize,
}

impl Grid {
    pub fn pages(&self, n: usize) -> usize {
        n.div_ceil(self.per_page.max(1)).max(1)
    }
}

/// Inner area of the stage after margins.
fn inner(area: Rect) -> (u16, u16) {
    (
        area.width.saturating_sub(2 * MARGIN_X),
        area.height.saturating_sub(MARGIN_BOTTOM),
    )
}

/// Best layout for exactly `k` tiles, ignoring the minimum size.
fn best_grid(k: usize, inner_w: u16, inner_h: u16) -> Option<Grid> {
    let mut best: Option<Grid> = None;
    let k16 = k.min(u16::MAX as usize) as u16;
    for cols in 1..=k16 {
        let rows = k16.div_ceil(cols);
        let gaps_x = GAP_X * (cols - 1);
        let gaps_y = GAP_Y * (rows - 1);
        if gaps_x >= inner_w {
            break;
        }
        if gaps_y >= inner_h {
            continue;
        }
        let by_width = (inner_w - gaps_x) / cols;
        let per_row = (inner_h - gaps_y) / rows;
        if per_row < 2 {
            continue;
        }
        let w = by_width.min(max_width_for_rows(per_row - 1));
        if best.is_none_or(|b| w > b.tile_w) {
            best = Some(Grid {
                cols,
                rows,
                tile_w: w,
                video_h: video_rows(w),
                per_page: k,
            });
        }
    }
    best
}

/// Lay out `n` tiles in `area`. `None` means not even one 32x9 tile fits:
/// fall back to the list.
pub fn fit(n: usize, area: Rect) -> Option<Grid> {
    if n == 0 {
        return None;
    }
    let (inner_w, inner_h) = inner(area);
    // Upper bound on tiles of the minimum size; no point trying more.
    let max_cols = (inner_w + GAP_X) / (MIN_TILE_W + GAP_X);
    let max_rows = (inner_h + GAP_Y) / (MIN_TILE_H + 1 + GAP_Y);
    let cap = (max_cols as usize) * (max_rows as usize);
    let mut per_page = n.min(cap);
    while per_page > 0 {
        if let Some(g) = best_grid(per_page, inner_w, inner_h) {
            if g.tile_w >= MIN_TILE_W {
                return Some(g);
            }
        }
        per_page -= 1;
    }
    None
}

/// Rects (video plus caption row) for the first `k` tiles of a page, centred
/// in `area`. A short last row is centred on its own.
pub fn place(grid: &Grid, k: usize, area: Rect) -> Vec<Rect> {
    let (inner_w, inner_h) = inner(area);
    let cols = grid.cols.max(1);
    let k = k.min(grid.per_page);
    let used_rows = (k as u16).div_ceil(cols).max(1);
    let tile_h = grid.video_h + 1;
    let row_span = |n: u16| n * grid.tile_w + GAP_X * n.saturating_sub(1);
    let total_h = used_rows * tile_h + GAP_Y * (used_rows - 1);
    let x0 = area.x + MARGIN_X;
    let y0 = area.y + inner_h.saturating_sub(total_h) / 2;
    let mut out = Vec::with_capacity(k);
    for i in 0..k as u16 {
        let row = i / cols;
        let col = i % cols;
        let in_row = (k as u16 - row * cols).min(cols);
        let rx = x0 + inner_w.saturating_sub(row_span(in_row)) / 2;
        out.push(Rect {
            x: rx + col * (grid.tile_w + GAP_X),
            y: y0 + row * (tile_h + GAP_Y),
            width: grid.tile_w,
            height: tile_h,
        });
    }
    out
}

/// Speaker layout: one big tile and, if there is room, a strip of
/// minimum-size tiles along the bottom.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SpeakerLayout {
    pub big: Rect,
    pub strip: Vec<Rect>,
}

pub fn speaker(others: usize, area: Rect) -> Option<SpeakerLayout> {
    let (inner_w, inner_h) = inner(area);
    let strip_slots = ((inner_w + GAP_X) / (MIN_TILE_W + GAP_X)) as usize;
    let strip_h = MIN_TILE_H + 1;
    let big_fit = |h: u16| -> Option<(u16, u16)> {
        if h < 2 {
            return None;
        }
        let w = inner_w.min(max_width_for_rows(h - 1));
        (w >= MIN_TILE_W).then_some((w, video_rows(w)))
    };
    let with_strip = if others > 0 && strip_slots > 0 {
        big_fit(inner_h.saturating_sub(strip_h + GAP_Y)).map(|b| (b, others.min(strip_slots)))
    } else {
        None
    };
    let ((w, vh), strip_n) = match with_strip {
        Some(v) => v,
        None => (big_fit(inner_h)?, 0),
    };
    let strip_n16 = strip_n as u16;
    let total_h = vh + 1 + if strip_n > 0 { GAP_Y + strip_h } else { 0 };
    let y0 = area.y + inner_h.saturating_sub(total_h) / 2;
    let x0 = area.x + MARGIN_X;
    let big = Rect {
        x: x0 + (inner_w - w) / 2,
        y: y0,
        width: w,
        height: vh + 1,
    };
    let span = strip_n16 * MIN_TILE_W + GAP_X * strip_n16.saturating_sub(1);
    let sx = x0 + inner_w.saturating_sub(span) / 2;
    let sy = y0 + vh + 1 + GAP_Y;
    let strip = (0..strip_n16)
        .map(|i| Rect {
            x: sx + i * (MIN_TILE_W + GAP_X),
            y: sy,
            width: MIN_TILE_W,
            height: strip_h,
        })
        .collect();
    Some(SpeakerLayout { big, strip })
}

/// Split the screen into header, stage, optional roster and footer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Frame {
    pub header: Rect,
    pub stage: Rect,
    /// Separator column plus roster, when the terminal is wide enough.
    pub roster: Option<Rect>,
    pub footer: Rect,
}

pub fn frame(area: Rect, want_roster: bool) -> Frame {
    let header = Rect {
        height: 1.min(area.height),
        ..area
    };
    let footer = Rect {
        y: area.bottom().saturating_sub(1),
        height: 1.min(area.height),
        ..area
    };
    let body = Rect {
        y: area.y + 1,
        height: area.height.saturating_sub(2),
        ..area
    };
    if want_roster && area.width >= ROSTER_MIN_COLS {
        let stage_w = area.width - ROSTER_W - 1;
        Frame {
            header,
            stage: Rect {
                width: stage_w,
                ..body
            },
            roster: Some(Rect {
                x: body.x + stage_w,
                width: ROSTER_W + 1,
                ..body
            }),
            footer,
        }
    } else {
        Frame {
            header,
            stage: body,
            roster: None,
            footer,
        }
    }
}

/// The self view's widest: the smallest peer tile.
pub const SELF_W: u16 = MIN_TILE_W;
/// The self view's narrowest (4 video rows); a stage too small for it
/// shows no self view.
pub const SELF_MIN_W: u16 = 16;

/// Where our own camera goes: a picture-in-picture overlay on the stage,
/// drawn over whatever is there, so it never takes the stage from a peer
/// or a share. A quarter of the stage's width (at most [`SELF_W`]) and at
/// most half its height, at 16:9 with a caption row below. Bottom right,
/// then bottom left, top right and top left: the first corner that covers
/// none of `avoid` (the focused tile's caption ink), else bottom right.
/// `None` when the stage is too small for [`SELF_MIN_W`].
pub fn self_view(stage: Rect, avoid: &[Rect]) -> Option<Rect> {
    let inner_w = stage.width.saturating_sub(2 * MARGIN_X);
    let max_h = stage.height.saturating_sub(MARGIN_BOTTOM) / 2;
    let w = SELF_W
        .min(inner_w / 4)
        .min(max_width_for_rows(max_h.saturating_sub(1)));
    if w < SELF_MIN_W {
        return None;
    }
    let h = video_rows(w) + 1;
    let left = stage.x + MARGIN_X;
    let right = stage.right() - MARGIN_X - w;
    let top = stage.y;
    let bottom = stage.bottom() - MARGIN_BOTTOM - h;
    let corners = [(right, bottom), (left, bottom), (right, top), (left, top)].map(|(x, y)| Rect {
        x,
        y,
        width: w,
        height: h,
    });
    corners
        .iter()
        .find(|spot| !avoid.iter().any(|ink| ink.intersects(**spot)))
        .or(corners.first())
        .copied()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The self view is an overlay in the bottom-right corner of the
    /// stage, whatever the stage holds; it moves only off the focused
    /// tile's caption, and keeps 16:9 (a cell is half as wide as tall).
    #[test]
    fn the_self_view_is_a_corner_overlay() {
        let s = stage(150, 48, false);
        let spot = self_view(s, &[]).expect("room");
        assert_eq!(
            (spot.right(), spot.bottom()),
            (s.right() - MARGIN_X, s.bottom() - MARGIN_BOTTOM)
        );
        assert_eq!((spot.width, spot.height), (SELF_W, video_rows(SELF_W) + 1));
        // Ink of the focused caption in the bottom-right: bottom left.
        let flag = Rect::new(s.right() - 2 - 5, spot.bottom() - 1, 5, 1);
        let moved = self_view(s, &[flag]).expect("room");
        assert_eq!((moved.x, moved.bottom()), (s.x + MARGIN_X, spot.bottom()));
        // Name on the left too: top right.
        let name = Rect::new(s.x + 5, spot.bottom() - 1, 10, 1);
        let top = self_view(s, &[flag, name]).expect("room");
        assert_eq!((top.right(), top.y), (spot.right(), s.y));
        // Every corner covers it: bottom right after all.
        let row = Rect::new(s.x, s.y, s.width, s.height);
        assert_eq!(self_view(s, &[row]), Some(spot));
        // With the roster, in the stage, not the roster.
        let fr = frame(Rect::new(0, 0, 200, 50), true);
        let spot = self_view(fr.stage, &[]).expect("room");
        assert!(spot.right() <= fr.stage.right());
    }

    /// Small, and always 16:9: a quarter of the stage's width at most, half
    /// its height at most, never narrower than 16 columns. That makes the
    /// smallest terminal that shows it 68x13; below, it hides.
    #[test]
    fn the_self_view_shrinks_with_the_terminal_and_hides_below_68x13() {
        for (cols, rows) in [(68, 13), (80, 24), (120, 40), (150, 48), (300, 90)] {
            let s = stage(cols, rows, false);
            let spot = self_view(s, &[]).unwrap_or_else(|| panic!("{cols}x{rows} shows it"));
            assert!((SELF_MIN_W..=SELF_W).contains(&spot.width), "{cols}x{rows}");
            assert_eq!(
                spot.height,
                video_rows(spot.width) + 1,
                "16:9 at {cols}x{rows}"
            );
            assert!(spot.width <= (s.width - 2 * MARGIN_X) / 4, "{cols}x{rows}");
            assert!(
                spot.height <= (s.height - MARGIN_BOTTOM) / 2,
                "{cols}x{rows}"
            );
        }
        for (cols, rows) in [(67, 40), (120, 12), (20, 4)] {
            assert_eq!(
                self_view(stage(cols, rows, false), &[]),
                None,
                "{cols}x{rows}"
            );
        }
    }

    fn stage(cols: u16, rows: u16, roster: bool) -> Rect {
        frame(Rect::new(0, 0, cols, rows), roster).stage
    }

    fn size(g: Grid) -> (u16, u16) {
        (g.tile_w, g.video_h)
    }

    #[test]
    fn video_rows_and_inverse_agree() {
        for w in 1..400u16 {
            let h = video_rows(w);
            assert!(max_width_for_rows(h) >= w);
            assert_eq!(video_rows(max_width_for_rows(h)), h);
        }
        assert_eq!(video_rows(32), 9);
        assert_eq!(max_width_for_rows(20), 74);
    }

    #[test]
    fn sizes_80x24() {
        let s = stage(80, 24, true);
        assert_eq!(size(fit(1, s).unwrap()), (74, 20));
        // Rules give 35x9 (floor(35*9/32) = 9); the spec quoted 32x9.
        let g4 = fit(4, s).unwrap();
        assert_eq!((g4.cols, g4.rows, size(g4)), (2, 2, (35, 9)));
        let g9 = fit(9, s).unwrap();
        assert_eq!(g9.per_page, 4);
        assert_eq!(g9.pages(9), 3);
        assert_eq!(fit(12, s).unwrap().pages(12), 3);
    }

    #[test]
    fn sizes_120x40() {
        let s = stage(120, 40, true);
        assert_eq!(size(fit(1, s).unwrap()), (116, 32));
        let g4 = fit(4, s).unwrap();
        assert_eq!((g4.cols, size(g4)), (2, (57, 16)));
        let g9 = fit(9, s).unwrap();
        assert_eq!((g9.cols, g9.rows, size(g9)), (3, 3, (37, 10)));
        assert_eq!(g9.per_page, 9);
    }

    #[test]
    fn sizes_200x50_with_roster() {
        let s = stage(200, 50, true);
        assert_eq!(s.width, 169);
        let g9 = fit(9, s).unwrap();
        // Rules give 53x14; the spec quoted 49x13.
        assert_eq!((g9.cols, g9.rows, size(g9)), (3, 3, (53, 14)));
        let g12 = fit(12, s).unwrap();
        assert_eq!(g12.per_page, 12);
        assert!(g12.tile_w >= MIN_TILE_W);
    }

    #[test]
    fn list_fallback_thresholds() {
        assert!(fit(1, stage(36, 13, false)).is_some());
        assert!(fit(1, stage(35, 13, false)).is_none());
        assert!(fit(1, stage(36, 12, false)).is_none());
        assert!(fit(0, stage(200, 50, false)).is_none());
        assert!(fit(3, stage(0, 0, false)).is_none());
    }

    #[test]
    fn many_peers_page_without_blowing_up() {
        let g = fit(10_000, stage(120, 40, false)).unwrap();
        assert_eq!(g.per_page, 9);
        assert_eq!(g.pages(10_000), 1112);
    }

    #[test]
    fn placement_centres_and_stays_inside() {
        let s = stage(80, 24, false);
        let g = fit(1, s).unwrap();
        let r = place(&g, 1, s);
        assert_eq!(r, vec![Rect::new(3, 1, 74, 21)]);

        let g = fit(3, s).unwrap();
        let r = place(&g, 3, s);
        assert_eq!(r.len(), 3);
        // The lone tile on the last row is centred.
        assert_eq!(r[2].x, (80 - g.tile_w) / 2);
        for t in &r {
            assert!(t.right() <= s.right() - MARGIN_X);
            assert!(t.bottom() <= s.bottom());
        }
    }

    #[test]
    fn every_size_fits_inside_its_stage() {
        for cols in (20..=240).step_by(7) {
            for rows in (4..=80).step_by(5) {
                let s = stage(cols, rows, true);
                for n in [1usize, 2, 3, 4, 5, 7, 9, 12, 25] {
                    if let Some(g) = fit(n, s) {
                        assert!(g.tile_w >= MIN_TILE_W);
                        assert!(g.video_h >= MIN_TILE_H);
                        for t in place(&g, n.min(g.per_page), s) {
                            assert!(t.x >= s.x + MARGIN_X, "{cols}x{rows} n={n}");
                            assert!(t.right() <= s.right() - MARGIN_X, "{cols}x{rows} n={n}");
                            assert!(t.bottom() <= s.bottom(), "{cols}x{rows} n={n}");
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn speaker_layout_has_strip_when_room() {
        let s = stage(120, 40, false);
        let l = speaker(3, s).unwrap();
        assert_eq!(l.strip.len(), 3);
        assert!(l.big.width >= MIN_TILE_W);
        assert!(l.strip.iter().all(|t| t.y > l.big.bottom()));
        // 80x24 has exactly enough rows for a 35x9 big tile over a strip.
        let s = stage(80, 24, false);
        let l = speaker(5, s).unwrap();
        assert_eq!(l.strip.len(), 2);
        assert!(l.big.bottom() < l.strip[0].y);
        // No strip when alone with the speaker.
        assert!(speaker(0, s).unwrap().strip.is_empty());
    }

    #[test]
    fn frame_split() {
        let f = frame(Rect::new(0, 0, 200, 50), true);
        assert_eq!(f.stage, Rect::new(0, 1, 169, 48));
        assert_eq!(f.roster, Some(Rect::new(169, 1, 31, 48)));
        assert_eq!(f.footer, Rect::new(0, 49, 200, 1));
        assert!(frame(Rect::new(0, 0, 159, 50), true).roster.is_none());
    }
}
