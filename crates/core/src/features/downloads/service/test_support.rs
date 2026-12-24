//! In-memory fakes and fixtures shared by the downloads service tests.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use time::OffsetDateTime;
use tokio::sync::{mpsc, Semaphore};
use url::Url;

use super::*;
use crate::clock::Clock;
use crate::features::downloads::model::filename::{filename_from_url, FALLBACK_FILENAME};
use crate::features::downloads::model::queue::Queue;
use crate::features::downloads::model::segment::Segment;
use crate::features::downloads::ports::{DownloadStatePersistence, FileProbe, SegmentPersistence};
use crate::features::downloads::segment_store::SegmentLoad;
use crate::features::downloads::state_store::RestoredDownloads;
use crate::features::video_downloads::{
    HlsPlaylist, VideoEngine, VideoError, VideoFormat, VideoFuture, VideoProgress, VideoRequest,
};
use crate::ports::fs::StorageError;
use crate::ports::net::{
    ByteRange, HeadResponse, HttpError, HttpFuture, HttpOrigin, HttpResponse, ResponseBody,
};

#[derive(Debug)]
pub(super) struct FixedClock(pub(super) OffsetDateTime);

impl Clock for FixedClock {
    fn now(&self) -> OffsetDateTime {
        self.0
    }
}

#[derive(Debug, Default)]
pub(super) struct MemoryState {
    pub(super) queue: Mutex<Option<Queue>>,
    pub(super) saves: AtomicUsize,
    pub(super) warning: Mutex<Option<&'static str>>,
    pub(super) fail_save: AtomicBool,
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
        if self.fail_save.load(Ordering::SeqCst) {
            return Err(DownloadError::Storage("state save failed".to_owned()));
        }
        *self.queue.lock().expect("lock") = Some(queue.clone());
        self.saves.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

#[derive(Debug, Default)]
pub(super) struct MemorySegments {
    pub(super) stored: Mutex<HashMap<DownloadId, Vec<Segment>>>,
    pub(super) saves: AtomicUsize,
    pub(super) deletes: AtomicUsize,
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
pub(super) struct MemoryStorage {
    pub(super) files: Mutex<HashMap<PathBuf, Vec<u8>>>,
    pub(super) fail_writes: Mutex<bool>,
    pub(super) fail_publication_check: Mutex<bool>,
}

impl MemoryStorage {
    pub(super) fn contents(&self, path: &Path) -> Option<Vec<u8>> {
        self.files.lock().expect("lock").get(path).cloned()
    }
}

impl StoragePort for MemoryStorage {
    fn check_publication(&self, _output: &Path) -> Result<(), StorageError> {
        if *self.fail_publication_check.lock().expect("lock") {
            return Err(StorageError::Io("publication unsupported".to_owned()));
        }
        Ok(())
    }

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
pub(super) struct MemoryProbe {
    pub(super) existing: Mutex<HashSet<PathBuf>>,
}

impl FileProbe for MemoryProbe {
    fn exists(&self, path: &Path) -> Result<bool, StorageError> {
        Ok(self.existing.lock().expect("lock").contains(path))
    }
}

#[derive(Debug, Default)]
pub(super) struct SequentialIds(AtomicU64);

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

pub(super) struct MemoryHttp {
    pub(super) etag: Mutex<Option<&'static str>>,
    pub(super) total: Option<u64>,
    pub(super) content_type: Option<String>,
    pub(super) filename: Option<String>,
    pub(super) supports_ranges: bool,
    pub(super) chunks: Vec<Vec<u8>>,
    pub(super) data: Vec<u8>,
    pub(super) status: AtomicU16,
    pub(super) get_error: Mutex<Option<HttpError>>,
    pub(super) interrupt: AtomicUsize,
    pub(super) rate_limit_once: AtomicBool,
    pub(super) requests: Mutex<Vec<Option<ByteRange>>>,
    pub(super) head_requests: AtomicUsize,
    pub(super) signal: Option<mpsc::UnboundedSender<()>>,
    pub(super) gate: Option<Arc<Semaphore>>,
    pub(super) blocked_heads: HashSet<String>,
    pub(super) head_started: Option<mpsc::UnboundedSender<String>>,
}

impl MemoryHttp {
    fn representation(&self, url: &Url) -> Option<crate::ports::net::Representation> {
        crate::ports::net::Representation::new(url.clone(), (*self.etag.lock().expect("lock"))?)
    }

