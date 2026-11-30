// SPDX-License-Identifier: MIT OR Apache-2.0

//! Pure validation and normalisation helpers for display names and meeting IDs.
//!
//! These functions contain **no web/wasm dependencies** and can be used from any
//! target (server, CLI, wasm). The server runs [`parse_display_name`] on every
//! name it signs into a token; clients run the same rule to give early feedback.
//!
//! # The display-name rule
//!
//! A display name is a real person's name in any script: "José", "李明",
//! "Олена", "محمد", "नेहा". The rule follows the PRECIS Nickname profile
//! (RFC 8266) for normalisation, the IDNA2008 CONTEXTJ rules (RFC 5892
//! Appendix A.1 and A.2) for the two zero-width joiners, and UTS #39
//! single-script detection against spoofing. In order:
//!
//! 0. Input over [`DISPLAY_NAME_MAX_INPUT_BYTES`] bytes is refused before any
//!    other work, so hostile input costs a bounded amount of time.
//! 1. Soft invisibles that keyboards and copy-paste insert (soft hyphen,
//!    CGJ, ALM, LRM/RLM, ZWSP, word joiner, BOM, variation selectors,
//!    Mongolian free variation selectors) are removed. They change at most a
//!    glyph variant, never the letters.
//! 2. Every whitespace character becomes U+0020.
//! 3. NFKC folds fullwidth, math-bold, ligatures and halfwidth forms into
//!    their plain letters, so a lookalike becomes the literal string.
//! 4. Leading and trailing spaces are trimmed and runs of spaces collapse.
//! 5. Each character is classified. Letters, combining marks, decimal digits,
//!    U+0020 and a short list of name punctuation are allowed. ZWNJ is kept
//!    after a virama or between two Arabic letters; ZWJ is kept after a
//!    virama; a joiner anywhere else is removed. Everything else is refused
//!    by class: controls, text-direction controls, tags, invisibles,
//!    private-use, unassigned, symbols (emoji included), other punctuation
//!    and the few letters that render as a colon.
//! 6. A combining mark must follow a letter or another mark, at most
//!    [`MAX_COMBINING_RUN`] in a row; no character (extended grapheme
//!    cluster) may be longer than [`MAX_SCALARS_PER_GRAPHEME`] code points;
//!    the name needs at least one letter or digit.
//! 7. At most [`DISPLAY_NAME_MAX_LEN`] characters (grapheme clusters) and
//!    [`DISPLAY_NAME_MAX_SCALARS`] code points.
//! 8. Each word (split on spaces and the allowed punctuation) is written in
//!    one script, so `Аlice` with a Cyrillic `А` is refused while
//!    `Олена Smith` is accepted. Han, Hiragana and Katakana count as one
//!    script, as do Han and Hangul.
//! 9. The result is NFKC (and so NFC) stable.

use std::fmt;

use unicode_normalization::char::{canonical_combining_class, is_public_assigned};
use unicode_normalization::UnicodeNormalization;
use unicode_properties::{GeneralCategory, GeneralCategoryGroup, UnicodeGeneralCategory};
use unicode_script::{Script, UnicodeScript};
use unicode_security::MixedScript;
use unicode_segmentation::UnicodeSegmentation;

/// Maximum length of a display name, in grapheme clusters (what a reader
/// counts as characters: `é` written as `e` plus an accent is one).
pub const DISPLAY_NAME_MAX_LEN: usize = 50;

/// Maximum length of a display name, in Unicode scalar values. At most 512
/// bytes of UTF-8, which fits the 255-character database columns.
pub const DISPLAY_NAME_MAX_SCALARS: usize = 128;

/// Raw input longer than this many bytes is refused before any other work.
pub const DISPLAY_NAME_MAX_INPUT_BYTES: usize = 1024;

/// Maximum number of consecutive combining marks after a base letter.
pub const MAX_COMBINING_RUN: usize = 4;

/// Maximum number of scalar values in one extended grapheme cluster.
pub const MAX_SCALARS_PER_GRAPHEME: usize = 12;

/// At most this many offending characters are named in an error message.
const MAX_LISTED_CHARS: usize = 8;

const ZWNJ: char = '\u{200C}';
const ZWJ: char = '\u{200D}';

/// Punctuation that appears inside real names: apostrophes (`O'Brien`,
/// `O’Brien`), hyphens, the full stop of initials, the underscore, the middle
/// dots of Catalan and Japanese, Hebrew geresh and gershayim, and the
/// Armenian hyphen. Brackets, colon and `@` stay out because they imitate
/// the `(Host)` / `(You)` badges and `Host:` labels clients draw next to names.
const NAME_PUNCTUATION: &[char] = &[
    '\'', '\u{2019}', '-', '\u{2010}', '.', '_', '\u{00B7}', '\u{30FB}', '\u{05F3}', '\u{05F4}',
    '\u{058A}',
];

