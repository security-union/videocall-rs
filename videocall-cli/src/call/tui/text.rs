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

//! Text that came from the network: sanitize, measure, truncate.
//!
//! `display_name`, `user_id`, `meeting_id` and `notice` are attacker
//! controlled. Before anything is measured or drawn it goes through
//! [`sanitize`], which removes every control character and terminal escape
//! sequence, so a name can never move the cursor, change colours, retitle the
//! window or reorder text. Widths are measured per grapheme with
//! `unicode-width`, the same rule ratatui uses when it writes cells, so what we
//! measure is what lands on screen.

use unicode_normalization::UnicodeNormalization;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

/// Longest display name we keep, in graphemes. Captions truncate further.
pub const MAX_NAME_GRAPHEMES: usize = 64;
/// Longest notice we keep, in graphemes.
pub const MAX_NOTICE_GRAPHEMES: usize = 200;
/// Code points kept per grapheme. Stops "zalgo" stacks of combining marks
/// from bleeding into the rows above and below on some terminals.
const MAX_CHARS_PER_GRAPHEME: usize = 8;

/// State of the escape-sequence stripper.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Scan {
    /// Plain text.
    Text,
    /// Saw ESC, waiting for the byte that says what kind of sequence it is.
    Start,
    /// ESC followed by intermediates (0x20..=0x2F); ends at the final byte.
    Intermediate,
    /// Control Sequence Introducer: parameters until a final byte.
    Csi,
    /// OSC, DCS, SOS, PM or APC: a string terminated by BEL or ST.
    Str,
    /// Inside a string, saw ESC: `\` ends it (ST).
    StrEsc,
}

/// Unicode `Default_Ignorable_Code_Point`, copied from
/// DerivedCoreProperties.txt (Unicode 18, the table `unicode-security`
/// carries but does not export). These render as nothing: joiners,
/// variation selectors, bidi controls, fillers, tag characters.
const DEFAULT_IGNORABLE: &[(char, char)] = &[
    ('\u{00AD}', '\u{00AD}'),
    ('\u{034F}', '\u{034F}'),
    ('\u{061C}', '\u{061C}'),
    ('\u{115F}', '\u{1160}'),
    ('\u{17B4}', '\u{17B5}'),
    ('\u{180B}', '\u{180F}'),
    ('\u{200B}', '\u{200F}'),
    ('\u{202A}', '\u{202E}'),
    ('\u{2060}', '\u{206F}'),
    ('\u{3164}', '\u{3164}'),
    ('\u{FE00}', '\u{FE0F}'),
    ('\u{FEFF}', '\u{FEFF}'),
    ('\u{FFA0}', '\u{FFA0}'),
    ('\u{FFF0}', '\u{FFF8}'),
    ('\u{1BCA0}', '\u{1BCA3}'),
    ('\u{1D173}', '\u{1D17A}'),
    ('\u{E0000}', '\u{E0FFF}'),
];

/// Characters that are invisible, reorder text or have no agreed glyph, and
/// so can be used to spoof: every `Default_Ignorable_Code_Point`, and the
/// general categories Cf (format: bidi controls, Arabic/Syriac number
/// signs, Egyptian hieroglyph format controls...), Co (private use: each
/// terminal font draws something different) and Cn (unassigned in the
/// `unicode-properties` tables; a character newer than them is dropped
/// too, which is why `Cargo.toml` pins the `unicode-properties` release
/// on the same Unicode version as `unicode-width` and `unicode-security`,
/// 18). U+2800 BRAILLE PATTERN BLANK is a visible-category character that
/// draws as an empty cell, so it is listed by hand.
///
/// Emoji: ZWJ (U+200D) and VS16 (U+FE0F) are default ignorable, so they go.
/// `👨‍👩‍👧` becomes `👨👩👧` and `❤️` becomes `❤` (text presentation). That is
/// deliberate: terminals disagree on how wide a joined sequence is, so
/// keeping them breaks the "what we measure is what lands on screen" rule,
/// and a joiner is exactly what a spoofer hides between letters. Single
/// emoji and skin-tone modifiers are not affected; a keycap keeps its
/// combining keycap mark (U+20E3) and loses its emoji presentation
/// selector, so `1️⃣` becomes `1⃣`.
///
/// ZWNJ (U+200C) is default ignorable too, so it goes, and that changes
/// how some scripts join: in Persian `می‌خواهم` the prefix `می` loses the
/// break the ZWNJ asked for and joins the next letter, and some Indic
/// conjuncts form where the writer asked for none. The name stays readable,
/// just joined differently; we take that over letting an invisible
/// character sit between letters.
fn is_format_or_invisible(c: char) -> bool {
    use unicode_properties::{GeneralCategory, UnicodeGeneralCategory};
    if c == '\u{2800}'
        || DEFAULT_IGNORABLE
            .binary_search_by(|&(lo, hi)| {
                if hi < c {
                    std::cmp::Ordering::Less
                } else if lo > c {
                    std::cmp::Ordering::Greater
                } else {
                    std::cmp::Ordering::Equal
                }
            })
            .is_ok()
    {
        return true;
    }
    matches!(
        c.general_category(),
        GeneralCategory::Format | GeneralCategory::PrivateUse | GeneralCategory::Unassigned
    )
}

