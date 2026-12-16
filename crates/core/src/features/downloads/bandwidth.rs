//! Global bandwidth budget and token-bucket pacing.
//!
//! Every running transfer shares one global bucket. A download with its own
//! limit uses a private bucket instead. Limits are read on every pacing step,
//! so a limit change applies to running transfers without a restart.

use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

use tokio::sync::watch;
use tokio::time::Instant;

use crate::dispatch::BoxFuture;
use crate::features::downloads::transfer::Pacing;
use crate::ids::DownloadId;

/// Largest pacing step; keeps limit changes responsive.
const PACING_QUANTUM: u64 = 16 * 1024;

/// Treats a zero rate as unlimited.
fn normalized_rate(rate: Option<u64>) -> Option<u64> {
    rate.filter(|value| *value > 0)
}

/// Token bucket that paces transfers by bytes per second.
#[derive(Debug, Clone)]
pub struct TokenBucket {
    rate: Option<u64>,
    capacity: u64,
    tokens: f64,
    last_refill: Instant,
}

impl TokenBucket {
    /// Creates a full bucket for a rate; `None` or zero means unlimited.
    #[must_use]
    pub fn new(rate: Option<u64>, now: Instant) -> Self {
        let rate = normalized_rate(rate);
        let capacity = rate.unwrap_or(u64::MAX).max(1);
        Self {
            rate,
            capacity,
            tokens: capacity as f64,
            last_refill: now,
        }
    }

    /// Returns the configured rate; `None` means unlimited.
    #[must_use]
    pub const fn rate(&self) -> Option<u64> {
        self.rate
    }

    /// Returns the maximum number of tokens the bucket can hold.
    #[must_use]
    pub const fn capacity(&self) -> u64 {
        self.capacity
    }

    /// Refills the bucket and tries to consume `bytes`.
    pub fn try_consume(&mut self, now: Instant, bytes: u64) -> bool {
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
    pub fn delay_for(&self, now: Instant, bytes: u64) -> Duration {
        let Some(rate) = self.rate else {
            return Duration::ZERO;
        };
        let tokens = self.tokens_at(now);
        let missing = (bytes as f64 - tokens).max(0.0);
        Duration::from_secs_f64((missing / rate as f64).max(0.0))
    }

    /// Replaces the rate and refills at the new rate. Zero means unlimited.
    pub fn set_rate(&mut self, rate: Option<u64>, now: Instant) {
        self.refill(now);
        let rate = normalized_rate(rate);
        self.rate = rate;
        self.capacity = rate.unwrap_or(u64::MAX).max(1);
        self.tokens = self.tokens.min(self.capacity as f64);
    }

    fn refill(&mut self, now: Instant) {
        let elapsed = (now - self.last_refill).as_secs_f64().max(0.0);
        if let Some(rate) = self.rate {
            self.tokens = (self.tokens + elapsed * rate as f64).min(self.capacity as f64);
        }
        self.last_refill = now;
    }

    fn tokens_at(&self, now: Instant) -> f64 {
        let elapsed = (now - self.last_refill).as_secs_f64().max(0.0);
        self.rate.map_or(f64::INFINITY, |rate| {
            (self.tokens + elapsed * rate as f64).min(self.capacity as f64)
        })
    }
}

/// Shared bandwidth budget for every running transfer.
///
/// A download without its own limit draws from the global bucket, so the
/// combined rate of those downloads never exceeds the global limit. A download
/// with its own limit uses a private bucket and keeps that limit.
#[derive(Debug)]
pub struct BandwidthGovernor {
    state: Mutex<GovernorState>,
    changed: watch::Sender<u64>,
}

#[derive(Debug)]
struct GovernorState {
    global: TokenBucket,
    overrides: HashMap<DownloadId, TokenBucket>,
}

impl GovernorState {
    fn bucket_mut(&mut self, id: DownloadId) -> &mut TokenBucket {
        match self.overrides.get_mut(&id) {
            Some(bucket) => bucket,
            None => &mut self.global,
        }
    }
}

impl BandwidthGovernor {
    /// Creates a governor with an optional global limit in bytes per second.
    #[must_use]
    pub fn new(global_limit: Option<u64>) -> Self {
        let (changed, _receiver) = watch::channel(0);
        Self {
            state: Mutex::new(GovernorState {
                global: TokenBucket::new(global_limit, Instant::now()),
                overrides: HashMap::new(),
            }),
            changed,
        }
    }