/// Letters that render as a colon, refused like the colon itself so they cannot
/// draw a `Host:` label.
const COLON_LIKE_LETTERS: &[char] = &['\u{02D0}', '\u{A4FD}', '\u{10781}', '\u{11DD9}'];

/// A display name that passed [`parse_display_name`]. Only this module can
/// build one, so a function taking `&DisplayName` cannot receive raw input.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct DisplayName(String);

impl DisplayName {
    /// The validated, normalised name.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Why a character is not allowed in a display name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CharClass {
    /// C0 and C1 control characters (gc = Cc).
    Control,
    /// Bidi embeddings, overrides and isolates (U+202A-202E, U+2066-2069).
    BidiControl,
    /// Tag characters (U+E0000-E007F).
    Tag,
    /// Other format characters and default-ignorable code points, which draw
    /// nothing.
    Invisible,
    /// Private-use characters (gc = Co), which each font draws differently.
    PrivateUse,
    /// Code points not assigned in the Unicode version the tables carry.
    Unassigned,
    /// Symbols of every kind, emoji included (gc = S*).
    Symbol,
    /// Punctuation outside the short list allowed in names (gc = P*).
    Punctuation,
    /// Anything else: enclosing marks, non-decimal numbers, separators.
    Other,
}

impl CharClass {
    fn describe(self) -> &'static str {
        match self {
            CharClass::Control => "Control characters are not allowed in names",
            CharClass::BidiControl => "Text direction controls are not allowed in names",
            CharClass::Tag => "Tag characters are not allowed in names",
            CharClass::Invisible => "Invisible characters are not allowed in names",
            CharClass::PrivateUse => "Private-use characters are not allowed in names",
            CharClass::Unassigned => "Unassigned characters are not allowed in names",
            CharClass::Symbol => "Symbols and emoji are not allowed in names",
            CharClass::Punctuation => "This punctuation is not allowed in names",
            CharClass::Other => "These characters are not allowed in names",
        }
    }
}

/// Why a display name was refused. [`fmt::Display`] gives the short message
/// shown to the user; offending characters are written as `U+XXXX` followed
/// by their escaped form, so invisible ones can be seen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DisplayNameError {
    /// Nothing left after trimming.
    Empty,
    /// The raw input is over [`DISPLAY_NAME_MAX_INPUT_BYTES`] bytes.
    InputTooLarge,
    /// More than `max` grapheme clusters.
    TooLong {
        /// The limit, [`DISPLAY_NAME_MAX_LEN`].
        max: usize,
    },
    /// More than `max` scalar values.
    TooManyCodePoints {
        /// The limit, [`DISPLAY_NAME_MAX_SCALARS`].
        max: usize,
    },
    /// Characters of a class that is not allowed. `chars` lists the
    /// distinct offenders of the first refused class, in order of appearance.
    Disallowed {
        /// The class of the first refused character.
        class: CharClass,
        /// Distinct characters of that class, at most a few.
        chars: Vec<char>,
    },
    /// A combining mark at the start or after something that is not a letter.
    OrphanMark,
    /// More than [`MAX_COMBINING_RUN`] combining marks in a row.
    CombiningRun,
    /// A grapheme cluster longer than [`MAX_SCALARS_PER_GRAPHEME`] code points.
    GraphemeTooLong,
    /// A word mixes letters from different scripts.
    MixedScript {
        /// The offending word.
        word: String,
    },
    /// No letter and no digit.
    NoLetterOrDigit,
}

fn write_chars(f: &mut fmt::Formatter<'_>, chars: &[char]) -> fmt::Result {
    for (i, c) in chars.iter().enumerate() {
        if i > 0 {
            f.write_str(", ")?;
        }
        write!(f, "U+{:04X} \"{}\"", *c as u32, c.escape_debug())?;
    }
    Ok(())
}

impl fmt::Display for DisplayNameError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DisplayNameError::Empty => f.write_str("Name cannot be empty."),
            DisplayNameError::InputTooLarge => f.write_str("Name is too long."),
            DisplayNameError::TooLong { max } => {
                write!(f, "Name is too long (max {max} characters).")
            }
            DisplayNameError::TooManyCodePoints { max } => {
                write!(f, "Name is too long (max {max} code points).")
            }
            DisplayNameError::Disallowed { class, chars } => {
                write!(f, "{}: ", class.describe())?;
                write_chars(f, chars)?;
                f.write_str(".")
            }
            DisplayNameError::OrphanMark => {
                f.write_str("An accent or combining mark must follow a letter.")
            }
            DisplayNameError::CombiningRun => write!(
                f,
                "Too many accents or combining marks on one letter (max {MAX_COMBINING_RUN})."
            ),
            DisplayNameError::GraphemeTooLong => write!(
                f,
                "A character in the name is too complex (max {MAX_SCALARS_PER_GRAPHEME} code points)."
            ),
            DisplayNameError::MixedScript { word } => write!(
                f,
                "The word \"{}\" mixes letters from different scripts.",
                word.escape_debug()
            ),
            DisplayNameError::NoLetterOrDigit => {
                f.write_str("Name must contain at least one letter or digit.")
            }
        }
    }
}

