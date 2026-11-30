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

//! One-row peer label: `›● name [marker] ... flag`.
//!
//! Column 0 holds the selection marker, column 1 the speaking dot, the label
//! starts at column 3 and the flag is right aligned. The label's name is drawn
//! in the name style and its [`Marker`](super::label::Marker) after it, in
//! brackets and [`Theme::marker`]. When space runs out a caption drops the
//! flag first, then truncates the name, then the name goes, and the marker is
//! shortened last ([`label::fit`]). List rows set `keep_flag`, because there
//! the flag is the content.

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Modifier;
use ratatui::widgets::Widget;

use super::color::Theme;
use super::label::{self, Label};
use super::text;

/// Symbols that change under `--ascii`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Glyphs {
    pub selected: &'static str,
    pub dot: &'static str,
    pub ellipsis: &'static str,
    pub spinner: &'static [&'static str],
}

impl Glyphs {
    pub const UNICODE: Glyphs = Glyphs {
        selected: "›",
        dot: "●",
        ellipsis: "…",
        spinner: &["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"],
    };
    pub const ASCII: Glyphs = Glyphs {
        selected: ">",
        dot: "*",
        ellipsis: "~",
        spinner: &["|", "/", "-", "\\"],
    };

    pub fn new(ascii: bool) -> Self {
        if ascii {
            Self::ASCII
        } else {
            Self::UNICODE
        }
    }
}

pub struct Caption<'a> {
    /// Name (already sanitized) and marker.
    pub label: &'a Label,
    pub selected: bool,
    pub speaking: bool,
    pub flag: Option<&'a str>,
    /// Truncate the name before dropping the flag (list rows).
    pub keep_flag: bool,
    /// Stale peer: everything dim.
    pub stale: bool,
    pub theme: &'a Theme,
    pub glyphs: &'a Glyphs,
}

/// Column the name starts at.
const NAME_COL: u16 = 3;