    /// Replaces the global limit; `None` means unlimited.
    pub fn set_global_limit(&self, limit: Option<u64>) {
        self.state().global.set_rate(limit, Instant::now());
        self.notify_changed();
    }

    /// Registers a running download and its optional private limit.
    pub fn register(&self, id: DownloadId, limit: Option<u64>) {
        {
            let mut state = self.state();
            match limit {
                Some(limit) => {
                    state
                        .overrides
                        .insert(id, TokenBucket::new(Some(limit), Instant::now()));
                }
                None => {
                    state.overrides.remove(&id);
                }
            }
        }
        self.notify_changed();
    }

    /// Removes a download when its transfer ends.
    pub fn unregister(&self, id: DownloadId) {
        self.state().overrides.remove(&id);
        self.notify_changed();
    }

    /// Returns whether a download currently has a private bucket.
    #[cfg(test)]
    pub(crate) fn has_override(&self, id: DownloadId) -> bool {
        self.state().overrides.contains_key(&id)
    }

    /// Replaces a running download's optional private limit.
    pub fn set_download_limit(&self, id: DownloadId, limit: Option<u64>) {
        {
            let mut state = self.state();
            match limit {
                Some(limit) => match state.overrides.get_mut(&id) {
                    Some(bucket) => bucket.set_rate(Some(limit), Instant::now()),
                    None => {
                        state
                            .overrides
                            .insert(id, TokenBucket::new(Some(limit), Instant::now()));
                    }
                },
                None => {
                    state.overrides.remove(&id);
                }
            }
        }
        self.notify_changed();
    }

    /// Waits until `bytes` may be transferred for a registered download.
    pub async fn acquire(&self, id: DownloadId, bytes: u64) {
        let mut remaining = bytes;
        while remaining > 0 {
            let Some(quantum) = self.quantum(id) else {
                return;
            };
            let quantum = quantum.min(remaining).max(1);
            self.acquire_quantum(id, quantum).await;
            remaining -= quantum;
        }
    }

    /// Reads the pacing step under one lock; `None` means unlimited.
    fn quantum(&self, id: DownloadId) -> Option<u64> {
        let mut state = self.state();
        let bucket = state.bucket_mut(id);
        bucket.rate()?;
        Some(bucket.capacity().clamp(1, PACING_QUANTUM))
    }

    async fn acquire_quantum(&self, id: DownloadId, bytes: u64) {
        loop {
            let mut changed = self.changed.subscribe();
            let delay = self.reserve(id, bytes);
            if delay.is_zero() {
                return;
            }
            tokio::select! {
                _ = changed.changed() => {}
                _ = tokio::time::sleep(delay) => {}
            }
        }
    }

    fn reserve(&self, id: DownloadId, bytes: u64) -> Duration {
        let now = Instant::now();
        let mut state = self.state();
        let bucket = state.bucket_mut(id);
        if bucket.try_consume(now, bytes) {
            Duration::ZERO
        } else {
            bucket.delay_for(now, bytes)
        }
    }

    fn notify_changed(&self) {
        let next = self.changed.borrow().wrapping_add(1);
        let _ = self.changed.send(next);
    }

    fn state(&self) -> MutexGuard<'_, GovernorState> {
        match self.state.lock() {
            Ok(state) => state,
            Err(poisoned) => poisoned.into_inner(),
        }
    }
}