impl std::error::Error for DisplayNameError {}

/// Trim and collapse every run of whitespace into one ASCII space.
pub fn normalize_spaces(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut prev_space = false;

    for ch in s.trim().chars() {
        if ch.is_whitespace() {
            if !prev_space {
                out.push(' ');
                prev_space = true;
            }
        } else {
            out.push(ch);
            prev_space = false;
        }
    }

    out
}

/// Step 1: invisibles removed without complaint. Keyboards and copy-paste
/// insert them, and they never change which letters a name has.
fn is_soft_invisible(c: char) -> bool {
    matches!(
        c,
        '\u{00AD}'
            | '\u{034F}'
            | '\u{061C}'
            | '\u{180B}'..='\u{180D}'
            | '\u{180F}'
            | '\u{200B}'
            | '\u{200E}'
            | '\u{200F}'
            | '\u{2060}'
            | '\u{FE00}'..='\u{FE0F}'
            | '\u{FEFF}'
            | '\u{E0100}'..='\u{E01EF}'
    )
}

/// `Default_Ignorable_Code_Point` from DerivedCoreProperties.txt.
/// `unicode-security` carries this table but does not export it. These
/// code points render as nothing: joiners, variation selectors, bidi
/// controls, Hangul fillers, tag characters.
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

fn is_default_ignorable(c: char) -> bool {
    DEFAULT_IGNORABLE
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
}

fn is_letter(c: char) -> bool {
    c.general_category_group() == GeneralCategoryGroup::Letter
}

fn is_mark(c: char) -> bool {
    c.general_category_group() == GeneralCategoryGroup::Mark
}

fn is_virama(c: char) -> bool {
    canonical_combining_class(c) == 9
}

fn is_arabic_letter(c: char) -> bool {
    is_letter(c) && c.script() == Script::Arabic
}

/// Step 5: the class of a character that is not allowed, or `None` when it
/// is allowed. Joiners are judged by [`keep_joiner`], not here.
fn refused_class(c: char) -> Option<CharClass> {
    if c == ' ' || NAME_PUNCTUATION.contains(&c) {
        return None;
    }
    let gc = c.general_category();
    if gc == GeneralCategory::Control {
        return Some(CharClass::Control);
    }
    if matches!(c, '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}') {
        return Some(CharClass::BidiControl);
    }
    if matches!(c, '\u{E0000}'..='\u{E007F}') {
        return Some(CharClass::Tag);
    }
    if gc == GeneralCategory::Format || is_default_ignorable(c) {
        return Some(CharClass::Invisible);
    }
    if gc == GeneralCategory::PrivateUse {
        return Some(CharClass::PrivateUse);
    }
    if gc == GeneralCategory::Unassigned || !is_public_assigned(c) {
        return Some(CharClass::Unassigned);
    }
    if COLON_LIKE_LETTERS.contains(&c) {
        return Some(CharClass::Punctuation);
    }
    match gc {
        GeneralCategory::UppercaseLetter
        | GeneralCategory::LowercaseLetter
        | GeneralCategory::TitlecaseLetter
        | GeneralCategory::ModifierLetter
        | GeneralCategory::OtherLetter
        | GeneralCategory::NonspacingMark
        | GeneralCategory::SpacingMark
        | GeneralCategory::DecimalNumber => None,
        _ => match c.general_category_group() {
            GeneralCategoryGroup::Symbol => Some(CharClass::Symbol),
            GeneralCategoryGroup::Punctuation => Some(CharClass::Punctuation),
            _ => Some(CharClass::Other),
        },
    }
}

/// RFC 5892 A.1 and A.2, simplified: ZWNJ after a virama or between two
/// Arabic letters, ZWJ after a virama. Never first, never doubled.
fn keep_joiner(joiner: char, prev: Option<char>, next: Option<char>) -> bool {
    let Some(prev) = prev else {
        return false;
    };
    if prev == ZWNJ || prev == ZWJ {
        return false;
    }
    if is_virama(prev) {
        return true;
    }
    joiner == ZWNJ && is_arabic_letter(prev) && next.is_some_and(is_arabic_letter)
}

/// Steps 1 to 4: strip soft invisibles, map whitespace, NFKC, trim and
/// collapse spaces. The input must already be bounded in size.
fn prepare(raw: &str) -> String {
    let mapped: String = raw
        .chars()
        .filter(|c| !is_soft_invisible(*c))
        .map(|c| if c.is_whitespace() { ' ' } else { c })
        .collect();
    let folded: String = mapped.nfkc().collect();
    normalize_spaces(&folded)
}