    pub(super) fn new(chunks: Vec<Vec<u8>>) -> Self {
        let data = chunks.concat();
        let total = data.len();
        Self {
            etag: Mutex::new(Some("\"original\"")),
            total: Some(u64::try_from(total).expect("fits")),
            content_type: None,
            filename: None,
            supports_ranges: false,
            chunks,
            data,
            status: AtomicU16::new(200),
            get_error: Mutex::new(None),
            interrupt: AtomicUsize::new(0),
            rate_limit_once: AtomicBool::new(false),
            requests: Mutex::new(Vec::new()),
            head_requests: AtomicUsize::new(0),
            signal: None,
            gate: None,
            blocked_heads: HashSet::new(),
            head_started: None,
        }
    }

    pub(super) fn ranges(mut self, supports: bool) -> Self {
        self.supports_ranges = supports;
        self
    }

    pub(super) fn interrupt_once(&self) {
        self.interrupt.store(1, Ordering::SeqCst);
    }

    pub(super) fn rate_limit_once(&self) {
        self.rate_limit_once.store(true, Ordering::SeqCst);
    }

    pub(super) fn gated(mut self, signal: mpsc::UnboundedSender<()>, gate: Arc<Semaphore>) -> Self {
        self.signal = Some(signal);
        self.gate = Some(gate);
        self
    }

    pub(super) fn blocking_head(
        mut self,
        url: &str,
        started: mpsc::UnboundedSender<String>,
    ) -> Self {
        self.blocked_heads.insert(url.to_owned());
        self.head_started = Some(started);
        self
    }

    pub(super) fn fail_with(&self, status: u16) {
        self.status.store(status, Ordering::SeqCst);
    }

    pub(super) fn succeed(&self) {
        self.status.store(200, Ordering::SeqCst);
    }
}

impl HttpPort for MemoryHttp {
    fn head(&self, url: &Url) -> HttpFuture<'_, Result<HeadResponse, HttpError>> {
        self.head_requests.fetch_add(1, Ordering::Relaxed);
        let response = HeadResponse {
            total_size: self.total,
            content_type: self.content_type.clone(),
            filename: Some(
                self.filename
                    .clone()
                    .or_else(|| filename_from_url(url))
                    .unwrap_or_else(|| FALLBACK_FILENAME.to_owned()),
            ),
            supports_ranges: self.supports_ranges,
            representation: self.representation(url),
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

    fn get_matching<'a>(
        &'a self,
        url: &'a Url,
        range: Option<ByteRange>,
        expected: &'a crate::ports::net::Representation,
    ) -> HttpFuture<'a, Result<HttpResponse, HttpError>> {
        if self.representation(url).as_ref() != Some(expected) {
            self.requests.lock().expect("lock").push(range);
            return Box::pin(async { Err(HttpError::Status(412)) });
        }
        self.get(url, range)
    }

    fn get_full<'a>(
        &'a self,
        url: &'a Url,
    ) -> HttpFuture<'a, Result<(HttpResponse, Option<crate::ports::net::Representation>), HttpError>>
    {
        Box::pin(async move { Ok((self.get(url, None).await?, self.representation(url))) })
    }

    fn get(
        &self,
        _url: &Url,
        range: Option<ByteRange>,
    ) -> HttpFuture<'_, Result<HttpResponse, HttpError>> {
        self.requests.lock().expect("lock").push(range);
        if let Some(error) = self.get_error.lock().expect("lock").clone() {
            return Box::pin(async { Err(error) });
        }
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

pub(super) struct Fixture {
    pub(super) service: DownloadsService,
    pub(super) state: Arc<MemoryState>,
    pub(super) segments: Arc<MemorySegments>,
    pub(super) storage: Arc<MemoryStorage>,
    pub(super) http: Arc<MemoryHttp>,
    pub(super) probe: Arc<MemoryProbe>,
    pub(super) events: Arc<EventBus>,
}

pub(super) fn fixture_with_segment_count(
    http: MemoryHttp,
    max_concurrent: u32,
    segment_count: u32,
) -> Fixture {
    make_fixture(http, max_concurrent, segment_count, false)
}

pub(super) fn video_fixture() -> Fixture {
    make_fixture(MemoryHttp::new(Vec::new()), 1, 1, true)
}

struct MemoryVideo(Arc<MemoryStorage>);

pub(super) const VIDEO_BYTES: &[u8] = b"muxed video";
pub(super) const VIDEO_OPTION: VideoOption = VideoOption {
    resolution: Some(720),
    estimated_bytes: Some(8192),
    duration: Some(Duration::from_secs(4)),
};

impl VideoTransfer for MemoryVideo {
    fn inspect_hls<'a>(
        &'a self,
        _url: &'a Url,
        _origin: Option<&'a HttpOrigin>,
    ) -> VideoFuture<'a, HlsPlaylist> {
        Box::pin(async { Err(VideoError::Unsupported) })
    }

