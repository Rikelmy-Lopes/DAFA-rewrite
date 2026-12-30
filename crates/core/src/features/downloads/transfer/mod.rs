//! Transfer engine, single-stream and segmented transfers.

mod engine;
mod segmented;
mod single_stream;

use std::future::Future;
use std::num::NonZeroUsize;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::Duration;

use thiserror::Error;

pub(super) use engine::{TransferEngine, TransferOutcome, TransferRequest};

use crate::ids::DownloadId;
use crate::ports::fs::StorageError;
use crate::ports::net::HttpError;
pub use crate::ports::net::Pacing;

async fn granted_length(
    pacing: Option<&dyn Pacing>,
    id: DownloadId,
    length: NonZeroUsize,
    cancel: &AtomicBool,
) -> Result<usize, TransferError> {
    let granted = match pacing {
        Some(pacing) => cancellable(pacing.grant(id, length), cancel).await?.get(),
        None => length.get(),
    };
    if granted > length.get() {
        return Err(TransferError::Http(HttpError::Body(
            "pacer granted more bytes than requested".to_owned(),
        )));
    }
    if cancel.load(Ordering::Relaxed) {
        return Err(TransferError::Cancelled);
    }
    Ok(granted)
}

/// Live transfer progress reported by the engine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProgressUpdate {
    /// Download identifier.
    pub id: DownloadId,
    /// Bytes transferred so far.
    pub downloaded: u64,
    /// Total size, when known.
    pub total: Option<u64>,
    /// Active elapsed time.
    pub elapsed: time::Duration,
    /// Current speed in bytes per second.
    pub speed: u64,
}

/// Receives live progress so the owner can keep its state current.
pub trait ProgressListener: Send + Sync {
    /// Records one coalesced progress snapshot.
    fn on_progress(&self, update: ProgressUpdate);

    /// Records the identity of a fresh full response before any of its bytes are written.
    ///
    /// # Errors
    ///
    /// Returns a transfer error when the identity cannot be persisted.
    fn on_full_response(
        &self,
        _id: DownloadId,
        _representation: Option<crate::ports::net::Representation>,
        _total: Option<u64>,
    ) -> Result<(), TransferError> {
        Ok(())
    }
}

/// Receives segment snapshots so the owner can persist resume state.
pub trait SegmentCheckpoint: Send + Sync {
    /// Stores the current segment progress for a download.
    fn checkpoint(
        &self,
        id: DownloadId,
        segments: &[crate::features::downloads::model::segment::Segment],
    );
}

/// Resume point recovered from persisted state between attempts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResumeState {
    /// Bytes already written, used by single-stream transfers.
    pub resume_from: u64,
    /// Segment snapshot, used by segmented transfers.
    pub segments: Vec<crate::features::downloads::model::segment::Segment>,
}

/// Recovers the resume point persisted by earlier checkpoints.
pub trait ResumeSource: Send + Sync {
    /// Returns the resume point for a download, or `None` when none is stored.
    fn resume(&self, id: DownloadId, destination: &Path) -> Option<ResumeState>;
}

/// Concurrency limit shared by all attempts of one transfer.
#[derive(Debug)]
pub struct SharedConcurrency {
    current: AtomicU32,
    configured: u32,
    running: AtomicU32,
    #[cfg(test)]
    adjusted: AtomicBool,
}

impl SharedConcurrency {
    /// Creates a limit of at least one.
    #[must_use]
    pub fn new(initial: u32) -> Self {
        let configured = initial.max(1);
        Self {
            current: AtomicU32::new(configured),
            configured,
            running: AtomicU32::new(0),
            #[cfg(test)]
            adjusted: AtomicBool::new(false),
        }
    }

    /// Returns the current maximum concurrent connections.
    #[must_use]
    pub fn current(&self) -> u32 {
        self.current.load(Ordering::Relaxed)
    }

    /// Returns the configured limit before any rate-limit reduction.
    #[must_use]
    pub const fn configured(&self) -> u32 {
        self.configured
    }

    /// Returns the number of segment tasks that are currently running.
    #[must_use]
    pub fn running(&self) -> u32 {
        self.running.load(Ordering::Relaxed)
    }

    /// Records one started segment task.
    pub(crate) fn segment_started(&self) {
        self.running.fetch_add(1, Ordering::Relaxed);
    }

    /// Records one finished segment task, never below zero.
    pub(crate) fn segment_finished(&self) {
        loop {
            let running = self.running.load(Ordering::Relaxed);
            let next = running.saturating_sub(1);
            if self
                .running
                .compare_exchange(running, next, Ordering::Relaxed, Ordering::Relaxed)
                .is_ok()
            {
                return;
            }
        }
    }

    /// Replaces the running count, used when a transfer starts or aborts.
    pub(crate) fn set_running(&self, running: u32) {
        self.running.store(running, Ordering::Relaxed);
    }

    /// Returns whether a rate limit reduced the limit.
    #[must_use]
    #[cfg(test)]
    fn adjusted(&self) -> bool {
        self.adjusted.load(Ordering::Relaxed)
    }

    /// Reduces the limit by one, never below one, and returns the new value.
    pub fn reduce(&self) -> u32 {
        loop {
            let previous = self.current.load(Ordering::Relaxed);
            let next = previous.saturating_sub(1).max(1);
            if self
                .current
                .compare_exchange(previous, next, Ordering::Relaxed, Ordering::Relaxed)
                .is_ok()
            {
                #[cfg(test)]
                if next < previous {
                    self.adjusted.store(true, Ordering::Relaxed);
                }
                return next;
            }
        }
    }
}