/// Step 5, joiners: remove every ZWJ and ZWNJ outside its context. Removing
/// one can bring a letter and its mark together again, so the result is
/// normalised and trimmed once more.
fn drop_stray_joiners(value: String) -> String {
    let chars: Vec<char> = value.chars().collect();
    let mut out = String::with_capacity(value.len());
    let mut prev: Option<char> = None;
    let mut dropped = false;
    for (i, &c) in chars.iter().enumerate() {
        if (c == ZWJ || c == ZWNJ) && !keep_joiner(c, prev, chars.get(i + 1).copied()) {
            dropped = true;
            continue;
        }
        out.push(c);
        prev = Some(c);
    }
    if dropped {
        normalize_spaces(&out.nfkc().collect::<String>())
    } else {
        out
    }
}

/// Step 5, every other character: the first refused class and its distinct
/// characters.
fn check_classes(value: &str) -> Result<(), DisplayNameError> {
    let mut found: Option<(CharClass, Vec<char>)> = None;
    for c in value.chars() {
        if c == ZWJ || c == ZWNJ {
            continue;
        }
        let Some(class) = refused_class(c) else {
            continue;
        };
        match &mut found {
            None => found = Some((class, vec![c])),
            Some((first, chars)) if *first == class => {
                if !chars.contains(&c) && chars.len() < MAX_LISTED_CHARS {
                    chars.push(c);
                }
            }
            Some(_) => {}
        }
    }
    match found {
        Some((class, chars)) => Err(DisplayNameError::Disallowed { class, chars }),
        None => Ok(()),
    }
}

/// Step 6: marks follow a letter, short mark runs, short graphemes, and at
/// least one letter or digit.
fn check_structure(value: &str) -> Result<(), DisplayNameError> {
    let mut prev_is_base_or_mark = false;
    let mut run = 0usize;
    let mut has_letter_or_digit = false;
    for c in value.chars() {
        if is_mark(c) {
            if !prev_is_base_or_mark {
                return Err(DisplayNameError::OrphanMark);
            }
            run += 1;
            if run > MAX_COMBINING_RUN {
                return Err(DisplayNameError::CombiningRun);
            }
        } else {
            run = 0;
            prev_is_base_or_mark = is_letter(c);
            if prev_is_base_or_mark || c.general_category() == GeneralCategory::DecimalNumber {
                has_letter_or_digit = true;
            }
        }
    }
    if value
        .graphemes(true)
        .any(|g| g.chars().count() > MAX_SCALARS_PER_GRAPHEME)
    {
        return Err(DisplayNameError::GraphemeTooLong);
    }
    if !has_letter_or_digit {
        return Err(DisplayNameError::NoLetterOrDigit);
    }
    Ok(())
}

/// Step 7: length in grapheme clusters and in scalar values.
fn check_length(value: &str) -> Result<(), DisplayNameError> {
    if value.graphemes(true).count() > DISPLAY_NAME_MAX_LEN {
        return Err(DisplayNameError::TooLong {
            max: DISPLAY_NAME_MAX_LEN,
        });
    }
    if value.chars().count() > DISPLAY_NAME_MAX_SCALARS {
        return Err(DisplayNameError::TooManyCodePoints {
            max: DISPLAY_NAME_MAX_SCALARS,
        });
    }
    Ok(())
}

/// Step 8: every word is single-script. Common and Inherited characters are
/// neutral; Han with Hiragana and Katakana, and Han with Hangul, resolve
/// together.
fn check_scripts(value: &str) -> Result<(), DisplayNameError> {
    for word in value
        .split(|c: char| c == ' ' || NAME_PUNCTUATION.contains(&c))
        .filter(|w| !w.is_empty())
    {
        if !word.is_single_script() {
            return Err(DisplayNameError::MixedScript {
                word: word.to_string(),
            });
        }
    }
    Ok(())
}

/// Validate and normalise a display name. See the module documentation for
/// the rule. Never panics; work is bounded by [`DISPLAY_NAME_MAX_INPUT_BYTES`].
pub fn parse_display_name(raw: &str) -> Result<DisplayName, DisplayNameError> {
    if raw.len() > DISPLAY_NAME_MAX_INPUT_BYTES {
        return Err(DisplayNameError::InputTooLarge);
    }
    let value = drop_stray_joiners(prepare(raw));
    if value.is_empty() {
        return Err(DisplayNameError::Empty);
    }
    check_classes(&value)?;
    check_structure(&value)?;
    check_length(&value)?;
    check_scripts(&value)?;
    Ok(DisplayName(value))
}

/// Validate and normalise a display name, with the error as its user-facing
/// message. A thin wrapper over [`parse_display_name`].
///
/// The server applies the same rule and is the authority; a client check
/// only gives earlier feedback.
pub fn validate_display_name(raw: &str) -> Result<String, String> {
    parse_display_name(raw)
        .map(|name| name.0)
        .map_err(|e| e.to_string())
}

