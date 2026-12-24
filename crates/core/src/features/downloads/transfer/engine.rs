//! Transfer engine: mode selection, retries, progress and completion.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use time::OffsetDateTime;
use tokio::sync::mpsc::unbounded_channel;
use url::Url;

use crate::clock::Clock;
use crate::dispatch::EventBus;
use crate::features::downloads::error::DownloadError;
use crate::features::downloads::events::DownloadProgress;
use crate::features::downloads::model::segment::{split, Segment};
use crate::features::downloads::model::speed::{SpeedMeter, DEFAULT_SPEED_WINDOW};
use crate::features::downloads::transfer::{
    segmented, single_stream, Pacing, ProgressListener, ProgressUpdate, ResumeSource,
    SegmentCheckpoint, SharedConcurrency, TransferError,
};
use crate::ids::DownloadId;
use crate::logging::{format_error_chain, redact_url};
use crate::ports::fs::StoragePort;
use crate::ports::net::{HttpPort, Representation};

const DEFAULT_PROGRESS_INTERVAL: time::Duration = time::Duration::milliseconds(250);
const DEFAULT_CHECKPOINT_INTERVAL: Duration = Duration::from_secs(2);

/// Bounded retry policy with exponential backoff.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetryPolicy {
    /// Maximum number of attempts, including the first.
    pub max_attempts: u32,
    /// Backoff before the second attempt.
    pub initial_backoff: Duration,
    /// Upper bound for backoff.
    pub max_backoff: Duration,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            max_attempts: 3,
            initial_backoff: Duration::from_secs(1),
            max_backoff: Duration::from_secs(30),
        }
    }
}

impl RetryPolicy {
    /// Returns the backoff before attempt `attempt`, counting from one.
    #[must_use]
    pub fn backoff_for(&self, attempt: u32) -> Duration {
        let exponent = attempt.saturating_sub(2).min(16);
        self.initial_backoff
            .saturating_mul(1_u32 << exponent)
            .min(self.max_backoff)
    }
}

/// Everything the engine needs for one transfer attempt.
#[derive(Debug, Clone)]
pub struct TransferRequest {
    /// Download identifier.
    pub id: DownloadId,
    /// Source URL.
    pub url: Url,
    /// Active (incomplete) file. The final filename is installed only after
    /// the transfer completes.
    pub destination: PathBuf,
    /// Total size reported by the server.
    pub total: Option<u64>,
    /// Sequential resume offset for single-stream transfers.
    pub resume_from: u64,
    /// Target segment count.
    pub segment_count: u32,
    /// Whether the server advertises range support.
    pub supports_ranges: bool,
    /// Strong validator for all requests that can reuse existing bytes.
    pub representation: Option<Representation>,
    /// Saved segments for a segmented resume.
    pub saved_segments: Vec<Segment>,
    /// Active elapsed time accumulated before this transfer run.
    pub elapsed_base: time::Duration,
    /// Adaptive concurrency limit shared by all attempts of this transfer.
    pub concurrency: Arc<SharedConcurrency>,
}

/// Result of a successful transfer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TransferOutcome {
    /// Bytes present in the destination.
    pub downloaded: u64,
    /// Total size, when known.
    pub total: Option<u64>,
}

/// Runs transfers through the HTTP and storage ports.
pub struct TransferEngine {
    http: Arc<dyn HttpPort>,
    storage: Arc<dyn StoragePort>,
    events: Arc<EventBus>,
    clock: Arc<dyn Clock>,
    progress_interval: time::Duration,
    retry: RetryPolicy,
    checkpoint: Option<Arc<dyn SegmentCheckpoint>>,
    checkpoint_interval: Duration,
    resume: Option<Arc<dyn ResumeSource>>,
    pacing: Option<Arc<dyn Pacing>>,
    rate_limit_backoff: Duration,
    max_rate_limit_retries_at_min: u32,
}

impl std::fmt::Debug for TransferEngine {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("TransferEngine")
            .field("retry", &self.retry)
            .finish_non_exhaustive()
    }
}

impl TransferEngine {
    /// Creates an engine with default retry and progress settings.
    #[must_use]
    pub fn new(
        http: Arc<dyn HttpPort>,
        storage: Arc<dyn StoragePort>,
        events: Arc<EventBus>,
        clock: Arc<dyn Clock>,
    ) -> Self {
        Self {
            http,
            storage,
            events,
            clock,
            progress_interval: DEFAULT_PROGRESS_INTERVAL,
            retry: RetryPolicy::default(),
            checkpoint: None,
            checkpoint_interval: DEFAULT_CHECKPOINT_INTERVAL,
            resume: None,
            pacing: None,
            rate_limit_backoff: segmented::DEFAULT_RATE_LIMIT_BACKOFF,
            max_rate_limit_retries_at_min: segmented::DEFAULT_RATE_LIMIT_RETRIES_AT_MIN,
        }
    }

    /// Attaches a segment checkpoint sink used to persist resume state.
    #[must_use]
    pub fn with_checkpoint(mut self, checkpoint: Arc<dyn SegmentCheckpoint>) -> Self {
        self.checkpoint = Some(checkpoint);
        self
    }

    /// Attaches the source that refreshes the resume point between attempts.
    #[must_use]
    pub fn with_resume(mut self, resume: Arc<dyn ResumeSource>) -> Self {
        self.resume = Some(resume);
        self
    }

    /// Replaces the interval between periodic segment checkpoint saves.
    #[must_use]
    pub fn with_checkpoint_interval(mut self, interval: Duration) -> Self {
        self.checkpoint_interval = interval;
        self
    }

    /// Attaches the bandwidth pacer used before each chunk is written.
    #[must_use]
    pub fn with_pacing(mut self, pacing: Arc<dyn Pacing>) -> Self {
        self.pacing = Some(pacing);
        self
    }

