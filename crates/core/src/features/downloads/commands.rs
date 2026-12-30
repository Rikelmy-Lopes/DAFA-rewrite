//! Commands owned by the downloads feature.

use std::path::PathBuf;

use crate::dispatch::{CommandId, TypedCommand};
use crate::features::video_downloads::VideoSource;
use crate::ids::DownloadId;

/// What the queue does with a newly added download.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum EnqueueMode {
    /// Keep the entry in the `Added` state until the user starts it.
    Hold,
    /// Let the scheduler start it when a concurrency slot is free.
    #[default]
    Start,
}

/// Adds a download to the queue.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnqueueDownload {
    /// Source URL.
    pub url: String,
    /// Explicit manifest type and resolution, when selected in the dialog.
    pub video: Option<VideoSource>,
    /// Manifest-derived size for the selected video, when known from preview.
    pub video_estimated_bytes: Option<u64>,
    /// Subtitle rendition to enqueue as an independent download beside the video.
    pub companion_subtitle: Option<url::Url>,
    /// Destination directory; the service default applies when absent.
    pub directory: Option<PathBuf>,
    /// Final filename; resolved from the response when absent.
    pub filename: Option<String>,
    /// Overrides the default segment count for this download only.
    pub segment_count: Option<u32>,
    /// Whether the scheduler may start the transfer.
    pub mode: EnqueueMode,
}

impl EnqueueDownload {
    /// Stable command identifier.
    pub const ID: CommandId = CommandId::new("downloads.enqueue");

    /// Builds a command that resolves its destination and starts normally.
    #[must_use]
    pub fn new(url: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            video: None,
            video_estimated_bytes: None,
            companion_subtitle: None,
            directory: None,
            filename: None,
            segment_count: None,
            mode: EnqueueMode::Start,
        }
    }
}

impl TypedCommand for EnqueueDownload {
    const ID: CommandId = EnqueueDownload::ID;
}

/// Pauses a queued or running download.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PauseDownload {
    /// Download identifier.
    pub id: DownloadId,
}

impl PauseDownload {
    /// Stable command identifier.
    pub const ID: CommandId = CommandId::new("downloads.pause");
}

impl TypedCommand for PauseDownload {
    const ID: CommandId = PauseDownload::ID;
}

/// Starts an added download or resumes a paused one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResumeDownload {
    /// Download identifier.
    pub id: DownloadId,
}

impl ResumeDownload {
    /// Stable command identifier.
    pub const ID: CommandId = CommandId::new("downloads.resume");
}

impl TypedCommand for ResumeDownload {
    const ID: CommandId = ResumeDownload::ID;
}

/// Cancels a download and keeps partial data.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CancelDownload {
    /// Download identifier.
    pub id: DownloadId,
}

impl CancelDownload {
    /// Stable command identifier.
    pub const ID: CommandId = CommandId::new("downloads.cancel");
}

impl TypedCommand for CancelDownload {
    const ID: CommandId = CancelDownload::ID;
}

/// Retries a failed download from the beginning.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetryDownload {
    /// Download identifier.
    pub id: DownloadId,
}

impl RetryDownload {
    /// Stable command identifier.
    pub const ID: CommandId = CommandId::new("downloads.retry");
}

impl TypedCommand for RetryDownload {
    const ID: CommandId = RetryDownload::ID;
}

/// Queues a failed video again with a newly selected resolution.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetryVideoDownload {
    /// Download identifier.
    pub id: DownloadId,
    /// Selected height in pixels, if advertised.
    pub resolution: Option<u32>,
    /// Manifest-derived size for the selected resolution, when known.
    pub estimated_bytes: Option<u64>,
}

impl RetryVideoDownload {
    /// Stable command identifier.
    pub const ID: CommandId = CommandId::new("downloads.retry_video");
}

impl TypedCommand for RetryVideoDownload {
    const ID: CommandId = RetryVideoDownload::ID;
}

/// Removes a download and deletes its partial data.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RemoveDownload {
    /// Download identifier.
    pub id: DownloadId,
}

impl RemoveDownload {
    /// Stable command identifier.
    pub const ID: CommandId = CommandId::new("downloads.remove");
}

impl TypedCommand for RemoveDownload {
    const ID: CommandId = RemoveDownload::ID;
}

/// File policy for removing selected downloads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemoveFiles {
    /// Keep a completed destination; delete temporary data of incomplete downloads.
    KeepDestination,
    /// Delete the destination and every temporary file.
    DeleteDestination,
}

/// Removes selected downloads with an explicit file policy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoveDownloads {
    /// Downloads to remove.
    pub ids: Vec<DownloadId>,
    /// What happens to their files.
    pub files: RemoveFiles,
}

impl RemoveDownloads {
    /// Stable command identifier.
    pub const ID: CommandId = CommandId::new("downloads.remove_selected");
}

impl TypedCommand for RemoveDownloads {
    const ID: CommandId = RemoveDownloads::ID;
}

/// Changes the optional per-download bandwidth limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SetDownloadBandwidthLimit {
    /// Download identifier.
    pub id: DownloadId,
    /// New limit in bytes per second; `None` removes the limit.
    pub limit: Option<u64>,
}

impl SetDownloadBandwidthLimit {
    /// Stable command identifier.
    pub const ID: CommandId = CommandId::new("downloads.set_bandwidth_limit");
}

impl TypedCommand for SetDownloadBandwidthLimit {
    const ID: CommandId = SetDownloadBandwidthLimit::ID;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_ids_are_unique_and_stable() {
        let expected = [
            (EnqueueDownload::ID, "downloads.enqueue"),
            (PauseDownload::ID, "downloads.pause"),
            (ResumeDownload::ID, "downloads.resume"),
            (CancelDownload::ID, "downloads.cancel"),
            (RetryDownload::ID, "downloads.retry"),
            (RetryVideoDownload::ID, "downloads.retry_video"),
            (RemoveDownload::ID, "downloads.remove"),
            (RemoveDownloads::ID, "downloads.remove_selected"),
            (
                SetDownloadBandwidthLimit::ID,
                "downloads.set_bandwidth_limit",
            ),
        ];

        for (id, name) in expected {
            assert_eq!(id.as_str(), name);
        }
    }
}