/// Best-effort repair of an untrusted name: steps 1 to 4, then refused
/// characters, orphan marks, overlong mark runs and overlong graphemes are
/// dropped, and the result is cut to the length limits. `None` when what is
/// left still fails [`parse_display_name`] (for example a mixed-script word).
fn repair_display_name(raw: &str) -> Option<DisplayName> {
    let mut end = raw.len().min(DISPLAY_NAME_MAX_INPUT_BYTES);
    while !raw.is_char_boundary(end) {
        end -= 1;
    }
    let value = drop_stray_joiners(prepare(&raw[..end]));

    let mut kept = String::with_capacity(value.len());
    let mut prev_is_base_or_mark = false;
    let mut run = 0usize;
    for c in value.chars() {
        let allowed = c == ZWJ || c == ZWNJ || refused_class(c).is_none();
        if !allowed {
            continue;
        }
        if is_mark(c) {
            if !prev_is_base_or_mark || run >= MAX_COMBINING_RUN {
                continue;
            }
            run += 1;
        } else {
            run = 0;
            prev_is_base_or_mark = is_letter(c);
        }
        kept.push(c);
    }

    let mut cut = String::with_capacity(kept.len());
    let mut scalars = 0usize;
    for grapheme in kept
        .graphemes(true)
        .filter(|g| g.chars().count() <= MAX_SCALARS_PER_GRAPHEME)
        .take(DISPLAY_NAME_MAX_LEN)
    {
        let n = grapheme.chars().count();
        if scalars + n > DISPLAY_NAME_MAX_SCALARS {
            break;
        }
        scalars += n;
        cut.push_str(grapheme);
    }
    parse_display_name(&cut).ok()
}

/// A name that is always safe to sign, for when no validated name is at hand:
/// a fallback such as an identity-provider profile name, or a stored row
/// written before the rule existed.
///
/// Tries, in order: `candidate` repaired by dropping what the rule refuses;
/// the title-cased local part of `user_id` ([`email_to_display_name`]);
/// `user_id` repaired; and last a fixed `"Guest"`. Never fails, never panics.
pub fn display_name_or_fallback(candidate: Option<&str>, user_id: &str) -> DisplayName {
    candidate
        .and_then(repair_display_name)
        .or_else(|| {
            let mut end = user_id.len().min(DISPLAY_NAME_MAX_INPUT_BYTES);
            while !user_id.is_char_boundary(end) {
                end -= 1;
            }
            repair_display_name(&email_to_display_name(&user_id[..end]))
        })
        .or_else(|| repair_display_name(user_id))
        .unwrap_or_else(|| DisplayName("Guest".to_string()))
}

/// Convert an email address (or its local-part) into a title-cased display name.
///
/// Splits on `.`, `_`, and `-`, title-cases each word, and joins with spaces.
/// For example `"john.doe"` becomes `"John Doe"`. The result is not validated;
/// pass it through [`parse_display_name`] before use.
pub fn email_to_display_name(email_or_local: &str) -> String {
    let local = email_or_local.split('@').next().unwrap_or(email_or_local);

    let words: Vec<String> = local
        .split(['.', '_', '-'])
        .filter(|part| !part.trim().is_empty())
        .map(|part| {
            let mut chars = part.trim().chars();
            match chars.next() {
                None => String::new(),
                Some(first) => {
                    let mut word = String::new();
                    word.extend(first.to_uppercase());
                    word.push_str(&chars.as_str().to_lowercase());
                    word
                }
            }
        })
        .collect();

    normalize_spaces(&words.join(" "))
}

/// The UTS #39 confusable skeleton of `name` after NFKC and `case`, keeping only
/// letters and digits: `you.`, `you!` and `y o u` give the same key as `you`. The
/// skeleton also drops default-ignorable code points.
fn skeleton_key(name: &str, case: fn(&str) -> String) -> String {
    let folded: String = case(&name.nfkc().collect::<String>()).nfkc().collect();
    unicode_security::skeleton(&folded)
        .filter(|c| c.is_alphanumeric())
        .collect()
}

/// The three keys [`is_lookalike`] compares: the skeleton key of `name` as
/// written, lowercased and uppercased. Two names are lookalikes when they hold
/// the same non-empty key at the same position; an empty key (a name with no
/// letter or digit) matches nothing. Callers grouping many names should hash on
/// these keys instead of calling [`is_lookalike`] pairwise.
pub fn lookalike_keys(name: &str) -> [String; 3] {
    let cases: [fn(&str) -> String; 3] = [str::to_owned, str::to_lowercase, str::to_uppercase];
    cases.map(|case| skeleton_key(name, case))
}

/// `true` when a reader could take one name for the other: their skeleton keys are
/// equal with both names as written, both lowercased, or both uppercased. Case is
/// changed before the skeleton is taken, never after, so `Ian` and `Lan` stay apart
/// while `AIice`, `A1ice`, `ALICE` and `Alice` match, and so do Cyrillic `ВОВ` and
/// `Bob`. Names with no letter or digit never match.
///
/// The work grows with the input, so pass only bounded strings (a validated name or
/// a database value).
pub fn is_lookalike(a: &str, b: &str) -> bool {
    let (left, right) = (lookalike_keys(a), lookalike_keys(b));
    left.iter()
        .zip(&right)
        .any(|(left, right)| !left.is_empty() && left == right)
}

