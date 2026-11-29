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

//! Participant labels: who a tile is.
//!
//! A label is two things kept apart: the peer's sanitized display name
//! (network text, drawn in the name style) and an optional [`Marker`] the
//! screen writes itself (drawn after the name, inside [`OPEN`]/[`CLOSE`], in
//! [`Theme::marker`](super::color::Theme::marker)). Names and id markers
//! never contain a bracket of any script ([`bracket_free`] swaps every
//! opening and closing bracket for a parenthesis), so even with
//! `--color never` a marker cannot be typed into a name.
//!
//! A verified peer whose name looks like a marker, `You`, or the
//! unverified placeholder, whose name ends in a bracketed group (the shape
//! of a marker), or whose name looks like another verified user's name
//! (ours included, when we know it), gets its real user id as a marker.
//! "Looks like" is the shared lookalike rule ([`lookalike_keys`]), not
//! equal bytes.
//! Whether a peer is our other device is decided by relay-verified user id
//! only.
//!
//! The host badge is the screen's word too: `host` joins the label's marker
//! in one bracket (`[host]`, `[you, host]`, `[you, other device, host]`,
//! `[host, alice@corp.com]`). It is set only for a relay-verified user id
//! equal to the host user id meeting-api gave, never from a name. With a
//! user id marker it comes first, so shortening cuts the id in the middle
//! and keeps its end; when even that does not fit, `host` goes before the
//! id does. A name that reads like `host` gets its user id, like `You`.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::sync::OnceLock;

use unicode_segmentation::UnicodeSegmentation;
use videocall_types::validation::lookalike_keys;

use super::text;
use crate::call::view::UNVERIFIED_NAME;

/// Opens a marker. Never part of a displayed name.
pub const OPEN: &str = "[";
/// Closes a marker. Never part of a displayed name.
pub const CLOSE: &str = "]";
/// Marker text for our own user's other sessions.
pub const OTHER_DEVICE: &str = "you, other device";
/// Marker text for our own roster row.
pub const YOU: &str = "you";
/// Marker text for the meeting's host.
pub const HOST: &str = "host";
/// User ids up to this many graphemes are shown whole at first.
const ID_SHORT: usize = 24;
/// Head and tail kept when the first try shortens an id.
const ID_HEAD: usize = 12;
const ID_TAIL: usize = 11;
/// Head and tail of the second, longer try.
const ID_HEAD_LONG: usize = 20;
const ID_TAIL_LONG: usize = 19;
/// Longest user id we keep, in graphemes.
const MAX_ID_GRAPHEMES: usize = text::MAX_NAME_GRAPHEMES;
/// The last escalation level of [`IdMarker::at_level`].
const MAX_LEVEL: u8 = 5;
/// Shown for an id that sanitizes to nothing, always with a tag.
const EMPTY_ID: &str = "?";

/// What the screen says about a peer, apart from its name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Marker {
    /// Our own roster row.
    You,
    /// A session whose verified user id is ours.
    OwnOtherDevice,
    /// A session the relay has not announced; no name is shown.
    Unverified,
    /// The verified user id, to tell this peer from a lookalike.
    UserId(IdMarker),
}

/// A user id as a marker shows it: `head`, then (if shortened) an ellipsis
/// and `tail`, then (if still ambiguous) `#tag`, a stable hash.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IdMarker {
    head: String,
    tail: Option<String>,
    tag: Option<String>,
}

impl IdMarker {
    /// `id` at escalation `level`: 0 and 1 show head and tail (whole when
    /// short enough), 2 the whole sanitized id, 3 to 5 add a 4, 8 or 16
    /// hex digit hash of the raw id. An id that sanitizes to nothing shows
    /// [`EMPTY_ID`] and a tag at every level.
    fn at_level(id: &str, level: u8) -> Self {
        let digits = match level {
            0..=2 => None,
            3 => Some(4),
            4 => Some(8),
            5.. => Some(16),
        };
        let tag = |digits: usize| format!("{:016x}", fnv1a(id.as_bytes()))[..digits].to_owned();
        let clean = bracket_free(&text::sanitize(id, MAX_ID_GRAPHEMES));
        if clean.is_empty() {
            return IdMarker {
                head: EMPTY_ID.to_owned(),
                tail: None,
                tag: Some(tag(digits.unwrap_or(4))),
            };
        }
        // An id that reads like one of our own markers says so.
        let clean = if imitates_reserved(&clean) {
            format!("id: {clean}")
        } else {
            clean
        };
        let graphemes: Vec<&str> = clean.graphemes(true).collect();
        let (head, tail) = match level {
            0 if graphemes.len() > ID_SHORT => (ID_HEAD, ID_TAIL),
            1 if graphemes.len() > ID_HEAD_LONG + ID_TAIL_LONG + 1 => (ID_HEAD_LONG, ID_TAIL_LONG),
            _ => (graphemes.len(), 0),
        };
        IdMarker {
            head: graphemes[..head].concat().trim_end().to_owned(),
            tail: (tail > 0).then(|| graphemes[graphemes.len() - tail..].concat()),
            tag: digits.map(tag),
        }
    }

    /// The marker text, `ellipsis` between head and tail.
    pub fn text(&self, ellipsis: &str) -> String {
        let mut out = self.head.clone();
        if let Some(tail) = &self.tail {
            out.push_str(ellipsis);
            out.push_str(tail.trim_start());
        }
        out.push_str(&self.tag_text());
        out
    }

    /// ` #tag`, or nothing.
    fn tag_text(&self) -> String {
        self.tag
            .as_ref()
            .map(|tag| format!(" #{tag}"))
            .unwrap_or_default()
    }