impl Pacing for BandwidthGovernor {
    fn pace<'a>(&'a self, id: DownloadId, bytes: u64) -> BoxFuture<'a, ()> {
        Box::pin(self.acquire(id, bytes))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(seed: u128) -> DownloadId {
        DownloadId::from_uuid(uuid::Uuid::from_u128(seed))
    }

    fn base() -> Instant {
        Instant::now()
    }

    fn time(millis: u64) -> Instant {
        base() + Duration::from_millis(millis)
    }

    #[test]
    fn token_bucket_paces_bytes_deterministically() {
        let t0 = Instant::now();
        let mut bucket = TokenBucket::new(Some(100), t0);
        let one_second = t0 + Duration::from_secs(1);

        assert!(bucket.try_consume(t0, 100));
        assert!(!bucket.try_consume(t0, 50));
        assert!(bucket.try_consume(one_second, 50));
        assert_eq!(bucket.delay_for(one_second, 100).as_millis(), 500_u128);
    }

    #[test]
    fn unlimited_bucket_never_blocks() {
        let mut bucket = TokenBucket::new(None, base());

        assert!(bucket.try_consume(base(), u64::MAX / 2));
        assert_eq!(bucket.delay_for(base(), u64::MAX / 2), Duration::ZERO);
    }

    #[test]
    fn zero_rate_is_unlimited() {
        let mut bucket = TokenBucket::new(Some(0), base());

        assert!(bucket.rate().is_none());
        assert!(bucket.try_consume(base(), u64::MAX / 2));
    }

    #[test]
    fn changing_the_rate_refills_before_applying() {
        let mut bucket = TokenBucket::new(Some(100), base());
        assert!(bucket.try_consume(base(), 100));

        bucket.set_rate(Some(10), time(1_000));

        assert!(!bucket.try_consume(time(1_000), 100));
        assert!(bucket.try_consume(time(10_000), 10));
    }

    #[test]
    fn global_bucket_is_shared_across_downloads() {
        let governor = BandwidthGovernor::new(Some(100));
        let first = id(1);
        let second = id(2);
        governor.register(first, None);
        governor.register(second, None);

        assert!(governor.reserve(first, 100).is_zero());
        assert!(!governor.reserve(second, 50).is_zero());
    }

    #[test]
    fn per_download_limit_uses_a_private_bucket() {
        let governor = BandwidthGovernor::new(Some(100));
        let shared = id(1);
        let private = id(2);
        governor.register(shared, None);
        governor.register(private, Some(1_000));

        assert!(governor.reserve(shared, 100).is_zero());
        assert!(governor.reserve(private, 100).is_zero());
        assert!(governor.reserve(private, 100).is_zero());
        assert!(!governor.reserve(shared, 1).is_zero());
    }

    #[test]
    fn removing_a_download_drops_its_private_bucket() {
        let governor = BandwidthGovernor::new(Some(100));
        let private = id(2);
        governor.register(private, Some(10));
        assert!(governor.reserve(private, 10).is_zero());
        assert!(!governor.reserve(private, 1).is_zero());

        governor.unregister(private);

        assert!(governor.reserve(private, 100).is_zero());
    }

    #[test]
    fn raising_the_global_limit_applies_immediately() {
        let governor = BandwidthGovernor::new(Some(10));
        let download = id(1);
        governor.register(download, None);
        assert!(governor.reserve(download, 10).is_zero());

        let before = governor.reserve(download, 10);
        governor.set_global_limit(Some(1_000));
        let after = governor.reserve(download, 10);

        assert!(before >= Duration::from_millis(900));
        assert!(after < Duration::from_millis(20));
    }

    #[test]
    fn lowering_the_global_limit_applies_immediately() {
        let governor = BandwidthGovernor::new(Some(1_000));
        let download = id(1);
        governor.register(download, None);
        assert!(governor.reserve(download, 1_000).is_zero());

        governor.set_global_limit(Some(100));

        assert!(governor.reserve(download, 100) >= Duration::from_millis(900));
    }

    #[test]
    fn unlimited_global_limit_never_blocks() {
        let governor = BandwidthGovernor::new(None);
        let download = id(1);
        governor.register(download, None);

        assert!(governor.reserve(download, u64::MAX / 2).is_zero());
    }

    #[tokio::test(start_paused = true)]
    async fn acquire_waits_for_missing_tokens() {
        let governor = BandwidthGovernor::new(Some(100));
        let download = id(1);
        governor.register(download, None);
        governor.acquire(download, 60).await;

        let started = Instant::now();
        governor.acquire(download, 60).await;

        assert!(started.elapsed() >= Duration::from_millis(200));
    }

    #[tokio::test(start_paused = true)]
    async fn raising_the_limit_wakes_waiting_acquires() {
        let governor = std::sync::Arc::new(BandwidthGovernor::new(Some(1)));
        let download = id(1);
        governor.register(download, None);
        governor.acquire(download, 1).await;
        let started = Instant::now();

        let waiting = tokio::spawn({
            let governor = std::sync::Arc::clone(&governor);
            async move { governor.acquire(download, 1).await }
        });
        tokio::task::yield_now().await;

        governor.set_global_limit(Some(1_000));
        waiting.await.expect("waiter joins");

        assert!(started.elapsed() < Duration::from_secs(1));
    }
}