/// Returns `true` iff the supplied string is non-empty and contains only
/// ASCII alphanumerics and underscores. Used for meeting ID validation.
pub fn is_valid_meeting_id(id: &str) -> bool {
    !id.is_empty() && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

#[cfg(test)]
mod tests {
    use super::*;
    use unicode_normalization::is_nfkc;

    use CharClass as C;
    use DisplayNameError as E;

    fn accept(input: &str, expected: &str) {
        match parse_display_name(input) {
            Ok(name) => {
                assert_eq!(name.as_str(), expected, "input {input:?}");
                assert!(is_nfkc(name.as_str()), "not NFKC: {:?}", name.as_str());
                // Validating the output again changes nothing.
                assert_eq!(
                    parse_display_name(name.as_str()).as_ref(),
                    Ok(&name),
                    "not idempotent: {input:?}"
                );
            }
            Err(e) => panic!("expected {input:?} to be accepted, got {e:?}"),
        }
    }

    fn reject(input: &str, expected: E) {
        assert_eq!(parse_display_name(input), Err(expected), "input {input:?}");
    }

    fn reject_class(input: &str, class: CharClass, chars: &[char]) {
        reject(
            input,
            E::Disallowed {
                class,
                chars: chars.to_vec(),
            },
        );
    }

    #[test]
    fn names_in_any_script_are_accepted_and_normalised() {
        accept("Jos\u{E9}", "Jos\u{E9}");
        accept("Jose\u{301}", "Jos\u{E9}");
        accept("Zoe\u{308}", "Zo\u{EB}");
        accept("李明", "李明");
        assert_eq!("李明".graphemes(true).count(), 2);
        accept("Олена", "Олена");
        accept("محمد", "محمد");
        accept("नेहा", "नेहा");
        assert_eq!("नेहा".chars().count(), 4);
        assert_eq!("नेहा".graphemes(true).count(), 2);
        accept("山田 タロウ", "山田 タロウ");
        accept("\u{FF76}\u{FF80}\u{FF76}\u{FF85}", "カタカナ");
        accept("\u{FF21}\u{FF4C}\u{FF49}\u{FF43}\u{FF45}", "Alice");
        accept("\u{1D400}\u{1D425}\u{1D422}\u{1D41C}\u{1D41E}", "Alice");
    }

    #[test]
    fn each_word_is_written_in_one_script() {
        reject(
            "\u{410}lice",
            E::MixedScript {
                word: "\u{410}lice".into(),
            },
        );
        accept("\u{412}\u{41E}\u{412}", "\u{412}\u{41E}\u{412}");
        accept("Олена Smith", "Олена Smith");
        reject(
            "Bob\u{663}",
            E::MixedScript {
                word: "Bob\u{663}".into(),
            },
        );
    }

    #[test]
    fn invisibles_are_stripped_and_joiners_kept_only_in_context() {
        reject_class("Bob\u{202E} nimdA", C::BidiControl, &['\u{202E}']);
        reject_class(
            "\u{2067}Host\u{2069}",
            C::BidiControl,
            &['\u{2067}', '\u{2069}'],
        );
        accept("Al\u{200B}ice", "Alice");
        accept("Al\u{200D}ice", "Alice");
        let alireza = "\u{639}\u{644}\u{6CC}\u{200C}\u{631}\u{636}\u{627}";
        accept(alireza, alireza);
        let chillu = "\u{D05}\u{D28}\u{D4D}\u{200D}";
        accept(chillu, chillu);
    }

    #[test]
    fn symbols_tags_private_use_unassigned_and_controls_are_refused() {
        reject_class("Ana \u{1F600}", C::Symbol, &['\u{1F600}']);
        reject_class(
            "\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}",
            C::Symbol,
            &['\u{1F468}', '\u{1F469}', '\u{1F467}'],
        );
        reject_class("\u{2764}\u{FE0F} Bob", C::Symbol, &['\u{2764}']);
        reject_class("Bob\u{1F3FB}", C::Symbol, &['\u{1F3FB}']);
        reject_class("Bob\u{E0041}\u{E0042}", C::Tag, &['\u{E0041}', '\u{E0042}']);
        reject_class("Bob\u{E000}", C::PrivateUse, &['\u{E000}']);
        reject_class("Bob\u{378}", C::Unassigned, &['\u{378}']);
        reject_class("Bob\u{7}", C::Control, &['\u{7}']);
    }

    #[test]
    fn whitespace_becomes_single_spaces() {
        accept("Bob\u{A}Smith", "Bob Smith");
        accept("  Mary   Jane  ", "Mary Jane");
        accept("Ana\u{3000}Li", "Ana Li");
        accept("Bob\u{A0}Smith", "Bob Smith");
    }

    #[test]
    fn marks_follow_letters_and_characters_stay_short() {
        reject("Z\u{336}\u{336}\u{336}\u{336}\u{336}", E::CombiningRun);
        accept(
            "Z\u{336}\u{336}\u{336}\u{336}",
            "Z\u{336}\u{336}\u{336}\u{336}",
        );
        reject("\u{301}abc", E::OrphanMark);
        reject("Ana \u{301}", E::OrphanMark);

        let conjunct = format!("{}\u{915}", "\u{915}\u{94D}".repeat(7));
        assert_eq!(conjunct.chars().count(), 15);
        assert_eq!(conjunct.graphemes(true).count(), 1);
        reject(&conjunct, E::GraphemeTooLong);

        let long = "\u{915}\u{94D}\u{937}\u{93F}".repeat(33);
        assert_eq!(long.chars().count(), 132);
        assert_eq!(long.graphemes(true).count(), 33);
        reject(&long, E::TooManyCodePoints { max: 128 });
    }

    #[test]
    fn length_is_counted_in_characters() {
        accept(&"a".repeat(50), &"a".repeat(50));
        reject(&"a".repeat(51), E::TooLong { max: 50 });
        accept(&"李".repeat(50), &"李".repeat(50));
        reject(&"李".repeat(51), E::TooLong { max: 50 });
        reject(&"a".repeat(2000), E::InputTooLarge);
    }

    #[test]
    fn only_name_punctuation_is_allowed() {
        accept("O'Brien", "O'Brien");
        accept("O\u{2019}Brien", "O\u{2019}Brien");
        accept("Dr. J. R. R. Tolkien", "Dr. J. R. R. Tolkien");
        accept("\u{2BB}Iolani", "\u{2BB}Iolani");
        reject_class("Alice (Host)", C::Punctuation, &['(', ')']);
        reject_class("admin@corp.com", C::Punctuation, &['@']);
        reject_class("\u{3231}Sony", C::Punctuation, &['(', ')']);
        accept("\u{FB01}ona", "fiona");
    }

    #[test]
    fn letters_that_render_as_a_colon_are_refused() {
        for colon in ['\u{02D0}', '\u{A4FD}', '\u{11DD9}'] {
            reject_class(&format!("Host{colon} Alice"), C::Punctuation, &[colon]);
        }
        // NFKC folds the superscript form into U+02D0.
        reject_class("Host\u{10781} Alice", C::Punctuation, &['\u{02D0}']);
    }

    #[test]
    fn fillers_empty_names_and_markup_are_refused() {
        // NFKC maps U+3164 HANGUL FILLER to U+1160, so the message names U+1160.
        reject_class("Bob\u{3164}", C::Invisible, &['\u{1160}']);
        reject_class("\u{3164}", C::Invisible, &['\u{1160}']);
        reject("---", E::NoLetterOrDigit);
        reject("", E::Empty);
        reject("   ", E::Empty);
        reject("\u{200B}", E::Empty);
        accept("李明\u{E0100}", "李明");
        reject_class("bad<name>", C::Symbol, &['<', '>']);
    }

    #[test]
    fn old_ascii_names_still_pass_unchanged() {
        for name in ["alice", "Bob 123", "O'Brien", "Mary-Jane", "user_name", "A"] {
            accept(name, name);
        }
        assert_eq!(
            validate_display_name("  hello   world  ").as_deref(),
            Ok("hello world")
        );
    }

    #[test]
    fn joiner_is_never_first_or_doubled() {
        accept("\u{200D}Ana", "Ana");
        accept(
            "\u{D05}\u{D28}\u{D4D}\u{200D}\u{200D}",
            "\u{D05}\u{D28}\u{D4D}\u{200D}",
        );
        // A stripped joiner next to a space leaves no stray space behind.
        accept("\u{200C} Ana", "Ana");
    }

    #[test]
    fn stripping_a_joiner_recomposes() {
        accept("e\u{200D}\u{301}", "\u{E9}");
    }

    #[test]
    fn messages_name_characters_as_code_points() {
        let msg = validate_display_name("Bob\u{202E} nimdA").unwrap_err();
        assert_eq!(
            msg,
            "Text direction controls are not allowed in names: U+202E \"\\u{202e}\"."
        );
        let msg = validate_display_name("Ana \u{1F600}").unwrap_err();
        assert_eq!(
            msg,
            "Symbols and emoji are not allowed in names: U+1F600 \"\u{1F600}\"."
        );
        let msg = validate_display_name("bad<name>").unwrap_err();
        assert_eq!(
            msg,
            "Symbols and emoji are not allowed in names: U+003C \"<\", U+003E \">\"."
        );
    }

    #[test]
    fn offending_characters_are_listed_at_most_a_few_times() {
        let many: String = ('\u{2600}'..='\u{2620}').collect();
        match parse_display_name(&format!("Ana{many}")) {
            Err(E::Disallowed { class, chars }) => {
                assert_eq!(class, C::Symbol);
                assert_eq!(chars.len(), MAX_LISTED_CHARS);
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn hostile_input_is_bounded() {
        // Exactly at the byte cap is processed; one byte over is refused.
        let at_cap = "a".repeat(DISPLAY_NAME_MAX_INPUT_BYTES);
        assert_eq!(
            parse_display_name(&at_cap),
            Err(E::TooLong {
                max: DISPLAY_NAME_MAX_LEN
            })
        );
        let over = format!("{at_cap}a");
        assert_eq!(parse_display_name(&over), Err(E::InputTooLarge));
        // A wall of combining marks fails fast and does not panic.
        let marks = format!("a{}", "\u{301}".repeat(400));
        assert_eq!(parse_display_name(&marks), Err(E::CombiningRun));
    }

    #[test]
    fn fallback_repairs_or_falls_back() {
        // A clean candidate is used as is.
        assert_eq!(
            display_name_or_fallback(Some("  José  "), "a@b.c").as_str(),
            "Jos\u{E9}"
        );
        // Refused characters are dropped.
        assert_eq!(
            display_name_or_fallback(Some("Bob\u{202E} \u{1F600}(Host)"), "a@b.c").as_str(),
            "Bob Host"
        );
        // Overlong names are cut to the limit.
        let cut = display_name_or_fallback(Some(&"a".repeat(5000)), "a@b.c");
        assert_eq!(cut.as_str(), "a".repeat(DISPLAY_NAME_MAX_LEN));
        // An unusable candidate falls back to the user id's local part.
        assert_eq!(
            display_name_or_fallback(Some("\u{410}lice"), "john.doe@example.com").as_str(),
            "John Doe"
        );
        assert_eq!(
            display_name_or_fallback(None, "john.doe@example.com").as_str(),
            "John Doe"
        );
        assert_eq!(
            display_name_or_fallback(Some("\u{1F600}"), "+++").as_str(),
            "Guest"
        );
    }

    #[test]
    fn every_fallback_result_is_valid() {
        let samples = [
            "",
            "\u{301}\u{301}x",
            "\u{202E}admin\u{202C}",
            "Z\u{336}\u{336}\u{336}\u{336}\u{336}\u{336}\u{336}",
            "a\u{200D}\u{200D}\u{200D}",
            "李明\u{E0100}(株)",
        ];
        for s in samples {
            let name = display_name_or_fallback(Some(s), "x@y.z");
            assert!(
                parse_display_name(name.as_str()).is_ok(),
                "{s:?} -> {name:?}"
            );
        }
    }

    #[test]
    fn test_normalize_spaces() {
        assert_eq!(normalize_spaces("  a   b  "), "a b");
        assert_eq!(normalize_spaces("hello"), "hello");
        assert_eq!(normalize_spaces("   "), "");
    }

    #[test]
    fn test_email_to_display_name() {
        assert_eq!(email_to_display_name("john.doe"), "John Doe");
        assert_eq!(email_to_display_name("john.doe@example.com"), "John Doe");
        assert_eq!(email_to_display_name("jane_smith"), "Jane Smith");
        assert_eq!(email_to_display_name("bob-jones"), "Bob Jones");
        assert_eq!(email_to_display_name("alice"), "Alice");
    }

    #[test]
    fn test_is_valid_meeting_id() {
        assert!(is_valid_meeting_id("abc123"));
        assert!(is_valid_meeting_id("meeting_1"));
        assert!(is_valid_meeting_id("A"));
        assert!(!is_valid_meeting_id(""));
        assert!(!is_valid_meeting_id("meeting-1"));
        assert!(!is_valid_meeting_id("meeting id"));
        assert!(!is_valid_meeting_id("user@name"));
    }

    #[test]
    fn lookalikes_share_a_skeleton() {
        let host = "Alice";
        for name in [
            "\u{FF21}\u{FF4C}\u{FF49}\u{FF43}\u{FF45}",
            "\u{1D400}\u{1D425}\u{1D422}\u{1D41C}\u{1D41E}",
            "ALICE",
            "A1ice",
            "AIice",
            "alice.",
        ] {
            assert!(is_lookalike(name, host), "{name:?}");
        }
        assert!(is_lookalike("\u{412}\u{41E}\u{412}", "Bob"));
        assert!(is_lookalike("\u{412}\u{41E}\u{412}", "BOB"));
        assert!(!is_lookalike("Alicia", host));
        assert!(!is_lookalike("---", "..."));
    }

    #[test]
    fn names_that_differ_by_i_and_l_are_not_lookalikes() {
        for (a, b) in [
            ("Ian", "Lan"),
            ("Eli", "Ell"),
            ("Lila", "Ilia"),
            ("Lu", "Iu"),
        ] {
            assert!(!is_lookalike(a, b), "{a:?} {b:?}");
            assert!(!is_lookalike(b, a), "{b:?} {a:?}");
        }
    }
}
