//! Downloads use cases: commands, queries, restore and transfer lifecycle.
//!
//! The service owns the in-memory queue and the scheduler. It never performs
//! network or filesystem work inline on the caller for a whole transfer:
//! enqueue resolves the target with one `HEAD` request and every transfer runs
//! in a background task.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use time::OffsetDateTime;

use crate::clock::Clock;
use crate::dispatch::{
    BoxFuture, Command, CommandError, CommandHandler, CommandId, Dispatcher, Event, EventBus,
};
use crate::features::downloads::bandwidth::BandwidthGovernor;
use crate::features::downloads::commands::{
    CancelDownload, EnqueueDownload, EnqueueMode, PauseDownload, RemoveDownload, RemoveDownloads,
    RemoveFiles, ResumeDownload, RetryDownload, SetDownloadBandwidthLimit,
};
use crate::features::downloads::error::DownloadError;
use crate::features::downloads::events::{
    DownloadCancelled, DownloadCompleted, DownloadFailed, DownloadPaused, DownloadQueued,
    DownloadRemoved, DownloadResumed, DownloadStarted, QueueChanged,
};
use crate::features::downloads::filename_resolver::{resolve_available_filename, resolve_target};
use crate::features::downloads::model::download::Download;
use crate::features::downloads::model::filename::part_path;
use crate::features::downloads::model::progress::Progress;
use crate::features::downloads::model::queue::Queue;
use crate::features::downloads::model::segment::{split, Segment};
use crate::features::downloads::model::state::{DownloadState, TransitionError};
use crate::features::downloads::ports::{DownloadStatePersistence, FileProbe, SegmentPersistence};
use crate::features::downloads::scheduler::Scheduler;
use crate::features::downloads::segment_store::{resume_plan, SegmentLoad};
use crate::features::downloads::transfer::{
    Pacing, ProgressListener, ProgressUpdate, ResumeSource, ResumeState, SegmentCheckpoint,
    SharedConcurrency, TransferEngine, TransferError, TransferOutcome, TransferRequest,
};
use crate::features::downloads::url::parse_source;
use crate::ids::{DownloadId, IdSource};
use crate::logging::{format_error_chain, redact_url};
use crate::ports::fs::{StorageError, StoragePort};
use crate::ports::net::HttpPort;

/// File cleanup selected for one removal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RemovalPolicy {
    /// Existing row action: completed files are deleted, partial data is deleted.
    Row,
    /// Keep a completed destination; delete temporary data.
    KeepDestination,
    /// Delete the destination and temporary data.
    DeleteDestination,
}

/// Ports and settings that the downloads service needs.
pub struct DownloadsPorts {
    /// Queue persistence.
    pub state: Arc<dyn DownloadStatePersistence>,
    /// Segment persistence.
    pub segments: Arc<dyn SegmentPersistence>,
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
            filename: download.filename.clone(),
            destination: download.destination.clone(),
            state: download.state,
            downloaded: download.progress.downloaded(),
            total: download.progress.total(),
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
    /// Total size reported by the server.
    pub total_size: Option<u64>,
}

/// Outcome of restoring the queue at startup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestoreReport {
    /// Catalog key for a recoverable problem, when any.
    pub warning: Option<&'static str>,
    /// Number of restored downloads.
    pub restored: usize,
}

struct Shared {
    queue: Mutex<Queue>,
    max_concurrent: AtomicU32,
    state: Arc<dyn DownloadStatePersistence>,
    segments: Arc<dyn SegmentPersistence>,
    engine: TransferEngine,
    http: Arc<dyn HttpPort>,
    storage: Arc<dyn StoragePort>,
    probe: Arc<dyn FileProbe>,
    ids: Arc<dyn IdSource>,
    clock: Arc<dyn Clock>,
    events: Arc<EventBus>,
    directory: PathBuf,
    segment_count: AtomicU32,
    bandwidth: Arc<BandwidthGovernor>,
    activities: Mutex<HashMap<DownloadId, Arc<SharedConcurrency>>>,
    cancels: Mutex<HashMap<DownloadId, CancelHandle>>,
    next_run: AtomicU64,
    shutting_down: AtomicBool,
    tasks: Mutex<Vec<tokio::task::JoinHandle<()>>>,
    enqueue_gate: tokio::sync::Mutex<()>,
}

/// Identity of one transfer execution for a download.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RunId(u64);

/// Cancellation token owned by one transfer execution.
struct CancelHandle {
    run: RunId,
    cancel: Arc<AtomicBool>,
}

/// Persists and recovers the resume state of a download.
struct StoreCheckpoint {
    segments: Arc<dyn SegmentPersistence>,
    storage: Arc<dyn StoragePort>,
}

impl SegmentCheckpoint for StoreCheckpoint {
    fn checkpoint(&self, id: DownloadId, segments: &[Segment]) {
        if let Err(error) = self.segments.save(id, segments) {
            tracing::warn!(
                id = %id,
                error = %format_error_chain(&error),
                "segment checkpoint failed"
            );
        }
    }
}

impl ResumeSource for StoreCheckpoint {
    fn resume(&self, id: DownloadId, destination: &Path) -> Option<ResumeState> {
        let file_len = match self.storage.len(destination) {
            Ok(length) => length,
            Err(StorageError::NotFound(_)) => 0,
            Err(error) => {
                tracing::warn!(
                    id = %id,
                    path = %destination.display(),
                    error = %format_error_chain(&error),
                    "resume length could not be read; restarting from zero"
                );
                0
            }
        };
        let saved = match self.segments.load(id) {
            Ok(SegmentLoad::Loaded(segments)) => segments,
            Ok(SegmentLoad::Missing) => Vec::new(),
            Ok(SegmentLoad::Corrupt) => {
                tracing::warn!(id = %id, "segment state is corrupt; restarting from zero");
                Vec::new()
            }
            Err(error) => {
                tracing::warn!(
                    id = %id,
                    error = %format_error_chain(&error),
                    "segment state could not be read; restarting from zero"
                );
                Vec::new()
            }
        };
        let plan = resume_plan(&saved, file_len);
        if plan.restart_all && !saved.is_empty() {
            return Some(self.restart(destination, id));
        }
        let segments = if plan.restart_all {
            Vec::new()
        } else {
            plan.segments
        };
        let resume_from = if segments.is_empty() {
            file_len
        } else {
            segments.iter().map(|segment| segment.offset).sum()
        };
        Some(ResumeState {
            resume_from,
            segments,
        })
    }
}

impl StoreCheckpoint {
    fn restart(&self, destination: &Path, id: DownloadId) -> ResumeState {
        if let Err(error) = self.storage.truncate(destination, 0) {
            tracing::warn!(
                id = %id,
                path = %destination.display(),
                error = %format_error_chain(&error),
                "incompatible partial data could not be truncated; restarting from zero"
            );
        }
        ResumeState {
            resume_from: 0,
            segments: Vec::new(),
        }
    }
}

/// Mirrors engine progress into the in-memory queue so queries stay current.
struct QueueProgress {
    shared: Arc<Shared>,
    run: RunId,
}

impl ProgressListener for QueueProgress {
    fn on_progress(&self, update: ProgressUpdate) {
        self.shared.record_progress(self.run, update);
    }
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
        let shared = Shared {
            queue: Mutex::new(Queue::new()),
            max_concurrent: AtomicU32::new(ports.max_concurrent.max(1)),
            state: ports.state,
            segments: ports.segments,
            engine,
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
            cancels: Mutex::new(HashMap::new()),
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
            "download queue restored"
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
        self.shared.max_concurrent.store(limit, Ordering::Relaxed);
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
        } else if let Some(remove) = any.downcast_ref::<RemoveDownload>() {
            self.remove(remove.id)?;
            Ok(())
        } else if let Some(remove) = any.downcast_ref::<RemoveDownloads>() {
            self.remove_selected(remove)?;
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

    /// Returns every destination and incomplete path currently owned by the
    /// queue.
    fn occupied_paths(&self) -> Result<HashSet<PathBuf>, DownloadError> {
        let Ok(queue) = self.shared.queue.lock() else {
            return Err(DownloadError::Storage("queue lock poisoned".to_owned()));
        };
        Ok(queue
            .ordered()
            .iter()
            .flat_map(|download| [download.destination.clone(), download.part_path()])
            .collect())
    }

    /// Resolves the filename and size a link would use without queueing it.
    ///
    /// # Errors
    ///
    /// Returns a typed [`CommandError`] when the URL is invalid or the server
    /// metadata cannot be read.
    pub async fn preview(
        &self,
        url: &str,
        directory: &Path,
    ) -> Result<DownloadPreview, CommandError> {
        let url = parse_source(url)?;
        let occupied = self.occupied_paths().map_err(command_error)?;
        let target = resolve_target(
            self.shared.http.as_ref(),
            &url,
            directory,
            self.shared.probe.as_ref(),
            &occupied,
        )
        .await
        .map_err(|error| {
            tracing::warn!(
                url = %redact_url(&url),
                directory = %directory.display(),
                error = %format_error_chain(&error),
                "download preview could not be resolved"
            );
            CommandError::rejected(error.message_key(), error.to_string())
        })?;
        Ok(DownloadPreview {
            filename: target.filename,
            total_size: target.total_size,
        })
    }

    async fn enqueue(&self, command: &EnqueueDownload) -> Result<(), CommandError> {
        let url = parse_source(&command.url)?;
        let directory = command
            .directory
            .clone()
            .unwrap_or_else(|| self.shared.directory.clone());
        let occupied = self.occupied_paths().map_err(command_error)?;
        // The HEAD runs outside the gate so one unresponsive server cannot stall
        // every later enqueue. The gate is taken only for the queue mutation.
        let target = resolve_target(
            self.shared.http.as_ref(),
            &url,
            &directory,
            self.shared.probe.as_ref(),
            &occupied,
        )
        .await
        .map_err(|error| {
            tracing::warn!(
                url = %redact_url(&url),
                directory = %directory.display(),
                error = %format_error_chain(&error),
                "download was rejected because its destination could not be resolved"
            );
            CommandError::rejected(error.message_key(), error.to_string())
        })?;
        let _enqueue = self.shared.enqueue_gate.lock().await;
        // Re-read the queue because another enqueue may have finished while the
        // HEAD was in flight.
        let occupied = self.occupied_paths().map_err(command_error)?;
        let id = self.shared.ids.next_id();
        let filename = match command.filename.as_deref() {
            Some(requested) => {
                resolve_available_filename(requested, &directory, &*self.shared.probe, &occupied)?
            }
            None => resolve_available_filename(
                &target.filename,
                &directory,
                &*self.shared.probe,
                &occupied,
            )?,
        };
        let destination = directory.join(&filename);
        let mut download = Download::new(
            id,
            url,
            destination,
            filename,
            self.shared.segment_count.load(Ordering::Relaxed),
            self.shared.clock.now(),
        );
        download.progress = Progress::new(target.total_size);
        download.supports_ranges = target.supports_ranges;
        if command.mode == EnqueueMode::Start {
            if let Err(error) =
                download.transition_to(DownloadState::Queued, self.shared.clock.now())
            {
                return Err(command_error(DownloadError::InvalidTransition(error)));
            }
        }
        tracing::info!(
            id = %id,
            url = %redact_url(&download.source_url),
            filename = %download.filename,
            destination = %download.destination.display(),
            state = ?download.state,
            "download enqueued"
        );
        {
            let Ok(mut queue) = self.shared.queue.lock() else {
                return Err(DownloadError::Storage("queue lock poisoned".to_owned()).into());
            };
            queue.add(download);
            self.shared.save_queue(&queue).map_err(command_error)?;
        }
        self.shared.publish(Arc::new(DownloadQueued { id }));
        self.shared.publish_queue_changed();
        if command.mode == EnqueueMode::Start {
            start_ready(&self.shared);
        }
        Ok(())
    }

    fn pause(&self, id: DownloadId) -> Result<(), DownloadError> {
        {
            let Ok(mut queue) = self.shared.queue.lock() else {
                return Err(DownloadError::Storage("queue lock poisoned".to_owned()));
            };
            let now = self.shared.clock.now();
            let Some(download) = queue.get_mut(id) else {
                return Err(DownloadError::NotFound(id));
            };
            let previous = download.state;
            let next = match previous {
                DownloadState::Running => DownloadState::Pausing,
                DownloadState::Queued => DownloadState::Paused,
                _ => {
                    return Err(DownloadError::InvalidTransition(TransitionError {
                        from: previous,
                        to: DownloadState::Paused,
                    }));
                }
            };
            download.transition_to(next, now)?;
            if next == DownloadState::Pausing {
                self.shared.request_cancel(id);
            } else {
                self.shared.publish(Arc::new(DownloadPaused { id }));
            }
            if let Err(error) = self.shared.save_queue(&queue) {
                tracing::warn!(
                    id = %id,
                    state = ?next,
                    error = %format_error_chain(&error),
                    "download state could not be saved"
                );
            }
        }
        self.shared.publish_queue_changed();
        tracing::info!(id = %id, "download paused");
        Ok(())
    }

    fn resume(&self, id: DownloadId) -> Result<(), DownloadError> {
        self.transition(id, DownloadState::Queued, |shared, _download, _previous| {
            shared.publish(Arc::new(DownloadResumed { id }));
        })?;
        tracing::info!(id = %id, "download resumed");
        start_ready(&self.shared);
        Ok(())
    }

    fn cancel(&self, id: DownloadId, publish: bool) -> Result<(), DownloadError> {
        self.transition(
            id,
            DownloadState::Cancelled,
            |shared, _download, _previous| {
                shared.request_cancel(id);
                if publish {
                    shared.publish(Arc::new(DownloadCancelled { id }));
                }
            },
        )?;
        tracing::info!(id = %id, cancelled_by_user = publish, "download cancelled");
        Ok(())
    }

    fn retry(&self, id: DownloadId) -> Result<(), DownloadError> {
        self.transition(id, DownloadState::Queued, |shared, download, _previous| {
            let checkpoint = checkpoint_bytes(shared, download);
            let total = download.progress.total();
            let elapsed = download.progress.elapsed();
            let speed = download.progress.speed();
            if let Err(error) = download.progress.reset(checkpoint, total, elapsed, speed) {
                tracing::warn!(
                    id = %id,
                    error = %format_error_chain(&error),
                    "retry progress could not be reset"
                );
            }
            download.last_error = None;
            shared.forget_cancel(id);
            shared.publish(Arc::new(DownloadQueued { id }));
        })?;
        tracing::info!(id = %id, "download queued for retry from its saved offset");
        start_ready(&self.shared);
        Ok(())
    }

    fn remove(&self, id: DownloadId) -> Result<(), DownloadError> {
        self.remove_with_policy(id, RemovalPolicy::Row)
    }

    fn remove_selected(&self, command: &RemoveDownloads) -> Result<(), DownloadError> {
        let policy = match command.files {
            RemoveFiles::KeepDestination => RemovalPolicy::KeepDestination,
            RemoveFiles::DeleteDestination => RemovalPolicy::DeleteDestination,
        };
        for id in &command.ids {
            self.remove_with_policy(*id, policy)?;
        }
        Ok(())
    }

    fn remove_with_policy(
        &self,
        id: DownloadId,
        policy: RemovalPolicy,
    ) -> Result<(), DownloadError> {
        let removed = {
            let Ok(mut queue) = self.shared.queue.lock() else {
                return Err(DownloadError::Storage("queue lock poisoned".to_owned()));
            };
            let Some(download) = queue.get(id) else {
                return Err(DownloadError::NotFound(id));
            };
            if download.state == DownloadState::Pausing {
                return Err(DownloadError::InvalidTransition(TransitionError {
                    from: DownloadState::Pausing,
                    to: DownloadState::Cancelled,
                }));
            }
            self.shared.request_cancel(id);
            let removed = queue.remove(id);
            if removed.is_some() {
                self.shared.save_queue(&queue)?;
            }
            removed
        };
        let Some(download) = removed else {
            return Err(DownloadError::NotFound(id));
        };
        let delete_destination = match policy {
            RemovalPolicy::Row => download.state == DownloadState::Completed,
            RemovalPolicy::KeepDestination => false,
            RemovalPolicy::DeleteDestination => true,
        };
        let delete_partial = match policy {
            RemovalPolicy::Row => download.state != DownloadState::Completed,
            RemovalPolicy::KeepDestination | RemovalPolicy::DeleteDestination => true,
        };
        if delete_destination {
            self.delete_file(
                id,
                &download.destination,
                "destination file could not be deleted",
            );
        }
        if delete_partial {
            self.delete_file(
                id,
                &download.part_path(),
                "partial download could not be deleted",
            );
        }
        if let Err(error) = self.shared.segments.delete(id) {
            tracing::warn!(
                id = %id,
                error = %format_error_chain(&error),
                "segment state could not be deleted"
            );
        }
        self.shared.forget_cancel(id);
        self.shared.forget_activity(id);
        self.shared.bandwidth.unregister(id);
        tracing::info!(id = %id, "download removed");
        self.shared.publish(Arc::new(DownloadRemoved { id }));
        self.shared.publish_queue_changed();
        start_ready(&self.shared);
        Ok(())
    }

    fn delete_file(&self, id: DownloadId, path: &Path, message: &'static str) {
        if let Err(error) = self.shared.storage.delete(path) {
            tracing::warn!(
                id = %id,
                path = %path.display(),
                error = %format_error_chain(&error),
                reason = message,
                "download file could not be deleted"
            );
        }
    }

    fn set_bandwidth_limit(&self, id: DownloadId, limit: Option<u64>) -> Result<(), DownloadError> {
        if limit == Some(0) {
            return Err(DownloadError::InvalidValue(
                "a per-download bandwidth limit must be positive".to_owned(),
            ));
        }
        let Ok(mut queue) = self.shared.queue.lock() else {
            return Err(DownloadError::Storage("queue lock poisoned".to_owned()));
        };
        let Some(download) = queue.get_mut(id) else {
            return Err(DownloadError::NotFound(id));
        };
        let running = download.state == DownloadState::Running;
        download.bandwidth_limit = limit;
        download.updated_at = self.shared.clock.now();
        if running {
            self.shared.bandwidth.set_download_limit(id, limit);
        }
        self.shared.save_queue(&queue)
    }

    fn transition(
        &self,
        id: DownloadId,
        next: DownloadState,
        after: impl FnOnce(&Shared, &mut Download, DownloadState),
    ) -> Result<(), DownloadError> {
        let updated = {
            let Ok(mut queue) = self.shared.queue.lock() else {
                return Err(DownloadError::Storage("queue lock poisoned".to_owned()));
            };
            let now = self.shared.clock.now();
            let Some(download) = queue.get_mut(id) else {
                return Err(DownloadError::NotFound(id));
            };
            let previous = download.state;
            download.transition_to(next, now)?;
            after(&self.shared, download, previous);
            if let Err(error) = self.shared.save_queue(&queue) {
                tracing::warn!(
                    id = %id,
                    state = ?next,
                    error = %format_error_chain(&error),
                    "download state could not be saved"
                );
            }
            true
        };
        if updated {
            self.shared.publish_queue_changed();
        }
        Ok(())
    }
}

impl Shared {
    fn publish(&self, event: Arc<dyn Event>) {
        self.events.publish(event);
    }