    /// [`IdMarker::text`] in at most `max` columns, cut in the middle: the
    /// tag and the end of the id stay (that is where lookalike ids
    /// differ once tagged), and the start keeps about half of what is left.
    fn short_text(&self, max: usize, ellipsis: &str) -> String {
        let full = self.text(ellipsis);
        if text::width(&full) <= max {
            return full;
        }
        let tag = self.tag_text();
        let (tag_w, ell_w) = (text::width(&tag), text::width(ellipsis));
        if max < tag_w + ell_w + 1 {
            // No room for a letter of the id: the tag alone, else nothing.
            let bare = tag.trim_start();
            return if !bare.is_empty() && ell_w + text::width(bare) <= max {
                format!("{ellipsis}{bare}")
            } else {
                ellipsis.to_owned()
            };
        }
        let avail = max - tag_w - ell_w;
        let head_w = avail / 2;
        let end = self.tail.as_deref().unwrap_or(&self.head);
        let head = prefix_within(&self.head, head_w);
        let tail = suffix_within(end, avail - text::width(head));
        format!("{}{ellipsis}{}{tag}", head.trim_end(), tail.trim_start())
    }
}

/// The longest prefix of `s` at most `max` columns wide.
fn prefix_within(s: &str, max: usize) -> &str {
    let mut used = 0;
    let mut end = 0;
    for (i, g) in s.grapheme_indices(true) {
        used += text::width(g);
        if used > max {
            break;
        }
        end = i + g.len();
    }
    &s[..end]
}

/// The longest suffix of `s` at most `max` columns wide.
fn suffix_within(s: &str, max: usize) -> &str {
    let mut used = 0;
    let mut start = s.len();
    for (i, g) in s.grapheme_indices(true).rev() {
        used += text::width(g);
        if used > max {
            break;
        }
        start = i;
    }
    &s[start..]
}

impl Marker {
    /// The text between the brackets.
    pub fn text(&self, ellipsis: &str) -> String {
        match self {
            Marker::You => YOU.to_owned(),
            Marker::OwnOtherDevice => OTHER_DEVICE.to_owned(),
            Marker::Unverified => UNVERIFIED_NAME.to_owned(),
            Marker::UserId(id) => id.text(ellipsis),
        }
    }

    /// The text in at most `max` columns. A user id is cut in the middle
    /// ([`IdMarker::short_text`]); the screen's own words from the end.
    fn short_text(&self, max: usize, ellipsis: &str) -> String {
        match self {
            Marker::UserId(id) => id.short_text(max, ellipsis),
            other => text::truncate(&other.text(ellipsis), max, ellipsis).0,
        }
    }
}

/// A peer's label: its name and what the screen says about it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Label {
    /// Sanitized, bracket free. Empty when only the marker is shown.
    pub name: String,
    pub marker: Option<Marker>,
    /// This is the meeting's host (by relay-verified user id).
    pub host: bool,
}

impl Label {
    /// The whole text between the brackets, if anything is bracketed.
    pub fn marker_text(&self, ellipsis: &str) -> Option<String> {
        match (&self.marker, self.host) {
            (None, false) => None,
            (None, true) => Some(HOST.to_owned()),
            (Some(Marker::UserId(id)), true) => Some(format!("{HOST}, {}", id.text(ellipsis))),
            (Some(marker), true) => Some(format!("{}, {HOST}", marker.text(ellipsis))),
            (Some(marker), false) => Some(marker.text(ellipsis)),
        }
    }

    /// The bracketed text in at most `max` columns: a user id keeps its
    /// tag and end (`host` goes first), the screen's own words are cut
    /// from the end.
    fn short_marker(&self, max: usize, ellipsis: &str) -> String {
        match &self.marker {
            Some(Marker::UserId(id)) => {
                let prefix = format!("{HOST}, ");
                // `host` stays only while the id keeps a dozen columns.
                if self.host && max >= text::width(&prefix) + 12 {
                    let rest = max - text::width(&prefix);
                    format!("{prefix}{}", id.short_text(rest, ellipsis))
                } else {
                    id.short_text(max, ellipsis)
                }
            }
            Some(marker) if !self.host => marker.short_text(max, ellipsis),
            _ => {
                let full = self.marker_text(ellipsis).unwrap_or_default();
                text::truncate(&full, max, ellipsis).0
            }
        }
    }

    /// A waiting-room row: the name and always the user id, since the host
    /// decides whom to let in by who they are, not by what they typed.
    pub fn waiting(name: &str, user_id: &str) -> Self {
        Label {
            name: bracket_free(name),
            marker: Some(Marker::UserId(IdMarker::at_level(user_id, WHOLE_ID))),
            host: false,
        }
    }

    /// A name without a marker. `name` must already be sanitized.
    pub fn named(name: &str) -> Self {
        Label {
            name: bracket_free(name),
            marker: None,
            host: false,
        }
    }

    /// Our own roster row.
    pub fn you() -> Self {
        Label {
            name: String::new(),
            marker: Some(Marker::You),
            host: false,
        }
    }

    /// Our own roster row, as host when `host`.
    pub fn you_hosting(host: bool) -> Self {
        Label {
            host,
            ..Label::you()
        }
    }

    /// A peer the relay has not announced. Never host.
    pub fn unverified() -> Self {
        Label {
            name: String::new(),
            marker: Some(Marker::Unverified),
            host: false,
        }
    }
}

/// `name [marker]`, for plain-text output (the headless `call` mode).
impl fmt::Display for Label {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.name)?;
        if let Some(marker) = self.marker_text("…") {
            if !self.name.is_empty() {
                f.write_str(" ")?;
            }
            write!(f, "{OPEN}{marker}{CLOSE}")?;
        }
        Ok(())
    }
}