impl Widget for Caption<'_> {
    fn render(self, area: Rect, buf: &mut Buffer) {
        if area.width == 0 || area.height == 0 {
            return;
        }
        let y = area.y;
        let base = if self.stale {
            self.theme.dim()
        } else {
            self.theme.plain()
        };
        if self.selected {
            buf.set_stringn(area.x, y, self.glyphs.selected, 1, base);
        }
        if self.speaking && area.width > 1 {
            let dot = if self.stale {
                base
            } else {
                self.theme.accent()
            };
            buf.set_stringn(area.x + 1, y, self.glyphs.dot, 1, dot);
        }
        if area.width <= NAME_COL {
            return;
        }
        let room = (area.width - NAME_COL) as usize;
        let ellipsis = self.glyphs.ellipsis;
        let label_w = label::full_width(self.label, ellipsis);
        let label_min = label::min_width(self.label, ellipsis);
        let flag = self.flag.map(|f| (f, text::width(f)));

        let (show_flag, label_budget) = match flag {
            Some((_, fw)) if label_w + 1 + fw <= room => (true, room - 1 - fw),
            Some((_, fw)) if self.keep_flag && room >= fw + 1 + label_min => (true, room - 1 - fw),
            _ => (false, room),
        };
        let fitted = label::fit(self.label, label_budget, ellipsis);
        let name_style = if self.speaking && !self.stale {
            base.add_modifier(Modifier::BOLD)
        } else {
            base
        };
        let x = area.x + NAME_COL;
        buf.set_stringn(x, y, &fitted.name, fitted.name_w, name_style);
        if let Some((marker, mw)) = &fitted.marker {
            let gap = if fitted.name_w > 0 { 1 } else { 0 };
            let style = if self.stale {
                self.theme.marker().add_modifier(Modifier::DIM)
            } else {
                self.theme.marker()
            };
            buf.set_stringn(x + (fitted.name_w + gap) as u16, y, marker, *mw, style);
        }

        if let (true, Some((f, fw))) = (show_flag, flag) {
            let x = area.right() - fw as u16;
            buf.set_stringn(x, y, f, fw, self.theme.dim());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::call::tui::color::Depth;
    use crate::call::tui::label::Marker;

    const THEME: Theme = Theme {
        depth: Depth::TrueColor,
        chrome_color: true,
    };

    fn render(width: u16, caption: Caption<'_>) -> String {
        let area = Rect::new(0, 0, width, 1);
        let mut buf = Buffer::empty(area);
        caption.render(area, &mut buf);
        let mut out = String::new();
        let mut skip = 0;
        for cell in buf.content() {
            if skip > 0 {
                skip -= 1;
                continue;
            }
            out.push_str(cell.symbol());
            skip = text::width(cell.symbol()).saturating_sub(1);
        }
        out
    }

    fn cap<'a>(label: &'a Label, flag: Option<&'a str>) -> Caption<'a> {
        Caption {
            label,
            selected: true,
            speaking: true,
            flag,
            keep_flag: false,
            stale: false,
            theme: &THEME,
            glyphs: &Glyphs::UNICODE,
        }
    }

    #[test]
    fn full_caption() {
        assert_eq!(
            render(32, cap(&Label::named("Priya Raman"), Some("muted"))),
            "›● Priya Raman             muted"
        );
    }

    #[test]
    fn flag_goes_before_name_is_cut() {
        // 3 + 11 + 1 + 5 = 20 > 19: flag goes, name still fits.
        assert_eq!(
            render(19, cap(&Label::named("Priya Raman"), Some("muted"))),
            "›● Priya Raman     "
        );
        // Narrower still: name truncates with an ellipsis.
        assert_eq!(
            render(10, cap(&Label::named("Priya Raman"), Some("muted"))),
            "›● Priya… "
        );
    }

    #[test]
    fn wide_names_truncate_on_grapheme_boundaries() {
        assert_eq!(render(8, cap(&Label::named("佐藤 花子"), None)), "›● 佐藤…");
        assert_eq!(render(7, cap(&Label::named("佐藤 花子"), None)), "›● 佐… ");
    }

    #[test]
    fn list_rows_keep_the_flag() {
        let label = Label::named("Omar Haddad the very long name");
        let empty = Label::default();
        let caption = Caption {
            label: &label,
            selected: false,
            speaking: false,
            flag: Some("cam off"),
            keep_flag: true,
            ..cap(&empty, None)
        };
        assert_eq!(render(24, caption), "   Omar Haddad…  cam off");
    }

    fn own_device() -> Label {
        Label {
            name: "Dario Lencina".into(),
            marker: Some(Marker::OwnOtherDevice),
            host: false,
        }
    }

    /// The marker is reserved and the name truncated instead.
    #[test]
    fn the_name_is_truncated_before_the_marker() {
        let label = own_device();
        assert_eq!(
            render(36, cap(&label, None)),
            "›● Dario Lencina [you, other device]"
        );
        assert_eq!(
            render(28, cap(&label, None)),
            "›● Dari… [you, other device]"
        );
        // No room for a letter next to it: the marker alone.
        assert_eq!(render(24, cap(&label, None)), "›● [you, other device]  ");
        // Narrower: the marker shortens, the name never comes back.
        assert_eq!(render(12, cap(&label, None)), "›● [you, o…]");
        assert_eq!(render(6, cap(&label, None)), "›● […]");
        assert_eq!(render(5, cap(&label, None)), "›●   ");
        // ASCII mode keeps the brackets and uses its own ellipsis.
        let ascii = Caption {
            glyphs: &Glyphs::ASCII,
            ..cap(&label, None)
        };
        assert_eq!(render(12, ascii), ">* [you, o~]");
    }

    #[test]
    fn a_list_row_keeps_flag_and_marker() {
        let label = own_device();
        let caption = Caption {
            keep_flag: true,
            ..cap(&label, Some("muted"))
        };
        assert_eq!(render(32, caption), "›● Da… [you, other device] muted");
    }

    /// A list row drops its flag before it shortens a user id,
    /// and two lookalike ids never draw the same marker.
    #[test]
    fn a_list_row_drops_the_flag_before_a_user_id_shrinks() {
        let peers = [
            label::PeerName {
                user_id: Some("alice@corp.example"),
                name: "Alice",
            },
            label::PeerName {
                user_id: Some("aIice@corp.example"),
                name: "Alice",
            },
        ];
        let labels = label::label_peers(&peers, None, None);
        let row = |label: &Label, width: u16| {
            render(
                width,
                Caption {
                    keep_flag: true,
                    ..cap(label, Some("muted"))
                },
            )
        };
        // 3 + [alice@corp.example #abcd] (26) + 1 + muted (5) = 35.
        let wide = row(&labels[0], 35);
        assert!(
            wide.ends_with("muted") && wide.contains("alice@corp.example #"),
            "{wide}"
        );
        // One column less: the flag goes, the marker stays whole.
        let narrow = row(&labels[0], 34);
        assert!(!narrow.contains("muted"), "{narrow}");
        assert!(narrow.contains("[alice@corp.example #"), "{narrow}");
        // The roster's width: still two different markers.
        assert_ne!(row(&labels[0], 23), row(&labels[1], 23));
    }

    /// The marker is its own span in its own style, in colour
    /// and without.
    #[test]
    fn the_marker_is_drawn_in_its_own_style() {
        let label = Label {
            name: "Ana".into(),
            marker: Some(Marker::Unverified),
            host: false,
        };
        for theme in [
            THEME,
            Theme {
                chrome_color: false,
                ..THEME
            },
        ] {
            let area = Rect::new(0, 0, 40, 1);
            let mut buf = Buffer::empty(area);
            Caption {
                speaking: false,
                theme: &theme,
                ..cap(&label, None)
            }
            .render(area, &mut buf);
            let name_style = buf[(3, 0)].style();
            let marker_style = buf[(7, 0)].style();
            assert_eq!(buf[(7, 0)].symbol(), "[");
            assert_eq!(name_style.add_modifier, Modifier::empty());
            assert_eq!(name_style.fg, Some(ratatui::style::Color::Reset));
            if theme.chrome_color {
                assert_eq!(marker_style.fg, theme.marker().fg);
            }
            assert_eq!(marker_style.add_modifier, theme.marker().add_modifier);
            assert_ne!(name_style, marker_style);
        }
    }
}
