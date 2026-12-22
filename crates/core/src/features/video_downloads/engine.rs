//! Runs parallel media requests and finalizes the staged tracks.

use std::future::Future;
use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use futures_util::stream::{FuturesUnordered, StreamExt};
use tokio::fs::File;
use tokio::io::AsyncWriteExt;
use tokio::time::Instant;
use url::Url;

use super::manifest::{cancelled, check_cancel, Manifests};
use super::staging::{publish, Staging, MAX_RESOURCE_BYTES};
use super::{mux, Plan, Resource, VideoError, VideoFormat, VideoSource};
use crate::ids::DownloadId;
use crate::ports::net::{HttpError, HttpOrigin, HttpPort, Pacing};

/// One run admitted to the shared queue.
pub struct VideoRequest {
    /// Stable download identifier.
    pub id: DownloadId,
    /// Manifest URL.
    pub url: Url,
    /// Selected format and resolution.
    pub source: VideoSource,
    /// Incomplete output in the destination directory.
    pub output: PathBuf,
    /// Maximum active segment requests across all tracks.
    pub parallelism: u32,
}

/// Current state of one video run.
#[derive(Debug, Clone, Copy)]
pub struct VideoProgress {
    /// Bytes in complete staged segments.
    pub downloaded: u64,
    /// Active request count.
    pub active: u32,
    /// Time since this run started.
    pub elapsed: Duration,
    /// Average transfer speed for this run.
    pub speed: u64,
    /// The network transfer is complete and muxing has started.
    pub finalizing: bool,
    /// Existing staging was checked and may differ from saved queue progress.
    pub restored: bool,
}

/// Plans and transfers videos without using the direct-file transfer engine.
pub struct VideoEngine {
    http: Arc<dyn HttpPort>,
    pacing: Arc<dyn Pacing>,
    root: PathBuf,
}

impl VideoEngine {
    /// Uses the HTTP transport and bandwidth budget supplied by the queue.
    #[must_use]
    pub fn new(http: Arc<dyn HttpPort>, pacing: Arc<dyn Pacing>, root: PathBuf) -> Self {
        Self { http, pacing, root }
    }

    /// Returns selectable resolutions in ascending order.
    ///
    /// An empty list means the stream has no declared resolution.
    ///
    /// # Errors
    ///
    /// Returns an error for inaccessible, malformed, or unsupported manifests.
    pub async fn resolutions(
        &self,
        url: &Url,
        format: VideoFormat,
        origin: Option<&HttpOrigin>,
    ) -> Result<Vec<u32>, VideoError> {
        let cancel = AtomicBool::new(false);
        let manifests = Manifests {
            http: &*self.http,
            cancel: &cancel,
            origin,
        };
        let mut resolutions: Vec<_> = manifests
            .plans(url, format, None)
            .await?
            .resolutions
            .into_iter()
            .flatten()
            .collect();
        resolutions.sort_unstable();
        resolutions.dedup();
        Ok(resolutions)
    }

    /// Downloads missing segments, then writes and syncs the incomplete MP4.
    ///
    /// # Errors
    ///
    /// Returns the manifest, transfer, storage, or cancellation error.
    pub async fn transfer(
        &self,
        request: &VideoRequest,
        cancel: &Arc<AtomicBool>,
        progress: &(dyn Fn(VideoProgress) + Send + Sync),
    ) -> Result<u64, VideoError> {
        let started = Instant::now();
        let manifests = Manifests {
            http: &*self.http,
            cancel,
            origin: request.source.origin.as_ref(),
        };
        let plan = manifests
            .plans(
                &request.url,
                request.source.format,
                Some(request.source.resolution),
            )
            .await?
            .selected
            .ok_or(VideoError::ResolutionUnavailable)?;
        let staging = Staging::new(&self.root, request.id);
        staging.prepare(&plan).await?;
        let work = Work {
            engine: self,
            request,
            staging: &staging,
            cancel,
            stopped: AtomicBool::new(false),
            progress,
            started,
        };
        work.download(&plan).await?;
        mux::write_mp4(&plan, &staging, &request.output, cancel).await
    }

    /// Removes staged files for a completed or removed video job.
    ///
    /// # Errors
    ///
    /// Returns an error when the staging directory cannot be deleted.
    pub async fn remove_staging(&self, id: DownloadId) -> Result<(), VideoError> {
        Staging::new(&self.root, id).remove().await
    }
}

struct Work<'a> {
    engine: &'a VideoEngine,
    request: &'a VideoRequest,
    staging: &'a Staging,
    cancel: &'a AtomicBool,
    stopped: AtomicBool,
    progress: &'a (dyn Fn(VideoProgress) + Send + Sync),
    started: Instant,
}

