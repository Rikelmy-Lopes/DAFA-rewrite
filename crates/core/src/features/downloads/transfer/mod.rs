//! Transfer engine, single-stream and segmented transfers.

pub mod engine;
pub mod segmented;
pub mod single_stream;

use std::path::Path;

use thiserror::Error;

pub use engine::{RetryPolicy, TransferEngine, TransferOutcome, TransferRequest};

use crate::dispatch::BoxFuture;
use crate::ids::DownloadId;
use crate::ports::fs::StorageError;
use crate::ports::net::HttpError;

/// Applies backpressure to a running transfer.
pub trait Pacing: Send + Sync {
    /// Waits until `bytes` may be transferred for one download.
    fn pace<'a>(&'a self, id: DownloadId, bytes: u64) -> BoxFuture<'a, ()>;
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
}

impl TransferError {
    /// Returns whether another attempt can succeed.
    #[must_use]
    pub fn retryable(&self) -> bool {
        match self {
            Self::Http(HttpError::Transport(_) | HttpError::Interrupted(_)) => true,
            Self::Http(HttpError::Status(status)) => *status >= 500,
            Self::Http(HttpError::Body(_)) | Self::Storage(_) | Self::Cancelled => false,
        }
    }
}

#[cfg(test)]
mod tests {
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
    fn protocol_storage_and_cancellation_are_not_retryable() {
        assert!(!TransferError::Http(HttpError::Body("bad range".to_owned())).retryable());
        assert!(!TransferError::Storage(StorageError::Io("disk full".to_owned())).retryable());
        assert!(!TransferError::Cancelled.retryable());
    }
}
