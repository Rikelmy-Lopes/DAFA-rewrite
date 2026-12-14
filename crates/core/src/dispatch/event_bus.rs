//! Event bus and progress coalescing.

use std::sync::Arc;

use thiserror::Error;
use time::{Duration, OffsetDateTime};
use tokio::sync::broadcast;

use super::Event;

/// Default event channel capacity.
pub const DEFAULT_EVENT_CAPACITY: usize = 256;

/// Default minimum interval between coalesced progress events.
pub const DEFAULT_PROGRESS_INTERVAL: Duration = Duration::milliseconds(250);

/// Failure while receiving an event.
#[derive(Debug, Error, Clone, Copy, PartialEq, Eq)]
pub enum SubscriptionError {
    /// The bus no longer has a sender.
    #[error("event bus closed")]
    Closed,
}

/// Broadcast event bus with lag-tolerant subscribers.
#[derive(Debug)]
pub struct EventBus {
    sender: broadcast::Sender<Arc<dyn Event>>,
}

impl EventBus {
    /// Creates a bus with the given subscriber buffer capacity.
    #[must_use]
    pub fn new(capacity: usize) -> Self {
        let (sender, _receiver) = broadcast::channel(capacity.max(1));
        Self { sender }
    }

    /// Publishes an event to every current subscriber.
    ///
    /// Publishing never blocks on a slow subscriber; a lagging subscriber
    /// misses old events and resumes from the next available one.
    pub fn publish(&self, event: Arc<dyn Event>) {
        let _ = self.sender.send(event);
    }

    /// Creates a new subscriber.
    #[must_use]
    pub fn subscribe(&self) -> EventSubscription {
        EventSubscription {
            receiver: self.sender.subscribe(),
        }
    }

    /// Returns the number of active subscribers.
    #[must_use]
    pub fn subscriber_count(&self) -> usize {
        self.sender.receiver_count()
    }
}

/// One subscriber of an [`EventBus`].
#[derive(Debug)]
pub struct EventSubscription {
    receiver: broadcast::Receiver<Arc<dyn Event>>,
}

impl EventSubscription {
    /// Receives the next event.
    ///
    /// Lagging is logged as a warning and skipped: the caller receives the
    /// next available event instead of a gap.
    ///
    /// # Errors
    ///
    /// Returns [`SubscriptionError::Closed`] when the bus is gone.
    pub async fn recv(&mut self) -> Result<Arc<dyn Event>, SubscriptionError> {
        loop {
            match self.receiver.recv().await {
                Ok(event) => return Ok(event),
                Err(broadcast::error::RecvError::Lagged(skipped)) => {
                    tracing::warn!(skipped, "event subscriber lagged; skipping stale events");
                }
                Err(broadcast::error::RecvError::Closed) => {
                    return Err(SubscriptionError::Closed);
                }
            }
        }
    }

    /// Tries to receive an event without waiting.
    #[must_use]
    pub fn try_recv(&mut self) -> Option<Arc<dyn Event>> {
        match self.receiver.try_recv() {
            Ok(event) => Some(event),
            Err(broadcast::error::TryRecvError::Lagged(skipped)) => {
                tracing::warn!(skipped, "event subscriber lagged; skipping stale events");
                self.receiver.try_recv().ok()
            }
            Err(broadcast::error::TryRecvError::Empty | broadcast::error::TryRecvError::Closed) => {
                None
            }
        }
    }
}

/// Interval-gated holder that keeps only the newest value.
#[derive(Debug, Clone)]
pub struct ProgressCoalescer<T> {
    interval: Duration,
    last_emitted: Option<OffsetDateTime>,
    pending: Option<T>,
}

impl<T> ProgressCoalescer<T> {
    /// Creates a coalescer with the given minimum interval.
    #[must_use]
    pub fn new(interval: Duration) -> Self {
        Self {
            interval,
            last_emitted: None,
            pending: None,
        }
    }

    /// Offers a value and returns it only when the interval has elapsed.
    ///
    /// A value offered before the interval elapses replaces any earlier
    /// pending value, so the newest value wins.
    pub fn push(&mut self, now: OffsetDateTime, value: T) -> Option<T> {
        let elapsed = match self.last_emitted {
            None => true,
            Some(last) => now - last >= self.interval,
        };
        if elapsed {
            self.last_emitted = Some(now);
            self.pending = None;
            Some(value)
        } else {
            self.pending = Some(value);
            None
        }
    }

    /// Returns the newest pending value, if any, and clears it.
    pub fn flush(&mut self) -> Option<T> {
        self.pending.take()
    }
}

#[cfg(test)]
mod tests {
    use std::any::Any;

    use super::*;

    #[derive(Debug)]
    struct Number;

    impl Event for Number {
        fn name(&self) -> &'static str {
            "Number"
        }

        fn as_any(&self) -> &dyn Any {
            self
        }
    }

    #[tokio::test]
    async fn slow_subscriber_lag_does_not_block_the_bus() {
        let bus = EventBus::new(2);
        let mut slow = bus.subscribe();
        let mut fast = bus.subscribe();
        for _ in 0..10 {
            bus.publish(Arc::new(Number));
            let event = fast.try_recv().expect("fast subscriber keeps up");
            assert!(event.as_any().downcast_ref::<Number>().is_some());
        }

        let next = slow.recv().await.expect("lag recovers");
        assert!(next.as_any().downcast_ref::<Number>().is_some());
    }

    #[test]
    fn coalescer_emits_at_most_one_event_per_interval_and_keeps_newest() {
        let start = OffsetDateTime::from_unix_timestamp(100).expect("valid time");
        let mut coalescer = ProgressCoalescer::new(Duration::milliseconds(250));

        assert_eq!(coalescer.push(start, 1), Some(1));
        assert_eq!(coalescer.push(start + Duration::milliseconds(100), 2), None);
        assert_eq!(coalescer.push(start + Duration::milliseconds(150), 3), None);
        assert_eq!(
            coalescer.push(start + Duration::milliseconds(250), 4),
            Some(4)
        );
        assert_eq!(coalescer.push(start + Duration::milliseconds(300), 5), None);
        assert_eq!(coalescer.flush(), Some(5));
        assert_eq!(coalescer.flush(), None);
    }

    #[test]
    fn bus_counts_subscribers() {
        let bus = EventBus::new(4);

        let first = bus.subscribe();
        let second = bus.subscribe();

        assert_eq!(bus.subscriber_count(), 2);
        drop(first);
        drop(second);
        assert_eq!(bus.subscriber_count(), 0);
    }
}
