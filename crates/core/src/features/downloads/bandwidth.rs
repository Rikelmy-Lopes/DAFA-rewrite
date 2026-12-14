//! Global bandwidth allocation and token-bucket pacing.

use std::collections::HashMap;

use time::{Duration, OffsetDateTime};

use crate::ids::DownloadId;

/// Allocation of the global budget to running downloads.
///
/// A `None` value means unlimited. Shares are equal splits of the global cap,
/// capped by each download's optional limit. A limited download leaves its
/// unused share as headroom; the aggregate never exceeds the budget.
#[must_use]
pub fn allocate(
    global_cap: Option<u64>,
    downloads: &[(DownloadId, Option<u64>)],
) -> HashMap<DownloadId, Option<u64>> {
    if downloads.is_empty() {
        return HashMap::new();
    }
    match global_cap {
        None | Some(0) => downloads.iter().map(|(id, limit)| (*id, *limit)).collect(),
        Some(cap) => {
            let share = cap / u64::try_from(downloads.len()).unwrap_or(1);
            downloads
                .iter()
                .map(|(id, limit)| {
                    let effective = limit.map_or(share, |limit| limit.min(share));
                    (*id, Some(effective))
                })
                .collect()
        }
    }
}

/// Splits a download share across its segments.
#[must_use]
pub fn segment_share(download_share: Option<u64>, segment_count: u32) -> Option<u64> {
    download_share.map(|share| share / u64::from(segment_count.max(1)))
}

/// Token bucket that paces transfers by bytes per second.
#[derive(Debug, Clone)]
pub struct TokenBucket {
    rate: Option<u64>,
    capacity: u64,
    tokens: f64,
    last_refill: OffsetDateTime,
}

impl TokenBucket {
    /// Creates a full bucket for a rate; `None` means unlimited.
    #[must_use]
    pub fn new(rate: Option<u64>, now: OffsetDateTime) -> Self {
        let capacity = rate.unwrap_or(u64::MAX).max(1);
        Self {
            rate,
            capacity,
            tokens: capacity as f64,
            last_refill: now,
        }
    }

    /// Refills the bucket and tries to consume `bytes`.
    pub fn try_consume(&mut self, now: OffsetDateTime, bytes: u64) -> bool {
        self.refill(now);
        let amount = bytes as f64;
        if self.rate.is_none() || self.tokens >= amount {
            self.tokens = (self.tokens - amount).max(0.0);
            true
        } else {
            false
        }
    }

    /// Returns how long to wait before `bytes` can be sent.
    #[must_use]
    pub fn delay_for(&self, now: OffsetDateTime, bytes: u64) -> Duration {
        let Some(rate) = self.rate else {
            return Duration::ZERO;
        };
        let tokens = self.tokens_at(now);
        let missing = (bytes as f64 - tokens).max(0.0);
        Duration::seconds_f64((missing / rate as f64).max(0.0))
    }

    /// Replaces the rate and refills at the new rate.
    pub fn set_rate(&mut self, rate: Option<u64>, now: OffsetDateTime) {
        self.refill(now);
        self.rate = rate;
        self.capacity = rate.unwrap_or(u64::MAX).max(1);
        self.tokens = self.tokens.min(self.capacity as f64);
    }

    fn refill(&mut self, now: OffsetDateTime) {
        let elapsed = (now - self.last_refill).as_seconds_f64().max(0.0);
        if let Some(rate) = self.rate {
            self.tokens = (self.tokens + elapsed * rate as f64).min(self.capacity as f64);
        }
        self.last_refill = now;
    }

    fn tokens_at(&self, now: OffsetDateTime) -> f64 {
        let elapsed = (now - self.last_refill).as_seconds_f64().max(0.0);
        self.rate.map_or(f64::INFINITY, |rate| {
            (self.tokens + elapsed * rate as f64).min(self.capacity as f64)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(seed: u128) -> DownloadId {
        DownloadId::from_uuid(uuid::Uuid::from_u128(seed))
    }

    fn time(seconds: i64) -> OffsetDateTime {
        OffsetDateTime::from_unix_timestamp(seconds).expect("time")
    }

    #[test]
    fn aggregate_allocation_never_exceeds_the_global_cap() {
        let downloads = vec![(id(1), None), (id(2), None), (id(3), None)];

        let shares = allocate(Some(300), &downloads);
        let total: u64 = shares.values().flatten().sum();

        assert_eq!(total, 300);
    }

    #[test]
    fn per_download_limit_caps_its_global_share() {
        let downloads = vec![(id(1), Some(50)), (id(2), None)];

        let shares = allocate(Some(1000), &downloads);

        assert_eq!(shares[&id(1)], Some(50));
        assert_eq!(shares[&id(2)], Some(500));
    }

    #[test]
    fn no_global_cap_keeps_per_download_limits() {
        let downloads = vec![(id(1), Some(50)), (id(2), None)];

        let shares = allocate(None, &downloads);

        assert_eq!(shares[&id(1)], Some(50));
        assert_eq!(shares[&id(2)], None);
    }

    #[test]
    fn zero_global_cap_means_unlimited_aggregate() {
        let downloads = vec![(id(1), Some(50)), (id(2), None)];

        let shares = allocate(Some(0), &downloads);

        assert_eq!(shares[&id(1)], Some(50));
        assert_eq!(shares[&id(2)], None);
    }

    #[test]
    fn segment_shares_split_the_download_share() {
        assert_eq!(segment_share(Some(100), 4), Some(25));
        assert_eq!(segment_share(None, 4), None);
        assert_eq!(segment_share(Some(100), 0), Some(100));
    }

    #[test]
    fn token_bucket_paces_bytes_deterministically() {
        let mut bucket = TokenBucket::new(Some(100), time(0));

        assert!(bucket.try_consume(time(0), 100));
        assert!(!bucket.try_consume(time(0), 50));
        assert!(bucket.try_consume(time(1), 50));
        assert_eq!(bucket.delay_for(time(1), 100).whole_milliseconds(), 500);
    }

    #[test]
    fn unlimited_bucket_never_blocks() {
        let mut bucket = TokenBucket::new(None, time(0));

        assert!(bucket.try_consume(time(0), u64::MAX / 2));
        assert_eq!(bucket.delay_for(time(0), u64::MAX / 2), Duration::ZERO);
    }

    #[test]
    fn changing_the_rate_refills_before_applying() {
        let mut bucket = TokenBucket::new(Some(100), time(0));
        assert!(bucket.try_consume(time(0), 100));

        bucket.set_rate(Some(10), time(1));

        assert!(!bucket.try_consume(time(1), 100));
        assert!(bucket.try_consume(time(10), 10));
    }
}
