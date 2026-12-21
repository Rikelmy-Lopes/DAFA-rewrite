//! Global bandwidth budget and token-bucket pacing.
//!
//! Every running transfer shares one global bucket. A download with its own
//! limit uses a private bucket instead. Limits are read on every pacing step,
//! so a limit change applies to running transfers without a restart.

use std::collections::{BTreeSet, HashMap, VecDeque};
use std::num::NonZeroUsize;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use tokio::sync::{watch, Notify};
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
/// combined long-term rate of those downloads is limited by the global bucket.
/// A download with its own limit uses a private bucket and keeps that limit.
#[derive(Debug)]
pub struct BandwidthGovernor {
    state: Mutex<GovernorState>,
    changed: watch::Sender<u64>,
}

#[derive(Debug)]
struct GovernorState {
    global: TokenBucket,
    overrides: HashMap<DownloadId, TokenBucket>,
    queues: HashMap<DownloadId, DownloadQueue>,
    ready: BTreeSet<(u128, u128, DownloadId)>,
    positions: HashMap<DownloadId, u128>,
    floor: u128,
    sequence: u128,
}

#[derive(Debug)]
struct DownloadQueue {
    position: u128,
    order: u128,
    requests: VecDeque<Waiter>,
}

#[derive(Debug)]
struct Waiter {
    ticket: u128,
    notify: Arc<Notify>,
}

impl GovernorState {
    fn bucket_mut(&mut self, id: DownloadId) -> &mut TokenBucket {
        match self.overrides.get_mut(&id) {
            Some(bucket) => bucket,
            None => &mut self.global,
        }
    }

    fn first(&self) -> Option<(DownloadId, u128, Arc<Notify>)> {
        let (_, _, id) = *self.ready.first()?;
        let waiter = self.queues.get(&id)?.requests.front()?;
        Some((id, waiter.ticket, Arc::clone(&waiter.notify)))
    }

    fn enqueue(&mut self, id: DownloadId) -> (u128, Arc<Notify>) {
        self.sequence = self.sequence.saturating_add(1);
        let ticket = self.sequence;
        let notify = Arc::new(Notify::new());
        let position = self
            .positions
            .get(&id)
            .copied()
            .unwrap_or(0)
            .max(self.floor);
        let queue = self.queues.entry(id).or_insert_with(|| DownloadQueue {
            position,
            order: ticket,
            requests: VecDeque::new(),
        });
        if queue.requests.is_empty() {
            self.ready.insert((queue.position, queue.order, id));
        }
        queue.requests.push_back(Waiter {
            ticket,
            notify: Arc::clone(&notify),
        });
        (ticket, notify)
    }

    fn remove(&mut self, id: DownloadId, ticket: u128, granted: Option<u64>) {
        let Some(queue) = self.queues.get_mut(&id) else {
            return;
        };
        let Some(index) = queue
            .requests
            .iter()
            .position(|waiter| waiter.ticket == ticket)
        else {
            return;
        };
        self.ready.remove(&(queue.position, queue.order, id));
        queue.requests.remove(index);
        if let Some(bytes) = granted {
            self.floor = self.floor.max(queue.position);
            queue.position = queue.position.saturating_add(u128::from(bytes));
            self.positions.insert(id, queue.position);
            if let Some(next) = queue.requests.front() {
                queue.order = next.ticket;
            }
        } else if index == 0 {
            if let Some(next) = queue.requests.front() {
                queue.order = next.ticket;
            }
        }
        if queue.requests.is_empty() {
            self.queues.remove(&id);
        } else {
            self.ready.insert((queue.position, queue.order, id));
        }
    }
}

struct QueueGuard<'a> {
    governor: &'a BandwidthGovernor,
    id: DownloadId,
    ticket: u128,
    notify: Arc<Notify>,
    active: bool,
}

impl Drop for QueueGuard<'_> {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        let mut state = self.governor.state();
        let old = state.first();
        state.remove(self.id, self.ticket, None);
        let next = state.first();
        drop(state);
        wake_heads(old, next);
    }
}

fn wake_heads(
    old: Option<(DownloadId, u128, Arc<Notify>)>,
    new: Option<(DownloadId, u128, Arc<Notify>)>,
) {
    if let Some((_, _, notify)) = old {
        notify.notify_one();
    }
    if let Some((_, _, notify)) = new {
        notify.notify_one();
    }
}

