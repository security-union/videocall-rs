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

//! Counts packets a producer could not queue and logs them at most once per second.

use std::time::{Duration, Instant};
use tracing::warn;

const LOG_INTERVAL: Duration = Duration::from_secs(1);

/// Per-producer tally of packets dropped by `try_send`.
pub struct DropLog {
    kind: &'static str,
    user_id: String,
    dropped: u64,
    last_log: Option<Instant>,
}

impl DropLog {
    /// `kind` names the media in the log line, for example "video".
    pub fn new(kind: &'static str, user_id: &str) -> Self {
        Self {
            kind,
            user_id: user_id.to_string(),
            dropped: 0,
            last_log: None,
        }
    }

    /// Records one dropped packet and logs the running count when a second
    /// has passed since the last log line.
    pub fn record(&mut self, error: &dyn std::fmt::Display) {
        if let Some(count) = self.count_drop(Instant::now()) {
            warn!(
                "Dropped {} {} packet(s) for {} since the last report: {}",
                count, self.kind, self.user_id, error
            );
        }
    }

    /// Adds one drop at `now`. Returns the number of drops to report when a
    /// log line is due (the first drop, then at most once per second), and
    /// resets the count.
    fn count_drop(&mut self, now: Instant) -> Option<u64> {
        self.dropped += 1;
        let due = self
            .last_log
            .is_none_or(|last| now.duration_since(last) >= LOG_INTERVAL);
        if !due {
            return None;
        }
        self.last_log = Some(now);
        Some(std::mem::take(&mut self.dropped))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn logs_first_drop_then_once_per_second_with_count() {
        let start = Instant::now();
        let mut log = DropLog::new("video", "link");
        assert_eq!(log.count_drop(start), Some(1));
        for ms in [10, 200, 999] {
            assert_eq!(log.count_drop(start + Duration::from_millis(ms)), None);
        }
        assert_eq!(log.count_drop(start + Duration::from_millis(1000)), Some(4));
        assert_eq!(log.count_drop(start + Duration::from_millis(1500)), None);
        assert_eq!(log.count_drop(start + Duration::from_millis(2100)), Some(2));
    }
}