/// Failure while transferring a download.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum TransferError {
    /// The HTTP adapter failed.
    #[error(transparent)]
    Http(#[from] HttpError),
    /// The storage adapter failed.
    #[error(transparent)]
    Storage(#[from] StorageError),
    /// The user cancelled the transfer.
    #[error("transfer cancelled")]
    Cancelled,
    /// A video transfer failed with a diagnostic and a UI translation key.
    #[error("video transfer failed: {diagnostic}")]
    Video {
        /// Localized message shown in the Downloads tab.
        message_key: &'static str,
        /// Action to offer when this failure reaches the queue.
        retry_action: super::model::download::RetryAction,
        /// Technical cause rendered in the log.
        diagnostic: String,
    },
}

/// Polls cancellation while awaiting transfer work, dropping the work on cancel.
pub(crate) async fn cancellable<T>(
    future: impl Future<Output = T>,
    cancel: &AtomicBool,
) -> Result<T, TransferError> {
    const POLL_INTERVAL: Duration = Duration::from_millis(25);

    if cancel.load(Ordering::Relaxed) {
        return Err(TransferError::Cancelled);
    }
    let mut future = std::pin::pin!(future);
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Err(TransferError::Cancelled);
        }
        tokio::select! {
            output = &mut future => return Ok(output),
            () = tokio::time::sleep(POLL_INTERVAL) => {}
        }
    }
}

impl TransferError {
    /// Returns whether another attempt can succeed.
    #[must_use]
    pub fn retryable(&self) -> bool {
        match self {
            Self::Http(HttpError::Transport(_) | HttpError::Interrupted(_)) => true,
            Self::Http(HttpError::Status(status)) => *status >= 500 || *status == 429,
            Self::Http(HttpError::Body(_) | HttpError::UnexpectedHtml)
            | Self::Storage(_)
            | Self::Video { .. }
            | Self::Cancelled => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::ports::fs::StorageError;

    #[test]
    fn transport_and_interrupted_bodies_are_retryable() {
        assert!(TransferError::Http(HttpError::Transport("reset".to_owned())).retryable());
        assert!(TransferError::Http(HttpError::Interrupted("cut".to_owned())).retryable());
    }

    #[test]
    fn server_errors_are_retryable_but_client_errors_are_not() {
        assert!(TransferError::Http(HttpError::Status(503)).retryable());
        assert!(!TransferError::Http(HttpError::Status(404)).retryable());
    }

    #[test]
    fn rate_limit_status_is_retryable() {
        assert!(TransferError::Http(HttpError::Status(429)).retryable());
    }

    #[test]
    fn shared_concurrency_reduces_until_one() {
        let concurrency = SharedConcurrency::new(3);

        assert_eq!(concurrency.reduce(), 2);
        assert!(concurrency.adjusted());
        assert_eq!(concurrency.reduce(), 1);
        assert_eq!(concurrency.reduce(), 1);
        assert_eq!(concurrency.current(), 1);
    }

    #[test]
    fn configured_limit_survives_rate_limit_reductions() {
        let concurrency = SharedConcurrency::new(4);

        concurrency.reduce();
        concurrency.reduce();

        assert_eq!(concurrency.current(), 2);
        assert_eq!(concurrency.configured(), 4);
    }

    #[test]
    fn running_segment_activity_tracks_start_and_finish() {
        let concurrency = SharedConcurrency::new(2);

        concurrency.segment_started();
        concurrency.segment_started();
        assert_eq!(concurrency.running(), 2);
        concurrency.segment_finished();
        assert_eq!(concurrency.running(), 1);
        concurrency.set_running(0);
        concurrency.segment_finished();
        assert_eq!(concurrency.running(), 0);
    }

    #[test]
    fn shared_concurrency_at_one_is_not_marked_adjusted() {
        let concurrency = SharedConcurrency::new(1);

        assert_eq!(concurrency.reduce(), 1);
        assert!(!concurrency.adjusted());
    }

    #[test]
    fn shared_concurrency_clone_shares_the_limit() {
        let concurrency = Arc::new(SharedConcurrency::new(2));
        let clone = Arc::clone(&concurrency);

        clone.reduce();

        assert_eq!(concurrency.current(), 1);
        assert!(concurrency.adjusted());
    }

    #[test]
    fn protocol_storage_and_cancellation_are_not_retryable() {
        assert!(!TransferError::Http(HttpError::Body("bad range".to_owned())).retryable());
        assert!(!TransferError::Storage(StorageError::Io("disk full".to_owned())).retryable());
        assert!(!TransferError::Cancelled.retryable());
    }

    #[tokio::test]
    async fn cancellation_interrupts_a_pending_future() {
        use std::sync::Arc;
        use std::time::Duration;

        let cancel = Arc::new(AtomicBool::new(false));
        let setter = Arc::clone(&cancel);
        let task = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            setter.store(true, Ordering::Relaxed);
        });
        let result = tokio::time::timeout(
            Duration::from_secs(1),
            cancellable(std::future::pending::<()>(), cancel.as_ref()),
        )
        .await;
        task.await.expect("setter");

        assert!(matches!(result, Ok(Err(TransferError::Cancelled))));
    }
}