fn is_control(c: char) -> bool {
    let cp = c as u32;
    cp < 0x20 || cp == 0x7F || (0x80..=0x9F).contains(&cp)
}

/// Strip control characters, escape sequences and invisible characters,
/// fold every kind of whitespace into one ASCII space, normalise to NFC,
/// drop graphemes that draw nothing, trim, and cap the result at
/// `max_graphemes`.
pub fn sanitize(input: &str, max_graphemes: usize) -> String {
    let mut plain = String::with_capacity(input.len().min(1024));
    let mut state = Scan::Text;
    let mut pending_space = false;
    for c in input.chars() {
        let cp = c as u32;
        match state {
            Scan::Text => {}
            Scan::Start => {
                state = match c {
                    '[' => Scan::Csi,
                    ']' | 'P' | 'X' | '^' | '_' => Scan::Str,
                    '\u{20}'..='\u{2F}' => Scan::Intermediate,
                    // Any other byte is the final byte of a two-byte escape.
                    _ => Scan::Text,
                };
                continue;
            }
            Scan::Intermediate => {
                if !(0x20..=0x2F).contains(&cp) {
                    state = Scan::Text;
                }
                continue;
            }
            Scan::Csi => {
                if (0x20..=0x3F).contains(&cp) {
                    continue;
                }
                state = Scan::Text;
                if (0x40..=0x7E).contains(&cp) {
                    continue;
                }
                // Malformed sequence: the terminal aborts it here; so do we,
                // and the character is handled as text below.
            }
            Scan::Str => {
                match cp {
                    0x07 | 0x9C => state = Scan::Text,
                    0x1B => state = Scan::StrEsc,
                    _ => {}
                }
                continue;
            }
            Scan::StrEsc => {
                state = if c == '\\' { Scan::Text } else { Scan::Str };
                continue;
            }
        }

        match cp {
            0x1B => state = Scan::Start,
            0x9B => state = Scan::Csi,
            0x90 | 0x98 | 0x9D | 0x9E | 0x9F => state = Scan::Str,
            _ if c.is_whitespace() => pending_space = !plain.is_empty(),
            _ if is_control(c) || is_format_or_invisible(c) => {}
            _ => {
                if pending_space {
                    plain.push(' ');
                    pending_space = false;
                }
                plain.push(c);
            }
        }
    }

    // NFC so one name has one spelling (`e` + U+0301 and `é` are the same
    // name, and measure the same).
    let plain: String = plain.nfc().collect();
    let mut out = String::with_capacity(plain.len());
    // A zero-width grapheme is a combining mark with no base (it would draw
    // onto whatever sits to its left) or something else that draws nothing.
    let graphemes = plain
        .graphemes(true)
        .filter(|g| UnicodeWidthStr::width(*g) != 0);
    for g in graphemes.take(max_graphemes) {
        if g.chars().count() > MAX_CHARS_PER_GRAPHEME {
            out.extend(g.chars().take(MAX_CHARS_PER_GRAPHEME));
        } else {
            out.push_str(g);
        }
    }
    let trimmed_len = out.trim_end().len();
    out.truncate(trimmed_len);
    out
}

/// Display width in terminal columns.
pub fn width(s: &str) -> usize {
    s.graphemes(true).map(UnicodeWidthStr::width).sum()
}

