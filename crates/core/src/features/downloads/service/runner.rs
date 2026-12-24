//! Shared service state and background transfer lifecycle.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use tokio::sync::oneshot;

use crate::clock::Clock;
use crate::dispatch::{Event, EventBus};
use crate::features::downloads::bandwidth::BandwidthGovernor;
use crate::features::downloads::error::DownloadError;
use crate::features::downloads::events::{
    DownloadCompleted, DownloadFailed, DownloadPaused, DownloadStarted, QueueChanged,
};
use crate::features::downloads::model::download::Download;
use crate::features::downloads::model::progress::Progress;
use crate::features::downloads::model::queue::Queue;
use crate::features::downloads::model::segment::split;
use crate::features::downloads::model::state::DownloadState;
use crate::features::downloads::ports::{DownloadStatePersistence, FileProbe, SegmentPersistence};
use crate::features::downloads::scheduler::Scheduler;
use crate::features::downloads::segment_store::{resume_plan, SegmentLoad};
use crate::features::downloads::service::DownloadView;
use crate::features::downloads::transfer::{
    ProgressListener, ProgressUpdate, SharedConcurrency, TransferEngine, TransferError,
    TransferOutcome, TransferRequest,
};
use crate::features::video_downloads::{VideoEngine, VideoError, VideoProgress, VideoRequest};
use crate::ids::{DownloadId, IdSource};
use crate::logging::{format_error_chain, redact_url};
use crate::ports::fs::{StorageError, StoragePort};
use crate::ports::net::{HttpError, HttpPort};

pub(super) type VideoFuture<'a, T> =
    std::pin::Pin<Box<dyn std::future::Future<Output = Result<T, VideoError>> + Send + 'a>>;

pub(super) trait VideoTransfer: Send + Sync {
    fn transfer<'a>(
        &'a self,
        request: &'a VideoRequest,
        cancel: &'a Arc<AtomicBool>,
        progress: &'a (dyn Fn(VideoProgress) + Send + Sync),
    ) -> VideoFuture<'a, u64>;

    fn remove_staging(&self, id: DownloadId) -> VideoFuture<'_, ()>;
}

impl VideoTransfer for VideoEngine {
    fn transfer<'a>(
        &'a self,
        request: &'a VideoRequest,
        cancel: &'a Arc<AtomicBool>,
        progress: &'a (dyn Fn(VideoProgress) + Send + Sync),
    ) -> VideoFuture<'a, u64> {
        Box::pin(VideoEngine::transfer(self, request, cancel, progress))
    }

    fn remove_staging(&self, id: DownloadId) -> VideoFuture<'_, ()> {
        Box::pin(VideoEngine::remove_staging(self, id))
    }
}

pub(super) struct Shared {
    pub(super) queue: Mutex<Queue>,
    // Access under the queue lock to keep limit changes ordered with admission.
    pub(super) max_concurrent: AtomicU32,
    pub(super) state: Arc<dyn DownloadStatePersistence>,
    pub(super) segments: Arc<dyn SegmentPersistence>,
    pub(super) engine: TransferEngine,
    pub(super) video: Arc<VideoEngine>,
    pub(super) video_transfer: Arc<dyn VideoTransfer>,
    pub(super) http: Arc<dyn HttpPort>,
    pub(super) storage: Arc<dyn StoragePort>,
    pub(super) probe: Arc<dyn FileProbe>,
    pub(super) ids: Arc<dyn IdSource>,
    pub(super) clock: Arc<dyn Clock>,
    pub(super) events: Arc<EventBus>,
    pub(super) directory: PathBuf,
    pub(super) segment_count: AtomicU32,
    pub(super) bandwidth: Arc<BandwidthGovernor>,
    pub(super) activities: Mutex<HashMap<DownloadId, Arc<SharedConcurrency>>>,
    pub(super) finalizing: Mutex<HashSet<DownloadId>>,
    pub(super) cancels: Mutex<HashMap<DownloadId, CancelHandle>>,
    pub(super) removing_video: Mutex<HashSet<DownloadId>>,
    pub(super) next_run: AtomicU64,
    pub(super) shutting_down: AtomicBool,
    pub(super) tasks: Mutex<Vec<tokio::task::JoinHandle<()>>>,
    pub(super) enqueue_gate: tokio::sync::Mutex<()>,
}

