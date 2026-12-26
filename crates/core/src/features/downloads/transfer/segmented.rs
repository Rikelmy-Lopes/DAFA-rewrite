//! Concurrent segmented transfer with offset writes.

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::mpsc::UnboundedSender;
use tokio::task::JoinSet;
use url::Url;

use crate::features::downloads::model::segment::{Segment, SegmentStatus};
use crate::features::downloads::transfer::{
    cancellable, Pacing, SegmentCheckpoint, SharedConcurrency, TransferError,
};
use crate::ids::DownloadId;
use crate::ports::fs::{StorageError, StoragePort};
use crate::ports::net::{ByteRange, HttpError, HttpPort, Representation};

/// Default pause after a rate-limited segment before retrying queued work.
pub const DEFAULT_RATE_LIMIT_BACKOFF: Duration = Duration::from_millis(250);
/// Default retries allowed for one segment while the limit is already one.
pub const DEFAULT_RATE_LIMIT_RETRIES_AT_MIN: u32 = 3;

#[derive(Debug)]
struct CheckpointState {
    segments: Vec<Segment>,
    dirty: bool,
}

/// Shared checkpoint state of one segmented transfer.
struct Checkpoint {
    id: DownloadId,
    sink: Option<Arc<dyn SegmentCheckpoint>>,
    state: Mutex<CheckpointState>,
}

#[derive(Clone, Copy)]
enum FlushMode {
    DirtyOnly,
    Final,
}

impl Checkpoint {
    fn record(&self, segment: &Segment) {
        if let Ok(mut state) = self.state.lock() {
            if let Some(slot) = state
                .segments
                .iter_mut()
                .find(|current| current.index == segment.index)
            {
                *slot = *segment;
                state.dirty = true;
            }
        }
    }

    fn take_snapshot(&self) -> Option<Vec<Segment>> {
        self.sink.as_ref()?;
        let mut state = self.state.lock().ok()?;
        if !state.dirty {
            return None;
        }
        state.dirty = false;
        Some(state.segments.clone())
    }

    async fn flush(
        &self,
        storage: &Arc<dyn StoragePort>,
        destination: &Path,
        mode: FlushMode,
    ) -> Result<(), StorageError> {
        // Writes recorded during sync belong to the next checkpoint.
        let snapshot = self.take_snapshot();
        if snapshot.is_none() && matches!(mode, FlushMode::DirtyOnly) {
            return Ok(());
        }
        let retry_on_error = snapshot.is_some();
        let storage = Arc::clone(storage);
        let destination = destination.to_owned();
        let sink = self.sink.clone();
        let id = self.id;
        let result = tokio::task::spawn_blocking(move || {
            storage.sync(&destination)?;
            if let (Some(sink), Some(snapshot)) = (sink, snapshot) {
                sink.checkpoint(id, &snapshot);
            }
            Ok(())
        })
        .await
        .map_err(|error| StorageError::Io(format!("segment sync task failed: {error}")))
        .and_then(|result| result);
        if result.is_err() && retry_on_error {
            if let Ok(mut state) = self.state.lock() {
                state.dirty = true;
            }
        }
        result
    }

    async fn flush_best_effort(&self, storage: &Arc<dyn StoragePort>, destination: &Path) {
        if let Err(error) = self.flush(storage, destination, FlushMode::DirtyOnly).await {
            tracing::warn!(id = %self.id, %error, "segment checkpoint sync failed");
        }
    }
}

/// One segmented transfer: source, destination and planned segments.
#[derive(Debug, Clone)]
pub struct SegmentRequest {
    /// Download identifier.
    pub id: DownloadId,
    /// Source URL.
    pub url: Url,
    /// Destination file.
    pub destination: PathBuf,
    /// Planned segments.
    pub segments: Vec<Segment>,
    /// Strong validator shared by every segment.
    pub representation: Option<Representation>,
}

/// Runtime options for one segmented transfer.
pub struct SegmentOptions {
    /// Optional sink for persisted segment snapshots.
    pub checkpoint: Option<Arc<dyn SegmentCheckpoint>>,
    /// Optional bandwidth pacer applied before each write.
    pub pacing: Option<Arc<dyn Pacing>>,
    /// Interval between periodic dirty checkpoint flushes.
    pub checkpoint_interval: Duration,
    /// Limit shared by every attempt of the transfer.
    pub concurrency: Arc<SharedConcurrency>,
    /// Pause after a rate limit before retrying queued segments.
    pub rate_limit_backoff: Duration,
    /// Retries allowed per segment once the limit reached one.
    pub max_rate_limit_retries_at_min: u32,
}

enum SegmentOutcome {
    Done(Segment),
    RateLimited(Segment),
    Failed(TransferError),
}

/// Task context shared by every segment task of one transfer.
struct Context {
    id: DownloadId,
    http: Arc<dyn HttpPort>,
    storage: Arc<dyn StoragePort>,
    url: Url,
    representation: Option<Representation>,
    destination: PathBuf,
    total: u64,
    cancel: Arc<AtomicBool>,
    progress: UnboundedSender<u64>,
    checkpoint: Arc<Checkpoint>,
    pacing: Option<Arc<dyn Pacing>>,
}

