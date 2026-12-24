//! Downloads use cases: commands, queries, restore and transfer lifecycle.
//!
//! The service owns the in-memory queue and the scheduler. It never performs
//! network or filesystem work inline on the caller for a whole transfer:
//! enqueue resolves the target with one `HEAD` request and every transfer runs
//! in a background task.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use time::OffsetDateTime;

use crate::clock::Clock;
use crate::dispatch::{Command, CommandError, EventBus};
use crate::features::downloads::bandwidth::BandwidthGovernor;
use crate::features::downloads::commands::{
    CancelDownload, EnqueueDownload, PauseDownload, RemoveDownload, RemoveDownloads,
    ResumeDownload, RetryDownload, SetDownloadBandwidthLimit,
};
use crate::features::downloads::error::DownloadError;
use crate::features::downloads::events::QueueChanged;
use crate::features::downloads::model::download::Download;
use crate::features::downloads::model::filename::part_path;
use crate::features::downloads::model::queue::Queue;
use crate::features::downloads::model::state::DownloadState;
use crate::features::downloads::ports::DownloadStatePersistence;
use crate::features::downloads::ports::{FileProbe, SegmentPersistence};
use crate::features::downloads::service::checkpoint::StoreCheckpoint;
use crate::features::downloads::service::runner::{counts_of, start_ready, Shared, VideoTransfer};
use crate::features::downloads::transfer::{
    Pacing, ResumeSource, SegmentCheckpoint, TransferEngine,
};
use crate::ids::{DownloadId, IdSource};
use crate::logging::format_error_chain;
use crate::ports::fs::StoragePort;
use crate::ports::net::HttpPort;

mod checkpoint;
mod completion;
mod handlers;
mod runner;
mod use_cases;

#[cfg(test)]
mod test_support;

use crate::features::video_downloads::{VideoEngine, VideoOption, VideoSource};
pub use handlers::{command_ids, register_handlers};

/// Ports and settings that the downloads service needs.
pub struct DownloadsPorts {
    /// Queue persistence.
    pub state: Arc<dyn DownloadStatePersistence>,
    /// Segment persistence.
    pub segments: Arc<dyn SegmentPersistence>,
    /// Directory for per-job video staging.
    pub video_segments_dir: PathBuf,
    /// HTTP transport.
    pub http: Arc<dyn HttpPort>,
    /// Byte storage.
    pub storage: Arc<dyn StoragePort>,
    /// Destination existence probe.
    pub probe: Arc<dyn FileProbe>,
    /// Identifier source.
    pub ids: Arc<dyn IdSource>,
    /// Time source.
    pub clock: Arc<dyn Clock>,
    /// Event bus.
    pub events: Arc<EventBus>,
    /// Download directory.
    pub directory: PathBuf,
    /// Segment count for new downloads.
    pub segment_count: u32,
    /// Maximum number of running downloads.
    pub max_concurrent: u32,
    /// Shared bandwidth budget for every running transfer.
    pub bandwidth: Arc<BandwidthGovernor>,
}

/// Read-only download snapshot for the UI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DownloadView {
    /// Stable identifier.
    pub id: DownloadId,
    /// Source URL.
    pub source_url: String,
    /// Selected video source, if this is a manifest download.
    pub video: Option<VideoSource>,
    /// Whether the running video job is writing the final MP4.
    pub finalizing: bool,
    /// Resolved file name.
    pub filename: String,
    /// Destination file path.
    pub destination: PathBuf,
    /// Lifecycle state.
    pub state: DownloadState,
    /// Bytes downloaded so far.
    pub downloaded: u64,
    /// Total size, when known.
    pub total: Option<u64>,
    /// Whether the total is a manifest-derived estimate.
    pub total_estimated: bool,
    /// Completed video part count.
    pub completed_parts: u32,
    /// Total video part count.
    pub total_parts: u32,
    /// Current speed in bytes per second.
    pub speed: u64,
    /// Active elapsed time.
    pub elapsed: time::Duration,
    /// Optional per-download bandwidth limit.
    pub bandwidth_limit: Option<u64>,
    /// Last failure detail, when failed.
    pub last_error: Option<String>,
    /// Creation time.
    pub created_at: OffsetDateTime,
    /// Last modification time.
    pub updated_at: OffsetDateTime,
    /// Segment tasks currently running.
    pub segments_running: u32,
    /// Configured maximum segments for this download.
    pub segments_max: u32,
}

impl DownloadView {
    /// Returns the file the user can open: the final name when completed,
    /// otherwise the temporary name.
    #[must_use]
    pub fn file_path(&self) -> PathBuf {
        if self.state == DownloadState::Completed {
            self.destination.clone()
        } else {
            part_path(&self.destination)
        }
    }
}

