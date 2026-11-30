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

//! Colour depth detection and the four semantic colours.
//!
//! Chrome uses the terminal's own foreground and background plus DIM. The
//! only colours are the accent (speaking dot, participant label markers),
//! red (mic off, errors), yellow (reconnecting, warnings) and the video
//! itself. With `NO_COLOR` or `--color never` the chrome falls back to bold,
//! dim, italic and reverse; video still renders at whatever depth the
//! terminal supports.

use ratatui::style::{Color, Modifier, Style};

use super::ColorMode;

/// How many colours the terminal can show for video.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Depth {
    TrueColor,
    Ansi256,
    /// 16-colour terminals get a four-step grey ramp.
    Ansi16,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Theme {
    pub depth: Depth,
    /// False under `NO_COLOR` / `--color never`.
    pub chrome_color: bool,
}

/// Accent `#1E6EF4`.
const ACCENT_RGB: (u8, u8, u8) = (0x1E, 0x6E, 0xF4);
/// The same accent in the xterm-256 cube.
const ACCENT_256: u8 = 27;

impl Theme {
    /// Resolve `mode` against the environment. `env` is injected so tests do
    /// not depend on the machine they run on.
    pub fn detect(mode: ColorMode, env: impl Fn(&str) -> Option<String>) -> Self {
        let set = |k: &str| env(k).filter(|v| !v.is_empty());
        // Over SSH, auto stops at 256 colours: a truecolor cell costs about
        // twice the escape bytes (`38;2;r;g;b` against `38;5;n`), and those
        // bytes are what the link runs out of. `--color truecolor` still
        // gets truecolor.
        let ssh = set("SSH_CONNECTION").is_some();
        let auto_depth = || {
            let colorterm = set("COLORTERM").unwrap_or_default().to_ascii_lowercase();
            if colorterm == "truecolor" || colorterm == "24bit" {
                if ssh {
                    Depth::Ansi256
                } else {
                    Depth::TrueColor
                }
            } else if set("TERM").is_some_and(|t| t.contains("256")) {
                Depth::Ansi256
            } else {
                Depth::Ansi16
            }
        };
        match mode {
            ColorMode::Auto => Theme {
                depth: auto_depth(),
                chrome_color: set("NO_COLOR").is_none(),
            },
            ColorMode::TrueColor => Theme {
                depth: Depth::TrueColor,
                chrome_color: true,
            },
            ColorMode::Ansi256 => Theme {
                depth: Depth::Ansi256,
                chrome_color: true,
            },
            ColorMode::Never => Theme {
                depth: auto_depth(),
                chrome_color: false,
            },
        }
    }

    /// Plain chrome: terminal default colours.
    pub fn plain(&self) -> Style {
        Style::new()
    }

    pub fn dim(&self) -> Style {
        Style::new().add_modifier(Modifier::DIM)
    }

    pub fn bold(&self) -> Style {
        Style::new().add_modifier(Modifier::BOLD)
    }

    /// Speaking dot.
    pub fn accent(&self) -> Style {
        if !self.chrome_color {
            return self.bold();
        }
        let color = match self.depth {
            Depth::TrueColor => Color::Rgb(ACCENT_RGB.0, ACCENT_RGB.1, ACCENT_RGB.2),
            Depth::Ansi256 => Color::Indexed(ACCENT_256),
            Depth::Ansi16 => Color::Blue,
        };
        Style::new().fg(color)
    }

    /// A participant label's marker (`[you, other device]`, a user id): text
    /// the screen wrote, not the peer. Accent coloured; without colour,
    /// underlined and italic (many terminals draw no italic, nearly all
    /// draw an underline). The brackets carry the distinction either way,
    /// since names cannot contain any bracket.
    pub fn marker(&self) -> Style {
        if self.chrome_color {
            self.accent()
        } else {
            Style::new().add_modifier(Modifier::UNDERLINED | Modifier::ITALIC)
        }
    }

    /// Mic off, errors.
    pub fn red(&self) -> Style {
        if self.chrome_color {
            Style::new().fg(Color::Red)
        } else {
            Style::new().add_modifier(Modifier::REVERSED)
        }
    }