impl Work<'_> {
    async fn download(&self, plan: &Plan) -> Result<(), VideoError> {
        let mut downloaded = 0_u64;
        let mut missing = Vec::new();
        for (index, resource) in resources(plan).enumerate() {
            check_cancel(self.cancel)?;
            if let Some(bytes) = self.staging.completed(index, resource).await? {
                downloaded = downloaded.saturating_add(bytes);
            } else {
                missing.push((index, resource));
            }
        }
        let restored = downloaded;
        self.report(downloaded, restored, 0, false, true);
        let mut missing = missing.into_iter();
        let mut active = FuturesUnordered::new();
        let parallelism = self.request.parallelism.max(1) as usize;
        loop {
            for (index, resource) in missing.by_ref().take(parallelism - active.len()) {
                active.push(self.fetch_with_retry(index, resource));
            }
            self.report(
                downloaded,
                restored,
                active.len() as u32,
                active.is_empty(),
                false,
            );
            let Some(result) = active.next().await else {
                return Ok(());
            };
            match result {
                Ok(bytes) => downloaded = downloaded.saturating_add(bytes),
                Err(error) => {
                    self.stopped.store(true, Ordering::Relaxed);
                    // Let in-flight writes and renames finish before cleanup or retry.
                    while let Some(result) = active.next().await {
                        if let Ok(bytes) = result {
                            downloaded = downloaded.saturating_add(bytes);
                        }
                    }
                    self.report(downloaded, restored, 0, false, false);
                    return Err(error);
                }
            }
        }
    }

    fn report(&self, downloaded: u64, resumed: u64, active: u32, finalizing: bool, restored: bool) {
        let elapsed = self.started.elapsed();
        let speed = if finalizing || elapsed.is_zero() {
            0
        } else {
            (downloaded.saturating_sub(resumed) as f64 / elapsed.as_secs_f64()) as u64
        };
        (self.progress)(VideoProgress {
            downloaded,
            active,
            elapsed,
            speed,
            finalizing,
            restored,
        });
    }

    async fn fetch_with_retry(&self, index: usize, resource: &Resource) -> Result<u64, VideoError> {
        let mut backoff = Duration::from_secs(1);
        for _ in 0..2 {
            match self.fetch(index, resource).await {
                Err(VideoError::Http {
                    source:
                        HttpError::Transport(_)
                        | HttpError::Interrupted(_)
                        | HttpError::Status(429 | 500..=599),
                    ..
                }) => self.wait(tokio::time::sleep(backoff)).await?,
                result => return result,
            }
            backoff *= 2;
        }
        self.fetch(index, resource).await
    }

    async fn fetch(&self, index: usize, resource: &Resource) -> Result<u64, VideoError> {
        let path = self.staging.path(index);
        let temp = path.with_extension("tmp");
        let (file, length) = self.read_resource(resource, &temp).await?;
        // Do not cancel a rename in flight. Only a fully synced file gets the
        // completion name, so retry can trust it after a pause or process exit.
        publish(file, &temp, &path).await?;
        Ok(length)
    }

    async fn read_resource(
        &self,
        resource: &Resource,
        temporary: &std::path::Path,
    ) -> Result<(File, u64), VideoError> {
        let remote = self
            .wait(self.engine.http.get_resource(
                &resource.url,
                resource.range,
                self.request.source.origin.as_ref(),
            ))
            .await?
            .map_err(|error| VideoError::http("video segment", &resource.url, error))?;
        let endpoint = &remote.final_url;
        let read_error = |error| VideoError::http("video segment", endpoint, error);
        let mut response = remote.response;
        let expected = match (resource.range, response.status) {
            (Some(requested), 206) if remote.range == Some(requested) => Some(requested.len()),
            (None, 200) => response.total_size,
            (requested, status @ 200..=299) => {
                return Err(VideoError::invalid_response(
                    endpoint,
                    format!(
                        "HTTP {status}; requested range {requested:?}, returned {:?}",
                        remote.range
                    ),
                ));
            }
            (_, status) => return Err(read_error(HttpError::Status(status))),
        };
        if expected.is_some_and(|length| length > MAX_RESOURCE_BYTES) {
            return Err(VideoError::Unsupported);
        }
        let mut file = File::create(temporary).await?;
        let mut length = 0;
        while let Some(chunk) = self
            .wait(response.body.next_chunk())
            .await?
            .map_err(read_error)?
        {
            length += chunk.len() as u64;
            if length > MAX_RESOURCE_BYTES || expected.is_some_and(|expected| length > expected) {
                return Err(VideoError::Invalid);
            }
            self.write_paced(&mut file, &chunk).await?;
        }
        if length == 0 || expected.is_some_and(|expected| expected != length) {
            let detail = expected.map_or_else(
                || "empty segment body".to_owned(),
                |expected| format!("segment body has {length} of {expected} expected bytes"),
            );
            return Err(read_error(HttpError::Interrupted(detail)));
        }
        Ok((file, length))
    }

    async fn write_paced(&self, file: &mut File, mut chunk: &[u8]) -> Result<(), VideoError> {
        while let Some(length) = NonZeroUsize::new(chunk.len()) {
            let granted = self
                .wait(self.engine.pacing.grant(self.request.id, length))
                .await?
                .get()
                .min(chunk.len());
            file.write_all(&chunk[..granted]).await?;
            chunk = &chunk[granted..];
        }
        Ok(())
    }

    async fn wait<T>(&self, future: impl Future<Output = T>) -> Result<T, VideoError> {
        tokio::select! {
            biased;
            () = cancelled(self.cancel) => Err(VideoError::Cancelled),
            () = cancelled(&self.stopped) => Err(VideoError::Cancelled),
            result = future => Ok(result),
        }
    }
}

