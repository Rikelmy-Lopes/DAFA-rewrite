//! Monotonic transfer progress and estimates.

use thiserror::Error;
use time::Duration;

/// Invalid progress update.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum ProgressError {
    /// Progress would move backwards within one run.
    #[error("progress would decrease from {current} to {requested}")]
    Decrease {
        /// Current byte count.
        current: u64,
        /// Requested byte count.
        requested: u64,
    },
    /// Progress exceeded the known total size.
    #[error("progress {requested} exceeds total {total}")]
    ExceedsTotal {
        /// Requested byte count.
        requested: u64,
        /// Known total size.
        total: u64,
    },
}

/// Transfer progress snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Progress {
    downloaded: u64,
    total: Option<u64>,
    estimated: bool,
    completed_parts: u32,
    total_parts: u32,
    elapsed: Duration,
    speed: u64,
}

impl Progress {
    /// Creates an empty progress snapshot.
    #[must_use]
    pub const fn new(total: Option<u64>) -> Self {
        Self {
            downloaded: 0,
            total,
            estimated: false,
            completed_parts: 0,
            total_parts: 0,
            elapsed: Duration::ZERO,
            speed: 0,
        }
    }

    /// Creates an empty snapshot with a manifest-derived size estimate.
    #[must_use]
    pub const fn estimated(total: Option<u64>) -> Self {
        Self {
            downloaded: 0,
            total,
            estimated: total.is_some(),
            completed_parts: 0,
            total_parts: 0,
            elapsed: Duration::ZERO,
            speed: 0,
        }
    }

    /// Returns the completed byte count.
    #[must_use]
    pub const fn downloaded(&self) -> u64 {
        self.downloaded
    }

    /// Returns the total size, when the server reported one.
    #[must_use]
    pub const fn total(&self) -> Option<u64> {
        self.total
    }

    /// Returns whether the total is a manifest-derived estimate.
    #[must_use]
    pub const fn total_estimated(&self) -> bool {
        self.estimated
    }

    /// Returns active elapsed time.
    #[must_use]
    pub const fn elapsed(&self) -> Duration {
        self.elapsed
    }

    /// Returns the current speed in bytes per second.
    #[must_use]
    pub const fn speed(&self) -> u64 {
        self.speed
    }

    /// Returns the completed video part count.
    #[must_use]
    pub const fn completed_parts(&self) -> u32 {
        self.completed_parts
    }

    /// Returns the total video part count.
    #[must_use]
    pub const fn total_parts(&self) -> u32 {
        self.total_parts
    }

    /// Records video part progress, clamping completed parts to the total.
    pub fn set_parts(&mut self, completed: u32, total: u32) {
        self.total_parts = total;
        self.completed_parts = completed.min(total);
    }

    /// Records a new snapshot.
    ///
    /// # Errors
    ///
    /// Returns [`ProgressError`] when progress decreases or exceeds the total.
    /// The snapshot is unchanged on error.
    pub fn record(
        &mut self,
        downloaded: u64,
        total: Option<u64>,
        elapsed: Duration,
        speed: u64,
    ) -> Result<(), ProgressError> {
        if downloaded < self.downloaded {
            return Err(ProgressError::Decrease {
                current: self.downloaded,
                requested: downloaded,
            });
        }
        self.reset(downloaded, total, elapsed, speed)
    }

    /// Resets the snapshot to a saved checkpoint for a new run.
    ///
    /// # Errors
    ///
    /// Returns [`ProgressError`] when the checkpoint exceeds the total.
    /// The snapshot is unchanged on error.
    pub fn reset(
        &mut self,
        downloaded: u64,
        total: Option<u64>,
        elapsed: Duration,
        speed: u64,
    ) -> Result<(), ProgressError> {
        let total = self.total.or(total);
        if let Some(total) = total {
            if downloaded > total {
                return Err(ProgressError::ExceedsTotal {
                    requested: downloaded,
                    total,
                });
            }
        }
        self.downloaded = downloaded;
        self.total = total;
        self.elapsed = elapsed;
        self.speed = speed;
        Ok(())
    }

    /// Records a snapshot whose total may be a growing manifest estimate.
    ///
    /// # Errors
    ///
    /// Returns [`ProgressError::Decrease`] when progress moves backwards.
    pub fn record_estimated(
        &mut self,
        downloaded: u64,
        total: Option<u64>,
        elapsed: Duration,
        speed: u64,
    ) -> Result<(), ProgressError> {
        if downloaded < self.downloaded {
            return Err(ProgressError::Decrease {
                current: self.downloaded,
                requested: downloaded,
            });
        }
        self.reset_estimated(downloaded, total, elapsed, speed)
    }

    /// Resets an estimated snapshot to a saved checkpoint.
    ///
    /// The estimate grows when downloaded bytes exceed it.
    pub fn reset_estimated(
        &mut self,
        downloaded: u64,
        total: Option<u64>,
        elapsed: Duration,
        speed: u64,
    ) -> Result<(), ProgressError> {
        let mut chosen = total.or(self.total);
        if let Some(value) = chosen {
            if downloaded > value {
                chosen = Some(downloaded);
            }
        }
        self.downloaded = downloaded;
        self.total = chosen;
        self.estimated = chosen.is_some();
        self.elapsed = elapsed;
        self.speed = speed;
        Ok(())
    }