    /// Reconnecting, warnings.
    pub fn yellow(&self) -> Style {
        if self.chrome_color {
            Style::new().fg(Color::Yellow)
        } else {
            self.bold()
        }
    }

    /// Colour for one video pixel.
    pub fn video(&self, r: u8, g: u8, b: u8) -> Color {
        match self.depth {
            Depth::TrueColor => Color::Rgb(quantize(r), quantize(g), quantize(b)),
            Depth::Ansi256 => Color::Indexed(rgb_to_256(r, g, b)),
            Depth::Ansi16 => grey16(r, g, b),
        }
    }
}

/// Drop the two low bits so near-identical pixels produce identical cells
/// and ratatui's diff skips them.
pub fn quantize(v: u8) -> u8 {
    v & 0xFC
}

/// Levels of the xterm 6x6x6 cube.
const CUBE: [u8; 6] = [0, 95, 135, 175, 215, 255];

fn cube_index(v: u8) -> u8 {
    match v {
        0..=47 => 0,
        48..=114 => 1,
        _ => (v - 35) / 40,
    }
}

fn dist2(a: (u8, u8, u8), b: (u8, u8, u8)) -> u32 {
    let d = |x: u8, y: u8| {
        let d = x as i32 - y as i32;
        (d * d) as u32
    };
    d(a.0, b.0) + d(a.1, b.1) + d(a.2, b.2)
}

/// Nearest xterm-256 colour, from the cube (16..=231) or the grey ramp
/// (232..=255).
pub fn rgb_to_256(r: u8, g: u8, b: u8) -> u8 {
    let (ri, gi, bi) = (cube_index(r), cube_index(g), cube_index(b));
    let cube = (CUBE[ri as usize], CUBE[gi as usize], CUBE[bi as usize]);
    let cube_idx = 16 + 36 * ri + 6 * gi + bi;

    let avg = ((r as u32 + g as u32 + b as u32) / 3) as u8;
    let grey_i = if avg < 8 { 0 } else { ((avg - 8) / 10).min(23) };
    let grey_v = 8 + 10 * grey_i;
    let grey_idx = 232 + grey_i;

    if dist2((r, g, b), (grey_v, grey_v, grey_v)) < dist2((r, g, b), cube) {
        grey_idx
    } else {
        cube_idx
    }
}