/// What `c` reads as, if it is a bracket: `(` for an opening one, `)` for
/// a closing one.
///
/// - every general category Ps (open) and Pe (close) character: `[`, `⟦`,
///   `⁅`, `⸢`, `〔`, fullwidth `［`, ...;
/// - the Pi/Pf (initial/final quote) characters of Supplemental
///   Punctuation, U+2E00..U+2E7F: these are the substitution,
///   transposition and half brackets (`⸂⸃`, `⸌⸍`, `⸜⸝`, `⸠⸡`), drawn as
///   corner brackets;
/// - the bracket pieces of Miscellaneous Technical (`⎛⎞`, `⎡⎤`, `⎧⎫`,
///   U+239B..U+23AD), which are math symbols (Sm) but draw as halves of a
///   tall bracket.
///
/// Quotation marks stay what they are, even the ones Unicode files as Ps
/// or Pe (`‚` U+201A, `„` U+201E, `⹂` U+2E42, `〝〞〟` U+301D..U+301F), and
/// so do the ordinary Pi/Pf quotes (`«»`, `‹›`, `“”`, `‘’`): they do not
/// read as a bracket, and names use them (`O’Brien`, a quoted nickname).
fn bracket_kind(c: char) -> Option<char> {
    use unicode_properties::{GeneralCategory as Category, UnicodeGeneralCategory};
    match c {
        '\u{201A}' | '\u{201E}' | '\u{2E42}' | '\u{301D}'..='\u{301F}' => None,
        '\u{239B}'..='\u{239D}' | '\u{23A1}'..='\u{23A3}' | '\u{23A7}'..='\u{23A9}' => Some('('),
        '\u{239E}'..='\u{23A0}' | '\u{23A4}'..='\u{23A6}' | '\u{23AB}'..='\u{23AD}' => Some(')'),
        _ => match c.general_category() {
            Category::OpenPunctuation => Some('('),
            Category::ClosePunctuation => Some(')'),
            Category::InitialPunctuation if ('\u{2E00}'..='\u{2E7F}').contains(&c) => Some('('),
            Category::FinalPunctuation if ('\u{2E00}'..='\u{2E7F}').contains(&c) => Some(')'),
            _ => None,
        },
    }
}

/// `name` with every bracket (see [`bracket_kind`]) swapped for a
/// parenthesis, so it can never hold something drawn like a marker.
pub(crate) fn bracket_free(name: &str) -> String {
    name.chars().map(|c| bracket_kind(c).unwrap_or(c)).collect()
}

/// True when a bracket-free name ends in a parenthesised group: the shape
/// of a marker, so the peer's user id goes after it.
fn ends_with_group(name: &str) -> bool {
    name.trim_end().ends_with(')')
}

/// `text`'s non-empty [`lookalike_keys`], each with its position: two texts
/// look alike when they share one. The keys hold only letters and digits, so
/// `you.`, `you!` and `y o u` share `you`'s.
fn name_keys(text: &str) -> impl Iterator<Item = (usize, String)> {
    lookalike_keys(text)
        .into_iter()
        .enumerate()
        .filter(|(_, key)| !key.is_empty())
}

/// Keys a name may not hold (`equal`) or hold inside one of its own at the
/// same position (`within`).
struct Reserved {
    equal: Vec<(usize, String)>,
    within: Vec<(usize, String)>,
}

fn reserved() -> &'static Reserved {
    static RESERVED: OnceLock<Reserved> = OnceLock::new();
    RESERVED.get_or_init(|| Reserved {
        equal: [YOU, "me", HOST].into_iter().flat_map(name_keys).collect(),
        within: ["other device", "unverified", UNVERIFIED_NAME]
            .into_iter()
            .flat_map(name_keys)
            .collect(),
    })
}

/// True when `text` is, or could be read as, one of the screen's own words:
/// `You` (or `me`) give or take punctuation and spaces, anything containing
/// "other device" or the unverified placeholder, or a marker bracket.
pub fn imitates_reserved(text: &str) -> bool {
    let reserved = reserved();
    text.contains(OPEN)
        || text.contains(CLOSE)
        || name_keys(text).any(|(at, key)| {
            reserved
                .equal
                .iter()
                .any(|(i, word)| *i == at && *word == key)
                || reserved
                    .within
                    .iter()
                    .any(|(i, word)| *i == at && key.contains(word.as_str()))
        })
}

/// 64-bit FNV-1a: a stable, dependency-free hash for the id tag. Not a
/// security boundary; it only has to tell two ids apart on screen.
fn fnv1a(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |h, b| {
        (h ^ u64::from(*b)).wrapping_mul(0x0000_0100_0000_01b3)
    })
}

/// One peer as [`label_peers`] reads it.
#[derive(Clone, Copy, Debug)]
pub struct PeerName<'a> {
    /// The relay-verified user id; `None` for an unverified peer.
    pub user_id: Option<&'a str>,
    /// Already sanitized, with fallbacks applied.
    pub name: &'a str,
}