    /// Replaces the retry policy.
    #[must_use]
    pub fn with_retry(mut self, retry: RetryPolicy) -> Self {
        self.retry = retry;
        self
    }

    /// Replaces the pause after a rate limit before retrying queued segments.
    #[must_use]
    pub fn with_rate_limit_backoff(mut self, backoff: Duration) -> Self {
        self.rate_limit_backoff = backoff;
        self
    }

    /// Replaces the retry bound once the concurrency limit reached one.
    #[must_use]
    pub fn with_rate_limit_retries_at_min(mut self, retries: u32) -> Self {
        self.max_rate_limit_retries_at_min = retries;
        self
    }

    /// Replaces the progress coalescing interval.
    #[must_use]
    pub fn with_progress_interval(mut self, interval: time::Duration) -> Self {
        self.progress_interval = interval;
        self
    }

    /// Transfers the download, retrying retryable failures.
    ///
    /// # Errors
    ///
    /// Returns [`TransferError`] when the transfer fails or is cancelled.
    pub async fn transfer(
        &self,
        request: &TransferRequest,
        cancel: Arc<AtomicBool>,
    ) -> Result<TransferOutcome, TransferError> {
        self.transfer_with_progress(request, cancel, None).await
    }

    /// Transfers the download and reports live progress to the listener.
    ///
    /// # Errors
    ///
    /// Returns [`TransferError`] when the transfer fails or is cancelled.
    pub async fn transfer_with_progress(
        &self,
        request: &TransferRequest,
        cancel: Arc<AtomicBool>,
        listener: Option<&dyn ProgressListener>,
    ) -> Result<TransferOutcome, TransferError> {
        let mut current = request.clone();
        if current.representation.is_none() && !current.supports_ranges {
            current.resume_from = 0;
            current.saved_segments.clear();
            current.supports_ranges = false;
            current.total = None;
        }
        if !current
            .total
            .is_some_and(|total| current.resume_from < total)
        {
            current.resume_from = 0;
        }
        let mut attempt = 1;
        loop {
            match self.attempt(&current, &cancel, listener).await {
                Ok(outcome) => return Ok(outcome),
                Err(error) => {
                    if !error.retryable()
                        || attempt >= self.retry.max_attempts
                        || cancel.load(Ordering::Relaxed)
                    {
                        return Err(error);
                    }
                    self.refresh_resume(&mut current);
                    let delay = self.retry.backoff_for(attempt);
                    tracing::warn!(
                        id = %request.id,
                        url = %redact_url(&request.url),
                        destination = %request.destination.display(),
                        attempt,
                        delay = ?delay,
                        resume_from = current.resume_from,
                        error = %format_error_chain(&error),
                        "retrying transfer after a retryable failure"
                    );
                    if crate::features::downloads::transfer::cancellable(
                        tokio::time::sleep(delay),
                        cancel.as_ref(),
                    )
                    .await
                    .is_err()
                    {
                        return Err(TransferError::Cancelled);
                    }
                    attempt += 1;
                }
            }
        }
    }

    fn refresh_resume(&self, request: &mut TransferRequest) {
        if request.representation.is_none() && !request.supports_ranges {
            return;
        }
        let Some(source) = &self.resume else {
            return;
        };
        let Some(state) = source.resume(request.id, &request.destination) else {
            return;
        };
        tracing::debug!(
            id = %request.id,
            resume_from = state.resume_from,
            segments = state.segments.len(),
            "resume point refreshed before the next attempt"
        );
        request.resume_from = if request.total.is_some_and(|total| state.resume_from < total) {
            state.resume_from
        } else {
            0
        };
        request.saved_segments = state.segments;
    }

    async fn attempt(
        &self,
        request: &TransferRequest,
        cancel: &Arc<AtomicBool>,
        listener: Option<&dyn ProgressListener>,
    ) -> Result<TransferOutcome, TransferError> {
        let segments = if request
            .saved_segments
            .iter()
            .all(|segment| segment.remaining() == 0)
        {
            split(request.total, request.segment_count)
        } else {
            request.saved_segments.clone()
        };
        let saved_segmented = request.saved_segments.len() > 1;
        let segmented_mode = request.total.is_some()
            && segments.len() > 1
            && (request.supports_ranges || saved_segmented);
        if segmented_mode {
            return self
                .attempt_segmented(request, segments, Arc::clone(cancel), listener)
                .await;
        }
        request.concurrency.set_running(1);
        let result = self
            .attempt_single(request, cancel.as_ref(), listener)
            .await;
        request.concurrency.set_running(0);
        result
    }

    async fn attempt_single(
        &self,
        request: &TransferRequest,
        cancel: &AtomicBool,
        listener: Option<&dyn ProgressListener>,
    ) -> Result<TransferOutcome, TransferError> {
        let started_at = self.clock.now();
        let downloaded = Arc::new(AtomicU64::new(request.resume_from));
        let session_downloaded = Arc::new(AtomicU64::new(0));
        let mut ticker = tokio::time::interval(tick_period(self.progress_interval));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        ticker.tick().await;
        let chunk_downloaded = Arc::clone(&downloaded);
        let chunk_session = Arc::clone(&session_downloaded);
        let mut on_chunk = move |length| {
            chunk_downloaded.fetch_add(length, Ordering::Relaxed);
            chunk_session.fetch_add(length, Ordering::Relaxed);
        };
        let run = single_stream::run(
            self.http.as_ref(),
            self.storage.as_ref(),
            request,
            cancel,
            self.pacing.as_deref(),
            listener,
            &mut on_chunk,
        );
        tokio::pin!(run);
        let mut meter = SpeedMeter::new(DEFAULT_SPEED_WINDOW);
        let mut coalescer = crate::dispatch::ProgressCoalescer::new(self.progress_interval);
        let outcome = loop {
            tokio::select! {
                result = &mut run => break result?,
                _ = ticker.tick() => {
                    let now = self.clock.now();
                    let session = session_downloaded.load(Ordering::Relaxed);
                    let speed = meter.record(now, session);
                    if coalescer.push(now, ()).is_some() {
                        let current = downloaded.load(Ordering::Relaxed);
                        self.publish_progress(request, current, started_at, speed, listener);
                    }
                }
            }
        };
        let session = session_downloaded.load(Ordering::Relaxed);
        let speed = meter.record(self.clock.now(), session);
        self.publish_progress(request, outcome, started_at, speed, listener);
        Ok(TransferOutcome {
            downloaded: outcome,
            total: Some(outcome),
        })
    }