    fn inspect_dash<'a>(
        &'a self,
        _url: &'a Url,
        _origin: Option<&'a HttpOrigin>,
    ) -> VideoFuture<'a, Option<Duration>> {
        Box::pin(async { Ok(VIDEO_OPTION.duration) })
    }

    fn options<'a>(
        &'a self,
        _url: &'a Url,
        _format: VideoFormat,
        _origin: Option<&'a HttpOrigin>,
        _variant: Option<&'a Url>,
    ) -> VideoFuture<'a, Vec<VideoOption>> {
        Box::pin(async { Ok(vec![VIDEO_OPTION]) })
    }

    fn transfer<'a>(
        &'a self,
        request: &'a VideoRequest,
        _cancel: &'a Arc<AtomicBool>,
        _progress: &'a (dyn Fn(VideoProgress) + Send + Sync),
    ) -> VideoFuture<'a, u64> {
        Box::pin(async move {
            self.0
                .write_at(&request.output, 0, VIDEO_BYTES)
                .expect("write video partial");
            Ok(VIDEO_BYTES.len() as u64)
        })
    }

    fn remove_staging(&self, _id: DownloadId) -> VideoFuture<'_, ()> {
        Box::pin(async { Ok(()) })
    }
}

pub(super) fn enqueue_video() -> EnqueueDownload {
    let mut command = enqueue("https://example.test/watch");
    command.video = Some(VideoSource {
        format: VideoFormat::Dash,
        resolution: Some(720),
        origin: None,
        hls_variant: None,
        audio_only: false,
    });
    command
}

fn make_fixture(
    http: MemoryHttp,
    max_concurrent: u32,
    segment_count: u32,
    fake_video: bool,
) -> Fixture {
    let http = Arc::new(http);
    let state = Arc::new(MemoryState::default());
    let segments = Arc::new(MemorySegments::default());
    let storage = Arc::new(MemoryStorage::default());
    let probe = Arc::new(MemoryProbe::default());
    let events = Arc::new(EventBus::new(256));
    let http_port: Arc<dyn HttpPort> = http.clone();
    let bandwidth = Arc::new(BandwidthGovernor::new(None));
    let video: Arc<dyn VideoTransfer> = if fake_video {
        Arc::new(MemoryVideo(storage.clone()))
    } else {
        Arc::new(VideoEngine::new(
            Arc::clone(&http_port),
            bandwidth.clone(),
            PathBuf::from("video-segments"),
        ))
    };
    let ports = DownloadsPorts {
        state: Arc::clone(&state) as Arc<dyn DownloadStatePersistence>,
        segments: Arc::clone(&segments) as Arc<dyn SegmentPersistence>,
        video,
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
        bandwidth,
    };
    Fixture {
        service: DownloadsService::new(ports),
        state,
        segments,
        storage,
        http,
        probe,
        events,
    }
}

pub(super) fn fixture(http: MemoryHttp, max_concurrent: u32) -> Fixture {
    fixture_with_segment_count(http, max_concurrent, 1)
}

pub(super) fn destination() -> PathBuf {
    PathBuf::from("downloads").join("file.bin")
}

pub(super) fn part_destination() -> PathBuf {
    PathBuf::from("downloads").join("file.bin.part")
}

pub(super) fn drain(subscription: &mut crate::dispatch::EventSubscription) -> Vec<String> {
    let mut names = Vec::new();
    while let Some(event) = subscription.try_recv() {
        names.push(event.name().to_owned());
    }
    names
}

pub(super) fn enqueue(url: &str) -> EnqueueDownload {
    EnqueueDownload::new(url)
}