/// Labels for a roster, in order. `me` is our own verified user id and
/// `my_name` our own display name, when known.
///
/// - unverified: the placeholder marker alone, whatever it claims;
/// - verified with our user id: its name and [`Marker::OwnOtherDevice`];
/// - verified, and its name looks like another verified user's name (ours
///   counts, through `my_name`), like one of the screen's own words, or
///   ends in a bracketed group: its name and its user id;
/// - otherwise its name alone.
///
/// User id markers are lengthened until no two look alike, and none looks
/// like `me`.
///
/// Linear in the roster: names are grouped through a `HashMap` on their
/// lookalike keys, never compared pairwise.
pub fn label_peers(peers: &[PeerName<'_>], me: Option<&str>, my_name: Option<&str>) -> Vec<Label> {
    let names: Vec<Option<String>> = peers
        .iter()
        .map(|p| p.user_id.map(|_| bracket_free(p.name)))
        .collect();
    let keyed = |name: &str| name_keys(name).collect::<Vec<_>>();
    let keys: Vec<Vec<(usize, String)>> = names
        .iter()
        .map(|name| name.as_deref().map(keyed).unwrap_or_default())
        .collect();
    let mine = me
        .zip(my_name)
        .map(|(id, name)| (id, keyed(&bracket_free(name))));
    // Per key: the one user id seen with it, or `None` once a second one is.
    let mut owners: HashMap<&(usize, String), Option<&str>> =
        HashMap::with_capacity(3 * (peers.len() + 1));
    let held = peers
        .iter()
        .zip(&keys)
        .filter_map(|(peer, keys)| Some((peer.user_id?, keys)))
        .chain(mine.iter().map(|(id, keys)| (*id, keys)));
    for (id, keys) in held {
        for key in keys {
            owners
                .entry(key)
                .and_modify(|owner| {
                    if *owner != Some(id) {
                        *owner = None;
                    }
                })
                .or_insert(Some(id));
        }
    }

    let mut labels = Vec::with_capacity(peers.len());
    let mut needs_id = Vec::new();
    for (i, ((peer, keys), name)) in peers.iter().zip(&keys).zip(names).enumerate() {
        let (Some(id), Some(name)) = (peer.user_id, name) else {
            labels.push(Label::unverified());
            continue;
        };
        let marker = if me == Some(id) {
            Some(Marker::OwnOtherDevice)
        } else {
            if keys.iter().any(|key| owners.get(key) == Some(&None))
                || imitates_reserved(&name)
                || ends_with_group(&name)
            {
                needs_id.push((i, id));
            }
            None
        };
        labels.push(Label {
            name,
            marker,
            host: false,
        });
    }
    for (i, marker) in id_markers(&needs_id, me.as_slice(), 0) {
        labels[i].marker = Some(Marker::UserId(marker));
    }
    labels
}

/// Labels for waiting-room rows, in order: each `(name, user id)` with its
/// whole user id, since the host admits people by who they are, not by
/// what they typed. A waiter whose name or id looks like a verified
/// roster member's (or ours: `me`, `my_name`) has its id lengthened
/// against theirs, a hash tag included if need be, until the two read
/// differently. Linear in the roster.
pub fn label_waiters(
    waiters: &[(&str, &str)],
    roster: &[PeerName<'_>],
    me: Option<&str>,
    my_name: Option<&str>,
) -> Vec<Label> {
    let mine = me.map(|id| (id, my_name.map(bracket_free)));
    let known = roster
        .iter()
        .filter_map(|peer| peer.user_id.map(|id| (id, Some(bracket_free(peer.name)))))
        .chain(mine);
    let id_keys = |id: &str| name_keys(&IdMarker::at_level(id, WHOLE_ID).text("…"));
    // Who is known by each name key and each whole-id key.
    let mut by_name: HashMap<(usize, String), Vec<&str>> = HashMap::new();
    let mut by_id: HashMap<(usize, String), Vec<&str>> = HashMap::new();
    for (id, name) in known {
        for key in name.as_deref().into_iter().flat_map(name_keys) {
            by_name.entry(key).or_default().push(id);
        }
        for key in id_keys(id) {
            by_id.entry(key).or_default().push(id);
        }
    }
    let mut rivals: Vec<&str> = Vec::new();
    let entries: Vec<(usize, &str)> = waiters.iter().map(|(_, id)| *id).enumerate().collect();
    for (name, id) in waiters {
        let near_name = name_keys(&bracket_free(name)).filter_map(|key| by_name.get(&key));
        let near_id = id_keys(id).filter_map(|key| by_id.get(&key));
        for other in near_name.chain(near_id).flatten() {
            if other != id && !rivals.contains(other) {
                rivals.push(other);
            }
        }
    }
    let markers: HashMap<usize, IdMarker> = id_markers(&entries, &rivals, WHOLE_ID)
        .into_iter()
        .collect();
    waiters
        .iter()
        .enumerate()
        .map(|(i, (name, id))| Label {
            name: bracket_free(name),
            marker: Some(Marker::UserId(
                markers
                    .get(&i)
                    .cloned()
                    .unwrap_or_else(|| IdMarker::at_level(id, WHOLE_ID)),
            )),
            host: false,
        })
        .collect()
}

/// The [`IdMarker`] level that shows a user id whole.
const WHOLE_ID: u8 = 2;

/// A marker for each `(index, user id)`, from `min_level` up, lengthened
/// until no two different ids look the same (share a lookalike key, or have
/// the same text).
/// `others` (our own id, a roster member a waiter imitates) take part
/// without being shown, so no marker looks like theirs.
fn id_markers(peers: &[(usize, &str)], others: &[&str], min_level: u8) -> Vec<(usize, IdMarker)> {
    if peers.is_empty() {
        return Vec::new();
    }
    // One level per distinct id: the same user on two sessions shows the
    // same marker.
    let mut level: HashMap<&str, u8> = peers
        .iter()
        .map(|(_, id)| *id)
        .chain(others.iter().copied())
        .map(|id| (id, min_level))
        .collect();
    // Every pass that bumps raises some level, and levels stop at
    // `MAX_LEVEL`, so this ends; it ends only on a pass with no bump, so
    // the markers it returns are the ones it checked.
    let markers = loop {
        let markers: HashMap<&str, IdMarker> = level
            .iter()
            .map(|(id, l)| (*id, IdMarker::at_level(id, *l)))
            .collect();
        let mut seen: HashMap<(usize, String), Vec<&str>> = HashMap::new();
        for (id, marker) in &markers {
            let text = marker.text("…");
            // Position 3 is the text itself, so texts without a letter or
            // digit are told apart too.
            for key in name_keys(&text).chain([(3, text.clone())]) {
                seen.entry(key).or_default().push(id);
            }
        }
        let clashing: HashSet<&str> = seen
            .values()
            .filter(|ids| ids.len() > 1)
            .flatten()
            .copied()
            .collect();
        let mut bumped = false;
        for id in clashing {
            let l = level.get_mut(id).expect("every marked id has a level");
            if *l < MAX_LEVEL {
                *l += 1;
                bumped = true;
            }
        }
        if !bumped {
            break markers;
        }
    };
    peers
        .iter()
        .map(|(i, id)| (*i, markers[id].clone()))
        .collect()
}

/// A label laid out in some number of columns.
#[derive(Debug, PartialEq, Eq)]
pub struct Fitted {
    /// The name part, possibly truncated; empty when only the marker fits.
    pub name: String,
    pub name_w: usize,
    /// `[marker]`, possibly shortened.
    pub marker: Option<(String, usize)>,
}

/// Columns a label takes in full.
pub fn full_width(label: &Label, ellipsis: &str) -> usize {
    let name_w = text::width(&label.name);
    match label.marker_text(ellipsis) {
        None => name_w,
        Some(m) => {
            let marker_w = text::width(&bracketed(&m));
            if name_w == 0 {
                marker_w
            } else {
                name_w + 1 + marker_w
            }
        }
    }
}

/// Fewest columns worth giving a label before a caption drops its flag: a
/// name cut to one letter and an ellipsis, the screen's own marker cut to
/// `[…]`, or a user id marker whole (a shortened id is the one thing two
/// lookalikes must not share, so the flag goes first).
pub fn min_width(label: &Label, ellipsis: &str) -> usize {
    match &label.marker {
        Some(Marker::UserId(id)) => text::width(&bracketed(&id.text(ellipsis))),
        Some(_) => 3,
        None if label.host => 3,
        None => 2,
    }
}

fn bracketed(s: &str) -> String {
    format!("{OPEN}{s}{CLOSE}")
}

/// `name` in `budget` columns: whole, or its first graphemes and an
/// ellipsis. `None` when not even the first grapheme and the ellipsis fit,
/// so a wide name never shrinks to a bare ellipsis.
fn fit_name(name: &str, budget: usize, ellipsis: &str) -> Option<(String, usize)> {
    let name_w = text::width(name);
    if name_w <= budget {
        return Some((name.to_owned(), name_w));
    }
    let first_w = name.graphemes(true).next().map_or(0, text::width);
    (first_w + text::width(ellipsis) <= budget).then(|| text::truncate(name, budget, ellipsis))
}

/// Lay `label` out in `budget` columns. The marker is the last thing to
/// go: the name is truncated first (down to one grapheme and an ellipsis),
/// then dropped, then the marker text is shortened inside its brackets
/// (`[you, oth…]`; a user id keeps its tag and end, `[ali…example #1a2b]`;
/// at the narrowest `[…]`). Under three columns a marked label draws
/// nothing rather than a name without its marker.
pub fn fit(label: &Label, budget: usize, ellipsis: &str) -> Fitted {
    let Some(marker_text) = label.marker_text(ellipsis) else {
        let (name, name_w) = fit_name(&label.name, budget, ellipsis).unwrap_or_default();
        return Fitted {
            name,
            name_w,
            marker: None,
        };
    };
    let full = bracketed(&marker_text);
    let marker_w = text::width(&full);
    let name_room = budget.checked_sub(marker_w + 1);
    if let Some((name, name_w)) = name_room
        .filter(|_| !label.name.is_empty())
        .and_then(|room| fit_name(&label.name, room, ellipsis))
    {
        return Fitted {
            name,
            name_w,
            marker: Some((full, marker_w)),
        };
    }
    let marker = if marker_w <= budget {
        Some((full, marker_w))
    } else if budget >= 3 {
        let inner = budget - 2;
        let short = if inner <= text::width(ellipsis) {
            ellipsis.to_owned()
        } else {
            label.short_marker(inner, ellipsis)
        };
        let short = bracketed(&short);
        let w = text::width(&short);
        Some((short, w))
    } else {
        None
    };
    Fitted {
        name: String::new(),
        name_w: 0,
        marker,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use videocall_types::validation::is_lookalike;

    fn v<'a>(id: &'a str, name: &'a str) -> PeerName<'a> {
        PeerName {
            user_id: Some(id),
            name,
        }
    }

    fn shown(labels: &[Label]) -> Vec<String> {
        labels.iter().map(ToString::to_string).collect()
    }

    // Markers are structured, never text a name can carry.

    #[test]
    fn a_name_cannot_carry_marker_brackets() {
        let labels = label_peers(
            &[v("eve@x", "Dario [you, other device]")],
            Some("me@x"),
            None,
        );
        assert!(!labels[0].name.contains(OPEN) && !labels[0].name.contains(CLOSE));
        assert_eq!(labels[0].name, "Dario (you, other device)");
        // And it imitates a marker, so it carries its real one.
        assert_eq!(shown(&labels), ["Dario (you, other device) [eve@x]"]);
    }

    #[test]
    fn names_that_imitate_the_screens_words_get_their_user_id() {
        let peers = [
            v("a@x", "You"),
            v("b@x", "yоu"), // Cyrillic о
            v("c@x", UNVERIFIED_NAME),
            v("d@x", "Dario (you, other device)"),
            v("e@x", "Alice ［alice@corp.com］"), // fullwidth brackets
            v("f@x", "Unverified"),
        ];
        let labels = label_peers(&peers, Some("me@x"), None);
        for (label, peer) in labels.iter().zip(&peers) {
            match &label.marker {
                Some(Marker::UserId(id)) => {
                    assert_eq!(id.text("…"), peer.user_id.unwrap(), "{label}")
                }
                other => panic!("{label}: {other:?}"),
            }
        }
    }

    #[test]
    fn ordinary_names_stay_bare() {
        let peers = [
            v("a@x", "Youssef"),
            // A group that is not at the end is not a marker's shape.
            v("b@x", "Bob (Sales) Smith"),
            v("c@x", "Yvonne"),
            v("d@x", "Ana \u{201C}Nan\u{201D}"),
            v("e@x", "Mea"),
            v("f@x", "Yours truly"),
        ];
        let labels = label_peers(&peers, None, None);
        assert!(labels.iter().all(|l| l.marker.is_none()), "{labels:?}");
    }

    #[test]
    fn our_other_device_is_known_by_user_id_never_by_name() {
        let peers = [
            v("me@x", "Dario"),
            v("eve@x", "Dario"),
            PeerName {
                user_id: None,
                name: "Dario",
            },
        ];
        let labels = label_peers(&peers, Some("me@x"), None);
        assert_eq!(labels[0].marker, Some(Marker::OwnOtherDevice));
        assert_eq!(
            shown(&labels),
            [
                "Dario [you, other device]",
                "Dario [eve@x]",
                "[Unverified participant]",
            ]
        );
        assert_eq!(
            labels[2].name, "",
            "an unverified peer shows no claimed name"
        );
    }

    // Same-name detection on the shared lookalike rule.

    #[test]
    fn lookalike_names_are_one_name() {
        for name in ["\u{410}lice", "alice", "ALICE", "Alıce"] {
            assert!(is_lookalike(name, "Alice"), "{name}");
        }
        // Sanitize composes and drops variation selectors before this.
        let jose = text::sanitize("Jose\u{301}", 64);
        assert!(is_lookalike(&jose, "Jos\u{e9}"));
        assert!(is_lookalike(&text::sanitize("Alice\u{FE0F}", 64), "Alice"));
        assert!(!is_lookalike("Alice", "Alicia"));
    }

    #[test]
    fn lookalike_verified_peers_get_a_user_id_each() {
        let peers = [
            v("alice@corp", "Alice"),
            v("mallory@evil", "\u{410}lice"),
            v("bo@x", "Bo"),
        ];
        let labels = label_peers(&peers, None, None);
        assert_eq!(
            shown(&labels),
            ["Alice [alice@corp]", "\u{410}lice [mallory@evil]", "Bo",]
        );
        // The same user on two sessions is one person: no marker.
        let labels = label_peers(&[v("a@x", "Ana"), v("a@x", "ana")], None, None);
        assert!(labels.iter().all(|l| l.marker.is_none()));
    }

    // Ids that share a prefix stay apart.

    #[test]
    fn long_ids_show_head_and_tail() {
        let id = "auth0|1234567890abcdefghij-tail-0001";
        let marker = IdMarker::at_level(id, 0);
        assert_eq!(marker.text("…"), "auth0|123456…j-tail-0001");
        assert_eq!(marker.text("~"), "auth0|123456~j-tail-0001");
    }

    #[test]
    fn ids_that_still_look_alike_are_lengthened_until_they_differ() {
        let a = "auth0|1234567890abcdefXXXXXXXXXXXXXXXXXXXX-tail-0001";
        let b = "auth0|1234567890abcdefYYYYYYYYYYYYYYYYYYYY-tail-0001";
        let peers = [v(a, "Sam"), v(b, "Sam")];
        let labels = label_peers(&peers, None, None);
        let texts: Vec<String> = labels
            .iter()
            .map(|l| l.marker.as_ref().unwrap().text("…"))
            .collect();
        assert!(!is_lookalike(&texts[0], &texts[1]), "{texts:?}");
        // Ids that sanitize to the same text get a stable hash tag.
        let peers = [v("ana@x", "Ana"), v("ana@x\u{1b}[0m", "Ana")];
        let labels = label_peers(&peers, None, None);
        let texts: Vec<String> = labels
            .iter()
            .map(|l| l.marker.as_ref().unwrap().text("…"))
            .collect();
        assert_ne!(texts[0], texts[1]);
        assert!(texts[0].starts_with("ana@x #") && texts[1].starts_with("ana@x #"));
        assert_eq!(texts, {
            let again = label_peers(&peers, None, None);
            again
                .iter()
                .map(|l| l.marker.as_ref().unwrap().text("…"))
                .collect::<Vec<_>>()
        });
        // Confusable ids (`rn` against `m`) are lengthened too.
        let peers = [v("rn@x", "Kim"), v("m@x", "Kim")];
        let texts: Vec<String> = label_peers(&peers, None, None)
            .iter()
            .map(|l| l.marker.as_ref().unwrap().text("…"))
            .collect();
        assert!(!is_lookalike(&texts[0], &texts[1]), "{texts:?}");
    }

    #[test]
    fn id_markers_are_sanitized_bounded_and_bracket_free() {
        let id = format!("\u{1b}]0;x\u{7}]evil[{}", "z".repeat(500));
        let text = IdMarker::at_level(&id, MAX_LEVEL).text("…");
        assert!(!text.contains(CLOSE) && !text.contains(OPEN));
        assert!(!text.chars().any(char::is_control));
        assert!(text::width(&text) <= MAX_ID_GRAPHEMES + 18, "{text}");
        // An id that reads like our own marker says it is an id.
        let text = IdMarker::at_level("you, other device", 0).text("…");
        assert_eq!(text, "id: you, other device");
    }

    // The marker is the last thing to go.

    fn fitted(label: &Label, budget: usize) -> String {
        let f = fit(label, budget, "…");
        let mut out = f.name.clone();
        if let Some((m, _)) = &f.marker {
            if !out.is_empty() {
                out.push(' ');
            }
            out.push_str(m);
        }
        assert!(text::width(&out) <= budget, "{out:?} > {budget}");
        out
    }

    #[test]
    fn the_name_is_cut_before_the_marker() {
        let label = Label {
            name: "Dario Lencina".into(),
            marker: Some(Marker::OwnOtherDevice),
            host: false,
        };
        assert_eq!(fitted(&label, 40), "Dario Lencina [you, other device]");
        assert_eq!(fitted(&label, 25), "Dari… [you, other device]");
        assert_eq!(fitted(&label, 22), "D… [you, other device]");
        // Too narrow for a letter and the marker: the marker alone.
        assert_eq!(fitted(&label, 21), "[you, other device]");
        assert_eq!(fitted(&label, 19), "[you, other device]");
        // Narrower: the marker text shortens inside its brackets.
        assert_eq!(fitted(&label, 10), "[you, ot…]");
        assert_eq!(fitted(&label, 3), "[…]");
        assert_eq!(fitted(&label, 2), "");
        assert_eq!(fitted(&label, 0), "");
    }

    fn marker_texts(labels: &[Label]) -> Vec<String> {
        labels
            .iter()
            .map(|l| l.marker.as_ref().expect("marked").text("…"))
            .collect()
    }

    // Every opening and closing bracket, not only ASCII.
    #[test]
    fn lookalike_brackets_become_parentheses() {
        for (name, want) in [
            ("Alice \u{2045}alice@corp\u{2046}", "Alice (alice@corp)"),
            ("Dario \u{2E22}you\u{2E23}", "Dario (you)"),
            ("Dario \u{27E6}you\u{27E7}", "Dario (you)"),
            ("Dario \u{3014}you\u{3015}", "Dario (you)"),
            ("Dario \u{23A1}you\u{23A4}", "Dario (you)"),
            ("Dario \u{2E0C}you\u{2E0D}", "Dario (you)"),
        ] {
            assert_eq!(Label::named(name).name, want, "{name}");
            let labels = label_peers(&[v("eve@x", name)], Some("me@x"), None);
            assert_eq!(marker_texts(&labels), ["eve@x"], "{name}");
        }
        // Ordinary quotes are not brackets.
        let quoted = "Ana \u{201C}Nan\u{201D} O\u{2019}Brien \u{201E}x\u{201C}";
        assert_eq!(Label::named(quoted).name, quoted);
        // Ids get the same treatment inside the marker.
        let text = IdMarker::at_level("\u{27E6}root\u{27E7}@x", 0).text("…");
        assert_eq!(text, "(root)@x");
    }

    // Capital I, small l, 1 and | are one letter; case changes before the
    // skeleton, so `Ian` and `Lan` stay apart.
    #[test]
    fn capital_i_meets_small_l() {
        for name in ["AIice", "A1ice", "A|ice", "ALICE", "alice"] {
            assert!(is_lookalike(name, "Alice"), "{name}");
        }
        let labels = label_peers(&[v("ian@x", "Ian"), v("lan@x", "Lan")], None, None);
        assert_eq!(shown(&labels), ["Ian", "Lan"]);
        let labels = label_peers(&[v("alice@corp", "Alice"), v("mal@x", "AIice")], None, None);
        assert_eq!(marker_texts(&labels), ["alice@corp", "mal@x"]);
        // Ids that differ only in I against l are lengthened apart.
        let labels = label_peers(
            &[v("alice@corp", "Ann"), v("aIice@corp", "Ann")],
            None,
            None,
        );
        let texts = marker_texts(&labels);
        assert!(!is_lookalike(&texts[0], &texts[1]), "{texts:?}");
    }

    // Our own name and id are in the collision sets.
    #[test]
    fn our_own_name_and_id_are_in_the_collision_sets() {
        for name in ["Dario", "DarIo", "Dar\u{456}o"] {
            let labels = label_peers(&[v("eve@x", name)], Some("me@x"), Some("Dario"));
            assert_eq!(marker_texts(&labels), ["eve@x"], "{name}");
        }
        // Our other device with our name is still just our other device.
        let labels = label_peers(&[v("me@x", "Dario")], Some("me@x"), Some("Dario"));
        assert_eq!(shown(&labels), ["Dario [you, other device]"]);
        // Without our name a lone "Dario" stays bare.
        let labels = label_peers(&[v("eve@x", "Dario")], Some("me@x"), None);
        assert_eq!(shown(&labels), ["Dario"]);
        // An id that sanitizes to ours never shows as a bare copy of it.
        let labels = label_peers(
            &[v("me@x\u{200B}", "Ana"), v("b@x", "Ana")],
            Some("me@x"),
            None,
        );
        let texts = marker_texts(&labels);
        assert!(!is_lookalike(&texts[0], "me@x"), "{texts:?}");
        assert_eq!(texts[1], "b@x");
    }

    // Punctuation and near-miss marker shapes.
    #[test]
    fn near_misses_of_the_screens_words_get_their_user_id() {
        for name in [
            "you.",
            "YOU!",
            "me",
            "You (me)",
            "Dario (you, othr device)",
            "Ana (admin)",
        ] {
            let labels = label_peers(&[v("eve@x", name)], Some("me@x"), None);
            assert_eq!(marker_texts(&labels), ["eve@x"], "{name}");
        }
    }

    // A shortened id keeps its tail and tag.
    #[test]
    fn shortened_lookalike_ids_still_differ() {
        let peers = [
            v("alice.anderson@corp.example", "Alice"),
            v("aIice.anderson@corp.example", "Alice"),
        ];
        let labels = label_peers(&peers, None, None);
        let (a, b) = (fitted(&labels[0], 20), fitted(&labels[1], 20));
        assert!(!is_lookalike(&a, &b), "{a} / {b}");
        assert!(a.contains(" #") && a.ends_with(CLOSE), "{a}");
        // Ids that differ at the start keep a bit of the start too.
        let labels = label_peers(
            &[
                v("bob.builder@corp.example.com", "Sam"),
                v("rob.builder@corp.example.com", "Sam"),
            ],
            None,
            None,
        );
        assert_ne!(fitted(&labels[0], 14), fitted(&labels[1], 14));
    }

    // Escalation ends with distinct markers.
    #[test]
    fn many_ids_that_sanitize_alike_all_differ() {
        let ids: Vec<String> = (0..100).map(|i| format!("ana@x\u{1b}[{i}m")).collect();
        let peers: Vec<PeerName<'_>> = ids.iter().map(|id| v(id, "Ana")).collect();
        let texts = marker_texts(&label_peers(&peers, None, None));
        for (i, a) in texts.iter().enumerate() {
            for b in &texts[i + 1..] {
                assert!(!is_lookalike(a, b), "{a} / {b}");
            }
        }
        // One user on two sessions: one untagged marker.
        let labels = label_peers(
            &[v("a@x", "Ana"), v("a@x", "Ana"), v("b@x", "Ana")],
            None,
            None,
        );
        assert_eq!(shown(&labels), ["Ana [a@x]", "Ana [a@x]", "Ana [b@x]"]);
    }

    // A name never shrinks to a bare ellipsis.
    #[test]
    fn a_wide_name_is_dropped_rather_than_shown_as_an_ellipsis() {
        assert_eq!(fitted(&Label::named("佐藤花子"), 2), "");
        assert_eq!(fitted(&Label::named("佐藤花子"), 3), "佐…");
        let label = Label {
            name: "佐藤".into(),
            marker: Some(Marker::You),
            host: false,
        };
        assert_eq!(fitted(&label, 8), "[you]");
        assert_eq!(fitted(&label, 9), "佐… [you]");
        assert_eq!(fitted(&label, 10), "佐藤 [you]");
    }

    // One key whatever the bracket.
    #[test]
    fn brackets_do_not_split_a_name() {
        let labels = label_peers(
            &[v("a@x", "Alice (x) Chen"), v("b@x", "Alice [x] Chen")],
            None,
            None,
        );
        assert_eq!(marker_texts(&labels), ["a@x", "b@x"]);
    }

    // An id that sanitizes to nothing.
    #[test]
    fn an_empty_id_shows_a_question_mark_and_a_tag() {
        let a = IdMarker::at_level("\u{1b}[0m", 0).text("…");
        let b = IdMarker::at_level("\u{200B}", 0).text("…");
        assert!(a.starts_with("? #") && b.starts_with("? #"), "{a} {b}");
        assert_ne!(a, b);
    }

    #[test]
    fn marker_only_labels_fit_too() {
        assert_eq!(fitted(&Label::unverified(), 40), "[Unverified participant]");
        assert_eq!(fitted(&Label::unverified(), 12), "[Unverifie…]");
        assert_eq!(fitted(&Label::you(), 5), "[you]");
        assert_eq!(fitted(&Label::named("Alice Chen"), 6), "Alice…");
        assert_eq!(full_width(&Label::you(), "…"), 5);
    }

    #[test]
    fn the_host_badge_joins_the_other_markers() {
        let mut alice = Label::named("Alice");
        alice.host = true;
        assert_eq!(alice.to_string(), "Alice [host]");
        assert_eq!(Label::you_hosting(true).to_string(), "[you, host]");
        let mut other = Label {
            name: "Me".into(),
            marker: Some(Marker::OwnOtherDevice),
            host: true,
        };
        assert_eq!(other.to_string(), "Me [you, other device, host]");
        other.marker = Some(Marker::UserId(IdMarker::at_level("alice@corp.com", 0)));
        assert_eq!(other.to_string(), "Me [host, alice@corp.com]");
        // Short of room, the id keeps its end and `host` goes first.
        let id = Label {
            name: String::new(),
            marker: Some(Marker::UserId(IdMarker::at_level("alice@corp.com", 0))),
            host: true,
        };
        assert_eq!(fitted(&id, 12), "[alic…p.com]");
        assert_eq!(fitted(&Label::you_hosting(true), 40), "[you, host]");
    }

    #[test]
    fn a_name_that_reads_host_gets_its_user_id() {
        let labels = label_peers(&[v("h@x", "Host"), v("g@x", "Ghost")], None, None);
        assert_eq!(shown(&labels), ["Host [h@x]", "Ghost"]);
    }

    /// A waiting row shows the whole id, however long, and a waiter
    /// imitating someone in the call (or us) by name or id gets an id that
    /// reads differently from theirs.
    #[test]
    fn a_waiting_row_shows_the_whole_id_and_lookalikes_escalate() {
        let long = "first.middle.last@a-long-company-domain.example";
        let rows = label_waiters(&[("Pat", long)], &[], None, None);
        assert_eq!(rows[0].to_string(), format!("Pat [{long}]"));
        // Mallory names herself Alice, who is in the call: ids are whole
        // and distinct already, so nothing more is added.
        let roster = [v("alice@corp.com", "Alice")];
        let rows = label_waiters(&[("Alice", "mallory@x")], &roster, None, None);
        assert_eq!(rows[0].to_string(), "Alice [mallory@x]");
        // Mallory takes a lookalike id too: the ids are tagged apart.
        let rows = label_waiters(&[("Alice", "aIice@corp.com")], &roster, None, None);
        let shown = rows[0].to_string();
        assert!(shown.starts_with("Alice [aIice@corp.com #"), "{shown}");
        // Against our own name and id, as host.
        let rows = label_waiters(&[("Dario", "dar1o@x")], &[], Some("dario@x"), Some("Dario"));
        assert!(rows[0].to_string().contains(" #"), "{}", rows[0]);
        // Unrelated waiters are untouched.
        let rows = label_waiters(
            &[("Erin", "erin@x")],
            &roster,
            Some("dario@x"),
            Some("Dario"),
        );
        assert_eq!(rows[0].to_string(), "Erin [erin@x]");
    }

    #[test]
    fn a_waiting_row_always_shows_the_user_id() {
        assert_eq!(
            Label::waiting("Dave [you]", "dave@x").to_string(),
            "Dave (you) [dave@x]"
        );
    }
}
