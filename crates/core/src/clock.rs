//! Time source port.
//!
//! Business logic reads time through [`Clock`] so tests inject a fixed or
//! advancing clock. [`SystemClock`] is the only implementation that reads the
//! operating system clock.

use time::OffsetDateTime;

/// Supplies the current time to use cases and models.
pub trait Clock: Send + Sync {
    /// Returns the current time.
    fn now(&self) -> OffsetDateTime;
}

/// Clock backed by the operating system.
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> OffsetDateTime {
        OffsetDateTime::now_utc()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn system_clock_returns_time_after_the_epoch() {
        let now = SystemClock.now();

        assert!(now.unix_timestamp() > 0);
    }
}