fn resources(plan: &Plan) -> impl Iterator<Item = &Resource> {
    std::iter::once(&plan.video)
        .chain(plan.audio.iter())
        .flat_map(|track| {
            std::iter::once(&track.init)
                .chain(track.segments.iter().map(|segment| &segment.resource))
        })
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;

    use bytes::Bytes;

    use super::*;
    use crate::dispatch::BoxFuture;
    use crate::logging::format_error_chain;
    use crate::ports::net::{
        ByteRange, HeadResponse, HttpFuture, HttpResource, HttpResponse, ResponseBody,
    };

    const PLAYLIST: &str = "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:1\n\
        #EXT-X-MAP:URI=\"init\"\n#EXTINF:1,\n#EXT-X-BYTERANGE:8@4\nmedia\n#EXT-X-ENDLIST\n";
    const MASTER: &str = "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=100,RESOLUTION=640x360\n/watch\n\
        #EXT-X-STREAM-INF:BANDWIDTH=200,RESOLUTION=640x360\n/watch\n\
        #EXT-X-STREAM-INF:BANDWIDTH=300,RESOLUTION=1280x720\n/watch\n";

    #[derive(Default)]
    struct MediaServer {
        inits: AtomicUsize,
        media: AtomicUsize,
        required_origin: Option<HttpOrigin>,
    }

    impl HttpPort for MediaServer {
        fn head<'a>(&'a self, _: &'a Url) -> HttpFuture<'a, Result<HeadResponse, HttpError>> {
            panic!("video preview and transfer use GET");
        }

        fn get<'a>(
            &'a self,
            _: &'a Url,
            _: Option<ByteRange>,
        ) -> HttpFuture<'a, Result<HttpResponse, HttpError>> {
            panic!("video needs redirect and range metadata");
        }

        fn get_resource<'a>(
            &'a self,
            url: &'a Url,
            range: Option<ByteRange>,
            origin: Option<&'a HttpOrigin>,
        ) -> HttpFuture<'a, Result<HttpResource, HttpError>> {
            Box::pin(async move {
                if origin != self.required_origin.as_ref() {
                    return Err(HttpError::Status(404));
                }
                let mut final_url = url.clone();
                let (status, actual, body): (_, _, &'static [u8]) = match url.path() {
                    "/master" => (200, None, MASTER.as_bytes()),
                    "/denied" => {
                        final_url.set_path("/redirected/master.m3u8");
                        (403, None, b"")
                    }
                    "/watch" => {
                        final_url.set_path("/redirected/playlist");
                        (200, None, PLAYLIST.as_bytes())
                    }
                    "/redirected/init" => {
                        self.inits.fetch_add(1, Ordering::Relaxed);
                        (200, None, b"not fMP4")
                    }
                    "/redirected/media" => {
                        assert_eq!(range, Some(ByteRange::new(4, 12)));
                        let attempt = self.media.fetch_add(1, Ordering::Relaxed);
                        let actual = if attempt == 0 {
                            Some(ByteRange::new(0, 8))
                        } else {
                            range
                        };
                        (206, actual, b"not fMP4")
                    }
                    path => panic!("unexpected URL: {path}"),
                };
                let response = HttpResponse {
                    status,
                    total_size: Some(body.len() as u64),
                    body: Box::new(Body(Some(Bytes::from_static(body)))),
                };
                Ok(HttpResource {
                    final_url,
                    range: actual,
                    response,
                })
            })
        }
    }

    struct Body(Option<Bytes>);

    impl ResponseBody for Body {
        fn next_chunk(&mut self) -> HttpFuture<'_, Result<Option<Bytes>, HttpError>> {
            Box::pin(async move { Ok(self.0.take()) })
        }
    }

    #[derive(Default)]
    struct Meter(std::sync::Mutex<Vec<(DownloadId, u64)>>);

    impl Pacing for Meter {
        fn pace<'a>(&'a self, id: DownloadId, bytes: u64) -> BoxFuture<'a, ()> {
            Box::pin(async move { self.0.lock().unwrap().push((id, bytes)) })
        }
    }

    #[tokio::test]
    async fn retry_keeps_staged_init_and_rejects_a_wrong_response_range() {
        let directory = tempfile::tempdir().unwrap();
        let origin = HttpOrigin::parse("https://player.example").unwrap();
        let http = Arc::new(MediaServer {
            required_origin: Some(origin.clone()),
            ..MediaServer::default()
        });
        let meter = Arc::new(Meter::default());
        let engine = VideoEngine::new(http.clone(), meter.clone(), directory.path().join("stage"));
        let request = VideoRequest {
            id: DownloadId::from_uuid(uuid::Uuid::nil()),
            url: Url::parse("https://example.test/master").unwrap(),
            source: VideoSource {
                format: VideoFormat::Hls,
                resolution: Some(720),
                origin: Some(origin),
            },
            output: directory.path().join("video.mp4.part"),
            parallelism: 1,
        };
        let cancel = Arc::new(AtomicBool::new(false));

        let first = engine.transfer(&request, &cancel, &|_| {}).await;
        let retry = engine.transfer(&request, &cancel, &|_| {}).await;

        let error = first.unwrap_err();
        assert!(matches!(error, VideoError::InvalidResponse { .. }));
        assert!(error.to_string().contains("HTTP 206; requested range"));
        let error = retry.unwrap_err();
        assert_eq!(error.message_key(), "errors.video.unsupported");
        assert!(format_error_chain(&error).contains("expected fragmented MP4"));
        assert_eq!(http.inits.load(Ordering::Relaxed), 1);
        assert_eq!(http.media.load(Ordering::Relaxed), 2);
        assert_eq!(*meter.0.lock().unwrap(), vec![(request.id, 8); 2]);
    }

    #[tokio::test]
    async fn only_unique_available_resolutions_are_offered() {
        let directory = tempfile::tempdir().unwrap();
        let engine = VideoEngine::new(
            Arc::new(MediaServer::default()),
            Arc::new(Meter::default()),
            directory.path().to_path_buf(),
        );
        let url = Url::parse("https://example.test/master").unwrap();

        let offered = engine
            .resolutions(&url, VideoFormat::Hls, None)
            .await
            .unwrap();

        assert_eq!(offered, [360, 720]);
    }

    #[tokio::test]
    async fn protected_preview_requires_the_origin_on_master_and_variant_requests() {
        let directory = tempfile::tempdir().unwrap();
        let origin = HttpOrigin::parse("https://player.example").unwrap();
        let engine = VideoEngine::new(
            Arc::new(MediaServer {
                required_origin: Some(origin.clone()),
                ..MediaServer::default()
            }),
            Arc::new(Meter::default()),
            directory.path().to_path_buf(),
        );
        let url = Url::parse("https://example.test/master").unwrap();

        let missing_origin = engine.resolutions(&url, VideoFormat::Hls, None).await;
        let correct_origin = engine
            .resolutions(&url, VideoFormat::Hls, Some(&origin))
            .await;

        assert!(matches!(
            missing_origin,
            Err(VideoError::Http {
                source: HttpError::Status(404),
                ..
            })
        ));
        assert_eq!(correct_origin.unwrap(), [360, 720]);
    }

    #[tokio::test]
    async fn manifest_failure_reports_the_redirected_endpoint_without_its_token() {
        let directory = tempfile::tempdir().unwrap();
        let engine = VideoEngine::new(
            Arc::new(MediaServer::default()),
            Arc::new(Meter::default()),
            directory.path().to_path_buf(),
        );
        let url = Url::parse("https://example.test/denied?token=secret").unwrap();

        let error = engine
            .resolutions(&url, VideoFormat::Hls, None)
            .await
            .unwrap_err();

        assert_eq!(
            format_error_chain(&error),
            "could not read video manifest at https://example.test/redirected/master.m3u8: unexpected status: 403"
        );
    }
}