impl Context {
    async fn run_segment(self: Arc<Self>, segment: Segment) -> SegmentOutcome {
        match self.download_segment(segment).await {
            Ok(outcome) => outcome,
            Err(error) => SegmentOutcome::Failed(error),
        }
    }
}

fn rate_limit_retry(
    concurrency: &SharedConcurrency,
    retries_at_min: &mut HashMap<u32, (u64, u32)>,
    segment: &Segment,
    max_retries: u32,
) -> Result<u32, TransferError> {
    let previous = concurrency.current();
    let next = concurrency.reduce();
    if previous <= 1 {
        let count = retries_at_min
            .entry(segment.index)
            .or_insert((segment.offset, 0));
        if count.0 != segment.offset {
            *count = (segment.offset, 0);
        }
        count.1 = count.1.saturating_add(1);
        if count.1 > max_retries {
            return Err(TransferError::Http(HttpError::Status(429)));
        }
    }
    Ok(next)
}

/// Downloads segments with a dynamic concurrency limit and writes each chunk
/// at its offset.
///
/// HTTP 429 lowers the limit for the whole transfer, requeues the affected
/// segment, and waits for active segments to finish before launching queued
/// work again.
///
/// # Errors
///
/// Returns the first segment failure. Cancellation is returned as
/// [`TransferError::Cancelled`]. Rate limiting beyond the retry bound returns
/// [`HttpError::Status`] with `429`. The destination and written offsets stay
/// on disk for resume.
pub async fn run(
    http: Arc<dyn HttpPort>,
    storage: Arc<dyn StoragePort>,
    request: SegmentRequest,
    cancel: Arc<AtomicBool>,
    progress: UnboundedSender<u64>,
    options: SegmentOptions,
) -> Result<Vec<Segment>, TransferError> {
    let SegmentRequest {
        id,
        url,
        destination,
        segments,
        representation,
    } = request;
    let SegmentOptions {
        checkpoint,
        pacing,
        checkpoint_interval,
        concurrency,
        rate_limit_backoff,
        max_rate_limit_retries_at_min,
    } = options;
    let checkpoint = Arc::new(Checkpoint {
        id,
        sink: checkpoint,
        state: Mutex::new(CheckpointState {
            segments: segments.clone(),
            dirty: false,
        }),
    });
    let mut pending = VecDeque::new();
    let mut finished = Vec::new();
    let total = segments
        .iter()
        .map(|segment| segment.range.end)
        .max()
        .unwrap_or(0);
    for mut segment in segments {
        if segment.status == SegmentStatus::Complete || segment.remaining() == 0 {
            segment.status = SegmentStatus::Complete;
            finished.push(segment);
        } else {
            pending.push_back(segment);
        }
    }
    let context = Arc::new(Context {
        id,
        http,
        storage: Arc::clone(&storage),
        url,
        representation,
        destination: destination.clone(),
        total,
        cancel: Arc::clone(&cancel),
        progress,
        checkpoint: Arc::clone(&checkpoint),
        pacing,
    });
    let mut active: JoinSet<SegmentOutcome> = JoinSet::new();
    concurrency.set_running(0);
    let mut hold_new_launches = false;
    let mut launch_after: Option<tokio::time::Instant> = None;
    let mut retries_at_min: HashMap<u32, (u64, u32)> = HashMap::new();
    let period = checkpoint_interval.max(Duration::from_millis(1));
    let mut ticker = tokio::time::interval(period);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    ticker.tick().await;
    let mut failure = None;
    loop {
        if cancel.load(Ordering::Relaxed) {
            failure = Some(TransferError::Cancelled);
            break;
        }
        if hold_new_launches && active.is_empty() {
            hold_new_launches = false;
        }
        let due = launch_after.is_none_or(|at| tokio::time::Instant::now() >= at);
        if !hold_new_launches && due {
            launch_after = None;
            let limit = concurrency.current().max(1) as usize;
            while active.len() < limit {
                let Some(segment) = pending.pop_front() else {
                    break;
                };
                concurrency.segment_started();
                active.spawn(Arc::clone(&context).run_segment(segment));
            }
        }
        if active.is_empty() && pending.is_empty() {
            break;
        }
        if active.is_empty() {
            if let Some(at) = launch_after {
                match cancellable(tokio::time::sleep_until(at), cancel.as_ref()).await {
                    Ok(()) => {
                        launch_after = None;
                        continue;
                    }
                    Err(error) => {
                        failure = Some(error);
                        break;
                    }
                }
            }
            continue;
        }
        tokio::select! {
            _ = ticker.tick() => checkpoint.flush_best_effort(&storage, &destination).await,
            result = active.join_next() => {
                if result.is_some() {
                    concurrency.segment_finished();
                }
                match result {
                    None => {}
                    Some(Ok(SegmentOutcome::Done(segment))) => {
                        retries_at_min.remove(&segment.index);
                        checkpoint.record(&segment);
                        finished.push(segment);
                    }
                    Some(Ok(SegmentOutcome::RateLimited(segment))) => {
                        checkpoint.record(&segment);
                        let next = match rate_limit_retry(
                            &concurrency,
                            &mut retries_at_min,
                            &segment,
                            max_rate_limit_retries_at_min,
                        ) {
                            Ok(next) => next,
                            Err(error) => {
                                failure = Some(error);
                                break;
                            }
                        };
                        pending.push_back(segment);
                        hold_new_launches = true;
                        launch_after =
                            Some(tokio::time::Instant::now() + rate_limit_backoff);
                        tracing::warn!(
                            id = %context.id,
                            segment = %segment.index,
                            limit = next,
                            "rate limited; reducing transfer concurrency"
                        );
                    }
                    Some(Ok(SegmentOutcome::Failed(error))) => {
                        failure = Some(error);
                        break;
                    }
                    Some(Err(error)) => {
                        failure = Some(TransferError::Http(HttpError::Transport(error.to_string())));
                        break;
                    }
                }
            }
        }
    }
    if let Some(error) = failure {
        active.abort_all();
        while active.join_next().await.is_some() {}
        concurrency.set_running(0);
        checkpoint.flush_best_effort(&storage, &destination).await;
        return Err(error);
    }
    concurrency.set_running(0);
    finished.sort_by_key(|segment| segment.index);
    checkpoint
        .flush(&storage, &destination, FlushMode::Final)
        .await?;
    Ok(finished)
}