/// Identity of one transfer execution for a download.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct RunId(pub(super) u64);

/// Controls cancellation and observes completion of one transfer execution.
pub(super) struct CancelHandle {
    pub(super) run: RunId,
    pub(super) cancel: Arc<AtomicBool>,
    pub(super) finished: oneshot::Receiver<()>,
}

/// Transfer parameters registered with the service before work starts.
pub(super) struct PreparedRun {
    run: RunId,
    request: RunRequest,
    cancel: Arc<AtomicBool>,
    completion: oneshot::Sender<()>,
}

enum RunRequest {
    File(TransferRequest),
    Video(VideoRequest, time::Duration),
}

#[cfg(test)]
impl PreparedRun {
    pub(super) fn file_request(&self) -> Option<&TransferRequest> {
        match &self.request {
            RunRequest::File(request) => Some(request),
            RunRequest::Video(..) => None,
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

    fn on_full_response(
        &self,
        id: DownloadId,
        representation: Option<crate::ports::net::Representation>,
        total: Option<u64>,
    ) -> Result<(), TransferError> {
        let persistence_error = |error: DownloadError| StorageError::Io(error.to_string());
        let mut queue = self
            .shared
            .queue
            .lock()
            .map_err(|_| StorageError::Io("queue lock poisoned".to_owned()))?;
        if !self.shared.is_current_run(id, self.run) {
            return Err(TransferError::Cancelled);
        }
        let download = queue.get_mut(id).ok_or(TransferError::Cancelled)?;
        self.shared.segments.delete(id).map_err(persistence_error)?;
        let elapsed = download.progress.elapsed();
        download.representation = representation;
        download.progress = Progress::new(total);
        let _ = download.progress.reset(0, total, elapsed, 0);
        // A new validator must never be written beside old partial data.
        self.shared.save_queue(&queue).map_err(persistence_error)?;
        Ok(())
    }
}

impl Shared {
    pub(super) fn publish(&self, event: Arc<dyn Event>) {
        self.events.publish(event);
    }

    pub(super) fn view(&self, download: &Download) -> DownloadView {
        let mut view = DownloadView::from(download);
        if let Ok(activities) = self.activities.lock() {
            if let Some(activity) = activities.get(&download.id) {
                view.segments_running = activity.running();
                view.segments_max = activity.configured();
            }
        }
        view.finalizing = download.state == DownloadState::Running
            && self
                .finalizing
                .lock()
                .is_ok_and(|active| active.contains(&download.id));
        view
    }

    pub(super) fn forget_activity(&self, id: DownloadId) {
        if let Ok(mut activities) = self.activities.lock() {
            activities.remove(&id);
        }
        if let Ok(mut active) = self.finalizing.lock() {
            active.remove(&id);
        }
    }

    pub(super) async fn remove_video_staging(&self, id: DownloadId) {
        if let Err(error) = self.video_transfer.remove_staging(id).await {
            tracing::warn!(id = %id, %error, "video staging could not be removed");
        }
    }

    pub(super) fn record_progress(&self, run: RunId, update: ProgressUpdate) {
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

    pub(super) fn publish_queue_changed(&self) {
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

    pub(super) fn save_queue(&self, queue: &Queue) -> Result<(), DownloadError> {
        self.state.save(queue)
    }

    pub(super) fn running_count(&self) -> usize {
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

    pub(super) fn request_cancel(&self, id: DownloadId) {
        if let Ok(cancels) = self.cancels.lock() {
            if let Some(handle) = cancels.get(&id) {
                handle.cancel.store(true, Ordering::Relaxed);
            }
        }
    }

    pub(super) fn forget_cancel(&self, id: DownloadId) {
        if let Ok(mut cancels) = self.cancels.lock() {
            cancels.remove(&id);
        }
    }

    pub(super) fn forget_run(&self, id: DownloadId, run: RunId) {
        if let Ok(mut cancels) = self.cancels.lock() {
            if cancels.get(&id).is_some_and(|handle| handle.run == run) {
                cancels.remove(&id);
            }
        }
    }

    pub(super) fn is_current_run(&self, id: DownloadId, run: RunId) -> bool {
        self.cancels
            .lock()
            .map(|cancels| cancels.get(&id).is_some_and(|handle| handle.run == run))
            .unwrap_or(false)
    }

    pub(super) fn prepare(&self, id: DownloadId) -> Option<PreparedRun> {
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
        let concurrency = Arc::new(SharedConcurrency::new(download.segment_count.max(1)));
        let request = match download.video.clone() {
            Some(source) => RunRequest::Video(
                VideoRequest {
                    id,
                    source,
                    url: download.source_url.clone(),
                    output: download.part_path(),
                    parallelism: download.segment_count,
                },
                download.progress.elapsed(),
            ),
            None => RunRequest::File(self.prepare_file(download, concurrency.clone())),
        };
        let run = RunId(self.next_run.fetch_add(1, Ordering::Relaxed) + 1);
        let cancel = Arc::new(AtomicBool::new(cancel_flag));
        let (completion, finished) = oneshot::channel();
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
                finished,
            },
        );
        drop(cancels);
        if let Ok(mut activities) = self.activities.lock() {
            activities.insert(id, concurrency);
        } else {
            tracing::warn!(id = %id, "segment activity could not be recorded");
        }
        Some(PreparedRun {
            run,
            request,
            cancel,
            completion,
        })
    }

    fn prepare_file(
        &self,
        download: &mut Download,
        concurrency: Arc<SharedConcurrency>,
    ) -> TransferRequest {
        let id = download.id;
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
        let can_resume = download.supports_ranges || download.representation.is_some();
        let saved_segments = if plan.restart_all || !can_resume {
            Vec::new()
        } else {
            plan.segments
        };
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
                Some(total) if can_resume && file_len < total => file_len,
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
        TransferRequest {
            id,
            url: download.source_url.clone(),
            destination: part,
            total,
            resume_from,
            segment_count: download.segment_count,
            supports_ranges: download.supports_ranges,
            representation: download.representation.clone(),
            saved_segments,
            elapsed_base: elapsed,
            concurrency,
        }
    }

    pub(super) fn finish(
        self: &Arc<Self>,
        id: DownloadId,
        run: RunId,
        result: Result<TransferOutcome, TransferError>,
    ) -> bool {
        let now = self.clock.now();
        let mut events: Vec<Arc<dyn Event>> = Vec::new();
        let mut delete_segments = false;
        {
            let Ok(mut queue) = self.queue.lock() else {
                tracing::warn!(
                    id = %id,
                    "final download result could not be recorded because the queue lock is poisoned"
                );
                return false;
            };
            if queue.get(id).is_none() {
                tracing::debug!(id = %id, "final result arrived for a removed download");
                return false;
            }
            if !self.is_current_run(id, run) {
                tracing::debug!(
                    id = %id,
                    "final result from a previous transfer run was ignored"
                );
                return false;
            }
            let Some(download) = queue.get_mut(id) else {
                return false;
            };
            match result {
                Ok(outcome) => {
                    let total = outcome.total.or_else(|| download.progress.total());
                    if download.video.is_none() {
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
                            if download.video.is_some() {
                                let elapsed = download.progress.elapsed();
                                let total_parts = download.progress.total_parts();
                                download.progress = Progress::new(total);
                                let _ =
                                    download
                                        .progress
                                        .record(outcome.downloaded, total, elapsed, 0);
                                download.progress.set_parts(total_parts, total_parts);
                            }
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
            self.forget_activity(id);
        }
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
        delete_segments
    }
}

pub(super) fn start_ready(shared: &Arc<Shared>) {
    if shared.shutting_down.load(Ordering::SeqCst) {
        return;
    }
    let now = shared.clock.now();
    let mut starts = Vec::new();
    {
        let Ok(mut queue) = shared.queue.lock() else {
            tracing::warn!("queued downloads could not start because the queue lock is poisoned");
            return;
        };
        let cancelled_video = shared.cancels.lock().map_or(0, |runs| {
            queue
                .ordered()
                .iter()
                .filter(|download| {
                    download.video.is_some()
                        && download.state == DownloadState::Cancelled
                        && runs.contains_key(&download.id)
                })
                .count() as u32
        });
        let limit = shared
            .max_concurrent
            .load(Ordering::Relaxed)
            .saturating_sub(cancelled_video)
            .saturating_sub(
                shared
                    .removing_video
                    .lock()
                    .map_or(0, |runs| runs.len() as u32),
            );
        if limit == 0 {
            return;
        }
        let scheduler = Scheduler::new(limit);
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
    let Some(PreparedRun {
        run,
        request,
        cancel,
        completion,
    }) = shared.prepare(id)
    else {
        // A cancelled admission can free its slot without reaching finish.
        start_ready(&shared);
        return;
    };
    let progress = QueueProgress {
        shared: Arc::clone(&shared),
        run,
    };
    let (output, video) = match &request {
        RunRequest::File(request) => (&request.destination, false),
        RunRequest::Video(request, _) => (&request.output, true),
    };
    let result = if cancel.load(Ordering::Relaxed) {
        Err(TransferError::Cancelled)
    } else if let Err(error) = shared.storage.check_publication(output) {
        Err(error.into())
    } else {
        match request {
            RunRequest::File(request) => run_file(&progress, request, cancel).await,
            RunRequest::Video(request, elapsed) => {
                run_video(&progress, &request, elapsed, &cancel).await
            }
        }
    };
    if shared.finish(id, run, result) && video {
        shared.remove_video_staging(id).await;
    }
    if video
        && shared
            .removing_video
            .lock()
            .is_ok_and(|mut runs| runs.remove(&id))
    {
        start_ready(&shared);
    }
    // Removal can delete the checkpoint once the transfer has stopped writing it.
    let _ = completion.send(());
}

async fn run_file(
    progress: &QueueProgress,
    mut request: TransferRequest,
    cancel: Arc<AtomicBool>,
) -> Result<TransferOutcome, TransferError> {
    let shared = &progress.shared;
    let result = shared
        .engine
        .transfer_with_progress(&request, Arc::clone(&cancel), Some(progress))
        .await;
    if !matches!(
        result,
        Err(TransferError::Http(HttpError::Status(412 | 416)))
    ) || (request.representation.is_none() && !request.supports_ranges)
    {
        return result;
    }
    if cancel.load(Ordering::Relaxed) {
        return Err(TransferError::Cancelled);
    }
    request.representation = None;
    request.supports_ranges = false;
    shared
        .engine
        .transfer_with_progress(&request, cancel, Some(progress))
        .await
}

async fn run_video(
    progress: &QueueProgress,
    request: &VideoRequest,
    elapsed: time::Duration,
    cancel: &Arc<AtomicBool>,
) -> Result<TransferOutcome, TransferError> {
    let update = |value| progress.video_update(request.id, elapsed, value);
    let downloaded = progress
        .shared
        .video_transfer
        .transfer(request, cancel, &update)
        .await
        .map_err(video_transfer_error)?;
    Ok(TransferOutcome {
        downloaded,
        total: Some(downloaded),
    })
}

fn video_transfer_error(error: VideoError) -> TransferError {
    if matches!(error, VideoError::Cancelled) {
        return TransferError::Cancelled;
    }
    TransferError::Video {
        message_key: error.message_key(),
        diagnostic: format_error_chain(&error),
    }
}

impl QueueProgress {
    fn video_update(&self, id: DownloadId, elapsed: time::Duration, value: VideoProgress) {
        let Ok(mut queue) = self.shared.queue.lock() else {
            return;
        };
        if !self.shared.is_current_run(id, self.run) {
            return;
        }
        let Some(download) = queue.get_mut(id) else {
            return;
        };
        if let Ok(activities) = self.shared.activities.lock() {
            if let Some(activity) = activities.get(&id) {
                activity.set_running(value.active);
            }
        }
        if value.finalizing {
            if let Ok(mut active) = self.shared.finalizing.lock() {
                active.insert(id);
            }
        }
        let elapsed =
            elapsed + time::Duration::try_from(value.elapsed).unwrap_or(time::Duration::ZERO);
        let recorded = if value.restored {
            download
                .progress
                .reset_estimated(value.downloaded, value.total, elapsed, value.speed)
        } else {
            download
                .progress
                .record_estimated(value.downloaded, value.total, elapsed, value.speed)
        };
        if let Err(error) = recorded {
            tracing::warn!(%id, %error, "video progress could not be recorded");
        } else {
            download
                .progress
                .set_parts(value.completed_parts, value.total_parts);
        }
        download.updated_at = self.shared.clock.now();
    }
}

pub(super) fn checkpoint_bytes(shared: &Shared, download: &Download) -> u64 {
    if download.video.is_some() {
        return download.progress.downloaded();
    }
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

pub(super) fn counts_of(queue: &Queue) -> (usize, usize) {
    (
        queue.count_in_state(DownloadState::Queued),
        queue.count_in_state(DownloadState::Running) + queue.count_in_state(DownloadState::Pausing),
    )
}

fn transfer_error_key(error: &TransferError) -> &'static str {
    match error {
        TransferError::Storage(_) => "errors.download.storage",
        TransferError::Cancelled => "errors.download.cancelled",
        TransferError::Http(HttpError::UnexpectedHtml) => "errors.download.unexpected_html",
        TransferError::Http(_) => "errors.download.transfer",
        TransferError::Video { message_key, .. } => message_key,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use tokio::sync::{mpsc, Semaphore};

    use super::*;
    use crate::features::downloads::commands::{
        CancelDownload, EnqueueMode, PauseDownload, SetDownloadBandwidthLimit,
    };
    use crate::features::downloads::model::filename::part_path;
    use crate::features::downloads::service::test_support::*;
    use crate::ports::net::HttpError;

    #[test]
    fn video_failure_keeps_the_http_cause_and_ui_key() {
        let error = video_transfer_error(VideoError::Http {
            resource: "video segment",
            endpoint: "https://example.test/segment.m4s".to_owned(),
            source: HttpError::Status(403),
        });

        assert_eq!(transfer_error_key(&error), "errors.download.transfer");
        assert_eq!(
            format_error_chain(&error),
            "video transfer failed: could not read video segment at https://example.test/segment.m4s: unexpected status: 403"
        );
    }

    #[tokio::test]
    async fn video_completion_publishes_the_partial() {
        let fixture = video_fixture();
        let destination = PathBuf::from("downloads").join("watch.mp4");

        fixture
            .service
            .apply(&enqueue_video())
            .await
            .expect("enqueue");
        fixture.service.wait_for_idle().await;

        assert_eq!(
            fixture.service.downloads()[0].state,
            DownloadState::Completed
        );
        assert_eq!(
            fixture.storage.contents(&destination).as_deref(),
            Some(VIDEO_BYTES)
        );
        assert!(fixture.storage.contents(&part_path(&destination)).is_none());
    }

    #[tokio::test]
    async fn video_rename_failure_keeps_the_partial_and_existing_destination() {
        let fixture = video_fixture();
        let destination = PathBuf::from("downloads").join("watch.mp4");
        fixture
            .storage
            .write_at(&destination, 0, b"existing")
            .expect("write destination");

        fixture
            .service
            .apply(&enqueue_video())
            .await
            .expect("enqueue");
        fixture.service.wait_for_idle().await;

        let view = &fixture.service.downloads()[0];
        assert_eq!(view.state, DownloadState::Failed);
        assert_eq!(view.last_error.as_deref(), Some("errors.download.storage"));
        assert_eq!(
            fixture.storage.contents(&destination).as_deref(),
            Some(b"existing".as_slice())
        );
        assert_eq!(
            fixture
                .storage
                .contents(&part_path(&destination))
                .as_deref(),
            Some(VIDEO_BYTES)
        );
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

        let prepared = fixture
            .service
            .shared
            .prepare(id)
            .expect("prepared while pausing");

        assert_eq!(
            fixture.service.download(id).map(|view| view.state),
            Some(DownloadState::Pausing)
        );
        assert!(prepared.cancel.load(Ordering::Relaxed));
    }

    #[tokio::test]
    async fn cancelling_before_prepare_starts_the_next_download() {
        let fixture = fixture(MemoryHttp::new(vec![b"hello".to_vec()]), 1);
        for name in ["first.bin", "second.bin"] {
            fixture
                .service
                .apply(&enqueue(&format!("https://example.test/{name}")))
                .await
                .expect("enqueue");
        }
        let downloads = fixture.service.downloads();
        assert_eq!(downloads[0].state, DownloadState::Running);
        assert_eq!(downloads[1].state, DownloadState::Queued);
        assert!(fixture
            .service
            .shared
            .cancels
            .lock()
            .expect("lock")
            .is_empty());

        fixture
            .service
            .apply(&CancelDownload {
                id: downloads[0].id,
            })
            .await
            .expect("cancel before preparation");
        fixture.service.wait_for_idle().await;

        assert_eq!(
            fixture
                .service
                .download(downloads[1].id)
                .expect("second")
                .state,
            DownloadState::Completed
        );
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
    async fn unsupported_publication_fails_before_requesting_the_body() {
        let fixture = fixture(MemoryHttp::new(vec![b"hello".to_vec()]), 1);
        *fixture.storage.fail_publication_check.lock().expect("lock") = true;

        fixture
            .service
            .apply(&enqueue("https://example.test/file.bin"))
            .await
            .expect("enqueue");
        fixture.service.wait_for_idle().await;

        let view = &fixture.service.downloads()[0];
        assert_eq!(view.state, DownloadState::Failed);
        assert_eq!(view.last_error.as_deref(), Some("errors.download.storage"));
        assert!(fixture.http.requests.lock().expect("lock").is_empty());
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

        let prepared = fixture
            .service
            .shared
            .prepare(id)
            .expect("prepared with maximum limit");

        let request = prepared.file_request().expect("direct-file request");
        assert_eq!(request.segment_count, 4);
        assert_eq!(request.concurrency.current(), 4);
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
    async fn pending_admission_uses_the_lowered_concurrency_limit() {
        struct GatedClock {
            waiting: mpsc::UnboundedSender<()>,
            resume: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
        }

        impl Clock for GatedClock {
            fn now(&self) -> time::OffsetDateTime {
                let resume = self.resume.lock().expect("clock lock").take();
                if let Some(resume) = resume {
                    self.waiting.send(()).expect("signal pending admission");
                    resume.recv().expect("resume pending admission");
                }
                time::OffsetDateTime::UNIX_EPOCH
            }
        }

        let mut fixture = fixture(MemoryHttp::new(vec![b"hello".to_vec()]), 2);
        for name in ["first.bin", "second.bin"] {
            let mut command = enqueue(&format!("https://example.test/{name}"));
            command.mode = EnqueueMode::Hold;
            fixture.service.apply(&command).await.expect("enqueue");
        }
        let downloads = fixture.service.downloads();
        let queued_id = downloads[1].id;
        let shared = Arc::get_mut(&mut fixture.service.shared).expect("unshared service");
        let queue = shared.queue.get_mut().expect("queue");
        queue.get_mut(downloads[0].id).expect("first").state = DownloadState::Running;
        queue.get_mut(queued_id).expect("second").state = DownloadState::Queued;
        let (waiting, mut pending) = mpsc::unbounded_channel();
        let (resume, paused) = std::sync::mpsc::channel();
        shared.clock = Arc::new(GatedClock {
            waiting,
            resume: Mutex::new(Some(paused)),
        });

        let shared = Arc::clone(&fixture.service.shared);
        let admission = tokio::task::spawn_blocking(move || start_ready(&shared));
        tokio::time::timeout(std::time::Duration::from_secs(5), pending.recv())
            .await
            .expect("admission reached the clock")
            .expect("pending admission");
        fixture.service.set_max_concurrent(1);
        resume.send(()).expect("release admission");
        admission.await.expect("admission finished");

        assert_eq!(
            fixture.service.download(queued_id).expect("second").state,
            DownloadState::Queued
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
}