impl From<&Download> for DownloadView {
    fn from(download: &Download) -> Self {
        Self {
            id: download.id,
            source_url: download.source_url.to_string(),
            video: download.video.clone(),
            finalizing: false,
            filename: download.filename.clone(),
            destination: download.destination.clone(),
            state: download.state,
            downloaded: download.progress.downloaded(),
            total: download.progress.total(),
            total_estimated: download.progress.total_estimated(),
            completed_parts: download.progress.completed_parts(),
            total_parts: download.progress.total_parts(),
            speed: download.progress.speed(),
            elapsed: download.progress.elapsed(),
            bandwidth_limit: download.bandwidth_limit,
            last_error: download.last_error.clone(),
            created_at: download.created_at,
            updated_at: download.updated_at,
            segments_running: 0,
            segments_max: download.segment_count,
        }
    }
}

/// Metadata resolved for a link before it is queued.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DownloadPreview {
    /// Final filename inside the destination directory.
    pub filename: String,
    /// Metadata specific to the type of download.
    pub kind: DownloadPreviewKind,
}

/// Source-specific metadata resolved before queueing a download.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DownloadPreviewKind {
    /// A direct-file download.
    File {
        /// Total size reported by the server.
        total_size: Option<u64>,
    },
    /// An HLS or DASH video download.
    Video {
        /// Detected or browser-observed video source.
        source: VideoSource,
        /// Available resolutions and their manifest-derived size estimates.
        options: Vec<VideoOption>,
    },
}

/// Outcome of restoring the queue at startup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestoreReport {
    /// Catalog key for a recoverable problem, when any.
    pub warning: Option<&'static str>,
    /// Number of restored downloads.
    pub restored: usize,
}

/// Applies download commands and answers queries.
#[derive(Clone)]
pub struct DownloadsService {
    shared: Arc<Shared>,
}

impl std::fmt::Debug for DownloadsService {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("DownloadsService")
            .finish_non_exhaustive()
    }
}

impl DownloadsService {
    /// Creates the service and wires the transfer engine to segment storage.
    #[must_use]
    pub fn new(ports: DownloadsPorts) -> Self {
        Self::with_video_transfer(ports, None)
    }

    fn with_video_transfer(
        ports: DownloadsPorts,
        video_transfer: Option<Arc<dyn VideoTransfer>>,
    ) -> Self {
        let checkpoint = Arc::new(StoreCheckpoint {
            segments: Arc::clone(&ports.segments),
            storage: Arc::clone(&ports.storage),
        });
        let engine = TransferEngine::new(
            Arc::clone(&ports.http),
            Arc::clone(&ports.storage),
            Arc::clone(&ports.events),
            Arc::clone(&ports.clock),
        )
        .with_checkpoint(Arc::clone(&checkpoint) as Arc<dyn SegmentCheckpoint>)
        .with_resume(checkpoint as Arc<dyn ResumeSource>)
        .with_pacing(Arc::clone(&ports.bandwidth) as Arc<dyn Pacing>);
        let video = Arc::new(VideoEngine::new(
            ports.http.clone(),
            ports.bandwidth.clone(),
            ports.video_segments_dir,
        ));
        let shared = Shared {
            queue: Mutex::new(Queue::new()),
            max_concurrent: AtomicU32::new(ports.max_concurrent.max(1)),
            state: ports.state,
            segments: ports.segments,
            engine,
            video_transfer: video_transfer.unwrap_or_else(|| video.clone()),
            video,
            http: ports.http,
            storage: ports.storage,
            probe: ports.probe,
            ids: ports.ids,
            clock: ports.clock,
            events: ports.events,
            directory: ports.directory,
            segment_count: AtomicU32::new(ports.segment_count.max(1)),
            bandwidth: ports.bandwidth,
            activities: Mutex::new(HashMap::new()),
            finalizing: Mutex::new(std::collections::HashSet::new()),
            cancels: Mutex::new(HashMap::new()),
            removing_video: Mutex::new(std::collections::HashSet::new()),
            next_run: AtomicU64::new(0),
            shutting_down: AtomicBool::new(false),
            tasks: Mutex::new(Vec::new()),
            enqueue_gate: tokio::sync::Mutex::new(()),
        };
        Self {
            shared: Arc::new(shared),
        }
    }

    /// Loads the persisted queue. Restored downloads never start on their own.
    ///
    /// # Errors
    ///
    /// Returns a typed error when the state file exists but cannot be read.
    pub fn restore(&self) -> Result<RestoreReport, DownloadError> {
        let restored = self.shared.state.load()?;
        let restored_count = restored.queue.len();
        tracing::info!(
            restored = restored_count,
            warning = restored.warning.unwrap_or("none"),
            "saved download queue loaded"
        );
        let counts = {
            let Ok(mut queue) = self.shared.queue.lock() else {
                return Err(DownloadError::Storage("queue lock poisoned".to_owned()));
            };
            *queue = restored.queue;
            let counts = counts_of(&queue);
            if let Err(error) = self.shared.state.save(&queue) {
                tracing::warn!(
                    error = %format_error_chain(&error),
                    "restored queue could not be written back"
                );
            }
            counts
        };
        self.shared.publish(Arc::new(QueueChanged {
            queued: counts.0,
            running: counts.1,
        }));
        Ok(RestoreReport {
            warning: restored.warning,
            restored: restored_count,
        })
    }