fn rate_limited(mut segment: Segment, checkpoint: &Checkpoint) -> SegmentOutcome {
    segment.status = SegmentStatus::Pending;
    checkpoint.record(&segment);
    SegmentOutcome::RateLimited(segment)
}

impl Context {
    async fn download_segment(
        &self,
        mut segment: Segment,
    ) -> Result<SegmentOutcome, TransferError> {
        let cancel = self.cancel.as_ref();
        let progress = &self.progress;
        let checkpoint = &self.checkpoint;
        let pacing = self.pacing.as_deref();
        let mut writer = self.storage.writer(&self.destination)?;
        loop {
            if cancel.load(Ordering::Relaxed) {
                return Err(TransferError::Cancelled);
            }
            if segment.remaining() == 0 {
                segment.status = SegmentStatus::Complete;
                checkpoint.record(&segment);
                self.storage.sync(&self.destination)?;
                return Ok(SegmentOutcome::Done(segment));
            }
            let range = ByteRange::new(segment.file_offset(), segment.range.end);
            let fetch = match self.representation.as_ref() {
                Some(expected) => self.http.get_matching(&self.url, Some(range), expected),
                None => self.http.get(&self.url, Some(range)),
            };
            let mut response = match cancellable(fetch, cancel).await {
                Ok(Ok(response)) => response,
                Ok(Err(HttpError::Status(429))) => return Ok(rate_limited(segment, checkpoint)),
                Ok(Err(error)) => return Err(TransferError::Http(error)),
                Err(error) => return Err(error),
            };
            match response.status {
                206 if response.total_size.is_some_and(|total| total != self.total) => {
                    return Err(HttpError::Status(412).into());
                }
                206 => {}
                200 => return Err(HttpError::Status(412).into()),
                416 => {
                    if segment.offset == segment.range.len() {
                        segment.status = SegmentStatus::Complete;
                        checkpoint.record(&segment);
                        return Ok(SegmentOutcome::Done(segment));
                    }
                    if segment.offset == 0 {
                        return Err(TransferError::Http(HttpError::Status(416)));
                    }
                    segment.offset = 0;
                    segment.status = SegmentStatus::Pending;
                    checkpoint.record(&segment);
                    continue;
                }
                429 => return Ok(rate_limited(segment, checkpoint)),
                status => return Err(TransferError::Http(HttpError::Status(status))),
            }
            let before = segment.offset;
            while let Some(chunk) = cancellable(response.body.next_chunk(), cancel).await?? {
                if cancel.load(Ordering::Relaxed) {
                    return Err(TransferError::Cancelled);
                }
                if chunk.is_empty() {
                    continue;
                }
                let length = u64::try_from(chunk.len()).unwrap_or(u64::MAX);
                if length > segment.remaining() {
                    return Err(TransferError::Http(HttpError::Body(
                        "segment write exceeded its range".to_owned(),
                    )));
                }
                let mut remaining = chunk.as_ref();
                while let Some(length) = std::num::NonZeroUsize::new(remaining.len()) {
                    let granted = super::granted_length(pacing, self.id, length, cancel).await?;
                    let (part, rest) = remaining.split_at(granted);
                    writer.write_at(segment.file_offset(), part)?;
                    let length = u64::try_from(granted).unwrap_or(u64::MAX);
                    if !segment.advance(length) {
                        return Err(TransferError::Http(HttpError::Body(
                            "segment write exceeded its range".to_owned(),
                        )));
                    }
                    checkpoint.record(&segment);
                    let _ = progress.send(length);
                    remaining = rest;
                }
            }
            if segment.offset == before {
                return Err(TransferError::Http(HttpError::Body(
                    "server returned an empty segment body".to_owned(),
                )));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reducing_to_one_does_not_spend_a_retry() {
        let concurrency = SharedConcurrency::new(2);
        let mut retries = HashMap::new();
        let segment = Segment::new(0, ByteRange::new(0, 10));

        assert_eq!(
            rate_limit_retry(&concurrency, &mut retries, &segment, 0).unwrap(),
            1
        );
        assert!(retries.is_empty());
    }

    #[test]
    fn rate_limit_retry_budget_resets_when_offset_changes() {
        let concurrency = SharedConcurrency::new(1);
        let mut retries = HashMap::new();
        let mut segment = Segment::new(0, ByteRange::new(0, 10));

        rate_limit_retry(&concurrency, &mut retries, &segment, 1).unwrap();
        assert!(matches!(
            rate_limit_retry(&concurrency, &mut retries, &segment, 1),
            Err(TransferError::Http(HttpError::Status(429)))
        ));

        segment.offset += 1;
        assert!(rate_limit_retry(&concurrency, &mut retries, &segment, 1).is_ok());
    }

    #[derive(Default)]
    struct RecordingSink {
        snapshots: Mutex<Vec<Vec<Segment>>>,
        events: Arc<Mutex<Vec<&'static str>>>,
    }

    impl SegmentCheckpoint for RecordingSink {
        fn checkpoint(&self, _id: DownloadId, segments: &[Segment]) {
            self.events.lock().expect("lock").push("save");
            self.snapshots.lock().expect("lock").push(segments.to_vec());
        }
    }

    #[tokio::test]
    async fn records_coalesce_until_one_sync_then_save() {
        let first = Segment::new(0, ByteRange::new(0, 10));
        let second = Segment::new(1, ByteRange::new(10, 20));
        let sink = Arc::new(RecordingSink::default());
        let storage: Arc<dyn StoragePort> = Arc::new(VecStorage {
            events: Arc::clone(&sink.events),
            ..VecStorage::default()
        });
        let destination = Path::new("download");
        let checkpoint = Checkpoint {
            id: DownloadId::from_uuid(uuid::Uuid::from_u128(1)),
            sink: Some(Arc::clone(&sink) as Arc<dyn SegmentCheckpoint>),
            state: Mutex::new(CheckpointState {
                segments: vec![first, second],
                dirty: false,
            }),
        };
        let mut updated = first;
        updated.offset = 4;
        updated.status = SegmentStatus::Running;

        checkpoint.record(&updated);

        assert!(sink.snapshots.lock().expect("lock").is_empty());

        for _ in 0..2 {
            checkpoint
                .flush(&storage, destination, FlushMode::DirtyOnly)
                .await
                .expect("flush");
        }

        assert_eq!(
            *sink.snapshots.lock().expect("lock"),
            [vec![updated, second]]
        );
        assert_eq!(*sink.events.lock().expect("lock"), ["sync", "save"]);
    }

    #[tokio::test]
    async fn failed_final_sync_keeps_previous_checkpoint_and_allows_retry() {
        let segment = Segment::new(0, ByteRange::new(0, 10));
        let sink = Arc::new(RecordingSink::default());
        let fake = Arc::new(VecStorage::default());
        let storage: Arc<dyn StoragePort> = fake.clone();
        let destination = Path::new("download");
        let checkpoint = Checkpoint {
            id: DownloadId::from_uuid(uuid::Uuid::from_u128(1)),
            sink: Some(sink.clone()),
            state: Mutex::new(CheckpointState {
                segments: vec![segment],
                dirty: false,
            }),
        };
        checkpoint.record(&segment);
        checkpoint
            .flush(&storage, destination, FlushMode::DirtyOnly)
            .await
            .expect("initial checkpoint");

        let mut complete = segment;
        assert!(complete.advance(10));
        checkpoint.record(&complete);
        fake.fail_sync.store(true, Ordering::Relaxed);

        assert!(checkpoint
            .flush(&storage, destination, FlushMode::Final)
            .await
            .is_err());
        assert_eq!(*sink.snapshots.lock().expect("lock"), [vec![segment]]);

        fake.fail_sync.store(false, Ordering::Relaxed);
        checkpoint
            .flush(&storage, destination, FlushMode::DirtyOnly)
            .await
            .expect("retry checkpoint");
        assert_eq!(
            *sink.snapshots.lock().expect("lock"),
            [vec![segment], vec![complete]]
        );
    }

    use std::sync::atomic::AtomicUsize;

    use bytes::Bytes;
    use tokio::sync::Semaphore;

    use crate::ports::fs::StorageError;
    use crate::ports::net::{HeadResponse, HttpFuture, HttpResponse, ResponseBody};

    #[derive(Default)]
    struct VecStorage {
        data: Mutex<Vec<u8>>,
        events: Arc<Mutex<Vec<&'static str>>>,
        fail_sync: AtomicBool,
    }

    impl StoragePort for VecStorage {
        fn preallocate(&self, _path: &Path, size: u64) -> Result<(), StorageError> {
            self.data.lock().expect("lock").resize(size as usize, 0);
            Ok(())
        }

        fn writer(
            &self,
            path: &Path,
        ) -> Result<Box<dyn crate::ports::fs::OffsetWriter + '_>, StorageError> {
            Ok(Box::new(crate::ports::fs::PortWriter::new(self, path)))
        }

        fn write_at(&self, _path: &Path, offset: u64, data: &[u8]) -> Result<(), StorageError> {
            let mut current = self.data.lock().expect("lock");
            let start = offset as usize;
            let end = start + data.len();
            if current.len() < end {
                current.resize(end, 0);
            }
            current[start..end].copy_from_slice(data);
            Ok(())
        }

        fn append(&self, _path: &Path, data: &[u8]) -> Result<(), StorageError> {
            self.data.lock().expect("lock").extend_from_slice(data);
            Ok(())
        }

        fn sync(&self, _path: &Path) -> Result<(), StorageError> {
            self.events.lock().expect("lock").push("sync");
            if self.fail_sync.load(Ordering::Relaxed) {
                return Err(StorageError::Io("sync failed".to_owned()));
            }
            Ok(())
        }

        fn truncate(&self, _path: &Path, size: u64) -> Result<(), StorageError> {
            self.data.lock().expect("lock").resize(size as usize, 0);
            Ok(())
        }

        fn rename_no_replace(&self, _from: &Path, _to: &Path) -> Result<(), StorageError> {
            Err(StorageError::Io("rename not supported".to_owned()))
        }

        fn delete(&self, _path: &Path) -> Result<(), StorageError> {
            self.data.lock().expect("lock").clear();
            Ok(())
        }

        fn len(&self, _path: &Path) -> Result<u64, StorageError> {
            Ok(self.data.lock().expect("lock").len() as u64)
        }
    }

    struct ChunkBody {
        chunk: Option<Vec<u8>>,
        gate: Option<Arc<Semaphore>>,
    }

    impl ResponseBody for ChunkBody {
        fn next_chunk(&mut self) -> HttpFuture<'_, Result<Option<Bytes>, HttpError>> {
            let gate = self.gate.take();
            let chunk = self.chunk.take();
            Box::pin(async move {
                if let Some(gate) = gate {
                    let _ = gate.acquire().await;
                }
                Ok(chunk.map(Bytes::from))
            })
        }
    }

    struct LimitedOnceHttp {
        data: Vec<u8>,
        limited: AtomicBool,
        requests: Mutex<Vec<u64>>,
    }

    impl LimitedOnceHttp {
        fn new(data: Vec<u8>) -> Self {
            Self {
                data,
                limited: AtomicBool::new(false),
                requests: Mutex::new(Vec::new()),
            }
        }
    }

    impl HttpPort for LimitedOnceHttp {
        fn head<'a>(&'a self, _url: &'a Url) -> HttpFuture<'a, Result<HeadResponse, HttpError>> {
            Box::pin(async { Err(HttpError::Status(404)) })
        }

        fn get<'a>(
            &'a self,
            _url: &'a Url,
            range: Option<ByteRange>,
        ) -> HttpFuture<'a, Result<HttpResponse, HttpError>> {
            let range = range.expect("range request");
            self.requests.lock().expect("lock").push(range.start);
            if range.start == 0 && !self.limited.swap(true, Ordering::SeqCst) {
                return Box::pin(async { Err(HttpError::Status(429)) });
            }
            let body = self
                .data
                .get(range.start as usize..range.end as usize)
                .unwrap_or(&[])
                .to_vec();
            Box::pin(async move {
                Ok(HttpResponse {
                    status: 206,
                    total_size: Some(12),
                    body: Box::new(ChunkBody {
                        chunk: Some(body),
                        gate: None,
                    }),
                })
            })
        }
    }

    struct FirstSlicePacing(AtomicUsize);

    impl Pacing for FirstSlicePacing {
        fn pace<'a>(&'a self, _id: DownloadId, _bytes: u64) -> crate::dispatch::BoxFuture<'a, ()> {
            Box::pin(async {})
        }

        fn grant<'a>(
            &'a self,
            _id: DownloadId,
            requested: std::num::NonZeroUsize,
        ) -> crate::dispatch::BoxFuture<'a, std::num::NonZeroUsize> {
            Box::pin(async move {
                if self.0.fetch_add(1, Ordering::SeqCst) > 0 {
                    std::future::pending::<()>().await;
                }
                std::num::NonZeroUsize::new(requested.get().min(4)).expect("nonzero")
            })
        }
    }

    #[tokio::test]
    async fn cancelled_segment_checkpoints_only_written_slices() {
        let id = DownloadId::from_uuid(uuid::Uuid::from_u128(1));
        let segment = Segment::new(0, ByteRange::new(0, 8));
        let http = LimitedOnceHttp::new(b"abcdefgh".to_vec());
        http.limited.store(true, Ordering::SeqCst);
        let storage = Arc::new(VecStorage::default());
        let destination = PathBuf::from("file.bin");
        let url = Url::parse("https://example.test/file.bin").expect("url");
        let checkpoint = Arc::new(Checkpoint {
            id,
            sink: None,
            state: Mutex::new(CheckpointState {
                segments: vec![segment],
                dirty: false,
            }),
        });
        let pacing = FirstSlicePacing(AtomicUsize::new(0));
        let cancel = Arc::new(AtomicBool::new(false));
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        let context = Context {
            id,
            http: Arc::new(http),
            storage: storage.clone(),
            url,
            representation: None,
            destination,
            total: 12,
            cancel: Arc::clone(&cancel),
            progress: sender,
            checkpoint: Arc::clone(&checkpoint),
            pacing: Some(Arc::new(pacing)),
        };
        let future = context.download_segment(segment);
        tokio::pin!(future);
        tokio::select! {
            biased;
            _ = &mut future => panic!("segment finished prematurely"),
            _ = tokio::task::yield_now() => {}
        }
        assert_eq!(receiver.try_recv().expect("first slice"), 4);
        cancel.store(true, Ordering::SeqCst);
        assert!(matches!(future.await, Err(TransferError::Cancelled)));
        assert_eq!(checkpoint.state.lock().expect("lock").segments[0].offset, 4);
        assert_eq!(storage.data.lock().expect("lock").as_slice(), b"abcd");
        assert!(receiver.try_recv().is_err());
    }

    struct PartialHttp {
        body: &'static [u8],
        total: u64,
    }

    impl HttpPort for PartialHttp {
        fn head<'a>(&'a self, _url: &'a Url) -> HttpFuture<'a, Result<HeadResponse, HttpError>> {
            Box::pin(async { Err(HttpError::Status(404)) })
        }

        fn get<'a>(
            &'a self,
            _url: &'a Url,
            _range: Option<ByteRange>,
        ) -> HttpFuture<'a, Result<HttpResponse, HttpError>> {
            Box::pin(async move {
                Ok(HttpResponse {
                    status: 206,
                    total_size: Some(self.total),
                    body: Box::new(ChunkBody {
                        chunk: Some(self.body.to_vec()),
                        gate: None,
                    }),
                })
            })
        }
    }

    #[tokio::test]
    async fn oversized_response_is_rejected_before_writing_outside_segment() {
        let result = rejected_segment(PartialHttp {
            body: b"oversized",
            total: 4,
        })
        .await;
        assert!(matches!(
            result,
            Err(TransferError::Http(HttpError::Body(_)))
        ));
    }

    #[tokio::test]
    async fn correct_range_length_with_wrong_resource_total_is_rejected() {
        let result = rejected_segment(PartialHttp {
            body: b"abcd",
            total: 8,
        })
        .await;
        assert!(matches!(
            result,
            Err(TransferError::Http(HttpError::Status(412)))
        ));
    }

    async fn rejected_segment(http: PartialHttp) -> Result<SegmentOutcome, TransferError> {
        let id = DownloadId::from_uuid(uuid::Uuid::from_u128(1));
        let segment = Segment::new(0, ByteRange::new(0, 4));
        let storage = Arc::new(VecStorage::default());
        let destination = PathBuf::from("file.bin");
        let url = Url::parse("https://example.test/file.bin").expect("url");
        let checkpoint = Checkpoint {
            id,
            sink: None,
            state: Mutex::new(CheckpointState {
                segments: vec![segment],
                dirty: false,
            }),
        };
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        let context = Context {
            id,
            http: Arc::new(http),
            storage: storage.clone(),
            url,
            representation: None,
            destination,
            total: 4,
            cancel: Arc::new(AtomicBool::new(false)),
            progress: sender,
            checkpoint: Arc::new(checkpoint),
            pacing: None,
        };
        let result = context.download_segment(segment).await;
        assert!(storage.data.lock().expect("lock").is_empty());
        assert!(receiver.try_recv().is_err());
        result
    }

    #[tokio::test]
    async fn rate_limit_reduces_concurrency_and_preserves_offsets() {
        let data: Vec<u8> = (0..12).collect();
        let http: Arc<dyn HttpPort> = Arc::new(LimitedOnceHttp::new(data.clone()));
        let storage = Arc::new(VecStorage::default());
        let cancel = Arc::new(AtomicBool::new(false));
        let concurrency = Arc::new(SharedConcurrency::new(3));
        let (sender, _receiver) = tokio::sync::mpsc::unbounded_channel();
        let request = SegmentRequest {
            id: DownloadId::from_uuid(uuid::Uuid::from_u128(1)),
            url: Url::parse("https://example.test/file.bin").expect("url"),
            representation: None,
            destination: PathBuf::from("file.bin"),
            segments: vec![
                Segment::new(0, ByteRange::new(0, 4)),
                Segment::new(1, ByteRange::new(4, 8)),
                Segment::new(2, ByteRange::new(8, 12)),
            ],
        };
        let options = SegmentOptions {
            checkpoint: None,
            pacing: None,
            checkpoint_interval: Duration::from_millis(1),
            concurrency: Arc::clone(&concurrency),
            rate_limit_backoff: Duration::ZERO,
            max_rate_limit_retries_at_min: 3,
        };

        let finished = run(http, storage.clone(), request, cancel, sender, options)
            .await
            .expect("transfer");

        assert!(concurrency.adjusted());
        assert_eq!(concurrency.current(), 2);
        assert_eq!(concurrency.configured(), 3);
        assert_eq!(concurrency.running(), 0);
        assert_eq!(finished.len(), 3);
        assert!(finished
            .iter()
            .all(|segment| segment.status == SegmentStatus::Complete));
        assert_eq!(storage.data.lock().expect("lock").as_slice(), data);
    }

    struct ActiveFirstHttp {
        data: Vec<u8>,
        gate: Arc<Semaphore>,
        limited: AtomicBool,
        starts: tokio::sync::mpsc::UnboundedSender<u64>,
    }

    impl HttpPort for ActiveFirstHttp {
        fn head<'a>(&'a self, _url: &'a Url) -> HttpFuture<'a, Result<HeadResponse, HttpError>> {
            Box::pin(async { Err(HttpError::Status(404)) })
        }

        fn get<'a>(
            &'a self,
            _url: &'a Url,
            range: Option<ByteRange>,
        ) -> HttpFuture<'a, Result<HttpResponse, HttpError>> {
            let range = range.expect("range request");
            let _ = self.starts.send(range.start);
            if range.start == 0 && !self.limited.swap(true, Ordering::SeqCst) {
                return Box::pin(async { Err(HttpError::Status(429)) });
            }
            let body = self
                .data
                .get(range.start as usize..range.end as usize)
                .unwrap_or(&[])
                .to_vec();
            let gate = (range.start == 4).then(|| Arc::clone(&self.gate));
            Box::pin(async move {
                Ok(HttpResponse {
                    status: 206,
                    total_size: Some(12),
                    body: Box::new(ChunkBody {
                        chunk: Some(body),
                        gate,
                    }),
                })
            })
        }
    }

    #[tokio::test]
    async fn rate_limit_waits_for_active_segments_before_launching_queued_work() {
        let data: Vec<u8> = (0..12).collect();
        let gate = Arc::new(Semaphore::new(0));
        let (starts, mut started) = tokio::sync::mpsc::unbounded_channel();
        let http: Arc<dyn HttpPort> = Arc::new(ActiveFirstHttp {
            data: data.clone(),
            gate: Arc::clone(&gate),
            limited: AtomicBool::new(false),
            starts,
        });
        let storage = Arc::new(VecStorage::default());
        let cancel = Arc::new(AtomicBool::new(false));
        let concurrency = Arc::new(SharedConcurrency::new(2));
        let (sender, _receiver) = tokio::sync::mpsc::unbounded_channel();
        let request = SegmentRequest {
            id: DownloadId::from_uuid(uuid::Uuid::from_u128(1)),
            url: Url::parse("https://example.test/file.bin").expect("url"),
            representation: None,
            destination: PathBuf::from("file.bin"),
            segments: vec![
                Segment::new(0, ByteRange::new(0, 4)),
                Segment::new(1, ByteRange::new(4, 8)),
                Segment::new(2, ByteRange::new(8, 12)),
            ],
        };
        let options = SegmentOptions {
            checkpoint: None,
            pacing: None,
            checkpoint_interval: Duration::from_millis(1),
            concurrency: Arc::clone(&concurrency),
            rate_limit_backoff: Duration::ZERO,
            max_rate_limit_retries_at_min: 3,
        };
        let handle = tokio::spawn(run(http, storage.clone(), request, cancel, sender, options));

        assert_eq!(started.recv().await, Some(0));
        assert_eq!(started.recv().await, Some(4));
        assert!(
            tokio::time::timeout(Duration::from_millis(50), started.recv())
                .await
                .is_err()
        );
        gate.add_permits(1);
        assert_eq!(started.recv().await, Some(8));
        assert_eq!(started.recv().await, Some(0));
        let finished = tokio::time::timeout(Duration::from_secs(1), handle)
            .await
            .expect("timeout")
            .expect("join")
            .expect("transfer");

        assert_eq!(finished.len(), 3);
        assert_eq!(concurrency.current(), 1);
        assert_eq!(concurrency.configured(), 2);
        assert_eq!(concurrency.running(), 0);
        assert_eq!(storage.data.lock().expect("lock").as_slice(), data);
    }

    struct AlwaysLimitedHttp {
        requests: AtomicUsize,
    }

    impl HttpPort for AlwaysLimitedHttp {
        fn head<'a>(&'a self, _url: &'a Url) -> HttpFuture<'a, Result<HeadResponse, HttpError>> {
            Box::pin(async { Err(HttpError::Status(404)) })
        }

        fn get<'a>(
            &'a self,
            _url: &'a Url,
            _range: Option<ByteRange>,
        ) -> HttpFuture<'a, Result<HttpResponse, HttpError>> {
            self.requests.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Err(HttpError::Status(429)) })
        }
    }

    #[tokio::test]
    async fn repeated_rate_limits_stop_at_minimum_with_bounded_retries() {
        let http: Arc<dyn HttpPort> = Arc::new(AlwaysLimitedHttp {
            requests: AtomicUsize::new(0),
        });
        let storage = Arc::new(VecStorage::default());
        let cancel = Arc::new(AtomicBool::new(false));
        let concurrency = Arc::new(SharedConcurrency::new(3));
        let (sender, _receiver) = tokio::sync::mpsc::unbounded_channel();
        let request = SegmentRequest {
            id: DownloadId::from_uuid(uuid::Uuid::from_u128(1)),
            url: Url::parse("https://example.test/file.bin").expect("url"),
            representation: None,
            destination: PathBuf::from("file.bin"),
            segments: vec![
                Segment::new(0, ByteRange::new(0, 2)),
                Segment::new(1, ByteRange::new(2, 4)),
            ],
        };
        let options = SegmentOptions {
            checkpoint: None,
            pacing: None,
            checkpoint_interval: Duration::from_millis(1),
            concurrency: Arc::clone(&concurrency),
            rate_limit_backoff: Duration::ZERO,
            max_rate_limit_retries_at_min: 1,
        };

        let result = tokio::time::timeout(
            Duration::from_secs(1),
            run(http, storage, request, cancel, sender, options),
        )
        .await
        .expect("timeout");

        assert!(matches!(
            result,
            Err(TransferError::Http(HttpError::Status(429)))
        ));
        assert_eq!(concurrency.current(), 1);
        assert!(concurrency.adjusted());
    }

    #[tokio::test]
    async fn cancellation_interrupts_rate_limit_backoff() {
        let http = Arc::new(AlwaysLimitedHttp {
            requests: AtomicUsize::new(0),
        });
        let http_port: Arc<dyn HttpPort> = Arc::clone(&http) as Arc<dyn HttpPort>;
        let storage = Arc::new(VecStorage::default());
        let cancel = Arc::new(AtomicBool::new(false));
        let concurrency = Arc::new(SharedConcurrency::new(1));
        let (sender, _receiver) = tokio::sync::mpsc::unbounded_channel();
        let request = SegmentRequest {
            id: DownloadId::from_uuid(uuid::Uuid::from_u128(1)),
            url: Url::parse("https://example.test/file.bin").expect("url"),
            representation: None,
            destination: PathBuf::from("file.bin"),
            segments: vec![Segment::new(0, ByteRange::new(0, 2))],
        };
        let options = SegmentOptions {
            checkpoint: None,
            pacing: None,
            checkpoint_interval: Duration::from_millis(1),
            concurrency,
            rate_limit_backoff: Duration::from_secs(10),
            max_rate_limit_retries_at_min: 3,
        };
        let handle = tokio::spawn(run(
            http_port,
            storage,
            request,
            Arc::clone(&cancel),
            sender,
            options,
        ));
        while http.requests.load(Ordering::SeqCst) == 0 {
            tokio::task::yield_now().await;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
        cancel.store(true, Ordering::SeqCst);

        let result = tokio::time::timeout(Duration::from_secs(1), handle)
            .await
            .expect("timeout")
            .expect("join");

        assert!(matches!(result, Err(TransferError::Cancelled)));
    }

    #[tokio::test]
    async fn rate_limited_segment_keeps_offset_and_pending_status() {
        let mut segment = Segment::new(0, ByteRange::new(0, 10));
        segment.offset = 4;
        segment.status = SegmentStatus::Running;
        let sink = Arc::new(RecordingSink::default());
        let checkpoint = Checkpoint {
            id: DownloadId::from_uuid(uuid::Uuid::from_u128(1)),
            sink: Some(Arc::clone(&sink) as Arc<dyn SegmentCheckpoint>),
            state: Mutex::new(CheckpointState {
                segments: vec![segment],
                dirty: false,
            }),
        };

        let outcome = rate_limited(segment, &checkpoint);
        let storage: Arc<dyn StoragePort> = Arc::new(VecStorage::default());
        checkpoint
            .flush(&storage, Path::new("download"), FlushMode::DirtyOnly)
            .await
            .expect("flush");

        let SegmentOutcome::RateLimited(requeued) = outcome else {
            panic!("expected rate limited outcome");
        };
        assert_eq!(requeued.offset, 4);
        assert_eq!(requeued.status, SegmentStatus::Pending);
        let snapshots = sink.snapshots.lock().expect("lock");
        assert_eq!(snapshots.len(), 1);
        assert_eq!(snapshots[0][0].offset, 4);
        assert_eq!(snapshots[0][0].status, SegmentStatus::Pending);
    }
}