/// Four-step grey ramp for 16-colour terminals.
pub fn grey16(r: u8, g: u8, b: u8) -> Color {
    let luma = (299 * r as u32 + 587 * g as u32 + 114 * b as u32) / 1000;
    match luma {
        0..=63 => Color::Black,
        64..=127 => Color::DarkGray,
        128..=191 => Color::Gray,
        _ => Color::White,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn env(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        move |k| map.get(k).cloned()
    }

    #[test]
    fn auto_stops_at_256_colours_over_ssh_unless_asked() {
        let over_ssh = [
            ("COLORTERM", "truecolor"),
            ("SSH_CONNECTION", "10.0.0.2 51000 10.0.0.1 22"),
        ];
        let t = Theme::detect(ColorMode::Auto, env(&over_ssh));
        assert_eq!(t.depth, Depth::Ansi256);
        let t = Theme::detect(ColorMode::TrueColor, env(&over_ssh));
        assert_eq!(t.depth, Depth::TrueColor);
        // A 16-colour terminal is not raised.
        let t = Theme::detect(ColorMode::Auto, env(&[over_ssh[1], ("TERM", "linux")]));
        assert_eq!(t.depth, Depth::Ansi16);
    }

    #[test]
    fn detects_truecolor_from_colorterm() {
        let t = Theme::detect(ColorMode::Auto, env(&[("COLORTERM", "truecolor")]));
        assert_eq!(t.depth, Depth::TrueColor);
        let t = Theme::detect(ColorMode::Auto, env(&[("COLORTERM", "24bit")]));
        assert_eq!(t.depth, Depth::TrueColor);
        assert!(t.chrome_color);
    }

    #[test]
    fn falls_back_to_256_then_16() {
        let t = Theme::detect(ColorMode::Auto, env(&[("TERM", "xterm-256color")]));
        assert_eq!(t.depth, Depth::Ansi256);
        let t = Theme::detect(ColorMode::Auto, env(&[("TERM", "linux")]));
        assert_eq!(t.depth, Depth::Ansi16);
        let t = Theme::detect(ColorMode::Auto, env(&[]));
        assert_eq!(t.depth, Depth::Ansi16);
    }

    #[test]
    fn no_color_turns_chrome_off_but_keeps_video_depth() {
        let t = Theme::detect(
            ColorMode::Auto,
            env(&[("NO_COLOR", "1"), ("COLORTERM", "truecolor")]),
        );
        assert!(!t.chrome_color);
        assert_eq!(t.depth, Depth::TrueColor);
        // Empty NO_COLOR does not count, per no-color.org.
        let t = Theme::detect(ColorMode::Auto, env(&[("NO_COLOR", "")]));
        assert!(t.chrome_color);
        let t = Theme::detect(ColorMode::Never, env(&[("TERM", "xterm-256color")]));
        assert!(!t.chrome_color);
        assert_eq!(t.depth, Depth::Ansi256);
        assert_eq!(t.red(), Style::new().add_modifier(Modifier::REVERSED));
    }

    #[test]
    fn explicit_modes_override_env() {
        let t = Theme::detect(ColorMode::TrueColor, env(&[("NO_COLOR", "1")]));
        assert_eq!(t.depth, Depth::TrueColor);
        assert!(t.chrome_color);
        let t = Theme::detect(ColorMode::Ansi256, env(&[("COLORTERM", "truecolor")]));
        assert_eq!(t.depth, Depth::Ansi256);
    }

    #[test]
    fn accent_per_depth() {
        let mk = |depth| Theme {
            depth,
            chrome_color: true,
        };
        assert_eq!(
            mk(Depth::TrueColor).accent().fg,
            Some(Color::Rgb(0x1E, 0x6E, 0xF4))
        );
        assert_eq!(mk(Depth::Ansi256).accent().fg, Some(Color::Indexed(27)));
        assert_eq!(mk(Depth::Ansi16).accent().fg, Some(Color::Blue));
    }

    #[test]
    fn markers_differ_from_names_with_and_without_colour() {
        let colour = Theme {
            depth: Depth::Ansi256,
            chrome_color: true,
        };
        assert_eq!(colour.marker(), colour.accent());
        assert_ne!(colour.marker(), colour.plain());
        let never = Theme {
            chrome_color: false,
            ..colour
        };
        // Underlined, so it differs on a terminal that draws no italic.
        assert!(never.marker().add_modifier.contains(Modifier::UNDERLINED));
        assert!(never.marker().add_modifier.contains(Modifier::ITALIC));
        assert_eq!(never.marker().fg, None, "no colour under --color never");
        assert_ne!(never.marker(), never.plain());
        assert_ne!(never.marker(), never.bold());
        assert_ne!(never.marker(), never.dim());
    }

    #[test]
    fn rgb_to_256_hits_known_entries() {
        assert_eq!(rgb_to_256(0, 0, 0), 16);
        assert_eq!(rgb_to_256(255, 255, 255), 231);
        assert_eq!(rgb_to_256(255, 0, 0), 196);
        assert_eq!(rgb_to_256(0, 255, 0), 46);
        assert_eq!(rgb_to_256(0, 0, 255), 21);
        assert_eq!(rgb_to_256(0x1E, 0x6E, 0xF4), 27);
        // Mid grey lands on the grey ramp, not the cube.
        assert_eq!(rgb_to_256(128, 128, 128), 244);
    }

    #[test]
    fn quantize_drops_low_bits() {
        assert_eq!(quantize(0xFF), 0xFC);
        assert_eq!(quantize(0x03), 0x00);
        assert_eq!(quantize(0x80), 0x80);
    }

    #[test]
    fn grey_ramp_has_four_steps() {
        assert_eq!(grey16(0, 0, 0), Color::Black);
        assert_eq!(grey16(100, 100, 100), Color::DarkGray);
        assert_eq!(grey16(160, 160, 160), Color::Gray);
        assert_eq!(grey16(255, 255, 255), Color::White);
    }
}