    fn view(&self, download: &Download) -> DownloadView {
        let mut view = DownloadView::from(download);
        if let Ok(activities) = self.activities.lock() {
            if let Some(activity) = activities.get(&download.id) {
                view.segments_running = activity.running();
                view.segments_max = activity.configured();
            }
        }
        view
    }

    fn forget_activity(&self, id: DownloadId) {
        if let Ok(mut activities) = self.activities.lock() {
            activities.remove(&id);
        }
    }

    fn record_progress(&self, run: RunId, update: ProgressUpdate) {
        let Ok(mut queue) = self.queue.lock() else {
            tracing::warn!(
                id = %update.id,
                "progress update dropped because the queue lock is poisoned"
            );
            return;
        };
        if !self.is_current_run(update.id, run) {
            tracing::debug!(
                id = %update.id,
                "progress update from a previous transfer run was ignored"
            );
            return;
        }
        let Some(download) = queue.get_mut(update.id) else {
            tracing::debug!(id = %update.id, "progress update for an unknown download");
            return;
        };
        match download.progress.record(
            update.downloaded,
            update.total,
            update.elapsed,
            update.speed,
        ) {
            Ok(()) => download.updated_at = self.clock.now(),
            Err(error) => tracing::warn!(
                id = %update.id,
                error = %format_error_chain(&error),
                "progress could not be recorded"
            ),
        }
    }

    fn publish_queue_changed(&self) {
        let counts = match self.queue.lock() {
            Ok(queue) => counts_of(&queue),
            Err(_) => {
                tracing::warn!("queue counts are unavailable because the queue lock is poisoned");
                (0, 0)
            }
        };
        self.publish(Arc::new(QueueChanged {
            queued: counts.0,
            running: counts.1,
        }));
    }

    fn save_queue(&self, queue: &Queue) -> Result<(), DownloadError> {
        self.state.save(queue)
    }

    fn running_count(&self) -> usize {
        match self.queue.lock() {
            Ok(queue) => {
                queue.count_in_state(DownloadState::Running)
                    + queue.count_in_state(DownloadState::Pausing)
            }
            Err(_) => {
                tracing::warn!("running count is unavailable because the queue lock is poisoned");
                0
            }
        }
    }

    fn request_cancel(&self, id: DownloadId) {
        if let Ok(cancels) = self.cancels.lock() {
            if let Some(handle) = cancels.get(&id) {
                handle.cancel.store(true, Ordering::Relaxed);
            }
        }
    }

    fn forget_cancel(&self, id: DownloadId) {
        if let Ok(mut cancels) = self.cancels.lock() {
            cancels.remove(&id);
        }
    }

    fn forget_run(&self, id: DownloadId, run: RunId) {
        if let Ok(mut cancels) = self.cancels.lock() {
            if cancels.get(&id).is_some_and(|handle| handle.run == run) {
                cancels.remove(&id);
            }
        }
    }

    fn is_current_run(&self, id: DownloadId, run: RunId) -> bool {
        self.cancels
            .lock()
            .map(|cancels| cancels.get(&id).is_some_and(|handle| handle.run == run))
            .unwrap_or(false)
    }

    fn prepare(&self, id: DownloadId) -> Option<(RunId, TransferRequest, Arc<AtomicBool>)> {
        let mut queue = match self.queue.lock() {
            Ok(queue) => queue,
            Err(_) => {
                tracing::warn!(id = %id, "download could not start: queue lock is poisoned");
                return None;
            }
        };
        let Some(download) = queue.get_mut(id) else {
            tracing::warn!(id = %id, "download could not start: it is no longer queued");
            return None;
        };
        let cancel_flag = match download.state {
            DownloadState::Running => self.shutting_down.load(Ordering::SeqCst),
            DownloadState::Pausing => true,
            state => {
                tracing::debug!(
                    id = %id,
                    state = ?state,
                    "download could not start because its state changed before preparation"
                );
                return None;
            }
        };
        let saved = match self.segments.load(id) {
            Ok(SegmentLoad::Loaded(segments)) => segments,
            Ok(SegmentLoad::Missing) => Vec::new(),
            Ok(SegmentLoad::Corrupt) => {
                tracing::warn!(
                    id = %id,
                    "segment state is corrupt; the download restarts from zero"
                );
                Vec::new()
            }
            Err(error) => {
                tracing::warn!(
                    id = %id,
                    error = %format_error_chain(&error),
                    "segment state could not be read; the download restarts from zero"
                );
                Vec::new()
            }
        };
        let part = download.part_path();
        let file_len = match self.storage.len(&part) {
            Ok(length) => length,
            Err(StorageError::NotFound(_)) => 0,
            Err(error) => {
                tracing::warn!(
                    id = %id,
                    path = %part.display(),
                    error = %format_error_chain(&error),
                    "destination length could not be read; the download restarts from zero"
                );
                0
            }
        };
        let plan = resume_plan(&saved, file_len);
        let saved_segments = if plan.restart_all {
            Vec::new()
        } else {
            plan.segments
        };
        let concurrency = Arc::new(SharedConcurrency::new(download.segment_count.max(1)));
        // Single-stream resumes only from bytes verified on disk. Persisted
        // progress can lag a hard kill or lead a shortened partial file, and
        // segmented mode ignores this field because it derives offsets from
        // its own segments.
        let total = download.progress.total();
        let segmented = total.is_some()
            && (if saved_segments.is_empty() {
                split(total, download.segment_count).len()
            } else {
                saved_segments.len()
            }) > 1
            && (download.supports_ranges || saved_segments.len() > 1);
        // Segmented parts are preallocated to their full size, so disk length
        // is the total size rather than the completed byte count.
        let resume_from = if segmented {
            saved_segments.iter().map(|segment| segment.offset).sum()
        } else {
            match total {
                Some(total) if file_len <= total => file_len,
                _ => 0,
            }
        };
        let elapsed = download.progress.elapsed();
        let speed = download.progress.speed();
        if download.progress.downloaded() != resume_from {
            if let Err(error) = download.progress.reset(resume_from, total, elapsed, speed) {
                tracing::warn!(
                    id = %id,
                    error = %format_error_chain(&error),
                    "resume offset could not be recorded"
                );
            }
        }
        let request = TransferRequest {
            id,
            url: download.source_url.clone(),
            destination: part,
            total,
            resume_from,
            segment_count: download.segment_count,
            supports_ranges: download.supports_ranges,
            saved_segments,
            elapsed_base: elapsed,
            concurrency: Arc::clone(&concurrency),
        };
        let run = RunId(self.next_run.fetch_add(1, Ordering::Relaxed) + 1);
        let cancel = Arc::new(AtomicBool::new(cancel_flag));
        self.bandwidth.register(id, download.bandwidth_limit);
        let Ok(mut cancels) = self.cancels.lock() else {
            tracing::warn!(id = %id, "download could not start: cancel lock is poisoned");
            self.bandwidth.unregister(id);
            return None;
        };
        cancels.insert(
            id,
            CancelHandle {
                run,
                cancel: Arc::clone(&cancel),
            },
        );
        drop(cancels);
        if let Ok(mut activities) = self.activities.lock() {
            activities.insert(id, concurrency);
        } else {
            tracing::warn!(id = %id, "segment activity could not be recorded");
        }
        Some((run, request, cancel))
    }