    async fn attempt_segmented(
        &self,
        request: &TransferRequest,
        segments: Vec<Segment>,
        cancel: Arc<AtomicBool>,
        listener: Option<&dyn ProgressListener>,
    ) -> Result<TransferOutcome, TransferError> {
        let total = request.total.ok_or_else(|| {
            TransferError::Http(crate::ports::net::HttpError::Body(
                "segmented transfer needs a total size".to_owned(),
            ))
        })?;
        self.storage.preallocate(&request.destination, total)?;
        let started_at = self.clock.now();
        let (sender, mut receiver) = unbounded_channel();
        let baseline: u64 = segments.iter().map(|segment| segment.offset).sum();
        let run = segmented::run(
            Arc::clone(&self.http),
            Arc::clone(&self.storage),
            segmented::SegmentRequest {
                id: request.id,
                url: request.url.clone(),
                destination: request.destination.clone(),
                segments,
                representation: request.representation.clone(),
            },
            Arc::clone(&cancel),
            sender,
            segmented::SegmentOptions {
                checkpoint: self.checkpoint.clone(),
                pacing: self.pacing.clone(),
                checkpoint_interval: self.checkpoint_interval,
                concurrency: Arc::clone(&request.concurrency),
                rate_limit_backoff: self.rate_limit_backoff,
                max_rate_limit_retries_at_min: self.max_rate_limit_retries_at_min,
            },
        );
        let mut downloaded = baseline;
        let mut meter = SpeedMeter::new(DEFAULT_SPEED_WINDOW);
        let mut coalescer = crate::dispatch::ProgressCoalescer::new(self.progress_interval);
        let mut ticker = tokio::time::interval(tick_period(self.progress_interval));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        ticker.tick().await;
        let pump = async {
            loop {
                tokio::select! {
                    chunk = receiver.recv() => {
                        let Some(length) = chunk else {
                            break;
                        };
                        downloaded = downloaded.saturating_add(length);
                        let now = self.clock.now();
                        let speed = meter.record(now, downloaded.saturating_sub(baseline));
                        if coalescer.push(now, ()).is_some() {
                            self.publish_progress(request, downloaded, started_at, speed, listener);
                        }
                    }
                    _ = ticker.tick() => {
                        let now = self.clock.now();
                        let speed = meter.record(now, downloaded.saturating_sub(baseline));
                        if coalescer.push(now, ()).is_some() {
                            self.publish_progress(request, downloaded, started_at, speed, listener);
                        }
                    }
                }
            }
        };
        let (result, ()) = tokio::join!(run, pump);
        let _ = result?;
        self.storage.sync(&request.destination)?;
        let speed = meter.record(self.clock.now(), total.saturating_sub(baseline));
        self.publish_progress(request, total, started_at, speed, listener);
        Ok(TransferOutcome {
            downloaded: total,
            total: Some(total),
        })
    }

    fn publish_progress(
        &self,
        request: &TransferRequest,
        downloaded: u64,
        started_at: OffsetDateTime,
        speed: u64,
        listener: Option<&dyn ProgressListener>,
    ) {
        let elapsed = request.elapsed_base + (self.clock.now() - started_at);
        let seconds = elapsed.whole_seconds().max(1);
        let update = ProgressUpdate {
            id: request.id,
            downloaded,
            total: request.total,
            elapsed,
            speed,
        };
        if let Some(listener) = listener {
            listener.on_progress(update);
        }
        self.events.publish(Arc::new(DownloadProgress {
            id: request.id,
            downloaded,
            total: request.total,
            elapsed_seconds: seconds,
            speed,
        }));
    }
}

fn tick_period(progress_interval: time::Duration) -> Duration {
    let millis = progress_interval.whole_milliseconds().max(250);
    Duration::from_millis(u64::try_from(millis).unwrap_or(u64::MAX))
}

