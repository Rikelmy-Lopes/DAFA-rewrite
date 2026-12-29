//! Ports owned by the downloads feature.

use std::path::Path;

use crate::features::downloads::error::DownloadError;
use crate::features::downloads::model::queue::Queue;
use crate::features::downloads::model::segment::Segment;
use crate::ids::DownloadId;
use crate::ports::fs::StorageError;

/// Result of restoring the queue from disk.
#[derive(Debug, Clone)]
pub struct RestoredDownloads {
    /// Restored queue.
    pub queue: Queue,
    /// Catalog key for a recoverable problem, when any.
    pub warning: Option<&'static str>,
}

/// Outcome of reading a segment state file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SegmentLoad {
    /// No state exists.
    Missing,
    /// State was read and is structurally valid.
    Loaded(Vec<Segment>),
    /// State was unreadable or incompatible; the download restarts.
    Corrupt,
}

/// Checks whether a destination file already exists.
pub trait FileProbe: Send + Sync {
    /// Returns whether the path exists.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError`] when existence cannot be determined.
    fn exists(&self, path: &Path) -> Result<bool, StorageError>;
}

/// Persists and restores the download queue.
pub trait DownloadStatePersistence: Send + Sync {
    /// Loads the queue.
    ///
    /// # Errors
    ///
    /// Returns a typed error when an existing state file cannot be read.
    fn load(&self) -> Result<RestoredDownloads, DownloadError>;

    /// Saves the queue atomically.
    ///
    /// # Errors
    ///
    /// Returns a typed error when serialization or the write fails.
    fn save(&self, queue: &Queue) -> Result<(), DownloadError>;
}

/// Persists per-download segment progress.
pub trait SegmentPersistence: Send + Sync {
    /// Loads segment state for a download.
    ///
    /// # Errors
    ///
    /// Returns a typed error when an existing state file cannot be read.
    fn load(&self, id: DownloadId) -> Result<SegmentLoad, DownloadError>;

    /// Saves segment state for a download atomically.
    ///
    /// # Errors
    ///
    /// Returns a typed error when serialization or the write fails.
    fn save(&self, id: DownloadId, segments: &[Segment]) -> Result<(), DownloadError>;

    /// Deletes segment state for a download.
    ///
    /// # Errors
    ///
    /// Returns a typed error when the file cannot be removed.
    fn delete(&self, id: DownloadId) -> Result<(), DownloadError>;
}
