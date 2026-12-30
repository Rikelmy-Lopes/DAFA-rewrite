//! Launch decisions and HTTP 429 recovery for one segmented transfer attempt.

use std::collections::HashMap;
use std::time::Duration;

use tokio::time::Instant;

use crate::features::downloads::model::segment::Segment;
use crate::features::downloads::transfer::{SharedConcurrency, TransferError};
use crate::ports::net::HttpError;

#[derive(Debug, PartialEq, Eq)]
pub(super) enum LaunchDecision {
    Start(usize),
    WaitForCompletion,
    WaitUntil(Instant),
}

pub(super) struct LaunchPolicy<'a> {
    concurrency: &'a SharedConcurrency,
    backoff: Duration,
    max_retries_at_min: u32,
    resume_at: Option<Instant>,
    retries_at_min: HashMap<u32, (u64, u32)>,
}

impl<'a> LaunchPolicy<'a> {
    pub(super) fn new(
        concurrency: &'a SharedConcurrency,
        backoff: Duration,
        max_retries_at_min: u32,
    ) -> Self {
        Self {
            concurrency,
            backoff,
            max_retries_at_min,
            resume_at: None,
            retries_at_min: HashMap::new(),
        }
    }

    pub(super) fn decision(&mut self, now: Instant, active: usize) -> LaunchDecision {
        if let Some(resume_at) = self.resume_at {
            // Drain active tasks even if the backoff has already expired.
            if active > 0 {
                return LaunchDecision::WaitForCompletion;
            }
            if now < resume_at {
                return LaunchDecision::WaitUntil(resume_at);
            }
            self.resume_at = None;
        }

        let slots = (self.concurrency.current() as usize).saturating_sub(active);
        if slots == 0 {
            LaunchDecision::WaitForCompletion
        } else {
            LaunchDecision::Start(slots)
        }
    }

    pub(super) fn completed(&mut self, index: u32) {
        self.retries_at_min.remove(&index);
    }

    pub(super) fn rate_limited(
        &mut self,
        now: Instant,
        segment: &Segment,
    ) -> Result<u32, TransferError> {
        let previous = self.concurrency.current();
        let next = self.concurrency.reduce();
        if previous == 1 {
            self.spend_retry(segment)?;
        }
        self.resume_at = Some(now + self.backoff);
        Ok(next)
    }

    fn spend_retry(&mut self, segment: &Segment) -> Result<(), TransferError> {
        let count = self
            .retries_at_min
            .entry(segment.index)
            .or_insert((segment.offset, 0));
        if count.0 != segment.offset {
            *count = (segment.offset, 0);
        }
        count.1 = count.1.saturating_add(1);
        if count.1 > self.max_retries_at_min {
            return Err(TransferError::Http(HttpError::Status(429)));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ports::net::ByteRange;

    #[test]
    fn starts_only_available_slots() {
        let concurrency = SharedConcurrency::new(3);
        let mut policy = LaunchPolicy::new(&concurrency, Duration::ZERO, 0);
        let now = Instant::now();

        assert_eq!(policy.decision(now, 1), LaunchDecision::Start(2));
        assert_eq!(policy.decision(now, 3), LaunchDecision::WaitForCompletion);
    }

    #[test]
    fn expired_backoff_still_waits_for_active_segments_to_drain() {
        let concurrency = SharedConcurrency::new(3);
        let backoff = Duration::from_secs(1);
        let mut policy = LaunchPolicy::new(&concurrency, backoff, 0);
        let now = Instant::now();
        policy
            .rate_limited(now, &Segment::new(0, ByteRange::new(0, 10)))
            .unwrap();

        let deadline = now + backoff;
        assert_eq!(
            policy.decision(deadline, 1),
            LaunchDecision::WaitForCompletion
        );
        assert_eq!(policy.decision(deadline, 0), LaunchDecision::Start(2));
        assert_eq!(policy.decision(deadline, 1), LaunchDecision::Start(1));
    }

    #[test]
    fn drained_segments_wait_until_the_latest_backoff_expires() {
        let concurrency = SharedConcurrency::new(3);
        let backoff = Duration::from_secs(1);
        let mut policy = LaunchPolicy::new(&concurrency, backoff, 0);
        let now = Instant::now();
        let later = now + Duration::from_millis(500);
        policy
            .rate_limited(now, &Segment::new(0, ByteRange::new(0, 10)))
            .unwrap();
        policy
            .rate_limited(later, &Segment::new(1, ByteRange::new(10, 20)))
            .unwrap();

        let deadline = later + backoff;
        assert_eq!(
            policy.decision(now + backoff, 0),
            LaunchDecision::WaitUntil(deadline)
        );
        assert_eq!(policy.decision(deadline, 0), LaunchDecision::Start(1));
    }

    #[test]
    fn reducing_to_one_does_not_spend_a_retry() {
        let concurrency = SharedConcurrency::new(2);
        let mut policy = LaunchPolicy::new(&concurrency, Duration::ZERO, 0);
        let segment = Segment::new(0, ByteRange::new(0, 10));

        assert_eq!(policy.rate_limited(Instant::now(), &segment).unwrap(), 1);
        assert!(policy.retries_at_min.is_empty());
    }

    #[test]
    fn rate_limit_retry_budget_resets_when_offset_changes() {
        let concurrency = SharedConcurrency::new(1);
        let mut policy = LaunchPolicy::new(&concurrency, Duration::ZERO, 1);
        let mut segment = Segment::new(0, ByteRange::new(0, 10));
        let now = Instant::now();

        policy.rate_limited(now, &segment).unwrap();
        assert_eq!(
            policy.rate_limited(now, &segment),
            Err(TransferError::Http(HttpError::Status(429)))
        );

        segment.offset += 1;
        assert!(policy.rate_limited(now, &segment).is_ok());
    }
}