impl From<TransferError> for DownloadError {
    fn from(error: TransferError) -> Self {
        match error {
            TransferError::Storage(error) => Self::Storage(error.to_string()),
            TransferError::Cancelled => Self::Cancelled,
            TransferError::Http(error) => Self::Transfer(error.to_string()),
            TransferError::Video { diagnostic, .. } => Self::Transfer(diagnostic),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::path::Path;
    use std::sync::atomic::AtomicUsize;
    use std::sync::Mutex;

    use bytes::Bytes;

    use super::*;
    use crate::clock::Clock;
    use crate::features::downloads::model::segment::SegmentStatus;
    use crate::features::downloads::transfer::ResumeState;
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
    struct MemoryStorage {
        files: Mutex<std::collections::HashMap<PathBuf, Vec<u8>>>,
        ops: Mutex<Vec<String>>,
        fail_writes: Mutex<bool>,
    }

    impl MemoryStorage {
        fn contents(&self, path: &Path) -> Option<Vec<u8>> {
            self.files.lock().expect("lock").get(path).cloned()
        }
    }

    impl StoragePort for MemoryStorage {
        fn preallocate(&self, path: &Path, size: u64) -> Result<(), StorageError> {
            self.ops
                .lock()
                .expect("lock")
                .push(format!("preallocate:{size}"));
            let mut files = self.files.lock().expect("lock");
            let buffer = files
                .entry(path.to_path_buf())
                .or_insert_with(|| vec![0; usize::try_from(size).unwrap_or(usize::MAX)]);
            buffer.resize(usize::try_from(size).unwrap_or(usize::MAX), 0);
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
            self.ops.lock().expect("lock").push("write_at".to_owned());
            let mut files = self.files.lock().expect("lock");
            let buffer = files.entry(path.to_path_buf()).or_default();
            let start = usize::try_from(offset).unwrap_or(usize::MAX);
            let end = start.saturating_add(data.len());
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
            self.ops.lock().expect("lock").push("append".to_owned());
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
            self.files
                .lock()
                .expect("lock")
                .entry(path.to_path_buf())
                .or_default()
                .resize(usize::try_from(size).unwrap_or(0), 0);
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
                .map(|data| u64::try_from(data.len()).unwrap_or(u64::MAX))
                .ok_or_else(|| StorageError::NotFound(path.display().to_string()))
        }
    }

    struct Body(VecDeque<Vec<u8>>);

    impl ResponseBody for Body {
        fn next_chunk(&mut self) -> HttpFuture<'_, Result<Option<Bytes>, HttpError>> {
            Box::pin(async move { Ok(self.0.pop_front().map(Bytes::from)) })
        }
    }

    struct RangeHttp {
        data: Vec<u8>,
        supports_ranges: bool,
        total: Option<u64>,
        ranges: Mutex<Vec<Option<ByteRange>>>,
    }

    impl RangeHttp {
        fn new(data: Vec<u8>, supports_ranges: bool) -> Self {
            Self {
                total: Some(u64::try_from(data.len()).unwrap_or(0)),
                data,
                supports_ranges,
                ranges: Mutex::new(Vec::new()),
            }
        }
    }

    macro_rules! matching_test_get {
        () => {
            fn get_matching<'a>(
                &'a self,
                url: &'a Url,
                range: Option<ByteRange>,
                _expected: &'a Representation,
            ) -> HttpFuture<'a, Result<HttpResponse, HttpError>> {
                self.get(url, range)
            }
        };
    }

    impl HttpPort for RangeHttp {
        matching_test_get!();
        fn head(&self, _url: &Url) -> HttpFuture<'_, Result<HeadResponse, HttpError>> {
            Box::pin(async move {
                Ok(HeadResponse {
                    total_size: self.total,
                    content_type: None,
                    filename: None,
                    supports_ranges: self.supports_ranges,
                    representation: None,
                })
            })
        }

        fn get(
            &self,
            _url: &Url,
            range: Option<ByteRange>,
        ) -> HttpFuture<'_, Result<HttpResponse, HttpError>> {
            self.ranges.lock().expect("lock").push(range);
            let (status, body) = match range {
                Some(range) => {
                    let start = usize::try_from(range.start).unwrap_or(0);
                    let end = usize::try_from(range.end).unwrap_or(self.data.len());
                    (
                        206,
                        self.data[start.min(end)..end.min(self.data.len())].to_vec(),
                    )
                }
                None => (200, self.data.clone()),
            };
            let total = self.total;
            Box::pin(async move {
                Ok(HttpResponse {
                    status,
                    total_size: total,
                    body: Box::new(Body(VecDeque::from([body]))),
                })
            })
        }
    }

    struct FailingHttp {
        failures: AtomicUsize,
        status: u16,
        attempts: AtomicUsize,
    }

    impl HttpPort for FailingHttp {
        matching_test_get!();
        fn head(&self, _url: &Url) -> HttpFuture<'_, Result<HeadResponse, HttpError>> {
            Box::pin(async { Err(HttpError::Transport("unused".to_owned())) })
        }

        fn get(
            &self,
            _url: &Url,
            _range: Option<ByteRange>,
        ) -> HttpFuture<'_, Result<HttpResponse, HttpError>> {
            self.attempts
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let remaining = self.failures.load(std::sync::atomic::Ordering::SeqCst);
            let status = self.status;
            Box::pin(async move {
                if remaining > 0 {
                    Err(HttpError::Transport("connection reset".to_owned()))
                } else if status == 200 {
                    Ok(HttpResponse {
                        status: 200,
                        total_size: Some(2),
                        body: Box::new(Body(VecDeque::from([b"ok".to_vec()]))),
                    })
                } else {
                    Err(HttpError::Status(status))
                }
            })
        }
    }

    fn contents(storage: &MemoryStorage) -> Vec<u8> {
        storage.contents(Path::new("file.bin")).unwrap_or_default()
    }

    fn request(total: Option<u64>, supports_ranges: bool) -> TransferRequest {
        TransferRequest {
            id: DownloadId::from_uuid(uuid::Uuid::from_u128(1)),
            url: Url::parse("https://example.test/file.bin").expect("url"),
            destination: PathBuf::from("file.bin"),
            total,
            resume_from: 0,
            segment_count: 4,
            supports_ranges,
            representation: Representation::new(
                Url::parse("https://example.test/file.bin").expect("url"),
                "\"test\"",
            ),
            saved_segments: Vec::new(),
            elapsed_base: time::Duration::ZERO,
            concurrency: Arc::new(SharedConcurrency::new(4)),
        }
    }

    fn engine(http: Arc<dyn HttpPort>, storage: Arc<MemoryStorage>) -> TransferEngine {
        TransferEngine::new(
            http,
            storage,
            Arc::new(EventBus::new(64)),
            Arc::new(FixedClock(
                OffsetDateTime::from_unix_timestamp(100).expect("time"),
            )),
        )
        .with_progress_interval(time::Duration::ZERO)
    }

    #[tokio::test]
    async fn full_single_stream_download_completes() {
        let http = Arc::new(RangeHttp::new(b"hello".to_vec(), false));
        let storage = Arc::new(MemoryStorage::default());
        let cancel = Arc::new(AtomicBool::new(false));

        let outcome = engine(http, Arc::clone(&storage))
            .transfer(&request(Some(5), false), cancel)
            .await
            .expect("transfer");

        assert_eq!(outcome.downloaded, 5);
        assert_eq!(contents(&storage), b"hello".to_vec());
    }

    #[derive(Debug, Default)]
    struct RecordingPacing {
        bytes: Mutex<u64>,
    }

    impl Pacing for RecordingPacing {
        fn pace<'a>(&'a self, _id: DownloadId, bytes: u64) -> crate::dispatch::BoxFuture<'a, ()> {
            *self.bytes.lock().expect("lock") += bytes;
            Box::pin(async {})
        }
    }

    #[tokio::test]
    async fn paced_transfers_acquire_every_chunk() {
        let http = Arc::new(RangeHttp::new(b"hello".to_vec(), false));
        let storage = Arc::new(MemoryStorage::default());
        let pacing = Arc::new(RecordingPacing::default());
        let cancel = Arc::new(AtomicBool::new(false));

        engine(http, storage)
            .with_pacing(Arc::clone(&pacing) as Arc<dyn Pacing>)
            .transfer(&request(Some(5), false), cancel)
            .await
            .expect("transfer");

        assert_eq!(*pacing.bytes.lock().expect("lock"), 5);
    }

    #[tokio::test]
    async fn segmented_download_writes_each_segment_at_its_offset() {
        let size = 4 * crate::features::downloads::model::segment::MIN_SEGMENT_SIZE;
        let data: Vec<u8> = (0..size).map(|index| (index % 251) as u8).collect();
        let http = Arc::new(RangeHttp::new(data.clone(), true));
        let storage = Arc::new(MemoryStorage::default());
        let cancel = Arc::new(AtomicBool::new(false));
        let request = TransferRequest {
            total: Some(size),
            ..request(Some(size), true)
        };

        engine(Arc::clone(&http) as Arc<dyn HttpPort>, Arc::clone(&storage))
            .transfer(&request, cancel)
            .await
            .expect("transfer");

        assert_eq!(contents(&storage), data);
        let ranges = http.ranges.lock().expect("lock");
        assert_eq!(ranges.len(), 4);
        for (index, range) in ranges.iter().enumerate() {
            let range = range.expect("range");
            assert_eq!(
                range.start,
                index as u64 * crate::features::downloads::model::segment::MIN_SEGMENT_SIZE
            );
        }
    }

    #[tokio::test]
    async fn saved_segments_force_segmented_resume_without_range_support() {
        let data = b"0123456789abcdef".to_vec();
        let http = Arc::new(RangeHttp::new(data.clone(), false));
        let storage = Arc::new(MemoryStorage::default());
        let mut saved = Vec::new();
        let mut part = vec![0_u8; data.len()];
        for (index, offset) in [2_u64, 4, 0, 3].into_iter().enumerate() {
            let start = u64::try_from(index).expect("fits") * 4;
            let range = ByteRange::new(start, start + 4);
            let mut segment = Segment::new(u32::try_from(index).expect("fits"), range);
            segment.offset = offset;
            segment.status = if offset == range.len() {
                SegmentStatus::Complete
            } else if offset == 0 {
                SegmentStatus::Pending
            } else {
                SegmentStatus::Running
            };
            let start = usize::try_from(start).expect("fits");
            let offset = usize::try_from(offset).expect("fits");
            part[start..start + offset].copy_from_slice(&data[start..start + offset]);
            saved.push(segment);
        }
        storage
            .files
            .lock()
            .expect("lock")
            .insert(PathBuf::from("file.bin"), part);
        let cancel = Arc::new(AtomicBool::new(false));
        let request = TransferRequest {
            saved_segments: saved,
            ..request(Some(16), false)
        };

        engine(Arc::clone(&http) as Arc<dyn HttpPort>, Arc::clone(&storage))
            .transfer(&request, cancel)
            .await
            .expect("transfer");

        assert_eq!(contents(&storage), data);
        let mut ranges: Vec<ByteRange> = http
            .ranges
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
    async fn unknown_total_falls_back_to_single_stream() {
        let http = Arc::new(RangeHttp {
            total: None,
            ..RangeHttp::new(b"hello".to_vec(), true)
        });
        let storage = Arc::new(MemoryStorage::default());
        let cancel = Arc::new(AtomicBool::new(false));

        engine(Arc::clone(&http) as Arc<dyn HttpPort>, Arc::clone(&storage))
            .transfer(&request(None, true), cancel)
            .await
            .expect("transfer");

        assert!(storage
            .ops
            .lock()
            .expect("lock")
            .iter()
            .all(|op| !op.starts_with("preallocate")));
        assert_eq!(*http.ranges.lock().expect("lock"), vec![None]);
    }

    #[tokio::test]
    async fn preallocation_happens_before_the_first_write() {
        let size = 4 * crate::features::downloads::model::segment::MIN_SEGMENT_SIZE;
        let http = Arc::new(RangeHttp::new(
            vec![7; usize::try_from(size).expect("fits")],
            true,
        ));
        let storage = Arc::new(MemoryStorage::default());
        let cancel = Arc::new(AtomicBool::new(false));

        engine(http, Arc::clone(&storage))
            .transfer(&request(Some(size), true), cancel)
            .await
            .expect("transfer");

        let ops = storage.ops.lock().expect("lock");
        let expected = format!("preallocate:{size}");
        assert_eq!(ops.first().map(String::as_str), Some(expected.as_str()));
    }

    #[tokio::test]
    async fn resume_continues_from_the_saved_offset() {
        let http = Arc::new(RangeHttp::new(b"abcdef".to_vec(), true));
        let storage = Arc::new(MemoryStorage::default());
        storage
            .files
            .lock()
            .expect("lock")
            .insert(PathBuf::from("file.bin"), b"abc".to_vec());
        let cancel = Arc::new(AtomicBool::new(false));
        let request = TransferRequest {
            resume_from: 3,
            ..request(Some(6), true)
        };

        engine(Arc::clone(&http) as Arc<dyn HttpPort>, Arc::clone(&storage))
            .transfer(&request, cancel)
            .await
            .expect("transfer");

        assert_eq!(contents(&storage), b"abcdef".to_vec());
        assert_eq!(
            *http.ranges.lock().expect("lock"),
            vec![Some(ByteRange::new(3, 6))]
        );
    }

    #[tokio::test]
    async fn retry_exhausts_its_bounded_attempts() {
        let http = Arc::new(FailingHttp {
            failures: AtomicUsize::new(10),
            status: 200,
            attempts: AtomicUsize::new(0),
        });
        let storage = Arc::new(MemoryStorage::default());
        let cancel = Arc::new(AtomicBool::new(false));
        let engine = engine(http.clone(), storage).with_retry(RetryPolicy {
            max_attempts: 2,
            initial_backoff: Duration::from_millis(1),
            max_backoff: Duration::from_millis(2),
        });

        let result = engine.transfer(&request(Some(2), false), cancel).await;

        assert!(result.is_err());
        assert_eq!(http.attempts.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn unrecoverable_status_fails_immediately() {
        let http = Arc::new(FailingHttp {
            failures: AtomicUsize::new(0),
            status: 404,
            attempts: AtomicUsize::new(0),
        });
        let storage = Arc::new(MemoryStorage::default());
        let cancel = Arc::new(AtomicBool::new(false));

        let result = engine(http.clone(), storage)
            .transfer(&request(Some(2), false), cancel)
            .await;

        assert!(matches!(
            result,
            Err(TransferError::Http(HttpError::Status(404)))
        ));
        assert_eq!(http.attempts.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    struct CutBody {
        chunk: Option<Vec<u8>>,
    }

    impl ResponseBody for CutBody {
        fn next_chunk(&mut self) -> HttpFuture<'_, Result<Option<Bytes>, HttpError>> {
            Box::pin(async move {
                match self.chunk.take() {
                    Some(chunk) => Ok(Some(Bytes::from(chunk))),
                    None => Err(HttpError::Interrupted("connection cut".to_owned())),
                }
            })
        }
    }

    struct CutOnceHttp {
        data: Vec<u8>,
        cut: AtomicBool,
        ranges: Mutex<Vec<Option<ByteRange>>>,
    }

    impl CutOnceHttp {
        fn new(data: Vec<u8>) -> Self {
            Self {
                data,
                cut: AtomicBool::new(false),
                ranges: Mutex::new(Vec::new()),
            }
        }
    }

    impl HttpPort for CutOnceHttp {
        matching_test_get!();
        fn head(&self, _url: &Url) -> HttpFuture<'_, Result<HeadResponse, HttpError>> {
            let total = Some(u64::try_from(self.data.len()).unwrap_or(0));
            Box::pin(async move {
                Ok(HeadResponse {
                    total_size: total,
                    content_type: None,
                    filename: None,
                    supports_ranges: false,
                    representation: None,
                })
            })
        }

        fn get(
            &self,
            _url: &Url,
            range: Option<ByteRange>,
        ) -> HttpFuture<'_, Result<HttpResponse, HttpError>> {
            self.ranges.lock().expect("lock").push(range);
            let total = Some(u64::try_from(self.data.len()).unwrap_or(0));
            let cut = range.is_none() && !self.cut.swap(true, Ordering::SeqCst);
            let body: Box<dyn ResponseBody> = if cut {
                let prefix = self.data[..2].to_vec();
                Box::new(CutBody {
                    chunk: Some(prefix),
                })
            } else {
                let bytes = match range {
                    Some(range) => {
                        let start = usize::try_from(range.start).unwrap_or(0);
                        let end = usize::try_from(range.end).unwrap_or(self.data.len());
                        self.data[start.min(end)..end.min(self.data.len())].to_vec()
                    }
                    None => self.data.clone(),
                };
                Box::new(Body(VecDeque::from([bytes])))
            };
            let status = if range.is_some() { 206 } else { 200 };
            Box::pin(async move {
                Ok(HttpResponse {
                    status,
                    total_size: total,
                    body,
                })
            })
        }
    }

    struct DiskResume {
        storage: Arc<MemoryStorage>,
    }

    impl ResumeSource for DiskResume {
        fn resume(&self, _id: DownloadId, destination: &Path) -> Option<ResumeState> {
            Some(ResumeState {
                resume_from: self.storage.len(destination).unwrap_or(0),
                segments: Vec::new(),
            })
        }
    }

    #[tokio::test]
    async fn interrupted_body_retries_from_the_written_offset() {
        let http = Arc::new(CutOnceHttp::new(b"hello".to_vec()));
        let storage = Arc::new(MemoryStorage::default());
        let resume = Arc::new(DiskResume {
            storage: Arc::clone(&storage),
        });
        let cancel = Arc::new(AtomicBool::new(false));
        let engine = engine(Arc::clone(&http) as Arc<dyn HttpPort>, Arc::clone(&storage))
            .with_resume(resume as Arc<dyn ResumeSource>)
            .with_retry(RetryPolicy {
                max_attempts: 3,
                initial_backoff: Duration::from_millis(1),
                max_backoff: Duration::from_millis(2),
            });

        let outcome = engine
            .transfer(&request(Some(5), false), cancel)
            .await
            .expect("transfer");

        assert_eq!(outcome.downloaded, 5);
        assert_eq!(contents(&storage), b"hello".to_vec());
        assert_eq!(
            *http.ranges.lock().expect("lock"),
            vec![None, Some(ByteRange::new(2, 5))]
        );
    }

    #[derive(Default)]
    struct SavedSegments(Mutex<Vec<Segment>>);

    impl SegmentCheckpoint for SavedSegments {
        fn checkpoint(&self, _id: DownloadId, segments: &[Segment]) {
            *self.0.lock().expect("lock") = segments.to_vec();
        }
    }

    impl ResumeSource for SavedSegments {
        fn resume(&self, _id: DownloadId, _destination: &Path) -> Option<ResumeState> {
            let segments = self.0.lock().expect("lock").clone();
            let resume_from = segments.iter().map(|segment| segment.offset).sum();
            Some(ResumeState {
                resume_from,
                segments,
            })
        }
    }

    struct InterruptedSegmentHttp {
        data: Vec<u8>,
        cut: AtomicBool,
        ranges: Mutex<Vec<Option<ByteRange>>>,
    }

    impl InterruptedSegmentHttp {
        fn new(data: Vec<u8>) -> Self {
            Self {
                data,
                cut: AtomicBool::new(false),
                ranges: Mutex::new(Vec::new()),
            }
        }

        fn slice(&self, range: ByteRange) -> Vec<u8> {
            let start = usize::try_from(range.start).unwrap_or(0);
            let end = usize::try_from(range.end).unwrap_or(self.data.len());
            self.data[start.min(end)..end.min(self.data.len())].to_vec()
        }
    }

    impl HttpPort for InterruptedSegmentHttp {
        matching_test_get!();
        fn head(&self, _url: &Url) -> HttpFuture<'_, Result<HeadResponse, HttpError>> {
            let total = Some(u64::try_from(self.data.len()).unwrap_or(0));
            Box::pin(async move {
                Ok(HeadResponse {
                    total_size: total,
                    content_type: None,
                    filename: None,
                    supports_ranges: true,
                    representation: None,
                })
            })
        }

        fn get(
            &self,
            _url: &Url,
            range: Option<ByteRange>,
        ) -> HttpFuture<'_, Result<HttpResponse, HttpError>> {
            self.ranges.lock().expect("lock").push(range);
            let total = Some(u64::try_from(self.data.len()).unwrap_or(0));
            let Some(range) = range else {
                return Box::pin(async move {
                    Ok(HttpResponse {
                        status: 200,
                        total_size: total,
                        body: Box::new(Body(VecDeque::from([Vec::new()]))),
                    })
                });
            };
            let first_segment = range == ByteRange::new(0, 5);
            let body: Box<dyn ResponseBody> =
                if first_segment && !self.cut.swap(true, Ordering::SeqCst) {
                    let prefix = self.data[..2].to_vec();
                    Box::new(CutBody {
                        chunk: Some(prefix),
                    })
                } else {
                    Box::new(Body(VecDeque::from([self.slice(range)])))
                };
            Box::pin(async move {
                Ok(HttpResponse {
                    status: 206,
                    total_size: total,
                    body,
                })
            })
        }
    }

    #[tokio::test]
    async fn interrupted_segment_retries_from_its_saved_offset() {
        let http = Arc::new(InterruptedSegmentHttp::new(b"abcdefghij".to_vec()));
        let storage = Arc::new(MemoryStorage::default());
        let saved = Arc::new(SavedSegments::default());
        let cancel = Arc::new(AtomicBool::new(false));
        let engine = TransferEngine::new(
            Arc::clone(&http) as Arc<dyn HttpPort>,
            Arc::clone(&storage) as Arc<dyn StoragePort>,
            Arc::new(EventBus::new(64)),
            Arc::new(FixedClock(
                OffsetDateTime::from_unix_timestamp(100).expect("time"),
            )),
        )
        .with_progress_interval(time::Duration::ZERO)
        .with_checkpoint(Arc::clone(&saved) as Arc<dyn SegmentCheckpoint>)
        .with_resume(saved as Arc<dyn ResumeSource>)
        .with_retry(RetryPolicy {
            max_attempts: 3,
            initial_backoff: Duration::from_millis(1),
            max_backoff: Duration::from_millis(2),
        });

        let mut request = request(Some(10), true);
        request.saved_segments = vec![
            Segment::new(0, ByteRange::new(0, 5)),
            Segment::new(1, ByteRange::new(5, 10)),
        ];
        let outcome = engine.transfer(&request, cancel).await.expect("transfer");

        assert_eq!(outcome.downloaded, 10);
        assert_eq!(contents(&storage), b"abcdefghij".to_vec());
        assert!(http
            .ranges
            .lock()
            .expect("lock")
            .contains(&Some(ByteRange::new(2, 5))));
    }

    #[tokio::test]
    async fn progress_events_carry_progress_and_speed() {
        let http = Arc::new(RangeHttp::new(b"hello".to_vec(), false));
        let storage = Arc::new(MemoryStorage::default());
        let bus = Arc::new(EventBus::new(16));
        let mut subscription = bus.subscribe();
        let cancel = Arc::new(AtomicBool::new(false));
        let engine = TransferEngine::new(
            http,
            storage,
            Arc::clone(&bus),
            Arc::new(FixedClock(
                OffsetDateTime::from_unix_timestamp(100).expect("time"),
            )),
        )
        .with_progress_interval(time::Duration::ZERO);

        engine
            .transfer(&request(Some(5), false), cancel)
            .await
            .expect("transfer");

        let event = subscription.try_recv().expect("progress event");
        let progress = event
            .as_any()
            .downcast_ref::<DownloadProgress>()
            .expect("progress");
        assert_eq!(progress.downloaded, 5);
        assert_eq!(progress.total, Some(5));
    }

    #[tokio::test]
    async fn progress_elapsed_includes_the_accumulated_base() {
        let http = Arc::new(RangeHttp::new(b"hello".to_vec(), false));
        let storage = Arc::new(MemoryStorage::default());
        let bus = Arc::new(EventBus::new(16));
        let mut subscription = bus.subscribe();
        let cancel = Arc::new(AtomicBool::new(false));
        let engine = TransferEngine::new(
            http,
            storage,
            Arc::clone(&bus),
            Arc::new(FixedClock(
                OffsetDateTime::from_unix_timestamp(100).expect("time"),
            )),
        )
        .with_progress_interval(time::Duration::ZERO);
        let request = TransferRequest {
            elapsed_base: time::Duration::seconds(7),
            ..request(Some(5), false)
        };

        engine.transfer(&request, cancel).await.expect("transfer");

        let event = subscription.try_recv().expect("progress event");
        let progress = event
            .as_any()
            .downcast_ref::<DownloadProgress>()
            .expect("progress");
        assert_eq!(progress.elapsed_seconds, 7);
    }

    #[tokio::test]
    async fn resume_speed_uses_session_bytes_not_total() {
        let data = b"abcdefghijklmnopqrstuvwxyz".to_vec();
        let http: Arc<dyn HttpPort> = Arc::new(RangeHttp::new(data.clone(), true));
        let storage_concrete = Arc::new(MemoryStorage::default());
        storage_concrete
            .files
            .lock()
            .expect("lock")
            .insert(PathBuf::from("file.bin"), b"abcdefghijklmnop".to_vec());
        let storage: Arc<dyn crate::ports::fs::StoragePort> =
            storage_concrete as Arc<dyn crate::ports::fs::StoragePort>;
        let bus = Arc::new(EventBus::new(16));
        let mut subscription = bus.subscribe();
        let cancel = Arc::new(AtomicBool::new(false));

        struct AdvancingClock {
            time: std::sync::Mutex<OffsetDateTime>,
        }

        impl crate::clock::Clock for AdvancingClock {
            fn now(&self) -> OffsetDateTime {
                *self.time.lock().expect("lock")
            }
        }

        let clock: Arc<dyn crate::clock::Clock> = Arc::new(AdvancingClock {
            time: std::sync::Mutex::new(OffsetDateTime::from_unix_timestamp(100).expect("time")),
        });

        let engine = TransferEngine::new(http, storage, bus, clock)
            .with_progress_interval(time::Duration::ZERO);

        let req = TransferRequest {
            resume_from: 16,
            ..request(Some(26), true)
        };

        engine.transfer(&req, cancel).await.expect("transfer");

        let event = subscription.try_recv().expect("progress event");
        let progress = event
            .as_any()
            .downcast_ref::<DownloadProgress>()
            .expect("progress");
        assert_eq!(progress.downloaded, 26);
        assert_eq!(progress.total, Some(26));
        assert_eq!(progress.speed, 10);
    }

    #[tokio::test]
    async fn storage_failure_is_typed() {
        let http = Arc::new(RangeHttp::new(b"hello".to_vec(), false));
        let storage = Arc::new(MemoryStorage::default());
        *storage.fail_writes.lock().expect("lock") = true;
        let cancel = Arc::new(AtomicBool::new(false));

        let result = engine(http, storage)
            .transfer(&request(Some(5), false), cancel)
            .await;

        assert!(matches!(result, Err(TransferError::Storage(_))));
    }

    #[tokio::test]
    async fn cancelled_before_start_touches_nothing() {
        let http = Arc::new(RangeHttp::new(b"hello".to_vec(), false));
        let storage = Arc::new(MemoryStorage::default());
        let cancel = Arc::new(AtomicBool::new(true));

        let result = engine(http, Arc::clone(&storage))
            .transfer(&request(Some(5), false), cancel)
            .await;

        assert!(matches!(result, Err(TransferError::Cancelled)));
        assert!(contents(&storage).is_empty());
    }

    struct AlwaysRateLimited {
        attempts: AtomicUsize,
    }

    impl HttpPort for AlwaysRateLimited {
        matching_test_get!();
        fn head(&self, _url: &Url) -> HttpFuture<'_, Result<HeadResponse, HttpError>> {
            Box::pin(async { Err(HttpError::Status(404)) })
        }

        fn get(
            &self,
            _url: &Url,
            _range: Option<ByteRange>,
        ) -> HttpFuture<'_, Result<HttpResponse, HttpError>> {
            self.attempts.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Err(HttpError::Status(429)) })
        }
    }

    #[tokio::test]
    async fn retry_after_rate_limit_starts_at_the_reduced_concurrency() {
        let http = Arc::new(AlwaysRateLimited {
            attempts: AtomicUsize::new(0),
        });
        let storage = Arc::new(MemoryStorage::default());
        let size = 2 * crate::features::downloads::model::segment::MIN_SEGMENT_SIZE;
        let mut transfer = request(Some(size), true);
        transfer.segment_count = 4;
        transfer.concurrency = Arc::new(SharedConcurrency::new(2));
        let transfer_engine = engine(http.clone(), storage)
            .with_retry(RetryPolicy {
                max_attempts: 2,
                initial_backoff: Duration::ZERO,
                max_backoff: Duration::ZERO,
            })
            .with_rate_limit_backoff(Duration::ZERO)
            .with_rate_limit_retries_at_min(0);

        let result = transfer_engine
            .transfer(&transfer, Arc::new(AtomicBool::new(false)))
            .await;

        assert!(matches!(
            result,
            Err(TransferError::Http(HttpError::Status(429)))
        ));
        assert_eq!(http.attempts.load(Ordering::SeqCst), 3);
        assert_eq!(transfer.concurrency.current(), 1);
        assert!(transfer.concurrency.adjusted());
    }

    #[test]
    fn backoff_grows_exponentially_and_is_capped() {
        let policy = RetryPolicy {
            max_attempts: 10,
            initial_backoff: Duration::from_secs(1),
            max_backoff: Duration::from_secs(5),
        };

        assert_eq!(policy.backoff_for(2), Duration::from_secs(1));
        assert_eq!(policy.backoff_for(3), Duration::from_secs(2));
        assert_eq!(policy.backoff_for(4), Duration::from_secs(4));
        assert_eq!(policy.backoff_for(5), Duration::from_secs(5));
    }
}