enum Attempt {
    Granted(u64),
    WaitTurn,
    WaitTokens(Duration),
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
                queues: HashMap::new(),
                ready: BTreeSet::new(),
                positions: HashMap::new(),
                floor: 0,
                sequence: 0,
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
        let mut state = self.state();
        let old = state.first();
        state.overrides.remove(&id);
        state.positions.remove(&id);
        if let Some(queue) = state.queues.remove(&id) {
            state.ready.remove(&(queue.position, queue.order, id));
            for waiter in queue.requests {
                waiter.notify.notify_one();
            }
        }
        let next = state.first();
        drop(state);
        wake_heads(old, next);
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
            remaining -= self.acquire_part(id, remaining).await;
        }
    }

    async fn acquire_part(&self, id: DownloadId, requested: u64) -> u64 {
        let mut guard: Option<QueueGuard<'_>> = None;
        loop {
            let mut changed = self.changed.subscribe();
            let attempt = self.attempt(id, requested, &mut guard);
            match attempt {
                Attempt::Granted(bytes) => return bytes,
                Attempt::WaitTurn => {
                    if let Some(waiter) = &guard {
                        tokio::select! {
                            _ = waiter.notify.notified() => {}
                            _ = changed.changed() => {}
                        }
                    }
                }
                Attempt::WaitTokens(delay) => {
                    if let Some(waiter) = &guard {
                        tokio::select! {
                            _ = waiter.notify.notified() => {}
                            _ = changed.changed() => {}
                            _ = tokio::time::sleep(delay) => {}
                        }
                    } else {
                        tokio::select! {
                            _ = changed.changed() => {}
                            _ = tokio::time::sleep(delay) => {}
                        }
                    }
                }
            }
        }
    }

    fn attempt<'a>(
        &'a self,
        id: DownloadId,
        requested: u64,
        guard: &mut Option<QueueGuard<'a>>,
    ) -> Attempt {
        let mut state = self.state();
        let old = state.first();
        if guard.as_ref().is_some_and(|queued| {
            !state.queues.get(&id).is_some_and(|queue| {
                queue
                    .requests
                    .iter()
                    .any(|waiter| waiter.ticket == queued.ticket)
            })
        }) {
            if let Some(mut queued) = guard.take() {
                queued.active = false;
            }
        }
        let private = state.overrides.contains_key(&id);
        let unlimited = state.bucket_mut(id).rate().is_none();
        if private || unlimited {
            if let Some(mut queued) = guard.take() {
                state.remove(id, queued.ticket, None);
                queued.active = false;
            }
        } else if guard.is_none() {
            let (ticket, notify) = state.enqueue(id);
            *guard = Some(QueueGuard {
                governor: self,
                id,
                ticket,
                notify,
                active: true,
            });
        }
        let is_turn = private
            || unlimited
            || guard.as_ref().is_some_and(|queued| {
                state
                    .first()
                    .is_some_and(|(first_id, ticket, _)| first_id == id && ticket == queued.ticket)
            });
        let result = if !is_turn {
            Attempt::WaitTurn
        } else if unlimited {
            Attempt::Granted(requested)
        } else {
            let bucket = state.bucket_mut(id);
            let bytes = requested.min(bucket.capacity()).min(PACING_QUANTUM);
            let now = Instant::now();
            if bucket.try_consume(now, bytes) {
                if let Some(mut queued) = guard.take() {
                    state.remove(id, queued.ticket, Some(bytes));
                    queued.active = false;
                }
                Attempt::Granted(bytes)
            } else {
                Attempt::WaitTokens(bucket.delay_for(now, bytes).max(Duration::from_nanos(1)))
            }
        };
        let next = state.first();
        let changed_head = old.as_ref().map(|(id, ticket, _)| (*id, *ticket))
            != next.as_ref().map(|(id, ticket, _)| (*id, *ticket));
        drop(state);
        if changed_head {
            wake_heads(old, next);
        }
        result
    }

    #[cfg(test)]
    fn reserve(&self, id: DownloadId, bytes: u64) -> Duration {
        let mut state = self.state();
        let now = Instant::now();
        let bucket = state.bucket_mut(id);
        if bucket.try_consume(now, bytes) {
            Duration::ZERO
        } else {
            bucket.delay_for(now, bytes)
        }
    }

    fn notify_changed(&self) {
        self.changed
            .send_modify(|value| *value = value.wrapping_add(1));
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

    fn grant<'a>(&'a self, id: DownloadId, requested: NonZeroUsize) -> BoxFuture<'a, NonZeroUsize> {
        Box::pin(async move {
            let bytes = u64::try_from(requested.get()).unwrap_or(u64::MAX);
            let granted = self.acquire_part(id, bytes).await;
            NonZeroUsize::new(usize::try_from(granted).unwrap_or(requested.get()))
                .unwrap_or(requested)
        })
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

    #[tokio::test(start_paused = true)]
    async fn global_waiters_are_ordered_by_download_not_segment() {
        let governor = BandwidthGovernor::new(Some(100));
        let a = id(1);
        let b = id(2);
        assert!(governor.reserve(a, 100).is_zero());
        let (mut first, mut second, mut other) = (None, None, None);
        assert!(matches!(
            governor.attempt(a, 50, &mut first),
            Attempt::WaitTokens(_)
        ));
        assert!(matches!(
            governor.attempt(a, 50, &mut second),
            Attempt::WaitTurn
        ));
        assert!(matches!(
            governor.attempt(b, 50, &mut other),
            Attempt::WaitTurn
        ));
        tokio::time::advance(Duration::from_millis(500)).await;
        assert!(matches!(
            governor.attempt(a, 50, &mut first),
            Attempt::Granted(50)
        ));
        assert!(matches!(
            governor.attempt(a, 50, &mut second),
            Attempt::WaitTurn
        ));
        tokio::time::advance(Duration::from_millis(500)).await;
        assert!(matches!(
            governor.attempt(b, 50, &mut other),
            Attempt::Granted(50)
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn fairness_accounts_for_bytes_instead_of_requests() {
        let governor = BandwidthGovernor::new(Some(100));
        let (a, b) = (id(1), id(2));
        assert!(governor.reserve(a, 100).is_zero());
        let (mut first, mut second, mut other) = (None, None, None);
        let _ = governor.attempt(a, 40, &mut first);
        let _ = governor.attempt(a, 40, &mut second);
        let _ = governor.attempt(b, 10, &mut other);
        tokio::time::advance(Duration::from_millis(400)).await;
        assert!(matches!(
            governor.attempt(a, 40, &mut first),
            Attempt::Granted(40)
        ));
        assert!(matches!(
            governor.attempt(b, 10, &mut other),
            Attempt::WaitTokens(_)
        ));
        tokio::time::advance(Duration::from_millis(100)).await;
        assert!(matches!(
            governor.attempt(b, 10, &mut other),
            Attempt::Granted(10)
        ));
        let mut b_again = None;
        assert!(matches!(
            governor.attempt(b, 10, &mut b_again),
            Attempt::WaitTokens(_)
        ));
        assert!(matches!(
            governor.attempt(a, 40, &mut second),
            Attempt::WaitTurn
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn cancelling_first_waiter_releases_next_download() {
        let governor = Arc::new(BandwidthGovernor::new(Some(10)));
        governor.acquire(id(9), 10).await;
        let first = tokio::spawn({
            let governor = Arc::clone(&governor);
            async move { governor.acquire(id(1), 10).await }
        });
        tokio::task::yield_now().await;
        let second = tokio::spawn({
            let governor = Arc::clone(&governor);
            async move { governor.acquire(id(2), 10).await }
        });
        tokio::task::yield_now().await;
        first.abort();
        let _ = first.await;
        tokio::time::advance(Duration::from_secs(1)).await;
        second.await.expect("second waiter finishes");
        assert!(governor.state().queues.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn waiting_download_switches_to_private_limit() {
        let governor = Arc::new(BandwidthGovernor::new(Some(1)));
        governor.acquire(id(9), 1).await;
        let task = tokio::spawn({
            let governor = Arc::clone(&governor);
            async move { governor.acquire(id(1), 5).await }
        });
        tokio::task::yield_now().await;
        governor.set_download_limit(id(1), Some(5));
        task.await.expect("private limit wakes waiter");
        assert!(governor.state().queues.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn unlimited_global_limit_releases_all_queued_downloads() {
        let governor = Arc::new(BandwidthGovernor::new(Some(1)));
        governor.acquire(id(9), 1).await;
        let first = tokio::spawn({
            let governor = Arc::clone(&governor);
            async move { governor.acquire(id(1), 10).await }
        });
        let second = tokio::spawn({
            let governor = Arc::clone(&governor);
            async move { governor.acquire(id(2), 10).await }
        });
        tokio::task::yield_now().await;
        governor.set_global_limit(None);
        first.await.expect("first wakes");
        second.await.expect("second wakes");
        assert!(governor.state().queues.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn waiting_private_download_switches_to_global_limit() {
        let governor = Arc::new(BandwidthGovernor::new(Some(10)));
        governor.register(id(1), Some(1));
        governor.acquire(id(1), 1).await;
        let task = tokio::spawn({
            let governor = Arc::clone(&governor);
            async move { governor.acquire(id(1), 5).await }
        });
        tokio::task::yield_now().await;
        governor.set_download_limit(id(1), None);
        task.await.expect("global limit wakes waiter");
        assert!(governor.state().queues.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn reducing_capacity_during_wait_recalculates_grant() {
        let governor = Arc::new(BandwidthGovernor::new(Some(100)));
        governor.acquire(id(1), 100).await;
        let started = Instant::now();
        let task = tokio::spawn({
            let governor = Arc::clone(&governor);
            async move { governor.acquire(id(1), 50).await }
        });
        tokio::task::yield_now().await;
        governor.set_global_limit(Some(10));
        task.await.expect("smaller grants finish");
        assert!(started.elapsed() >= Duration::from_secs(5));
    }
}
