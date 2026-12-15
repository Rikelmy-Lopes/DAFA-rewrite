//! Sliding-window transfer speed measurement.

use std::collections::VecDeque;

use time::{Duration, OffsetDateTime};

/// Default window used to measure current transfer throughput.
pub const DEFAULT_SPEED_WINDOW: Duration = Duration::seconds(1);

#[derive(Debug, Clone, Copy)]
struct Sample {
    at: OffsetDateTime,
    bytes: u64,
}

/// Measures current throughput over a short sliding window.
#[derive(Debug, Clone)]
pub struct SpeedMeter {
    window: Duration,
    samples: VecDeque<Sample>,
}

impl SpeedMeter {
    /// Creates a meter that measures throughput over `window`.
    #[must_use]
    pub fn new(window: Duration) -> Self {
        Self {
            window: window.max(Duration::ZERO),
            samples: VecDeque::new(),
        }
    }

    /// Records cumulative session bytes at `at` and returns bytes per second.
    ///
    /// The rate only uses samples inside the window, so increases and drops
    /// in throughput replace the previous rate within one window.
    pub fn record(&mut self, mut at: OffsetDateTime, bytes: u64) -> u64 {
        let had_history = !self.samples.is_empty();
        if let Some(last) = self.samples.back() {
            if at < last.at {
                at = last.at;
            }
        }
        self.samples.push_back(Sample { at, bytes });
        let cutoff = at - self.window;
        while self.samples.len() > 1 {
            let Some(oldest) = self.samples.front() else {
                break;
            };
            if oldest.at < cutoff {
                self.samples.pop_front();
            } else {
                break;
            }
        }
        let Some(oldest) = self.samples.front().copied() else {
            return 0;
        };
        let Some(newest) = self.samples.back().copied() else {
            return 0;
        };
        if self.samples.len() == 1 && had_history {
            return 0;
        }
        let transferred = newest.bytes.saturating_sub(oldest.bytes);
        let elapsed = newest.at - oldest.at;
        if elapsed <= Duration::ZERO {
            return newest.bytes;
        }
        let nanos = u128::try_from(elapsed.whole_nanoseconds().max(1)).unwrap_or(u128::MAX);
        let rate = u128::from(transferred)
            .saturating_mul(1_000_000_000)
            .checked_div(nanos)
            .unwrap_or(0);
        u64::try_from(rate).unwrap_or(u64::MAX)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(seconds: i64, millis: i64) -> OffsetDateTime {
        OffsetDateTime::from_unix_timestamp(100).expect("time")
            + Duration::seconds(seconds)
            + Duration::milliseconds(millis)
    }

    #[test]
    fn speed_tracks_current_throughput_not_lifetime_average() {
        let mut meter = SpeedMeter::new(Duration::seconds(1));
        assert_eq!(meter.record(at(0, 0), 0), 0);
        assert_eq!(meter.record(at(1, 0), 4_000_000), 4_000_000);
        assert_eq!(meter.record(at(2, 0), 10_000_000), 6_000_000);
    }

    #[test]
    fn speed_drops_quickly_after_throughput_slows() {
        let mut meter = SpeedMeter::new(Duration::seconds(1));
        assert_eq!(meter.record(at(0, 0), 0), 0);
        assert_eq!(meter.record(at(1, 0), 4_000_000), 4_000_000);
        assert_eq!(meter.record(at(2, 0), 4_000_000), 0);
        assert_eq!(meter.record(at(2, 500), 4_500_000), 1_000_000);
    }

    #[test]
    fn zero_elapsed_falls_back_to_session_bytes_per_second() {
        let mut meter = SpeedMeter::new(Duration::seconds(1));

        assert_eq!(meter.record(at(0, 0), 10), 10);
    }

    #[test]
    fn old_samples_are_pruned_from_the_window() {
        let mut meter = SpeedMeter::new(Duration::milliseconds(500));
        meter.record(at(0, 0), 0);
        meter.record(at(0, 500), 1_000);
        meter.record(at(1, 0), 2_000);

        assert_eq!(meter.record(at(1, 0), 3_000), 4_000);
    }

    #[test]
    fn stalled_transfer_reports_zero_speed() {
        let mut meter = SpeedMeter::new(Duration::seconds(1));
        meter.record(at(0, 0), 0);
        meter.record(at(1, 0), 4_000_000);

        assert_eq!(meter.record(at(3, 0), 4_000_000), 0);
    }
}
