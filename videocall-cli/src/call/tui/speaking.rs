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

//! Speaking indicator debounce.
//!
//! A peer counts as speaking once its input has been active for 150 ms and
//! stops 600 ms after the input goes quiet, so the dot does not flicker on
//! every syllable. Speaker layout uses the "sustained" time to switch only
//! after 2 s of continuous speech.

use std::time::{Duration, Instant};

/// RMS level above which decoded audio counts as voice.
pub const LEVEL_THRESHOLD: f32 = 0.1;
/// Input must stay active this long before the dot lights.
pub const ATTACK: Duration = Duration::from_millis(150);
/// The dot stays lit this long after the input goes quiet.
pub const HANGOVER: Duration = Duration::from_millis(600);
/// Speech needed before speaker layout moves the big tile.
pub const SPEAKER_SWITCH: Duration = Duration::from_secs(2);

/// Read a level stored as `f32` bits, clamped to 0.0..=1.0 (NaN -> 0).
pub fn level_from_bits(bits: u32) -> f32 {
    let v = f32::from_bits(bits);
    if v.is_nan() {
        0.0
    } else {
        v.clamp(0.0, 1.0)
    }
}

/// Whether the raw inputs say "voice right now".
pub fn is_active(is_speaking: bool, level: f32) -> bool {
    is_speaking || level > LEVEL_THRESHOLD
}

#[derive(Clone, Debug, Default)]
pub struct Speaking {
    /// When the current run of active samples began.
    active_since: Option<Instant>,
    /// Last time an active sample was seen.
    last_active: Option<Instant>,
    /// When the debounced state turned on.
    speaking_since: Option<Instant>,
    /// Last level seen, for picking the loudest speaker.
    pub level: f32,
}

impl Speaking {
    /// Feed one sample. Returns the debounced state.
    pub fn update(&mut self, active: bool, level: f32, now: Instant) -> bool {
        self.level = level;
        if active {
            self.last_active = Some(now);
            let since = *self.active_since.get_or_insert(now);
            if self.speaking_since.is_none() && now.saturating_duration_since(since) >= ATTACK {
                self.speaking_since = Some(since);
            }
        } else {
            self.active_since = None;
            if let Some(last) = self.last_active {
                if now.saturating_duration_since(last) >= HANGOVER {
                    self.speaking_since = None;
                    self.last_active = None;
                }
            }
        }
        self.speaking_since.is_some()
    }

    pub fn is_speaking(&self) -> bool {
        self.speaking_since.is_some()
    }

    /// How long the debounced state has been on, hangover included.
    pub fn sustained(&self, now: Instant) -> Duration {
        self.speaking_since
            .map(|s| now.saturating_duration_since(s))
            .unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    #[test]
    fn needs_150ms_of_activity() {
        let t0 = Instant::now();
        let mut s = Speaking::default();
        assert!(!s.update(true, 0.5, t0));
        assert!(!s.update(true, 0.5, t0 + ms(100)));
        assert!(s.update(true, 0.5, t0 + ms(150)));
    }

    #[test]
    fn short_blips_never_light() {
        let t0 = Instant::now();
        let mut s = Speaking::default();
        for i in 0..10 {
            let base = t0 + ms(i * 200);
            assert!(!s.update(true, 0.5, base));
            assert!(!s.update(true, 0.5, base + ms(100)));
            assert!(!s.update(false, 0.0, base + ms(120)));
        }
    }

    #[test]
    fn hangover_holds_600ms() {
        let t0 = Instant::now();
        let mut s = Speaking::default();
        s.update(true, 0.5, t0);
        assert!(s.update(true, 0.5, t0 + ms(200)));
        assert!(s.update(false, 0.0, t0 + ms(300)));
        assert!(s.update(false, 0.0, t0 + ms(799)));
        assert!(!s.update(false, 0.0, t0 + ms(800)));
    }

    #[test]
    fn a_pause_inside_the_hangover_keeps_sustained_time() {
        let t0 = Instant::now();
        let mut s = Speaking::default();
        s.update(true, 0.5, t0);
        s.update(true, 0.5, t0 + ms(200));
        s.update(false, 0.0, t0 + ms(500));
        s.update(true, 0.5, t0 + ms(900));
        assert!(s.is_speaking());
        assert_eq!(s.sustained(t0 + ms(2100)), ms(2100));
    }

    #[test]
    fn level_bits_are_sanitized() {
        assert_eq!(level_from_bits(f32::NAN.to_bits()), 0.0);
        assert_eq!(level_from_bits(5.0f32.to_bits()), 1.0);
        assert_eq!(level_from_bits((-1.0f32).to_bits()), 0.0);
        assert_eq!(level_from_bits(0.25f32.to_bits()), 0.25);
    }

    #[test]
    fn heartbeat_or_level_activates() {
        assert!(is_active(true, 0.0));
        assert!(is_active(false, 0.2));
        assert!(!is_active(false, 0.1));
    }
}
