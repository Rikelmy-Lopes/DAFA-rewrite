//! Transfer engine, single-stream and segmented transfers.

pub mod engine;
pub mod segmented;
pub mod single_stream;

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
            Self::Http(HttpError::Transport(_)) => true,
            Self::Http(HttpError::Status(status)) => *status >= 500,
            Self::Http(HttpError::Body(_)) | Self::Storage(_) | Self::Cancelled => false,
        }
    }
}