    fn finish(
        self: &Arc<Self>,
        id: DownloadId,
        run: RunId,
        result: Result<TransferOutcome, TransferError>,
    ) {
        let now = self.clock.now();
        let mut events: Vec<Arc<dyn Event>> = Vec::new();
        let mut delete_segments = false;
        {
            let Ok(mut queue) = self.queue.lock() else {
                tracing::warn!(
                    id = %id,
                    "final download result could not be recorded because the queue lock is poisoned"
                );
                return;
            };
            if queue.get(id).is_none() {
                tracing::warn!(id = %id, "final result arrived for a removed download");
                return;
            }
            if !self.is_current_run(id, run) {
                tracing::debug!(
                    id = %id,
                    "final result from a previous transfer run was ignored"
                );
                return;
            }
            let Some(download) = queue.get_mut(id) else {
                return;
            };
            match result {
                Ok(outcome) => {
                    let total = outcome.total.or_else(|| download.progress.total());
                    let elapsed = download.progress.elapsed();
                    let speed = download.progress.speed();
                    if let Err(error) =
                        download
                            .progress
                            .record(outcome.downloaded, total, elapsed, speed)
                    {
                        tracing::warn!(
                            id = %id,
                            error = %format_error_chain(&error),
                            "final progress could not be recorded"
                        );
                    }
                    if matches!(
                        download.state,
                        DownloadState::Running | DownloadState::Pausing
                    ) {
                        let pausing = download.state == DownloadState::Pausing;
                        let part = download.part_path();
                        let rename_failed = if part == download.destination {
                            false
                        } else {
                            match self.storage.rename_no_replace(&part, &download.destination) {
                                Ok(()) => false,
                                Err(error) => {
                                    tracing::error!(
                                        id = %id,
                                        part = %part.display(),
                                        destination = %download.destination.display(),
                                        error = %format_error_chain(&error),
                                        "completed download could not be renamed from its temporary path"
                                    );
                                    true
                                }
                            }
                        };
                        if rename_failed {
                            if pausing {
                                download.last_error = None;
                                if download.transition_to(DownloadState::Paused, now).is_ok() {
                                    events.push(Arc::new(DownloadPaused { id }));
                                }
                            } else {
                                download.last_error = Some("errors.download.storage".to_owned());
                                if download.transition_to(DownloadState::Failed, now).is_ok() {
                                    events.push(Arc::new(DownloadFailed {
                                        id,
                                        message_key: "errors.download.storage".to_owned(),
                                    }));
                                }
                            }
                        } else if download
                            .transition_to(DownloadState::Completed, now)
                            .is_ok()
                        {
                            delete_segments = true;
                            tracing::info!(
                                id = %id,
                                destination = %download.destination.display(),
                                downloaded = outcome.downloaded,
                                total = ?total,
                                "download completed"
                            );
                            events.push(Arc::new(DownloadCompleted { id }));
                        }
                    }
                }
                Err(TransferError::Cancelled) => {
                    tracing::info!(id = %id, "download transfer stopped by cancellation");
                    let total = download.progress.total();
                    let checkpoint = checkpoint_bytes(self, download);
                    let elapsed = download.progress.elapsed();
                    let speed = download.progress.speed();
                    let _ = download.progress.reset(checkpoint, total, elapsed, speed);
                    if download.state == DownloadState::Running {
                        let _ = download.transition_to(DownloadState::Pausing, now);
                    }
                    if download.state == DownloadState::Pausing {
                        download.last_error = None;
                        if download.transition_to(DownloadState::Paused, now).is_ok() {
                            events.push(Arc::new(DownloadPaused { id }));
                        }
                    }
                }
                Err(error) => {
                    let key = transfer_error_key(&error);
                    let total = download.progress.total();
                    let checkpoint = checkpoint_bytes(self, download);
                    let elapsed = download.progress.elapsed();
                    let speed = download.progress.speed();
                    if let Err(error) = download.progress.reset(checkpoint, total, elapsed, speed) {
                        tracing::warn!(
                            id = %id,
                            error = %format_error_chain(&error),
                            "failed download progress could not be reset"
                        );
                    }
                    match download.state {
                        DownloadState::Pausing => {
                            tracing::warn!(
                                id = %id,
                                url = %redact_url(&download.source_url),
                                destination = %download.destination.display(),
                                error = %format_error_chain(&error),
                                "download failed while pausing; keeping partial data paused"
                            );
                            download.last_error = None;
                            if download.transition_to(DownloadState::Paused, now).is_ok() {
                                events.push(Arc::new(DownloadPaused { id }));
                            }
                        }
                        DownloadState::Running => {
                            tracing::error!(
                                id = %id,
                                url = %redact_url(&download.source_url),
                                destination = %download.destination.display(),
                                error = %format_error_chain(&error),
                                "download failed"
                            );
                            download.last_error = Some(key.to_owned());
                            if download.transition_to(DownloadState::Failed, now).is_ok() {
                                events.push(Arc::new(DownloadFailed {
                                    id,
                                    message_key: key.to_owned(),
                                }));
                            }
                        }
                        _ => {}
                    }
                }
            }
            if let Err(error) = self.save_queue(&queue) {
                tracing::warn!(
                    id = %id,
                    error = %format_error_chain(&error),
                    "download state could not be saved"
                );
            }
            self.forget_run(id, run);
            self.bandwidth.unregister(id);
        }
        self.forget_activity(id);
        if delete_segments {
            if let Err(error) = self.segments.delete(id) {
                tracing::warn!(
                    id = %id,
                    error = %format_error_chain(&error),
                    "segment state could not be deleted on completion"
                );
            }
        }
        for event in events {
            self.publish(event);
        }
        self.publish_queue_changed();
        start_ready(self);
    }
}

fn start_ready(shared: &Arc<Shared>) {
    if shared.shutting_down.load(Ordering::SeqCst) {
        return;
    }
    let now = shared.clock.now();
    let scheduler = Scheduler::new(shared.max_concurrent.load(Ordering::Relaxed));
    let mut starts = Vec::new();
    {
        let Ok(mut queue) = shared.queue.lock() else {
            tracing::warn!("queued downloads could not start because the queue lock is poisoned");
            return;
        };
        loop {
            match scheduler.admit_next(&mut queue, now) {
                Ok(Some(id)) => starts.push(id),
                Ok(None) => break,
                Err(error) => {
                    tracing::error!(
                        error = %format_error_chain(&error),
                        "a queued download could not be admitted"
                    );
                    break;
                }
            }
        }
        if !starts.is_empty() {
            if let Err(error) = shared.save_queue(&queue) {
                tracing::warn!(
                    error = %format_error_chain(&error),
                    "download state could not be saved after admission"
                );
            }
        }
    }
    if starts.is_empty() {
        return;
    }
    for id in &starts {
        shared.publish(Arc::new(DownloadStarted { id: *id }));
    }
    shared.publish_queue_changed();
    for id in starts {
        spawn_run(shared, id);
    }
}

fn spawn_run(shared: &Arc<Shared>, id: DownloadId) {
    let inner = Arc::clone(shared);
    let handle = tokio::spawn(async move {
        run_transfer(inner, id).await;
    });
    match shared.tasks.lock() {
        Ok(mut tasks) => tasks.push(handle),
        Err(_) => tracing::warn!(id = %id, "download task handle could not be recorded"),
    }
}

async fn run_transfer(shared: Arc<Shared>, id: DownloadId) {
    tracing::info!(id = %id, "download transfer started");
    let Some((run, request, cancel)) = shared.prepare(id) else {
        return;
    };
    let progress = QueueProgress {
        shared: Arc::clone(&shared),
        run,
    };
    let result = shared
        .engine
        .transfer_with_progress(&request, cancel, Some(&progress))
        .await;
    shared.finish(id, run, result);
}

fn checkpoint_bytes(shared: &Shared, download: &Download) -> u64 {
    let loaded = match shared.segments.load(download.id) {
        Ok(SegmentLoad::Loaded(segments)) => Some(segments),
        Ok(SegmentLoad::Missing) => None,
        Ok(SegmentLoad::Corrupt) => {
            tracing::warn!(
                id = %download.id,
                "segment checkpoint is corrupt; using the destination length"
            );
            None
        }
        Err(error) => {
            tracing::warn!(
                id = %download.id,
                error = %format_error_chain(&error),
                "segment checkpoint could not be read; using the destination length"
            );
            None
        }
    };
    let from_segments = loaded
        .as_ref()
        .map(|segments| segments.iter().map(|segment| segment.offset).sum());
    let total = download.progress.total();
    let segments_count = match loaded.as_ref() {
        Some(segments) if !segments.is_empty() => segments.len(),
        _ => split(total, download.segment_count).len(),
    };
    let saved_segmented = loaded.as_ref().is_some_and(|segments| segments.len() > 1);
    let segmented =
        total.is_some() && segments_count > 1 && (download.supports_ranges || saved_segmented);
    let bytes = from_segments.unwrap_or_else(|| {
        if segmented {
            0
        } else {
            shared
                .storage
                .len(&download.part_path())
                .unwrap_or_else(|error| {
                    tracing::warn!(
                        id = %download.id,
                        path = %download.part_path().display(),
                        error = %format_error_chain(&error),
                        "destination length could not be read; using the recorded progress"
                    );
                    download.progress.downloaded()
                })
        }
    });
    total.map_or(bytes, |total| bytes.min(total))
}

fn counts_of(queue: &Queue) -> (usize, usize) {
    (
        queue.count_in_state(DownloadState::Queued),
        queue.count_in_state(DownloadState::Running) + queue.count_in_state(DownloadState::Pausing),
    )
}

fn transfer_error_key(error: &TransferError) -> &'static str {
    match error {
        TransferError::Storage(_) => "errors.download.storage",
        TransferError::Cancelled => "errors.download.cancelled",
        TransferError::Http(_) => "errors.download.transfer",
    }
}

fn command_error(error: DownloadError) -> CommandError {
    match &error {
        DownloadError::NotFound(_) => {
            CommandError::rejected(error.message_key(), error.to_string())
        }
        DownloadError::InvalidTransition(_) | DownloadError::InvalidValue(_) => {
            CommandError::rejected(error.message_key(), error.to_string())
        }
        _ => CommandError::handler(error.message_key(), error.to_string()),
    }
}

impl From<DownloadError> for CommandError {
    fn from(error: DownloadError) -> Self {
        command_error(error)
    }
}

/// Registers every downloads command with the dispatcher.
pub fn register_handlers(dispatcher: &Dispatcher, service: DownloadsService) {
    let handler: Arc<dyn CommandHandler> = Arc::new(DownloadsHandlers { service });
    for id in [
        EnqueueDownload::ID,
        PauseDownload::ID,
        ResumeDownload::ID,
        CancelDownload::ID,
        RetryDownload::ID,
        RemoveDownload::ID,
        RemoveDownloads::ID,
        SetDownloadBandwidthLimit::ID,
    ] {
        dispatcher.register(id, Arc::clone(&handler));
    }
}

struct DownloadsHandlers {
    service: DownloadsService,
}

impl CommandHandler for DownloadsHandlers {
    fn handle<'a>(
        &'a self,
        command: &'a dyn Command,
    ) -> BoxFuture<'a, Result<Vec<Arc<dyn Event>>, CommandError>> {
        Box::pin(async move {
            self.service.apply(command).await?;
            Ok(Vec::new())
        })
    }
}