    /// Replaces the maximum concurrent downloads limit and re-evaluates the
    /// queue immediately. Running downloads are never interrupted; a lower
    /// limit only stops new downloads from starting until slots free up.
    pub fn set_max_concurrent(&self, max_concurrent: u32) {
        let limit = max_concurrent.max(1);
        {
            let Ok(_queue) = self.shared.queue.lock() else {
                tracing::warn!("maximum concurrent downloads could not change because the queue lock is poisoned");
                return;
            };
            self.shared.max_concurrent.store(limit, Ordering::Relaxed);
        }
        tracing::info!(limit, "maximum concurrent downloads changed at runtime");
        start_ready(&self.shared);
    }

    /// Replaces the segment count for downloads enqueued after this call.
    /// Existing downloads keep the count assigned when they were enqueued.
    pub fn set_segment_count(&self, segment_count: u32) {
        let count = segment_count.max(1);
        self.shared.segment_count.store(count, Ordering::Relaxed);
        tracing::info!(
            segment_count = count,
            "segment count changed at runtime for new downloads"
        );
    }

    /// Returns every download in queue order.
    #[must_use]
    pub fn downloads(&self) -> Vec<DownloadView> {
        self.shared
            .queue
            .lock()
            .map(|queue| {
                queue
                    .ordered()
                    .iter()
                    .map(|download| self.shared.view(download))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Returns one download by identifier.
    #[must_use]
    pub fn download(&self, id: DownloadId) -> Option<DownloadView> {
        self.shared
            .queue
            .lock()
            .ok()
            .and_then(|queue| queue.get(id).map(|download| self.shared.view(download)))
    }

    /// Persists the queue now.
    ///
    /// # Errors
    ///
    /// Returns a typed error when the write fails.
    pub fn flush(&self) -> Result<(), DownloadError> {
        let Ok(queue) = self.shared.queue.lock() else {
            return Err(DownloadError::Storage("queue lock poisoned".to_owned()));
        };
        self.shared.state.save(&queue)
    }

    /// Applies one command. Events are published before the call returns;
    /// transfers continue in the background.
    ///
    /// # Errors
    ///
    /// Returns a typed [`CommandError`] and changes nothing when the command is
    /// unknown, references a missing download or is illegal in its state.
    pub async fn apply(&self, command: &dyn Command) -> Result<(), CommandError> {
        let any = command.as_any();
        if let Some(enqueue) = any.downcast_ref::<EnqueueDownload>() {
            self.enqueue(enqueue).await?;
            Ok(())
        } else if let Some(pause) = any.downcast_ref::<PauseDownload>() {
            self.pause(pause.id)?;
            Ok(())
        } else if let Some(resume) = any.downcast_ref::<ResumeDownload>() {
            self.resume(resume.id)?;
            Ok(())
        } else if let Some(cancel) = any.downcast_ref::<CancelDownload>() {
            self.cancel(cancel.id, true)?;
            Ok(())
        } else if let Some(retry) = any.downcast_ref::<RetryDownload>() {
            self.retry(retry.id)?;
            Ok(())
        } else if let Some(retry) =
            any.downcast_ref::<crate::features::downloads::commands::RetryVideoDownload>()
        {
            self.retry_video(retry)?;
            Ok(())
        } else if let Some(remove) = any.downcast_ref::<RemoveDownload>() {
            self.remove(remove.id).await?;
            Ok(())
        } else if let Some(remove) = any.downcast_ref::<RemoveDownloads>() {
            self.remove_selected(remove).await?;
            Ok(())
        } else if let Some(limit) = any.downcast_ref::<SetDownloadBandwidthLimit>() {
            self.set_bandwidth_limit(limit.id, limit.limit)?;
            Ok(())
        } else {
            Err(CommandError::Unknown(command.id()))
        }
    }

    /// Stops every transfer, waits for the workers and persists the queue.
    pub async fn shutdown(&self) {
        self.shared.shutting_down.store(true, Ordering::SeqCst);
        let cancels: Vec<Arc<AtomicBool>> = self
            .shared
            .cancels
            .lock()
            .map(|cancels| {
                cancels
                    .values()
                    .map(|handle| Arc::clone(&handle.cancel))
                    .collect()
            })
            .unwrap_or_default();
        for cancel in cancels {
            cancel.store(true, Ordering::Relaxed);
        }
        self.wait_for_idle().await;
        if let Err(error) = self.flush() {
            tracing::error!(
                error = %format_error_chain(&error),
                "download state could not be flushed on shutdown"
            );
        }
    }

    /// Waits until no transfer is running and no queued download can start.
    pub async fn wait_for_idle(&self) {
        loop {
            let handles: Vec<tokio::task::JoinHandle<()>> = self
                .shared
                .tasks
                .lock()
                .map(|mut tasks| std::mem::take(&mut *tasks))
                .unwrap_or_default();
            if handles.is_empty() {
                if self.shared.running_count() == 0 {
                    return;
                }
                tokio::task::yield_now().await;
            }
            for handle in handles {
                if let Err(error) = handle.await {
                    tracing::warn!(
                        error = %format_error_chain(&error),
                        "a download task ended unexpectedly"
                    );
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use url::Url;

    use super::*;
    use crate::features::downloads::service::test_support::*;

    #[test]
    fn download_view_starts_with_zero_running_and_configured_segment_max() {
        let now = OffsetDateTime::from_unix_timestamp(1000).expect("time");
        let download = Download::new(
            DownloadId::from_uuid(uuid::Uuid::from_u128(1)),
            Url::parse("https://example.test/file.bin").expect("url"),
            PathBuf::from("file.bin"),
            "file.bin".to_owned(),
            32,
            now,
        );

        let view = DownloadView::from(&download);

        assert_eq!(view.segments_running, 0);
        assert_eq!(view.segments_max, 32);
        assert_eq!(view.completed_parts, 0);
        assert_eq!(view.total_parts, 0);
    }

    #[test]
    fn download_view_carries_video_part_progress() {
        let now = OffsetDateTime::from_unix_timestamp(1000).expect("time");
        let mut download = Download::new(
            DownloadId::from_uuid(uuid::Uuid::from_u128(2)),
            Url::parse("https://example.test/video.m3u8").expect("url"),
            PathBuf::from("video.mp4"),
            "video.mp4".to_owned(),
            4,
            now,
        );
        download.progress.set_parts(2, 5);

        let view = DownloadView::from(&download);

        assert_eq!(view.completed_parts, 2);
        assert_eq!(view.total_parts, 5);
    }

    #[tokio::test]
    async fn restore_maps_running_to_paused_and_starts_nothing() {
        let fixture = fixture(MemoryHttp::new(vec![b"hello".to_vec()]), 1);
        let mut queue = Queue::new();
        let mut download = Download::new(
            DownloadId::from_uuid(uuid::Uuid::from_u128(7)),
            Url::parse("https://example.test/file.bin").expect("url"),
            destination(),
            "file.bin".to_owned(),
            1,
            OffsetDateTime::from_unix_timestamp(900).expect("time"),
        );
        download.state = DownloadState::Running;
        queue.add(download);
        *fixture.state.queue.lock().expect("lock") = Some(queue);
        *fixture.state.warning.lock().expect("lock") = Some("downloads.warning.missing_state");

        let report = fixture.service.restore().expect("restore");
        fixture.service.wait_for_idle().await;

        assert_eq!(report.restored, 1);
        assert_eq!(report.warning, Some("downloads.warning.missing_state"));
        assert_eq!(fixture.service.downloads()[0].state, DownloadState::Paused);
        assert!(fixture.service.downloads()[0].downloaded == 0);
    }

    #[tokio::test]
    async fn restored_elapsed_survives_restart_and_resume() {
        let fixture = fixture(MemoryHttp::new(vec![b"hello".to_vec()]), 1);
        let mut queue = Queue::new();
        let mut download = Download::new(
            DownloadId::from_uuid(uuid::Uuid::from_u128(8)),
            Url::parse("https://example.test/file.bin").expect("url"),
            destination(),
            "file.bin".to_owned(),
            1,
            OffsetDateTime::from_unix_timestamp(900).expect("time"),
        );
        download.state = DownloadState::Running;
        download
            .progress
            .record(0, Some(5), time::Duration::seconds(9), 0)
            .expect("progress");
        queue.add(download);
        *fixture.state.queue.lock().expect("lock") = Some(queue);

        fixture.service.restore().expect("restore");
        let id = fixture.service.downloads()[0].id;
        assert_eq!(
            fixture.service.download(id).map(|view| view.elapsed),
            Some(time::Duration::seconds(9))
        );
        assert_eq!(
            fixture.service.download(id).map(|view| view.state),
            Some(DownloadState::Paused)
        );

        fixture
            .service
            .apply(&ResumeDownload { id })
            .await
            .expect("resume");
        fixture.service.wait_for_idle().await;

        let view = fixture.service.download(id).expect("download");
        assert_eq!(view.state, DownloadState::Completed);
        assert_eq!(view.elapsed, time::Duration::seconds(9));
    }
}