    /// Returns the completion percentage, or `None` when the total is unknown.
    #[must_use]
    pub fn percent(&self) -> Option<u8> {
        let total = self.total?;
        if total == 0 {
            return Some(100);
        }
        let percent = self.downloaded.saturating_mul(100) / total;
        Some(u8::try_from(percent.min(100)).unwrap_or(100))
    }

    /// Estimates remaining time from the current speed.
    #[must_use]
    pub fn remaining(&self) -> Option<Duration> {
        let total = self.total?;
        if self.speed == 0 || self.downloaded >= total {
            return None;
        }
        let seconds = (total - self.downloaded) / self.speed;
        Some(Duration::seconds(
            i64::try_from(seconds).unwrap_or(i64::MAX),
        ))
    }
}

/// Returns the completed fraction of bytes or parts, clamped to the unit interval.
#[must_use]
pub fn completion_fraction(completed: u64, total: Option<u64>) -> f32 {
    match total {
        Some(total) if total > 0 => (completed as f32 / total as f32).clamp(0.0, 1.0),
        _ => 0.0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fraction_is_clamped_and_zero_without_a_positive_total() {
        assert_eq!(completion_fraction(50, Some(100)), 0.5);
        assert_eq!(completion_fraction(1, Some(4)), 0.25);
        assert_eq!(completion_fraction(5, Some(4)), 1.0);
        assert_eq!(completion_fraction(200, Some(100)), 1.0);
        assert_eq!(completion_fraction(1, Some(0)), 0.0);
        assert_eq!(completion_fraction(50, None), 0.0);
    }

    #[test]
    fn progress_never_decreases_within_a_run() {
        let mut progress = Progress::new(Some(100));
        progress
            .record(50, Some(100), Duration::seconds(1), 50)
            .expect("advance");

        let result = progress.record(49, Some(100), Duration::seconds(2), 10);

        assert!(matches!(result, Err(ProgressError::Decrease { .. })));
        assert_eq!(progress.downloaded(), 50);
    }

    #[test]
    fn progress_never_exceeds_the_total() {
        let mut progress = Progress::new(Some(100));

        let result = progress.record(101, Some(100), Duration::ZERO, 0);

        assert!(matches!(result, Err(ProgressError::ExceedsTotal { .. })));
        assert_eq!(progress.downloaded(), 0);
    }

    #[test]
    fn unknown_total_is_learned_once_and_kept() {
        let mut progress = Progress::new(None);
        progress
            .record(10, Some(100), Duration::seconds(1), 10)
            .expect("learn total");
        progress
            .record(20, None, Duration::seconds(2), 10)
            .expect("keep total");

        assert_eq!(progress.total(), Some(100));
    }

    #[test]
    fn reset_rewinds_progress_to_a_saved_checkpoint() {
        let mut progress = Progress::new(Some(100));
        progress
            .record(80, Some(100), Duration::seconds(1), 80)
            .expect("advance");

        progress
            .reset(50, Some(100), Duration::seconds(2), 25)
            .expect("reset");

        assert_eq!(progress.downloaded(), 50);
        assert_eq!(progress.total(), Some(100));
        assert_eq!(progress.elapsed(), Duration::seconds(2));
        assert_eq!(progress.speed(), 25);
    }

    #[test]
    fn reset_rejects_a_checkpoint_beyond_the_total() {
        let mut progress = Progress::new(Some(100));
        progress
            .record(80, Some(100), Duration::seconds(1), 80)
            .expect("advance");

        let result = progress.reset(101, Some(100), Duration::seconds(2), 0);

        assert!(matches!(result, Err(ProgressError::ExceedsTotal { .. })));
        assert_eq!(progress.downloaded(), 80);
    }

    #[test]
    fn percentage_and_remaining_time_follow_progress() {
        let mut progress = Progress::new(Some(100));
        progress
            .record(25, Some(100), Duration::seconds(1), 25)
            .expect("advance");

        assert_eq!(progress.percent(), Some(25));
        assert_eq!(progress.remaining(), Some(Duration::seconds(3)));
    }

    #[test]
    fn estimated_total_grows_when_download_exceeds_it() {
        let mut progress = Progress::estimated(Some(100));
        progress
            .record_estimated(50, Some(100), Duration::seconds(1), 50)
            .expect("advance");

        progress
            .record_estimated(120, Some(100), Duration::seconds(2), 60)
            .expect("grow estimate");

        assert_eq!(progress.downloaded(), 120);
        assert_eq!(progress.total(), Some(120));
        assert!(progress.total_estimated());
    }

    #[test]
    fn unknown_total_has_no_percentage_or_estimate() {
        let progress = Progress::new(None);

        assert_eq!(progress.percent(), None);
        assert_eq!(progress.remaining(), None);
    }

    #[test]
    fn part_progress_is_clamped_to_the_total() {
        let mut progress = Progress::new(None);

        progress.set_parts(3, 5);
        assert_eq!(progress.completed_parts(), 3);
        assert_eq!(progress.total_parts(), 5);

        progress.set_parts(7, 5);
        assert_eq!(progress.completed_parts(), 5);
        assert_eq!(progress.total_parts(), 5);
    }
}