/// Returns every downloads command identifier.
#[must_use]
pub fn command_ids() -> [CommandId; 8] {
    crate::features::downloads::commands::command_ids()
}
#[cfg(test)]
mod tests {
    use std::collections::{HashMap, HashSet, VecDeque};
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU16, AtomicU64, AtomicUsize, Ordering};
    use std::sync::Mutex;

    use bytes::Bytes;
    use tokio::sync::{mpsc, Semaphore};
    use url::Url;

    use super::*;
    use crate::clock::Clock;
    use crate::features::downloads::model::filename::{filename_from_url, FALLBACK_FILENAME};
    use crate::features::downloads::model::segment::SegmentStatus;
    use crate::features::downloads::segment_store::SegmentLoad;
    use crate::features::downloads::state_store::RestoredDownloads;
    use crate::ports::fs::StorageError;
    use crate::ports::net::{
        ByteRange, HeadResponse, HttpError, HttpFuture, HttpResponse, ResponseBody,
    };

    #[derive(Debug)]
    struct FixedClock(OffsetDateTime);

    impl Clock for FixedClock {
        fn now(&self) -> OffsetDateTime {
            self.0
        }
    }

    #[derive(Debug, Default)]
    struct MemoryState {
        queue: Mutex<Option<Queue>>,
        saves: AtomicUsize,
        warning: Mutex<Option<&'static str>>,
    }

    impl DownloadStatePersistence for MemoryState {
        fn load(&self) -> Result<RestoredDownloads, DownloadError> {
            let stored = self.queue.lock().expect("lock").clone().unwrap_or_default();
            let mut queue = Queue::new();
            for mut download in stored.ordered().iter().cloned() {
                if let Some(state) = download.state.restored() {
                    download.state = state;
                    queue.add(download);
                }
            }
            let warning = *self.warning.lock().expect("lock");
            Ok(RestoredDownloads { queue, warning })
        }

        fn save(&self, queue: &Queue) -> Result<(), DownloadError> {
            *self.queue.lock().expect("lock") = Some(queue.clone());
            self.saves.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    #[derive(Debug, Default)]
    struct MemorySegments {
        stored: Mutex<HashMap<DownloadId, Vec<Segment>>>,
        saves: AtomicUsize,
        deletes: AtomicUsize,
    }

    impl SegmentPersistence for MemorySegments {
        fn load(&self, id: DownloadId) -> Result<SegmentLoad, DownloadError> {
            Ok(match self.stored.lock().expect("lock").get(&id) {
                Some(segments) => SegmentLoad::Loaded(segments.clone()),
                None => SegmentLoad::Missing,
            })
        }

        fn save(&self, id: DownloadId, segments: &[Segment]) -> Result<(), DownloadError> {
            self.stored
                .lock()
                .expect("lock")
                .insert(id, segments.to_vec());
            self.saves.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }

        fn delete(&self, id: DownloadId) -> Result<(), DownloadError> {
            self.deletes.fetch_add(1, Ordering::SeqCst);
            self.stored.lock().expect("lock").remove(&id);
            Ok(())
        }
    }

    #[derive(Debug, Default)]
    struct MemoryStorage {
        files: Mutex<HashMap<PathBuf, Vec<u8>>>,
        fail_writes: Mutex<bool>,
    }

    impl MemoryStorage {
        fn contents(&self, path: &Path) -> Option<Vec<u8>> {
            self.files.lock().expect("lock").get(path).cloned()
        }
    }

    impl StoragePort for MemoryStorage {
        fn preallocate(&self, path: &Path, size: u64) -> Result<(), StorageError> {
            let mut files = self.files.lock().expect("lock");
            let buffer = files
                .entry(path.to_path_buf())
                .or_insert_with(|| vec![0; usize::try_from(size).expect("fits")]);
            buffer.resize(usize::try_from(size).expect("fits"), 0);
            Ok(())
        }

        fn writer(
            &self,
            path: &Path,
        ) -> Result<Box<dyn crate::ports::fs::OffsetWriter + '_>, StorageError> {
            Ok(Box::new(crate::ports::fs::PortWriter::new(self, path)))
        }

        fn write_at(&self, path: &Path, offset: u64, data: &[u8]) -> Result<(), StorageError> {
            if *self.fail_writes.lock().expect("lock") {
                return Err(StorageError::Io("disk full".to_owned()));
            }
            let mut files = self.files.lock().expect("lock");
            let buffer = files.entry(path.to_path_buf()).or_default();
            let start = usize::try_from(offset).expect("fits");
            let end = start + data.len();
            if buffer.len() < end {
                buffer.resize(end, 0);
            }
            buffer[start..end].copy_from_slice(data);
            Ok(())
        }

        fn append(&self, path: &Path, data: &[u8]) -> Result<(), StorageError> {
            if *self.fail_writes.lock().expect("lock") {
                return Err(StorageError::Io("disk full".to_owned()));
            }
            self.files
                .lock()
                .expect("lock")
                .entry(path.to_path_buf())
                .or_default()
                .extend_from_slice(data);
            Ok(())
        }

        fn sync(&self, _path: &Path) -> Result<(), StorageError> {
            Ok(())
        }

        fn truncate(&self, path: &Path, size: u64) -> Result<(), StorageError> {
            let mut files = self.files.lock().expect("lock");
            let buffer = files.entry(path.to_path_buf()).or_default();
            buffer.resize(usize::try_from(size).expect("fits"), 0);
            Ok(())
        }

        fn rename_no_replace(&self, from: &Path, to: &Path) -> Result<(), StorageError> {
            let mut files = self.files.lock().expect("lock");
            if files.contains_key(to) {
                return Err(StorageError::AlreadyExists(format!(
                    "rename {} to {} fails because the target exists",
                    from.display(),
                    to.display()
                )));
            }
            let contents = files.remove(from).ok_or_else(|| {
                StorageError::NotFound(format!(
                    "rename source {} to target {}",
                    from.display(),
                    to.display()
                ))
            })?;
            files.insert(to.to_path_buf(), contents);
            Ok(())
        }

        fn delete(&self, path: &Path) -> Result<(), StorageError> {
            self.files.lock().expect("lock").remove(path);
            Ok(())
        }

        fn len(&self, path: &Path) -> Result<u64, StorageError> {
            self.files
                .lock()
                .expect("lock")
                .get(path)
                .map(|data| u64::try_from(data.len()).expect("fits"))
                .ok_or_else(|| StorageError::NotFound(path.display().to_string()))
        }
    }

    #[derive(Debug, Default)]
    struct MemoryProbe {
        existing: Mutex<HashSet<PathBuf>>,
    }

    impl FileProbe for MemoryProbe {
        fn exists(&self, path: &Path) -> Result<bool, StorageError> {
            Ok(self.existing.lock().expect("lock").contains(path))
        }
    }

    #[derive(Debug, Default)]
    struct SequentialIds(AtomicU64);

    impl IdSource for SequentialIds {
        fn next_id(&self) -> DownloadId {
            let value = self.0.fetch_add(1, Ordering::SeqCst) + 1;
            DownloadId::from_uuid(uuid::Uuid::from_u128(u128::from(value)))
        }
    }

    #[derive(Debug)]
    struct GatedBody {
        chunks: VecDeque<Vec<u8>>,
        signal: Option<mpsc::UnboundedSender<()>>,
        gate: Option<Arc<Semaphore>>,
        interrupt: bool,
    }

    impl ResponseBody for GatedBody {
        fn next_chunk(&mut self) -> HttpFuture<'_, Result<Option<Bytes>, HttpError>> {
            Box::pin(async move {
                if let Some(chunk) = self.chunks.pop_front() {
                    if let Some(signal) = self.signal.take() {
                        let _ = signal.send(());
                        return Ok(Some(Bytes::from(chunk)));
                    }
                    if let Some(gate) = self.gate.take() {
                        let _ = gate.acquire().await;
                    }
                    return Ok(Some(Bytes::from(chunk)));
                }
                if let Some(gate) = self.gate.take() {
                    let _ = gate.acquire().await;
                }
                if self.interrupt {
                    self.interrupt = false;
                    return Err(HttpError::Interrupted("connection cut".to_owned()));
                }
                Ok(None)
            })
        }
    }

    struct MemoryHttp {
        total: Option<u64>,
        filename: Option<String>,
        supports_ranges: bool,
        chunks: Vec<Vec<u8>>,
        data: Vec<u8>,
        status: AtomicU16,
        interrupt: AtomicUsize,
        rate_limit_once: AtomicBool,
        requests: Mutex<Vec<Option<ByteRange>>>,
        signal: Option<mpsc::UnboundedSender<()>>,
        gate: Option<Arc<Semaphore>>,
        blocked_heads: HashSet<String>,
        head_started: Option<mpsc::UnboundedSender<String>>,
    }

    impl MemoryHttp {
        fn new(chunks: Vec<Vec<u8>>) -> Self {
            let data = chunks.concat();
            let total = data.len();
            Self {
                total: Some(u64::try_from(total).expect("fits")),
                filename: None,
                supports_ranges: false,
                chunks,
                data,
                status: AtomicU16::new(200),
                interrupt: AtomicUsize::new(0),
                rate_limit_once: AtomicBool::new(false),
                requests: Mutex::new(Vec::new()),
                signal: None,
                gate: None,
                blocked_heads: HashSet::new(),
                head_started: None,
            }
        }

        fn ranges(mut self, supports: bool) -> Self {
            self.supports_ranges = supports;
            self
        }

        fn interrupt_once(&self) {
            self.interrupt.store(1, Ordering::SeqCst);
        }

        fn rate_limit_once(&self) {
            self.rate_limit_once.store(true, Ordering::SeqCst);
        }

        fn gated(mut self, signal: mpsc::UnboundedSender<()>, gate: Arc<Semaphore>) -> Self {
            self.signal = Some(signal);
            self.gate = Some(gate);
            self
        }

        fn blocking_head(mut self, url: &str, started: mpsc::UnboundedSender<String>) -> Self {
            self.blocked_heads.insert(url.to_owned());
            self.head_started = Some(started);
            self
        }

        fn fail_with(&self, status: u16) {
            self.status.store(status, Ordering::SeqCst);
        }

        fn succeed(&self) {
            self.status.store(200, Ordering::SeqCst);
        }
    }

    impl HttpPort for MemoryHttp {
        fn head(&self, url: &Url) -> HttpFuture<'_, Result<HeadResponse, HttpError>> {
            let response = HeadResponse {
                total_size: self.total,
                filename: Some(
                    self.filename
                        .clone()
                        .or_else(|| filename_from_url(url))
                        .unwrap_or_else(|| FALLBACK_FILENAME.to_owned()),
                ),
                supports_ranges: self.supports_ranges,
            };
            let blocked = self.blocked_heads.contains(url.as_str());
            let started = self.head_started.clone();
            let endpoint = url.to_string();
            Box::pin(async move {
                if blocked {
                    if let Some(started) = started {
                        let _ = started.send(endpoint);
                    }
                    std::future::pending::<()>().await;
                }
                Ok(response)
            })
        }

        fn get(
            &self,
            _url: &Url,
            range: Option<ByteRange>,
        ) -> HttpFuture<'_, Result<HttpResponse, HttpError>> {
            self.requests.lock().expect("lock").push(range);
            if range.is_some() && self.rate_limit_once.swap(false, Ordering::SeqCst) {
                return Box::pin(async { Err(HttpError::Status(429)) });
            }
            let status = self.status.load(Ordering::SeqCst);
            let total = self.total;
            let (status, body) = match range {
                Some(byte_range) => {
                    let start = usize::try_from(byte_range.start).unwrap_or(usize::MAX);
                    let end = usize::try_from(byte_range.end).unwrap_or(self.data.len());
                    (
                        if status == 200 { 206 } else { status },
                        self.data.get(start..end).unwrap_or(&[]).to_vec(),
                    )
                }
                None => (status, self.data.clone()),
            };
            let chunks: std::collections::VecDeque<Vec<u8>> = match range {
                Some(_) => vec![body].into(),
                None => self.chunks.iter().cloned().collect(),
            };
            let interrupt = range.is_none() && self.interrupt.swap(0, Ordering::SeqCst) > 0;
            let mut chunks = chunks;
            if interrupt {
                chunks.truncate(1);
            }
            let body = GatedBody {
                chunks,
                signal: self.signal.clone(),
                gate: self.gate.clone(),
                interrupt,
            };
            Box::pin(async move {
                if status != 200 && status != 206 {
                    return Err(HttpError::Status(status));
                }
                Ok(HttpResponse {
                    status,
                    total_size: total,
                    body: Box::new(body),
                })
            })
        }
    }

    struct Fixture {
        service: DownloadsService,
        state: Arc<MemoryState>,
        segments: Arc<MemorySegments>,
        storage: Arc<MemoryStorage>,
        http: Arc<MemoryHttp>,
        probe: Arc<MemoryProbe>,
        events: Arc<EventBus>,
    }

    fn fixture_with_segment_count(
        http: MemoryHttp,
        max_concurrent: u32,
        segment_count: u32,
    ) -> Fixture {
        let http = Arc::new(http);
        let state = Arc::new(MemoryState::default());
        let segments = Arc::new(MemorySegments::default());
        let storage = Arc::new(MemoryStorage::default());
        let probe = Arc::new(MemoryProbe::default());
        let events = Arc::new(EventBus::new(256));
        let http_port: Arc<dyn HttpPort> = Arc::clone(&http) as Arc<dyn HttpPort>;
        let service = DownloadsService::new(DownloadsPorts {
            state: Arc::clone(&state) as Arc<dyn DownloadStatePersistence>,
            segments: Arc::clone(&segments) as Arc<dyn SegmentPersistence>,
            http: http_port,
            storage: Arc::clone(&storage) as Arc<dyn StoragePort>,
            probe: Arc::clone(&probe) as Arc<dyn FileProbe>,
            ids: Arc::new(SequentialIds::default()),
            clock: Arc::new(FixedClock(
                OffsetDateTime::from_unix_timestamp(1_000).expect("time"),
            )),
            events: Arc::clone(&events),
            directory: PathBuf::from("downloads"),
            segment_count,
            max_concurrent,
            bandwidth: Arc::new(BandwidthGovernor::new(None)),
        });
        Fixture {
            service,
            state,
            segments,
            storage,
            http,
            probe,
            events,
        }
    }

    fn fixture(http: MemoryHttp, max_concurrent: u32) -> Fixture {
        fixture_with_segment_count(http, max_concurrent, 1)
    }

    fn destination() -> PathBuf {
        PathBuf::from("downloads").join("file.bin")
    }

    fn part_destination() -> PathBuf {
        PathBuf::from("downloads").join("file.bin.part")
    }

    fn drain(subscription: &mut crate::dispatch::EventSubscription) -> Vec<String> {
        let mut names = Vec::new();
        while let Some(event) = subscription.try_recv() {
            names.push(event.name().to_owned());
        }
        names
    }

    fn enqueue(url: &str) -> EnqueueDownload {
        EnqueueDownload::new(url)
    }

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
    }

    #[tokio::test]
    async fn enqueue_resolves_filename_queues_and_completes() {
        let fixture = fixture(MemoryHttp::new(vec![b"hello".to_vec()]), 1);
        let mut events = fixture.events.subscribe();

        fixture
            .service
            .apply(&enqueue("https://example.test/file.bin"))
            .await
            .expect("enqueue");

        let running = fixture.service.downloads();
        assert_eq!(running.len(), 1);
        assert_eq!(running[0].filename, "file.bin");
        assert_eq!(running[0].state, DownloadState::Running);
        assert!(fixture.state.saves.load(Ordering::SeqCst) >= 2);

        fixture.service.wait_for_idle().await;

        let view = &fixture.service.downloads()[0];
        assert_eq!(view.state, DownloadState::Completed);
        assert_eq!(view.file_path(), destination());
        assert_eq!(view.downloaded, 5);
        assert_eq!(view.total, Some(5));
        assert_eq!(
            fixture.storage.contents(&destination()),
            Some(b"hello".to_vec())
        );
        assert!(fixture.storage.contents(&part_destination()).is_none());
        let names = drain(&mut events);
        assert!(names.contains(&"DownloadQueued".to_owned()));
        assert!(names.contains(&"DownloadStarted".to_owned()));
        assert!(names.contains(&"DownloadCompleted".to_owned()));
        assert!(names.contains(&"QueueChanged".to_owned()));
    }

    #[tokio::test]
    async fn stalled_head_does_not_block_other_enqueues() {
        let (started, mut head_started) = mpsc::unbounded_channel();
        let fixture = fixture(
            MemoryHttp::new(vec![b"hello".to_vec()])
                .blocking_head("https://example.test/slow.bin", started),
            1,
        );
        let slow_service = fixture.service.clone();
        let slow = tokio::spawn(async move {
            slow_service
                .apply(&enqueue("https://example.test/slow.bin"))
                .await
        });
        let blocked = head_started.recv().await.expect("slow HEAD started");
        assert_eq!(blocked, "https://example.test/slow.bin");

        let result = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            fixture
                .service
                .apply(&enqueue("https://example.test/fast.bin")),
        )
        .await;
        slow.abort();

        assert!(result.is_ok(), "second enqueue waited for the stalled HEAD");
        result.expect("timeout").expect("enqueue");
        assert!(fixture
            .service
            .downloads()
            .iter()
            .any(|view| view.filename == "fast.bin"));
    }

    #[tokio::test]
    async fn preview_reports_the_resolved_filename_and_size_without_queueing() {
        let fixture = fixture(MemoryHttp::new(vec![b"hello".to_vec()]), 1);
        fixture
            .probe
            .existing
            .lock()
            .expect("lock")
            .insert(PathBuf::from("chosen").join("file.bin"));

        let preview = fixture
            .service
            .preview("https://example.test/file.bin", Path::new("chosen"))
            .await
            .expect("preview");

        assert_eq!(preview.filename, "file-1.bin");
        assert_eq!(preview.total_size, Some(5));
        assert!(fixture.service.downloads().is_empty());
    }

    #[tokio::test]
    async fn hold_mode_adds_the_entry_in_added_without_starting() {
        let fixture = fixture(MemoryHttp::new(vec![b"hello".to_vec()]), 1);
        let mut events = fixture.events.subscribe();
        let mut command = enqueue("https://example.test/file.bin");
        command.mode = EnqueueMode::Hold;

        fixture.service.apply(&command).await.expect("enqueue");
        fixture.service.wait_for_idle().await;

        let downloads = fixture.service.downloads();
        assert_eq!(downloads[0].state, DownloadState::Added);
        assert_eq!(downloads[0].file_path(), part_destination());
        assert_eq!(fixture.storage.contents(&destination()), None);
        assert!(fixture.storage.contents(&part_destination()).is_none());
        let names = drain(&mut events);
        assert!(!names.contains(&"DownloadStarted".to_owned()));
    }

    #[tokio::test]
    async fn resume_starts_an_added_download() {
        let fixture = fixture(MemoryHttp::new(vec![b"hello".to_vec()]), 1);
        let mut command = enqueue("https://example.test/file.bin");
        command.mode = EnqueueMode::Hold;
        fixture.service.apply(&command).await.expect("enqueue");
        let id = fixture.service.downloads()[0].id;
        assert_eq!(
            fixture.service.download(id).map(|view| view.state),
            Some(DownloadState::Added)
        );

        fixture
            .service
            .apply(&ResumeDownload { id })
            .await
            .expect("resume");
        fixture.service.wait_for_idle().await;

        let view = fixture.service.download(id).expect("download");
        assert_eq!(view.state, DownloadState::Completed);
        assert_eq!(
            fixture.storage.contents(&destination()),
            Some(b"hello".to_vec())
        );
    }

    #[tokio::test]
    async fn duplicate_queued_downloads_receive_distinct_destinations() {
        let fixture = fixture(MemoryHttp::new(vec![b"hello".to_vec()]), 1);
        let mut command = enqueue("https://example.test/file.bin");
        command.mode = EnqueueMode::Hold;

        fixture
            .service
            .apply(&command)
            .await
            .expect("first enqueue");
        fixture
            .service
            .apply(&command)
            .await
            .expect("second enqueue");

        let downloads = fixture.service.downloads();
        assert_eq!(downloads.len(), 2);
        assert_eq!(downloads[0].filename, "file.bin");
        assert_eq!(downloads[0].destination, destination());
        assert_eq!(downloads[1].filename, "file-1.bin");
        assert_eq!(
            downloads[1].destination,
            PathBuf::from("downloads").join("file-1.bin")
        );
    }

    #[tokio::test]
    async fn duplicate_explicit_filenames_avoid_queued_destinations() {
        let fixture = fixture(MemoryHttp::new(vec![b"hello".to_vec()]), 1);
        let mut command = enqueue("https://example.test/file.bin");
        command.mode = EnqueueMode::Hold;
        command.filename = Some("renamed.bin".to_owned());

        fixture
            .service
            .apply(&command)
            .await
            .expect("first enqueue");
        fixture
            .service
            .apply(&command)
            .await
            .expect("second enqueue");

        let downloads = fixture.service.downloads();
        assert_eq!(downloads[0].filename, "renamed.bin");
        assert_eq!(downloads[1].filename, "renamed-1.bin");
    }

    #[tokio::test]
    async fn explicit_directory_and_filename_override_the_resolved_target() {
        let fixture = fixture(MemoryHttp::new(vec![b"hello".to_vec()]), 1);
        let expected = PathBuf::from("chosen").join("renamed.bin");
        let mut command = enqueue("https://example.test/file.bin");
        command.directory = Some(PathBuf::from("chosen"));
        command.filename = Some("renamed.bin".to_owned());

        fixture.service.apply(&command).await.expect("enqueue");
        fixture.service.wait_for_idle().await;

        assert_eq!(fixture.service.downloads()[0].destination, expected);
        assert_eq!(fixture.storage.contents(&expected), Some(b"hello".to_vec()));
    }

    #[tokio::test]
    async fn explicit_filename_also_avoids_an_existing_part_file() {
        let fixture = fixture(MemoryHttp::new(vec![b"hello".to_vec()]), 1);
        fixture
            .probe
            .existing
            .lock()
            .expect("lock")
            .insert(PathBuf::from("chosen").join("renamed.bin.part"));
        let mut command = enqueue("https://example.test/file.bin");
        command.directory = Some(PathBuf::from("chosen"));
        command.filename = Some("renamed.bin".to_owned());

        fixture.service.apply(&command).await.expect("enqueue");
        fixture.service.wait_for_idle().await;

        let view = &fixture.service.downloads()[0];
        assert_eq!(view.filename, "renamed-1.bin");
        assert_eq!(view.destination, PathBuf::from("chosen/renamed-1.bin"));
        assert_eq!(
            fixture
                .storage
                .contents(&PathBuf::from("chosen/renamed-1.bin")),
            Some(b"hello".to_vec())
        );
    }

    #[tokio::test]
    async fn preview_rejects_malformed_links() {
        let fixture = fixture(MemoryHttp::new(vec![b"hello".to_vec()]), 1);

        let result = fixture
            .service
            .preview("not a url", Path::new("downloads"))
            .await;

        assert!(matches!(result, Err(CommandError::Rejected { .. })));
    }

    #[tokio::test]
    async fn running_download_reports_live_progress() {
        let (signal, mut first_chunk) = mpsc::unbounded_channel();
        let gate = Arc::new(Semaphore::new(0));
        let fixture = fixture(
            MemoryHttp::new(vec![b"hello".to_vec()]).gated(signal, Arc::clone(&gate)),
            1,
        );
        let mut events = fixture.events.subscribe();
        fixture
            .service
            .apply(&enqueue("https://example.test/file.bin"))
            .await
            .expect("enqueue");
        first_chunk.recv().await.expect("first chunk");

        let progress = loop {
            let event = events.recv().await.expect("event");
            if let Some(progress) = event
                .as_any()
                .downcast_ref::<crate::features::downloads::events::DownloadProgress>(
            ) {
                break progress.clone();
            }
        };
        let view = fixture.service.downloads()[0].clone();
        assert_eq!(progress.downloaded, 5);
        assert_eq!(view.state, DownloadState::Running);
        assert_eq!(view.downloaded, 5);

        gate.add_permits(1);
        fixture.service.wait_for_idle().await;
    }

    #[tokio::test]
    async fn enqueue_rejects_unsupported_scheme_and_malformed_urls() {
        let fixture = fixture(MemoryHttp::new(vec![b"hello".to_vec()]), 1);

        let scheme = fixture
            .service
            .apply(&enqueue("ftp://example.test/file.bin"))
            .await;
        let malformed = fixture.service.apply(&enqueue("not a url")).await;

        assert!(matches!(scheme, Err(CommandError::Rejected { .. })));
        assert!(matches!(malformed, Err(CommandError::Rejected { .. })));
        assert!(fixture.service.downloads().is_empty());
    }

    #[tokio::test]
    async fn pause_keeps_partial_data_and_state_for_resume() {
        let (signal, mut first_chunk) = mpsc::unbounded_channel();
        let gate = Arc::new(Semaphore::new(0));
        let fixture = fixture(
            MemoryHttp::new(vec![b"hello".to_vec(), b"world".to_vec()])
                .gated(signal, Arc::clone(&gate)),
            1,
        );
        fixture
            .service
            .apply(&enqueue("https://example.test/file.bin"))
            .await
            .expect("enqueue");
        first_chunk.recv().await.expect("first chunk");
        let id = fixture.service.downloads()[0].id;

        fixture
            .service
            .apply(&PauseDownload { id })
            .await
            .expect("pause");
        assert_eq!(
            fixture.service.download(id).map(|view| view.state),
            Some(DownloadState::Pausing)
        );

        gate.add_permits(1);
        fixture.service.wait_for_idle().await;

        let view = fixture.service.download(id).expect("download");
        assert_eq!(view.state, DownloadState::Paused);
        assert!(view.last_error.is_none());
        assert_eq!(view.downloaded, 5);
        assert!(fixture.storage.contents(&part_destination()).is_some());
        assert!(fixture.storage.contents(&destination()).is_none());
    }

    #[tokio::test]
    async fn pausing_rejects_resume_cancel_and_remove() {
        let (signal, mut first_chunk) = mpsc::unbounded_channel();
        let gate = Arc::new(Semaphore::new(0));
        let fixture = fixture(
            MemoryHttp::new(vec![b"hello".to_vec(), b"world".to_vec()])
                .gated(signal, Arc::clone(&gate)),
            1,
        );
        fixture
            .service
            .apply(&enqueue("https://example.test/file.bin"))
            .await
            .expect("enqueue");
        first_chunk.recv().await.expect("first chunk");
        let id = fixture.service.downloads()[0].id;
        fixture
            .service
            .apply(&PauseDownload { id })
            .await
            .expect("pause");

        let resume = fixture.service.apply(&ResumeDownload { id }).await;
        let cancel = fixture.service.apply(&CancelDownload { id }).await;
        let remove = fixture.service.apply(&RemoveDownload { id }).await;

        assert!(matches!(resume, Err(CommandError::Rejected { .. })));
        assert!(matches!(cancel, Err(CommandError::Rejected { .. })));
        assert!(matches!(remove, Err(CommandError::Rejected { .. })));
        assert_eq!(
            fixture.service.download(id).map(|view| view.state),
            Some(DownloadState::Pausing)
        );

        gate.add_permits(1);
        fixture.service.wait_for_idle().await;
        assert_eq!(
            fixture.service.download(id).map(|view| view.state),
            Some(DownloadState::Paused)
        );
    }

    #[tokio::test]
    async fn pausing_keeps_the_concurrency_slot_until_the_transfer_stops() {
        let (signal, mut first_chunk) = mpsc::unbounded_channel();
        let gate = Arc::new(Semaphore::new(0));
        let fixture = fixture(
            MemoryHttp::new(vec![b"hello".to_vec(), b"world".to_vec()])
                .gated(signal, Arc::clone(&gate)),
            1,
        );
        fixture
            .service
            .apply(&enqueue("https://example.test/file.bin"))
            .await
            .expect("first");
        first_chunk.recv().await.expect("first chunk");
        let id = fixture.service.downloads()[0].id;
        fixture
            .service
            .apply(&PauseDownload { id })
            .await
            .expect("pause");
        fixture
            .service
            .apply(&enqueue("https://example.test/second.bin"))
            .await
            .expect("second");

        let states: Vec<DownloadState> = fixture
            .service
            .downloads()
            .iter()
            .map(|view| view.state)
            .collect();
        assert_eq!(states, vec![DownloadState::Pausing, DownloadState::Queued]);

        gate.add_permits(2);
        fixture.service.wait_for_idle().await;

        let states: Vec<DownloadState> = fixture
            .service
            .downloads()
            .iter()
            .map(|view| view.state)
            .collect();
        assert_eq!(
            states,
            vec![DownloadState::Paused, DownloadState::Completed]
        );
        assert!(fixture.storage.contents(&part_destination()).is_some());
    }

    #[tokio::test]
    async fn queued_pause_goes_directly_to_paused() {
        let (signal, mut first_chunk) = mpsc::unbounded_channel();
        let gate = Arc::new(Semaphore::new(0));
        let fixture = fixture(
            MemoryHttp::new(vec![b"hello".to_vec(), b"world".to_vec()])
                .gated(signal, Arc::clone(&gate)),
            1,
        );
        fixture
            .service
            .apply(&enqueue("https://example.test/file.bin"))
            .await
            .expect("first");
        first_chunk.recv().await.expect("first chunk");
        fixture
            .service
            .apply(&enqueue("https://example.test/second.bin"))
            .await
            .expect("second");
        let id = fixture.service.downloads()[1].id;

        fixture
            .service
            .apply(&PauseDownload { id })
            .await
            .expect("pause");

        assert_eq!(
            fixture.service.download(id).map(|view| view.state),
            Some(DownloadState::Paused)
        );

        gate.add_permits(1);
        fixture.service.wait_for_idle().await;
        assert_eq!(
            fixture.service.download(id).map(|view| view.state),
            Some(DownloadState::Paused)
        );
    }

    #[tokio::test]
    async fn stale_run_finish_is_ignored() {
        let (signal, mut first_chunk) = mpsc::unbounded_channel();
        let gate = Arc::new(Semaphore::new(0));
        let fixture = fixture(
            MemoryHttp::new(vec![b"hello".to_vec(), b"world".to_vec()])
                .gated(signal, Arc::clone(&gate)),
            1,
        );
        fixture
            .service
            .apply(&enqueue("https://example.test/file.bin"))
            .await
            .expect("enqueue");
        first_chunk.recv().await.expect("first chunk");
        let id = fixture.service.downloads()[0].id;
        fixture
            .service
            .apply(&SetDownloadBandwidthLimit {
                id,
                limit: Some(100),
            })
            .await
            .expect("limit");

        fixture
            .service
            .shared
            .finish(id, RunId(0), Err(TransferError::Cancelled));

        assert_eq!(
            fixture.service.download(id).map(|view| view.state),
            Some(DownloadState::Running)
        );
        assert!(fixture.service.shared.bandwidth.has_override(id));
        assert!(fixture
            .service
            .shared
            .cancels
            .lock()
            .expect("lock")
            .contains_key(&id));

        fixture
            .service
            .apply(&PauseDownload { id })
            .await
            .expect("pause");
        gate.add_permits(1);
        fixture.service.wait_for_idle().await;

        let view = fixture.service.download(id).expect("download");
        assert_eq!(view.state, DownloadState::Paused);
        assert!(view.last_error.is_none());
        assert!(!fixture.service.shared.bandwidth.has_override(id));
        assert!(!fixture
            .service
            .shared
            .cancels
            .lock()
            .expect("lock")
            .contains_key(&id));
    }

    #[tokio::test]
    async fn pause_before_prepare_starts_the_engine_cancelled() {
        let fixture = fixture(MemoryHttp::new(vec![b"hello".to_vec()]), 1);
        let mut command = enqueue("https://example.test/file.bin");
        command.mode = EnqueueMode::Hold;
        fixture.service.apply(&command).await.expect("enqueue");
        let id = fixture.service.downloads()[0].id;
        {
            let mut queue = fixture.service.shared.queue.lock().expect("lock");
            let download = queue.get_mut(id).expect("download");
            download.state = DownloadState::Running;
        }
        fixture
            .service
            .apply(&PauseDownload { id })
            .await
            .expect("pause");

        let (_, _, cancel) = fixture
            .service
            .shared
            .prepare(id)
            .expect("prepared while pausing");

        assert_eq!(
            fixture.service.download(id).map(|view| view.state),
            Some(DownloadState::Pausing)
        );
        assert!(cancel.load(Ordering::Relaxed));
    }

    #[tokio::test]
    async fn pause_interrupts_a_blocked_body_read() {
        let (signal, mut first_chunk) = mpsc::unbounded_channel();
        let gate = Arc::new(Semaphore::new(0));
        let fixture = fixture(
            MemoryHttp::new(vec![b"hello".to_vec(), b"world".to_vec()])
                .gated(signal, Arc::clone(&gate)),
            1,
        );
        fixture
            .service
            .apply(&enqueue("https://example.test/file.bin"))
            .await
            .expect("enqueue");
        first_chunk.recv().await.expect("first chunk");
        let id = fixture.service.downloads()[0].id;

        fixture
            .service
            .apply(&PauseDownload { id })
            .await
            .expect("pause");
        tokio::time::timeout(
            std::time::Duration::from_secs(1),
            fixture.service.wait_for_idle(),
        )
        .await
        .expect("paused promptly");

        assert_eq!(
            fixture.service.download(id).map(|view| view.state),
            Some(DownloadState::Paused)
        );
    }

    #[tokio::test]
    async fn shutdown_interrupts_blocked_transfers_and_starts_nothing() {
        let (signal, mut first_chunk) = mpsc::unbounded_channel();
        let gate = Arc::new(Semaphore::new(0));
        let fixture = fixture(
            MemoryHttp::new(vec![b"hello".to_vec(), b"world".to_vec()])
                .gated(signal, Arc::clone(&gate)),
            1,
        );
        fixture
            .service
            .apply(&enqueue("https://example.test/file.bin"))
            .await
            .expect("first");
        first_chunk.recv().await.expect("first chunk");
        fixture
            .service
            .apply(&enqueue("https://example.test/second.bin"))
            .await
            .expect("second");

        tokio::time::timeout(
            std::time::Duration::from_secs(1),
            fixture.service.shutdown(),
        )
        .await
        .expect("shutdown promptly");

        let states: Vec<DownloadState> = fixture
            .service
            .downloads()
            .iter()
            .map(|view| view.state)
            .collect();
        assert_eq!(states, vec![DownloadState::Paused, DownloadState::Queued]);
    }

    #[tokio::test]
    async fn transfer_error_while_pausing_ends_paused_without_error() {
        let (signal, mut first_chunk) = mpsc::unbounded_channel();
        let gate = Arc::new(Semaphore::new(0));
        let fixture = fixture(
            MemoryHttp::new(vec![b"hello".to_vec(), b"world".to_vec()])
                .gated(signal, Arc::clone(&gate)),
            1,
        );
        fixture
            .service
            .apply(&enqueue("https://example.test/file.bin"))
            .await
            .expect("enqueue");
        first_chunk.recv().await.expect("first chunk");
        let id = fixture.service.downloads()[0].id;
        let run = fixture
            .service
            .shared
            .cancels
            .lock()
            .expect("lock")
            .get(&id)
            .expect("cancel handle")
            .run;
        fixture
            .service
            .apply(&PauseDownload { id })
            .await
            .expect("pause");

        fixture
            .service
            .shared
            .finish(id, run, Err(TransferError::Http(HttpError::Status(500))));

        let view = fixture.service.download(id).expect("download");
        assert_eq!(view.state, DownloadState::Paused);
        assert!(view.last_error.is_none());

        gate.add_permits(1);
        fixture.service.wait_for_idle().await;
        let view = fixture.service.download(id).expect("download");
        assert_eq!(view.state, DownloadState::Paused);
        assert!(view.last_error.is_none());
    }

    #[tokio::test]
    async fn resume_moves_paused_to_queued_and_completes() {
        let (signal, mut first_chunk) = mpsc::unbounded_channel();
        let gate = Arc::new(Semaphore::new(0));
        let fixture = fixture(
            MemoryHttp::new(vec![b"hello".to_vec(), b"world".to_vec()])
                .gated(signal, Arc::clone(&gate)),
            1,
        );
        fixture
            .service
            .apply(&enqueue("https://example.test/file.bin"))
            .await
            .expect("enqueue");
        first_chunk.recv().await.expect("first chunk");
        let id = fixture.service.downloads()[0].id;
        fixture
            .service
            .apply(&PauseDownload { id })
            .await
            .expect("pause");
        gate.add_permits(1);
        fixture.service.wait_for_idle().await;

        fixture
            .service
            .apply(&ResumeDownload { id })
            .await
            .expect("resume");
        fixture.service.wait_for_idle().await;

        let view = fixture.service.download(id).expect("download");
        assert_eq!(view.state, DownloadState::Completed);
        assert_eq!(view.file_path(), destination());
        assert_eq!(
            fixture.storage.contents(&destination()),
            Some(b"helloworld".to_vec())
        );
        assert!(fixture.storage.contents(&part_destination()).is_none());
    }

    #[tokio::test]
    async fn cancel_is_terminal_and_keeps_partial_data() {
        let (signal, mut first_chunk) = mpsc::unbounded_channel();
        let gate = Arc::new(Semaphore::new(0));
        let fixture = fixture(
            MemoryHttp::new(vec![b"hello".to_vec()]).gated(signal, Arc::clone(&gate)),
            1,
        );
        fixture
            .service
            .apply(&enqueue("https://example.test/file.bin"))
            .await
            .expect("enqueue");
        first_chunk.recv().await.expect("first chunk");
        let id = fixture.service.downloads()[0].id;

        fixture
            .service
            .apply(&CancelDownload { id })
            .await
            .expect("cancel");
        gate.add_permits(1);
        fixture.service.wait_for_idle().await;

        let view = fixture.service.download(id).expect("download");
        assert_eq!(view.state, DownloadState::Cancelled);
        assert!(fixture.storage.contents(&part_destination()).is_some());
        assert!(fixture.storage.contents(&destination()).is_none());
    }

    #[tokio::test]
    async fn retry_after_failure_queues_again_and_clears_the_error() {
        let fixture = fixture(MemoryHttp::new(vec![b"hello".to_vec()]), 1);
        fixture.http.fail_with(404);
        fixture
            .service
            .apply(&enqueue("https://example.test/file.bin"))
            .await
            .expect("enqueue");
        fixture.service.wait_for_idle().await;
        let id = fixture.service.downloads()[0].id;
        let failed = fixture.service.download(id).expect("download");
        assert_eq!(failed.state, DownloadState::Failed);
        assert!(failed.last_error.is_some());

        fixture.http.succeed();
        fixture
            .service
            .apply(&RetryDownload { id })
            .await
            .expect("retry");
        fixture.service.wait_for_idle().await;

        let view = fixture.service.download(id).expect("download");
        assert_eq!(view.state, DownloadState::Completed);
        assert!(view.last_error.is_none());
    }

    #[tokio::test]
    async fn interrupted_body_resumes_without_restarting_the_download() {
        let http = MemoryHttp::new(vec![b"hel".to_vec(), b"lo".to_vec()]).ranges(true);
        http.interrupt_once();
        let fixture = fixture(http, 1);

        fixture
            .service
            .apply(&enqueue("https://example.test/file.bin"))
            .await
            .expect("enqueue");
        fixture.service.wait_for_idle().await;

        let view = fixture.service.downloads()[0].clone();
        assert_eq!(view.state, DownloadState::Completed);
        assert_eq!(
            fixture.storage.contents(&destination()),
            Some(b"hello".to_vec())
        );
        assert_eq!(
            fixture.http.requests.lock().expect("lock").last().cloned(),
            Some(Some(ByteRange::new(3, 5)))
        );
    }

    #[tokio::test]
    async fn remove_deletes_partial_data_and_segment_state() {
        let (signal, mut first_chunk) = mpsc::unbounded_channel();
        let gate = Arc::new(Semaphore::new(0));
        let fixture = fixture(
            MemoryHttp::new(vec![b"hello".to_vec()]).gated(signal, Arc::clone(&gate)),
            1,
        );
        let mut events = fixture.events.subscribe();
        fixture
            .service
            .apply(&enqueue("https://example.test/file.bin"))
            .await
            .expect("enqueue");
        first_chunk.recv().await.expect("first chunk");
        let id = fixture.service.downloads()[0].id;

        fixture
            .service
            .apply(&RemoveDownload { id })
            .await
            .expect("remove");
        gate.add_permits(1);
        fixture.service.wait_for_idle().await;

        assert!(fixture.service.download(id).is_none());
        assert!(fixture.storage.contents(&destination()).is_none());
        assert!(fixture.storage.contents(&part_destination()).is_none());
        assert!(fixture.segments.deletes.load(Ordering::SeqCst) >= 1);
        assert!(drain(&mut events).contains(&"DownloadRemoved".to_owned()));
    }

    #[tokio::test]
    async fn remove_selected_keeping_destination_removes_completed_download_only() {
        let fixture = fixture(MemoryHttp::new(vec![b"hello".to_vec()]), 1);
        fixture
            .service
            .apply(&enqueue("https://example.test/file.bin"))
            .await
            .expect("enqueue");
        fixture.service.wait_for_idle().await;
        let id = fixture.service.downloads()[0].id;

        fixture
            .service
            .apply(&RemoveDownloads {
                ids: vec![id],
                files: RemoveFiles::KeepDestination,
            })
            .await
            .expect("remove selected");

        assert!(fixture.service.download(id).is_none());
        assert_eq!(
            fixture.storage.contents(&destination()),
            Some(b"hello".to_vec())
        );
        assert!(fixture.segments.deletes.load(Ordering::SeqCst) >= 1);
    }

    #[tokio::test]
    async fn remove_selected_deleting_files_removes_destination_and_partial_data() {
        let (signal, mut first_chunk) = mpsc::unbounded_channel();
        let gate = Arc::new(Semaphore::new(0));
        let fixture = fixture(
            MemoryHttp::new(vec![b"hello".to_vec()]).gated(signal, Arc::clone(&gate)),
            1,
        );
        fixture
            .storage
            .write_at(&destination(), 0, b"existing")
            .expect("seed destination");
        fixture
            .service
            .apply(&enqueue("https://example.test/file.bin"))
            .await
            .expect("enqueue");
        first_chunk.recv().await.expect("first chunk");
        let id = fixture.service.downloads()[0].id;

        fixture
            .service
            .apply(&RemoveDownloads {
                ids: vec![id],
                files: RemoveFiles::DeleteDestination,
            })
            .await
            .expect("remove selected");
        gate.add_permits(1);
        fixture.service.wait_for_idle().await;

        assert!(fixture.service.download(id).is_none());
        assert!(fixture.storage.contents(&destination()).is_none());
        assert!(fixture.storage.contents(&part_destination()).is_none());
        assert!(fixture.segments.deletes.load(Ordering::SeqCst) >= 1);
    }

    #[tokio::test]
    async fn remove_selected_deletes_every_listed_download() {
        let fixture = fixture(MemoryHttp::new(vec![b"hello".to_vec()]), 2);
        fixture
            .service
            .apply(&EnqueueDownload {
                filename: Some("first.bin".to_owned()),
                ..enqueue("https://example.test/file.bin")
            })
            .await
            .expect("first");
        fixture
            .service
            .apply(&EnqueueDownload {
                filename: Some("second.bin".to_owned()),
                ..enqueue("https://example.test/other.bin")
            })
            .await
            .expect("second");
        fixture.service.wait_for_idle().await;
        let ids: Vec<DownloadId> = fixture
            .service
            .downloads()
            .iter()
            .map(|download| download.id)
            .collect();

        fixture
            .service
            .apply(&RemoveDownloads {
                ids,
                files: RemoveFiles::DeleteDestination,
            })
            .await
            .expect("remove selected");

        assert!(fixture.service.downloads().is_empty());
        assert!(fixture
            .storage
            .contents(&PathBuf::from("downloads").join("first.bin"))
            .is_none());
        assert!(fixture
            .storage
            .contents(&PathBuf::from("downloads").join("second.bin"))
            .is_none());
    }

    #[tokio::test]
    async fn running_download_writes_only_the_part_until_completion() {
        let (signal, mut first_chunk) = mpsc::unbounded_channel();
        let gate = Arc::new(Semaphore::new(0));
        let fixture = fixture(
            MemoryHttp::new(vec![b"hello".to_vec()]).gated(signal, Arc::clone(&gate)),
            1,
        );

        fixture
            .service
            .apply(&enqueue("https://example.test/file.bin"))
            .await
            .expect("enqueue");
        first_chunk.recv().await.expect("first chunk");

        assert_eq!(fixture.service.downloads()[0].state, DownloadState::Running);
        assert!(fixture.storage.contents(&part_destination()).is_some());
        assert!(fixture.storage.contents(&destination()).is_none());

        gate.add_permits(1);
        fixture.service.wait_for_idle().await;

        assert_eq!(
            fixture.service.downloads()[0].state,
            DownloadState::Completed
        );
        assert!(fixture.storage.contents(&destination()).is_some());
        assert!(fixture.storage.contents(&part_destination()).is_none());
    }

    #[tokio::test]
    async fn completion_rename_failure_keeps_the_part_and_marks_failed() {
        let (signal, mut first_chunk) = mpsc::unbounded_channel();
        let gate = Arc::new(Semaphore::new(0));
        let fixture = fixture(
            MemoryHttp::new(vec![b"hello".to_vec()]).gated(signal, Arc::clone(&gate)),
            1,
        );

        fixture
            .service
            .apply(&enqueue("https://example.test/file.bin"))
            .await
            .expect("enqueue");
        first_chunk.recv().await.expect("first chunk");
        fixture
            .storage
            .files
            .lock()
            .expect("lock")
            .insert(destination(), b"final".to_vec());

        gate.add_permits(1);
        fixture.service.wait_for_idle().await;

        let view = fixture.service.downloads()[0].clone();
        assert_eq!(view.state, DownloadState::Failed);
        assert_eq!(view.last_error.as_deref(), Some("errors.download.storage"));
        assert!(fixture.storage.contents(&part_destination()).is_some());
        assert_eq!(
            fixture.storage.contents(&destination()),
            Some(b"final".to_vec())
        );
    }

    #[tokio::test]
    async fn retry_resumes_from_the_saved_partial_file() {
        let (signal, mut first_chunk) = mpsc::unbounded_channel();
        let gate = Arc::new(Semaphore::new(0));
        let fixture = fixture(
            MemoryHttp::new(vec![b"hel".to_vec(), b"lo".to_vec()]).gated(signal, Arc::clone(&gate)),
            1,
        );

        fixture
            .service
            .apply(&enqueue("https://example.test/file.bin"))
            .await
            .expect("enqueue");
        first_chunk.recv().await.expect("first chunk");
        let id = fixture.service.downloads()[0].id;
        assert_eq!(
            fixture.storage.contents(&part_destination()),
            Some(b"hel".to_vec())
        );

        *fixture.storage.fail_writes.lock().expect("lock") = true;
        gate.add_permits(1);
        fixture.service.wait_for_idle().await;
        assert_eq!(
            fixture.service.download(id).map(|view| view.state),
            Some(DownloadState::Failed)
        );
        assert!(fixture.storage.contents(&part_destination()).is_some());

        *fixture.storage.fail_writes.lock().expect("lock") = false;
        fixture.http.succeed();
        fixture
            .service
            .apply(&RetryDownload { id })
            .await
            .expect("retry");
        fixture.service.wait_for_idle().await;

        let view = fixture.service.download(id).expect("download");
        assert_eq!(view.state, DownloadState::Completed);
        assert_eq!(view.file_path(), destination());
        assert_eq!(
            fixture.storage.contents(&destination()),
            Some(b"hello".to_vec())
        );
        assert!(fixture.storage.contents(&part_destination()).is_none());
    }

    #[tokio::test]
    async fn retry_resets_progress_to_the_saved_segment_checkpoint() {
        let (signal, mut first_chunk) = mpsc::unbounded_channel();
        let gate = Arc::new(Semaphore::new(0));
        let fixture = fixture(
            MemoryHttp::new(vec![b"hello".to_vec()]).gated(signal, Arc::clone(&gate)),
            1,
        );
        fixture
            .service
            .apply(&enqueue("https://example.test/first.bin"))
            .await
            .expect("first");
        first_chunk.recv().await.expect("first chunk");
        let mut hold = EnqueueDownload::new("https://example.test/second.bin");
        hold.mode = EnqueueMode::Hold;
        fixture.service.apply(&hold).await.expect("second");
        let id = fixture
            .service
            .downloads()
            .into_iter()
            .find(|view| view.filename == "second.bin")
            .expect("second view")
            .id;
        {
            let mut queue = fixture.service.shared.queue.lock().expect("lock");
            let download = queue.get_mut(id).expect("download");
            download.state = DownloadState::Failed;
            download.last_error = Some("errors.download.transfer".to_owned());
            download
                .progress
                .record(5, Some(5), time::Duration::ZERO, 0)
                .expect("progress");
        }
        fixture
            .segments
            .save(
                id,
                &[Segment {
                    index: 0,
                    range: ByteRange::new(0, 5),
                    offset: 2,
                    status: SegmentStatus::Running,
                }],
            )
            .expect("save segments");

        fixture
            .service
            .apply(&RetryDownload { id })
            .await
            .expect("retry");

        let view = fixture.service.download(id).expect("download");
        assert_eq!(view.state, DownloadState::Queued);
        assert_eq!(view.downloaded, 2);
        gate.add_permits(4);
        fixture.service.wait_for_idle().await;
    }

    #[tokio::test]
    async fn retry_uses_the_partial_length_without_segment_state() {
        let (signal, mut first_chunk) = mpsc::unbounded_channel();
        let gate = Arc::new(Semaphore::new(0));
        let fixture = fixture(
            MemoryHttp::new(vec![b"hello".to_vec()])
                .ranges(true)
                .gated(signal, Arc::clone(&gate)),
            1,
        );
        fixture
            .service
            .apply(&enqueue("https://example.test/first.bin"))
            .await
            .expect("first");
        first_chunk.recv().await.expect("first chunk");
        let mut hold = EnqueueDownload::new("https://example.test/second.bin");
        hold.mode = EnqueueMode::Hold;
        fixture.service.apply(&hold).await.expect("second");
        let id = fixture
            .service
            .downloads()
            .into_iter()
            .find(|view| view.filename == "second.bin")
            .expect("second view")
            .id;
        {
            let mut queue = fixture.service.shared.queue.lock().expect("lock");
            let download = queue.get_mut(id).expect("download");
            download.state = DownloadState::Failed;
            download.supports_ranges = true;
            download.last_error = Some("errors.download.transfer".to_owned());
            download
                .progress
                .record(5, Some(5), time::Duration::ZERO, 0)
                .expect("progress");
        }
        fixture
            .storage
            .write_at(
                &PathBuf::from("downloads").join("second.bin.part"),
                0,
                b"he",
            )
            .expect("partial");

        fixture
            .service
            .apply(&RetryDownload { id })
            .await
            .expect("retry");

        let view = fixture.service.download(id).expect("download");
        assert_eq!(view.state, DownloadState::Queued);
        assert_eq!(view.downloaded, 2);
        gate.add_permits(4);
        fixture.service.wait_for_idle().await;
    }

    #[tokio::test]
    async fn segmented_download_writes_only_the_part_until_completion() {
        let size = 4 * crate::features::downloads::model::segment::MIN_SEGMENT_SIZE;
        let data: Vec<u8> = (0..size).map(|index| (index % 251) as u8).collect();
        let fixture =
            fixture_with_segment_count(MemoryHttp::new(vec![data.clone()]).ranges(true), 1, 4);

        fixture
            .service
            .apply(&enqueue("https://example.test/segment.bin"))
            .await
            .expect("enqueue");
        fixture.service.wait_for_idle().await;

        let view = fixture.service.downloads()[0].clone();
        assert_eq!(view.state, DownloadState::Completed);
        assert_eq!(view.file_path(), PathBuf::from("downloads/segment.bin"));
        assert_eq!(
            fixture
                .storage
                .contents(&PathBuf::from("downloads/segment.bin")),
            Some(data)
        );
        assert!(fixture
            .storage
            .contents(&PathBuf::from("downloads/segment.bin.part"))
            .is_none());
    }

    #[tokio::test]
    async fn rate_limited_segmented_download_reduces_limit_and_completes() {
        let size = 2 * crate::features::downloads::model::segment::MIN_SEGMENT_SIZE;
        let data: Vec<u8> = (0..size).map(|index| (index % 251) as u8).collect();
        let http = MemoryHttp::new(vec![data.clone()]).ranges(true);
        http.rate_limit_once();
        let fixture = fixture_with_segment_count(http, 1, 2);

        fixture
            .service
            .apply(&enqueue("https://example.test/segment.bin"))
            .await
            .expect("enqueue");
        fixture.service.wait_for_idle().await;

        let view = fixture.service.downloads()[0].clone();
        assert_eq!(view.state, DownloadState::Completed);
        assert_eq!(
            fixture
                .storage
                .contents(&PathBuf::from("downloads/segment.bin")),
            Some(data)
        );
    }

    #[tokio::test]
    async fn prepare_starts_at_maximum_segment_count() {
        let fixture =
            fixture_with_segment_count(MemoryHttp::new(vec![b"hello".to_vec()]).ranges(true), 1, 4);
        let mut command = enqueue("https://example.test/file.bin");
        command.mode = EnqueueMode::Hold;
        fixture.service.apply(&command).await.expect("enqueue");
        let id = fixture.service.downloads()[0].id;
        {
            let mut queue = fixture.service.shared.queue.lock().expect("lock");
            let download = queue.get_mut(id).expect("download");
            download.state = DownloadState::Running;
        }

        let (_, request, _) = fixture
            .service
            .shared
            .prepare(id)
            .expect("prepared with maximum limit");

        assert_eq!(request.segment_count, 4);
        assert_eq!(request.concurrency.current(), 4);
    }

    #[tokio::test]
    async fn dispatcher_routes_registered_commands_to_use_cases() {
        let fixture = fixture(MemoryHttp::new(vec![b"hello".to_vec()]), 1);
        let dispatcher = Dispatcher::new(Arc::clone(&fixture.events));
        register_handlers(&dispatcher, fixture.service.clone());

        dispatcher
            .dispatch(&enqueue("https://example.test/file.bin"))
            .await
            .expect("dispatch");

        fixture.service.wait_for_idle().await;
        let downloads = fixture.service.downloads();
        assert_eq!(downloads.len(), 1);
        assert_eq!(downloads[0].state, DownloadState::Completed);
    }

    #[tokio::test]
    async fn enqueue_returns_before_the_transfer_finishes() {
        let (signal, _first_chunk) = mpsc::unbounded_channel();
        let gate = Arc::new(Semaphore::new(0));
        let fixture = fixture(
            MemoryHttp::new(vec![b"hello".to_vec()]).gated(signal, Arc::clone(&gate)),
            1,
        );

        fixture
            .service
            .apply(&enqueue("https://example.test/file.bin"))
            .await
            .expect("enqueue");

        let view = &fixture.service.downloads()[0];
        assert_eq!(view.state, DownloadState::Running);

        gate.add_permits(1);
        fixture.service.wait_for_idle().await;
        assert_eq!(
            fixture.service.downloads()[0].state,
            DownloadState::Completed
        );
    }

    #[tokio::test]
    async fn concurrency_limit_keeps_extra_downloads_queued() {
        let (signal, mut first_chunk) = mpsc::unbounded_channel();
        let gate = Arc::new(Semaphore::new(0));
        let fixture = fixture(
            MemoryHttp::new(vec![b"hello".to_vec()]).gated(signal, Arc::clone(&gate)),
            1,
        );
        fixture
            .service
            .apply(&enqueue("https://example.test/file.bin"))
            .await
            .expect("first");
        first_chunk.recv().await.expect("first chunk");
        fixture
            .service
            .apply(&enqueue("https://example.test/second.bin"))
            .await
            .expect("second");

        let states: Vec<DownloadState> = fixture
            .service
            .downloads()
            .iter()
            .map(|view| view.state)
            .collect();
        assert_eq!(states, vec![DownloadState::Running, DownloadState::Queued]);

        gate.add_permits(1);
        fixture.service.wait_for_idle().await;

        assert!(
            fixture
                .service
                .downloads()
                .iter()
                .all(|view| view.state == DownloadState::Completed),
            "states: {:?}",
            fixture.service.downloads()
        );
    }

    #[tokio::test]
    async fn raising_concurrency_limit_starts_queued_downloads_immediately() {
        let (signal, mut first_chunk) = mpsc::unbounded_channel();
        let gate = Arc::new(Semaphore::new(0));
        let fixture = fixture(
            MemoryHttp::new(vec![b"hello".to_vec()]).gated(signal, Arc::clone(&gate)),
            1,
        );
        fixture
            .service
            .apply(&enqueue("https://example.test/file.bin"))
            .await
            .expect("first");
        first_chunk.recv().await.expect("first chunk");
        fixture
            .service
            .apply(&enqueue("https://example.test/second.bin"))
            .await
            .expect("second");

        let states: Vec<DownloadState> = fixture
            .service
            .downloads()
            .iter()
            .map(|view| view.state)
            .collect();
        assert_eq!(states, vec![DownloadState::Running, DownloadState::Queued]);

        fixture.service.set_max_concurrent(2);

        let states: Vec<DownloadState> = fixture
            .service
            .downloads()
            .iter()
            .map(|view| view.state)
            .collect();
        assert_eq!(states, vec![DownloadState::Running, DownloadState::Running]);

        gate.add_permits(2);
        fixture.service.wait_for_idle().await;
        assert!(
            fixture
                .service
                .downloads()
                .iter()
                .all(|view| view.state == DownloadState::Completed),
            "states: {:?}",
            fixture.service.downloads()
        );
    }

    #[tokio::test]
    async fn lowering_concurrency_limit_keeps_running_downloads_and_queues_new_ones() {
        let (signal, mut first_chunk) = mpsc::unbounded_channel();
        let gate = Arc::new(Semaphore::new(0));
        let fixture = fixture(
            MemoryHttp::new(vec![b"hello".to_vec()]).gated(signal, Arc::clone(&gate)),
            2,
        );
        fixture
            .service
            .apply(&enqueue("https://example.test/file.bin"))
            .await
            .expect("first");
        first_chunk.recv().await.expect("first chunk");
        fixture
            .service
            .apply(&enqueue("https://example.test/second.bin"))
            .await
            .expect("second");
        fixture
            .service
            .apply(&enqueue("https://example.test/third.bin"))
            .await
            .expect("third");

        let states: Vec<DownloadState> = fixture
            .service
            .downloads()
            .iter()
            .map(|view| view.state)
            .collect();
        assert_eq!(
            states,
            vec![
                DownloadState::Running,
                DownloadState::Running,
                DownloadState::Queued
            ]
        );

        fixture.service.set_max_concurrent(1);

        let states: Vec<DownloadState> = fixture
            .service
            .downloads()
            .iter()
            .map(|view| view.state)
            .collect();
        assert_eq!(
            states,
            vec![
                DownloadState::Running,
                DownloadState::Running,
                DownloadState::Queued
            ]
        );

        gate.add_permits(3);
        fixture.service.wait_for_idle().await;
        assert!(
            fixture
                .service
                .downloads()
                .iter()
                .all(|view| view.state == DownloadState::Completed),
            "states: {:?}",
            fixture.service.downloads()
        );
    }

    #[tokio::test]
    async fn segment_count_change_applies_only_to_new_downloads() {
        let (signal, mut first_chunk) = mpsc::unbounded_channel();
        let gate = Arc::new(Semaphore::new(0));
        let fixture = fixture_with_segment_count(
            MemoryHttp::new(vec![b"hello".to_vec()]).gated(signal, Arc::clone(&gate)),
            1,
            2,
        );
        fixture
            .service
            .apply(&enqueue("https://example.test/first.bin"))
            .await
            .expect("first");
        first_chunk.recv().await.expect("first chunk");
        let mut queued = enqueue("https://example.test/second.bin");
        queued.mode = EnqueueMode::Hold;
        fixture.service.apply(&queued).await.expect("second");

        fixture.service.set_segment_count(5);
        fixture
            .service
            .apply(&enqueue("https://example.test/third.bin"))
            .await
            .expect("third");
        fixture
            .service
            .apply(&enqueue("https://example.test/fourth.bin"))
            .await
            .expect("fourth");

        let downloads = fixture.service.downloads();
        assert_eq!(
            downloads.iter().map(|view| view.state).collect::<Vec<_>>(),
            vec![
                DownloadState::Running,
                DownloadState::Added,
                DownloadState::Queued,
                DownloadState::Queued
            ]
        );
        for (index, view) in downloads.iter().enumerate() {
            let expected = if index < 2 { 2 } else { 5 };
            let stored = fixture
                .state
                .queue
                .lock()
                .expect("lock")
                .as_ref()
                .expect("queue")
                .get(view.id)
                .expect("download")
                .segment_count;
            assert_eq!(stored, expected, "download {}", view.filename);
        }

        gate.add_permits(4);
        fixture.service.wait_for_idle().await;
    }

    #[tokio::test]
    async fn concurrent_limit_changes_never_start_a_download_twice() {
        let (signal, mut first_chunk) = mpsc::unbounded_channel();
        let gate = Arc::new(Semaphore::new(0));
        let fixture = fixture(
            MemoryHttp::new(vec![b"hello".to_vec()]).gated(signal, Arc::clone(&gate)),
            1,
        );
        for name in ["file.bin", "second.bin", "third.bin"] {
            fixture
                .service
                .apply(&enqueue(&format!("https://example.test/{name}")))
                .await
                .expect("enqueue");
        }
        first_chunk.recv().await.expect("first chunk");

        let first = fixture.service.clone();
        let second = fixture.service.clone();
        tokio::spawn(async move { first.set_max_concurrent(2) })
            .await
            .expect("first change");
        tokio::spawn(async move { second.set_max_concurrent(2) })
            .await
            .expect("second change");

        let running: Vec<DownloadId> = fixture
            .service
            .downloads()
            .iter()
            .filter(|view| view.state == DownloadState::Running)
            .map(|view| view.id)
            .collect();
        let unique: HashSet<DownloadId> = running.iter().copied().collect();
        assert_eq!(running.len(), 2);
        assert_eq!(unique.len(), running.len());

        gate.add_permits(3);
        fixture.service.wait_for_idle().await;
        assert!(
            fixture
                .service
                .downloads()
                .iter()
                .all(|view| view.state == DownloadState::Completed),
            "states: {:?}",
            fixture.service.downloads()
        );
    }

    #[tokio::test]
    async fn invalid_commands_return_typed_errors_without_state_change() {
        let fixture = fixture(MemoryHttp::new(vec![b"hello".to_vec()]), 1);
        fixture
            .service
            .apply(&enqueue("https://example.test/file.bin"))
            .await
            .expect("enqueue");
        fixture.service.wait_for_idle().await;
        let id = fixture.service.downloads()[0].id;

        let missing = fixture
            .service
            .apply(&PauseDownload {
                id: DownloadId::from_uuid(uuid::Uuid::from_u128(99)),
            })
            .await;
        let illegal = fixture.service.apply(&PauseDownload { id }).await;

        assert!(matches!(missing, Err(CommandError::Rejected { .. })));
        assert!(matches!(illegal, Err(CommandError::Rejected { .. })));
        assert_eq!(
            fixture.service.download(id).map(|view| view.state),
            Some(DownloadState::Completed)
        );
    }

    #[tokio::test]
    async fn per_download_bandwidth_limit_is_stored() {
        let fixture = fixture(MemoryHttp::new(vec![b"hello".to_vec()]), 1);
        fixture
            .service
            .apply(&enqueue("https://example.test/file.bin"))
            .await
            .expect("enqueue");
        fixture.service.wait_for_idle().await;
        let id = fixture.service.downloads()[0].id;

        fixture
            .service
            .apply(&SetDownloadBandwidthLimit {
                id,
                limit: Some(100),
            })
            .await
            .expect("limit");

        assert_eq!(
            fixture
                .service
                .download(id)
                .map(|view| view.bandwidth_limit),
            Some(Some(100))
        );
    }

    #[tokio::test]
    async fn zero_per_download_bandwidth_limit_is_rejected() {
        let fixture = fixture(MemoryHttp::new(vec![b"hello".to_vec()]), 1);
        fixture
            .service
            .apply(&enqueue("https://example.test/file.bin"))
            .await
            .expect("enqueue");
        fixture.service.wait_for_idle().await;
        let id = fixture.service.downloads()[0].id;

        let result = fixture
            .service
            .apply(&SetDownloadBandwidthLimit { id, limit: Some(0) })
            .await;

        assert!(matches!(result, Err(CommandError::Rejected { .. })));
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

    #[tokio::test]
    async fn restored_stale_progress_resumes_from_partial_file_length() {
        let fixture = fixture(MemoryHttp::new(vec![b"hello".to_vec()]), 1);
        let id = DownloadId::from_uuid(uuid::Uuid::from_u128(9));
        let mut download = Download::new(
            id,
            Url::parse("https://example.test/file.bin").expect("url"),
            destination(),
            "file.bin".to_owned(),
            1,
            OffsetDateTime::from_unix_timestamp(900).expect("time"),
        );
        download.state = DownloadState::Running;
        download
            .progress
            .record(0, Some(5), time::Duration::ZERO, 0)
            .expect("progress");
        let mut queue = Queue::new();
        queue.add(download);
        *fixture.state.queue.lock().expect("lock") = Some(queue);
        fixture
            .storage
            .files
            .lock()
            .expect("lock")
            .insert(part_destination(), b"hel".to_vec());

        fixture.service.restore().expect("restore");
        fixture
            .service
            .apply(&ResumeDownload { id })
            .await
            .expect("resume");
        fixture.service.wait_for_idle().await;

        assert_eq!(
            fixture.http.requests.lock().expect("lock").last().cloned(),
            Some(Some(ByteRange::new(3, 5)))
        );
        assert_eq!(
            fixture.storage.contents(&destination()),
            Some(b"hello".to_vec())
        );
    }

    #[tokio::test]
    async fn restored_progress_ahead_of_partial_file_resumes_from_disk_length() {
        let fixture = fixture(MemoryHttp::new(vec![b"hello".to_vec()]), 1);
        let id = DownloadId::from_uuid(uuid::Uuid::from_u128(10));
        let mut download = Download::new(
            id,
            Url::parse("https://example.test/file.bin").expect("url"),
            destination(),
            "file.bin".to_owned(),
            1,
            OffsetDateTime::from_unix_timestamp(900).expect("time"),
        );
        download.state = DownloadState::Running;
        download
            .progress
            .record(4, Some(5), time::Duration::ZERO, 0)
            .expect("progress");
        let mut queue = Queue::new();
        queue.add(download);
        *fixture.state.queue.lock().expect("lock") = Some(queue);
        fixture
            .storage
            .files
            .lock()
            .expect("lock")
            .insert(part_destination(), b"h".to_vec());

        fixture.service.restore().expect("restore");
        fixture
            .service
            .apply(&ResumeDownload { id })
            .await
            .expect("resume");
        fixture.service.wait_for_idle().await;

        assert_eq!(
            fixture.http.requests.lock().expect("lock").last().cloned(),
            Some(Some(ByteRange::new(1, 5)))
        );
        assert_eq!(
            fixture.storage.contents(&destination()),
            Some(b"hello".to_vec())
        );
    }

    const RESTART_DATA: &[u8] = b"0123456789abcdef";

    fn restored_segmented_fixture(supports_ranges: bool) -> Fixture {
        let data = RESTART_DATA.to_vec();
        let fixture =
            fixture_with_segment_count(MemoryHttp::new(vec![data.clone()]).ranges(true), 1, 4);
        let id = DownloadId::from_uuid(uuid::Uuid::from_u128(7));
        let now = OffsetDateTime::from_unix_timestamp(900).expect("time");
        let mut download = Download::new(
            id,
            Url::parse("https://example.test/file.bin").expect("url"),
            destination(),
            "file.bin".to_owned(),
            4,
            now,
        );
        download.state = DownloadState::Running;
        download.supports_ranges = supports_ranges;
        let mut segments = Vec::new();
        let mut part = vec![0_u8; data.len()];
        for (index, offset) in [2_u64, 4, 0, 3].into_iter().enumerate() {
            let start = u64::try_from(index).expect("fits") * 4;
            let range = ByteRange::new(start, start + 4);
            let status = if offset == range.len() {
                SegmentStatus::Complete
            } else if offset == 0 {
                SegmentStatus::Pending
            } else {
                SegmentStatus::Running
            };
            let start = usize::try_from(start).expect("fits");
            let offset = usize::try_from(offset).expect("fits");
            part[start..start + offset].copy_from_slice(&data[start..start + offset]);
            segments.push(Segment {
                index: u32::try_from(index).expect("fits"),
                range,
                offset: u64::try_from(offset).expect("fits"),
                status,
            });
        }
        let saved: u64 = segments.iter().map(|segment| segment.offset).sum();
        download.progress = Progress::new(Some(16));
        download
            .progress
            .record(saved, Some(16), time::Duration::ZERO, 0)
            .expect("progress");
        let mut queue = Queue::new();
        queue.add(download);
        *fixture.state.queue.lock().expect("lock") = Some(queue);
        fixture
            .segments
            .stored
            .lock()
            .expect("lock")
            .insert(id, segments);
        fixture
            .storage
            .files
            .lock()
            .expect("lock")
            .insert(part_destination(), part);

        let report = fixture.service.restore().expect("restore");

        assert_eq!(report.restored, 1);
        assert_eq!(fixture.service.downloads()[0].state, DownloadState::Paused);
        fixture
    }

    async fn assert_restarted_segmented_download_resumes(supports_ranges: bool) {
        let fixture = restored_segmented_fixture(supports_ranges);
        let id = fixture.service.downloads()[0].id;

        fixture
            .service
            .apply(&ResumeDownload { id })
            .await
            .expect("resume");
        fixture.service.wait_for_idle().await;

        let view = &fixture.service.downloads()[0];
        assert_eq!(view.state, DownloadState::Completed);
        assert_eq!(view.downloaded, 16);
        assert_eq!(
            fixture.storage.contents(&destination()),
            Some(RESTART_DATA.to_vec())
        );
        assert!(fixture.segments.saves.load(Ordering::SeqCst) > 0);
        let mut ranges: Vec<ByteRange> = fixture
            .http
            .requests
            .lock()
            .expect("lock")
            .iter()
            .map(|range| range.expect("range"))
            .collect();
        ranges.sort_by_key(|range| range.start);
        assert_eq!(
            ranges,
            vec![
                ByteRange::new(2, 4),
                ByteRange::new(8, 12),
                ByteRange::new(15, 16)
            ]
        );
    }

    #[tokio::test]
    async fn restart_resumes_segmented_download_with_range_support() {
        assert_restarted_segmented_download_resumes(true).await;
    }

    #[tokio::test]
    async fn restart_resumes_legacy_segmented_download_without_range_support() {
        assert_restarted_segmented_download_resumes(false).await;
    }

    #[tokio::test]
    async fn prepare_resumes_segmented_progress_from_saved_segment_offsets() {
        let fixture = restored_segmented_fixture(true);
        let id = fixture.service.downloads()[0].id;
        {
            let mut queue = fixture.service.shared.queue.lock().expect("lock");
            queue.get_mut(id).expect("download").state = DownloadState::Running;
        }

        let (_run, request, _cancel) = fixture.service.shared.prepare(id).expect("prepare");

        assert_eq!(request.resume_from, 9);
        assert_eq!(
            fixture.service.download(id).expect("download").downloaded,
            9
        );
    }
}