/// Cut `s` to at most `max` columns on a grapheme boundary, ending with
/// `ellipsis` when anything was removed. Returns the text and its width.
pub fn truncate(s: &str, max: usize, ellipsis: &str) -> (String, usize) {
    let full = width(s);
    if full <= max {
        return (s.to_owned(), full);
    }
    let ell_w = width(ellipsis);
    let (budget, ell) = if max > ell_w {
        (max - ell_w, ellipsis)
    } else {
        (max, "")
    };
    let mut out = String::new();
    let mut used = 0;
    for g in s.graphemes(true) {
        let w = UnicodeWidthStr::width(g);
        if used + w > budget {
            break;
        }
        out.push_str(g);
        used += w;
    }
    let trimmed_len = out.trim_end().len();
    if trimmed_len != out.len() {
        used -= out.len() - trimmed_len;
        out.truncate(trimmed_len);
    }
    out.push_str(ell);
    (out, used + width(ell))
}

/// First grapheme of each of the first two words, uppercased where the
/// script has case. `name` must already be sanitized. Empty names give "?".
pub fn initials(name: &str) -> String {
    let mut out = String::new();
    for word in name.split(' ').filter(|w| !w.is_empty()).take(2) {
        if let Some(g) = word.graphemes(true).next() {
            let upper = g.to_uppercase();
            // Some letters uppercase to several ("ß" -> "SS"); keep those as
            // they are so an initial stays one letter.
            if upper.chars().count() == g.chars().count() {
                out.push_str(&upper);
            } else {
                out.push_str(g);
            }
        }
    }
    if out.is_empty() {
        out.push('?');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blank_lookalikes_and_orphan_marks_are_dropped() {
        // U+2800 BRAILLE PATTERN BLANK draws as an empty cell.
        assert_eq!(sanitize("\u{2800}\u{2800}", 64), "");
        assert_eq!(sanitize("A\u{2800}B", 64), "AB");
        // A combining mark with no base would stack onto whatever is drawn
        // to its left (a border, the previous caption).
        assert_eq!(sanitize("\u{0301}\u{0301}Bob", 64), "Bob");
        assert_eq!(sanitize(" \u{0301}Bob", 64), "Bob");
        // Marks on a base stay, composed to NFC.
        assert_eq!(sanitize("Jose\u{0301}", 64), "Jos\u{e9}");
    }

    #[test]
    fn every_default_ignorable_and_format_character_is_dropped() {
        for c in [
            '\u{FE00}',  // variation selector 1
            '\u{FE0F}',  // VS16
            '\u{E0100}', // variation selector 17
            '\u{E01EF}', // variation selector 256
            '\u{1BCA0}', // shorthand format letter overlap
            '\u{1BCA3}',
            '\u{13430}', // Egyptian hieroglyph format controls
            '\u{1343F}',
            '\u{0600}', // Arabic number sign
            '\u{0605}',
            '\u{06DD}',  // Arabic end of ayah
            '\u{070F}',  // Syriac abbreviation mark
            '\u{08E2}',  // Arabic disputed end of ayah
            '\u{110BD}', // Kaithi number sign
            '\u{110CD}',
            '\u{E000}',   // private use
            '\u{F8FF}',   // private use (the Apple logo in some fonts)
            '\u{F0000}',  // supplementary private use A
            '\u{10FFFD}', // supplementary private use B
            '\u{E0FFF}',  // unassigned but default ignorable
            '\u{0378}',   // unassigned
            '\u{200C}',   // ZWNJ: see the joining trade-off on is_format_or_invisible
        ] {
            let name = format!("Al{c}ice");
            assert_eq!(clean(&name), "Alice", "U+{:04X} survived", c as u32);
        }
    }

    #[test]
    fn zero_width_graphemes_are_dropped_anywhere() {
        // A lone Hangul medial vowel is its own grapheme and zero columns
        // wide: it would draw onto the letter before it.
        assert_eq!(clean("A\u{1161}B"), "AB");
        assert_eq!(clean("A\u{1161}\u{1161}"), "A");
        // A complete Hangul syllable written as jamo stays (and composes).
        assert_eq!(clean("\u{1100}\u{1161}"), "\u{AC00}");
    }

    /// Log lines quote network text with `{:?}` (driver/api.rs) or log it
    /// after [`sanitize`] (call/view.rs). Debug quoting must escape what
    /// sanitize strips, or a log viewer could be driven by a peer.
    #[test]
    fn debug_quoting_escapes_controls_and_format_characters() {
        let hostile = "\x1b]0;t\x07\x1b[2J\u{202e}\u{200d}\u{9b}x";
        let quoted = format!("{hostile:?}");
        assert!(
            !quoted
                .chars()
                .any(|c| c.is_control() || is_format_or_invisible(c)),
            "{quoted}"
        );
    }

    #[test]
    fn names_are_nfc() {
        assert_eq!(clean("Jose\u{0301}"), clean("Jos\u{e9}"));
        assert_eq!(clean("A\u{030A}ngstr\u{f6}m"), "\u{c5}ngstr\u{f6}m");
    }

    /// The documented emoji trade-off: plain emoji stay, joiners and VS16
    /// go, so the cell count is what unicode-width says.
    #[test]
    fn emoji_lose_joiners_and_vs16_but_plain_emoji_stay() {
        assert_eq!(clean("🦀"), "🦀");
        assert_eq!(clean("👍🏽 ok"), "👍🏽 ok", "skin tone modifiers stay");
        assert_eq!(clean("👨\u{200D}👩\u{200D}👧"), "👨👩👧");
        assert_eq!(clean("\u{2764}\u{FE0F}"), "\u{2764}");
        assert_eq!(
            clean("1\u{FE0F}\u{20E3}"),
            "1\u{20E3}",
            "keycap mark stays, emoji presentation selector goes"
        );
        // Subdivision flags are tag sequences: only the base flag survives.
        assert_eq!(
            clean("🏴\u{E0067}\u{E0062}\u{E0065}\u{E006E}\u{E0067}\u{E007F}"),
            "🏴"
        );
    }

    fn clean(s: &str) -> String {
        sanitize(s, MAX_NAME_GRAPHEMES)
    }

    /// The general category table is on the same Unicode
    /// version as the width table, so a Unicode 18 emoji is not dropped as
    /// unassigned. U+1FA8B is new in Unicode 18 (unassigned in
    /// `unicode-properties` 0.1.4, which carries Unicode 17).
    #[test]
    fn a_unicode_18_emoji_survives() {
        use unicode_properties::{GeneralCategory, UnicodeGeneralCategory};
        let emoji = '\u{1FA8B}';
        assert_ne!(emoji.general_category(), GeneralCategory::Unassigned);
        assert_eq!(clean(&format!("Ana {emoji}")), format!("Ana {emoji}"));
        assert_eq!(width(&emoji.to_string()), 2);
    }

    #[test]
    fn plain_names_pass_through() {
        assert_eq!(clean("Alice Chen"), "Alice Chen");
        assert_eq!(clean("佐藤 花子"), "佐藤 花子");
        assert_eq!(clean("José Ñúñez"), "José Ñúñez");
        assert_eq!(clean("🦀 Ferris"), "🦀 Ferris");
    }

    #[test]
    fn csi_sequences_are_removed_whole() {
        assert_eq!(clean("\x1b[31mRed\x1b[0m"), "Red");
        assert_eq!(clean("\x1b[2J\x1b[HBob"), "Bob");
        assert_eq!(clean("\x1b[38;2;255;0;0mx"), "x");
        assert_eq!(clean("a\x1b[?25lb"), "ab");
        // C1 CSI.
        assert_eq!(clean("a\u{9b}31mb"), "ab");
    }

    #[test]
    fn osc_and_string_sequences_are_removed_whole() {
        // Window title via BEL and via ST.
        assert_eq!(clean("\x1b]0;pwned\x07Mallory"), "Mallory");
        assert_eq!(clean("\x1b]0;pwned\x1b\\Mallory"), "Mallory");
        // OSC 8 hyperlink.
        assert_eq!(
            clean("\x1b]8;;https://evil.example\x1b\\click\x1b]8;;\x1b\\"),
            "click"
        );
        // DCS and APC.
        assert_eq!(clean("\x1bPq#0;2;0;0;0\x1b\\ok"), "ok");
        assert_eq!(clean("\x1b_payload\x1b\\ok"), "ok");
        // C1 OSC terminated by C1 ST.
        assert_eq!(clean("\u{9d}0;t\u{9c}ok"), "ok");
    }

    #[test]
    fn two_byte_and_charset_escapes_are_removed() {
        assert_eq!(clean("\x1b7a\x1b8"), "a");
        assert_eq!(clean("\x1b(0lqk\x1b(B"), "lqk");
        assert_eq!(clean("\x1bcreset"), "reset");
    }

    #[test]
    fn unterminated_sequences_eat_the_rest() {
        assert_eq!(clean("Bob\x1b]0;forever"), "Bob");
        assert_eq!(clean("Bob\x1b["), "Bob");
        assert_eq!(clean("Bob\x1b"), "Bob");
    }

    #[test]
    fn malformed_csi_keeps_following_text() {
        assert_eq!(clean("\x1b[12佐藤"), "佐藤");
    }

    #[test]
    fn controls_are_removed_and_whitespace_folded() {
        assert_eq!(clean("a\x00b\x07c\x08d\x7fe"), "abcde");
        assert_eq!(clean("a\u{80}b\u{8f}c"), "abc");
        // NEL is a line break, so a space.
        assert_eq!(clean("a\u{85}b"), "a b");
        // C1 APC opens a string that eats everything up to ST.
        assert_eq!(clean("a\u{9f}hidden\u{9c}b"), "ab");
        assert_eq!(clean("  line1\r\nline2\tend  "), "line1 line2 end");
        assert_eq!(clean("a\u{3000}\u{2028}\u{a0}b"), "a b");
        assert_eq!(clean("\x1b[1m\x1b[0m"), "");
        assert_eq!(clean(" \t\n"), "");
    }

    #[test]
    fn bidi_and_zero_width_spoofing_is_removed() {
        // RLO would display "exe.gnp" as "png.exe".
        assert_eq!(clean("Mallory\u{202e}gnp.exe"), "Mallorygnp.exe");
        assert_eq!(clean("a\u{2066}b\u{2069}c\u{200f}"), "abc");
        assert_eq!(clean("Ad\u{200b}min"), "Admin");
        assert_eq!(clean("Ad\u{200d}min"), "Admin");
        assert_eq!(clean("\u{feff}\u{2060}x\u{e0041}"), "x");
        // Hangul filler renders blank and wide.
        assert_eq!(clean("\u{3164}\u{3164}"), "");
    }

    #[test]
    fn zalgo_is_capped_per_grapheme() {
        let zalgo = format!("a{}", "\u{0301}".repeat(50));
        let out = clean(&zalgo);
        assert_eq!(out.chars().count(), MAX_CHARS_PER_GRAPHEME);
        assert_eq!(width(&out), 1);
    }

    #[test]
    fn long_input_is_capped() {
        let long = "x".repeat(10_000);
        assert_eq!(clean(&long).len(), MAX_NAME_GRAPHEMES);
    }

    #[test]
    fn hostile_output_has_no_controls_left() {
        let nasty = "\x1b[31m\u{9b}\u{202e}\x00\x1b]2;t\x07\u{200d}\r\n\x1bPx\x1b\\\x7f\u{85}ok";
        let out = clean(nasty);
        assert_eq!(out, "ok");
        assert!(!out.chars().any(|c| c.is_control()));
    }

    #[test]
    fn width_counts_wide_graphemes() {
        assert_eq!(width("abc"), 3);
        assert_eq!(width("佐藤"), 4);
        assert_eq!(width("🦀"), 2);
        assert_eq!(width("e\u{0301}"), 1);
    }

    #[test]
    fn truncate_respects_width_and_boundaries() {
        assert_eq!(truncate("Alice", 10, "…"), ("Alice".into(), 5));
        assert_eq!(truncate("Alice Chen", 6, "…"), ("Alice…".into(), 6));
        // Trailing space before the ellipsis is dropped.
        assert_eq!(truncate("Alice Chen", 7, "…"), ("Alice…".into(), 6));
        // A wide char that would straddle the limit is left out.
        assert_eq!(truncate("佐藤花子", 4, "…"), ("佐…".into(), 3));
        assert_eq!(truncate("佐藤花子", 5, "…"), ("佐藤…".into(), 5));
        assert_eq!(truncate("Alice", 3, "~"), ("Al~".into(), 3));
        assert_eq!(truncate("Alice", 1, "…"), ("A".into(), 1));
        assert_eq!(truncate("Alice", 0, "…"), ("".into(), 0));
        // Combining marks stay attached.
        assert_eq!(
            truncate("e\u{0301}e\u{0301}e", 2, ""),
            ("e\u{0301}e\u{0301}".into(), 2)
        );
    }

    #[test]
    fn initials_cover_scripts() {
        assert_eq!(initials("Alice Chen"), "AC");
        assert_eq!(initials("bob martinez jr"), "BM");
        assert_eq!(initials("Cher"), "C");
        assert_eq!(initials("佐藤 花子"), "佐花");
        assert_eq!(initials("🦀 Ferris"), "🦀F");
        assert_eq!(initials("élodie ßtraße"), "Éß");
        assert_eq!(initials(""), "?");
    }
}
