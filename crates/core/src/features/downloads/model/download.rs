//! Download entity and state transitions.

use std::path::PathBuf;

use time::OffsetDateTime;
use url::Url;

use crate::features::downloads::model::filename::part_path;
use crate::features::downloads::model::progress::Progress;
use crate::features::downloads::model::state::{DownloadState, TransitionError};
use crate::features::video_downloads::VideoSource;
use crate::ids::DownloadId;

/// One download owned by the queue.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Download {
    /// Stable identifier.
    pub id: DownloadId,
    /// Source URL.
    pub source_url: Url,
    /// Manifest information for a video download.
    pub video: Option<VideoSource>,
    /// Destination file path.
    pub destination: PathBuf,
    /// Resolved file name.
    pub filename: String,
    /// Optional per-download bandwidth limit in bytes per second.
    pub bandwidth_limit: Option<u64>,
    /// Current lifecycle state.
    pub state: DownloadState,
    /// Transfer progress.
    pub progress: Progress,
    /// Target segment count.
    pub segment_count: u32,
    /// Whether the server advertised byte-range support when resolved.
    pub supports_ranges: bool,
    /// Strong validator associated with the partial file.
    pub representation: Option<crate::ports::net::Representation>,
    /// Last failure message, when failed.
    pub last_error: Option<String>,
    /// Action to offer when retrying this download.
    pub retry_action: RetryAction,
    /// Creation time; queue order is oldest first.
    pub created_at: OffsetDateTime,
    /// Last modification time.
    pub updated_at: OffsetDateTime,
}

impl Download {
    /// Creates a new download in the [`DownloadState::Added`] state.
    #[must_use]
    pub fn new(
        id: DownloadId,
        source_url: Url,
        destination: PathBuf,
        filename: String,
        segment_count: u32,
        now: OffsetDateTime,
    ) -> Self {
        Self {
            id,
            source_url,
            video: None,
            destination,
            filename,
            bandwidth_limit: None,
            state: DownloadState::Added,
            progress: Progress::new(None),
            segment_count: segment_count.max(1),
            supports_ranges: false,
            representation: None,
            last_error: None,
            retry_action: RetryAction::Retry,
            created_at: now,
            updated_at: now,
        }
    }

    /// Moves the download to a new state.
    ///
    /// # Errors
    ///
    /// Returns [`TransitionError`] and changes nothing for an illegal
    /// transition.
    pub fn transition_to(
        &mut self,
        next: DownloadState,
        now: OffsetDateTime,
    ) -> Result<(), TransitionError> {
        self.state.transition_to(next)?;
        self.updated_at = now;
        Ok(())
    }

    /// Returns the path of the file while this download is incomplete.
    #[must_use]
    pub fn part_path(&self) -> PathBuf {
        part_path(&self.destination)
    }

    /// Returns the effective cap: the private limit when set, otherwise the
    /// global limit.
    ///
    /// A per-download limit replaces the global limit for this download. `None`
    /// for the global limit means no global cap.
    #[must_use]
    pub fn effective_bandwidth_limit(&self, global_limit: Option<u64>) -> Option<u64> {
        self.bandwidth_limit.or(global_limit)
    }
}

/// Next action when a user retries a download.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RetryAction {
    /// Retry using the existing download settings.
    #[default]
    Retry,
    /// Ask the user to select an available video resolution.
    ChooseResolution,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn download(limit: Option<u64>) -> Download {
        let now = OffsetDateTime::from_unix_timestamp(100).expect("time");
        let mut download = Download::new(
            DownloadId::from_uuid(uuid::Uuid::from_u128(1)),
            Url::parse("https://example.test/file.bin").expect("url"),
            PathBuf::from("file.bin"),
            "file.bin".to_owned(),
            4,
            now,
        );
        download.bandwidth_limit = limit;
        download
    }

    #[test]
    fn effective_cap_prefers_the_private_limit() {
        let download = download(Some(500));

        assert_eq!(download.effective_bandwidth_limit(Some(1000)), Some(500));
        assert_eq!(download.effective_bandwidth_limit(Some(200)), Some(500));
    }

    #[test]
    fn no_global_cap_keeps_the_per_download_limit() {
        let download = download(Some(500));

        assert_eq!(download.effective_bandwidth_limit(None), Some(500));
    }

    #[test]
    fn download_without_a_limit_uses_the_global_allocation() {
        let download = download(None);

        assert_eq!(download.effective_bandwidth_limit(Some(1000)), Some(1000));
        assert_eq!(download.effective_bandwidth_limit(None), None);
    }

    #[test]
    fn part_path_while_incomplete_keeps_the_final_name_as_prefix() {
        let download = download(None);

        assert_eq!(download.part_path(), PathBuf::from("file.bin.part"));
    }

    #[test]
    fn illegal_transition_leaves_the_download_unchanged() {
        let mut download = download(None);

        let result = download.transition_to(DownloadState::Completed, download.created_at);

        assert!(result.is_err());
        assert_eq!(download.state, DownloadState::Added);
    }

    #[test]
    fn legal_transition_updates_state_and_timestamp() {
        let mut download = download(None);
        let later = download.created_at + time::Duration::seconds(5);

        download
            .transition_to(DownloadState::Queued, later)
            .expect("queued");

        assert_eq!(download.state, DownloadState::Queued);
        assert_eq!(download.updated_at, later);
    }
}
