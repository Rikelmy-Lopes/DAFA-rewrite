//! Runs parallel media requests and finalizes the staged tracks.

use std::future::Future;
use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use futures_util::stream::{FuturesUnordered, StreamExt};
use tokio::time::Instant;
use url::Url;

use super::keys::Keys;
use super::manifest::{cancelled, check_cancel, Manifests, PlanRequest};
use super::{dash, hls, subtitles};
use super::{
    mux, HlsPlaylist, Plan, Resource, ResourceWriter, VideoError, VideoFormat, VideoOption,
    VideoSource, VideoStaging, MAX_RESOURCE_BYTES,
};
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
    /// Estimated total bytes from the manifest, when known.
    pub total: Option<u64>,
    /// Completed media resources, including restored staged resources.
    pub completed_parts: u32,
    /// Total media resources in the selected plan.
    pub total_parts: u32,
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
    staging: Arc<dyn VideoStaging>,
}

impl VideoEngine {
    /// Uses the supplied transport, bandwidth budget and checkpoint storage.
    #[must_use]
    pub fn new(
        http: Arc<dyn HttpPort>,
        pacing: Arc<dyn Pacing>,
        staging: Arc<dyn VideoStaging>,
    ) -> Self {
        Self {
            http,
            pacing,
            staging,
        }
    }

    /// Inspects one playlist without following any of its rendition or segment links.
    ///
    /// Returns an error when the playlist cannot be read or parsed.
    pub async fn inspect_hls(
        &self,
        url: &Url,
        origin: Option<&HttpOrigin>,
    ) -> Result<HlsPlaylist, VideoError> {
        let (endpoint, body) = self.read_manifest(url, origin).await?;
        let mut playlist = HlsPlaylist::parse(endpoint, &body)?;
        if playlist.duration().is_none() {
            if let Some(source) = playlist.duration_source() {
                if let Ok((endpoint, body)) = self.read_manifest(&source, origin).await {
                    if let Ok(child) = HlsPlaylist::parse(endpoint, &body) {
                        playlist.set_duration(child.duration());
                    }
                }
            }
        }
        Ok(playlist)
    }

    /// Reads one DASH manifest and returns its declared presentation duration.
    ///
    /// Returns an error when the manifest cannot be read or parsed.
    pub async fn inspect_dash(
        &self,
        url: &Url,
        origin: Option<&HttpOrigin>,
    ) -> Result<Option<Duration>, VideoError> {
        let (_, body) = self.read_manifest(url, origin).await?;
        dash::duration(&body)
    }

    async fn read_manifest(
        &self,
        url: &Url,
        origin: Option<&HttpOrigin>,
    ) -> Result<(Url, Vec<u8>), VideoError> {
        let manifests = Manifests {
            http: &*self.http,
            cancel: &AtomicBool::new(false),
            origin,
        };
        tokio::time::timeout(Duration::from_secs(5), manifests.read(url))
            .await
            .map_err(|_| {
                VideoError::http(
                    "video manifest",
                    url,
                    HttpError::Transport("inspection timed out".into()),
                )
            })?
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
        variant: Option<&Url>,
    ) -> Result<Vec<u32>, VideoError> {
        Ok(self
            .options(url, format, origin, variant)
            .await?
            .into_iter()
            .filter_map(|option| option.resolution)
            .collect())
    }

    /// Returns choices sorted by height with size estimates when available.
    ///
    /// # Errors
    ///
    /// Returns an error for inaccessible, malformed, or unsupported manifests.
    pub async fn options(
        &self,
        url: &Url,
        format: VideoFormat,
        origin: Option<&HttpOrigin>,
        variant: Option<&Url>,
    ) -> Result<Vec<VideoOption>, VideoError> {
        let cancel = AtomicBool::new(false);
        let manifests = Manifests {
            http: &*self.http,
            cancel: &cancel,
            origin,
        };
        let mut options = manifests
            .plans(url, format, PlanRequest::Discover, variant)
            .await?
            .options;
        options.sort_unstable_by_key(|option| option.resolution);
        Ok(options)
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
        if request.source.is_subtitle() {
            return self
                .transfer_subtitle(request, cancel, progress, &manifests, started)
                .await;
        }
        let discovery = manifests
            .plans(
                &request.url,
                request.source.format,
                PlanRequest::Select {
                    height: request.source.resolution,
                },
                request.source.hls_variant.as_ref(),
            )
            .await?;
        let estimated = discovery
            .options
            .first()
            .and_then(|option| option.estimated_bytes);
        let plan = discovery
            .selected
            .ok_or(VideoError::ResolutionUnavailable)?;
        let keys = Keys::load(&plan, &*self.http, request.source.origin.as_ref(), cancel).await?;
        self.staging.prepare(request.id, &plan).await?;
        let work = Work {
            engine: self,
            request,
            cancel,
            stopped: AtomicBool::new(false),
            progress,
            started,
            estimated,
        };
        work.download(&plan).await?;
        mux::write_mp4(
            &plan,
            self.staging.clone(),
            request.id,
            &request.output,
            cancel,
            keys,
        )
        .await
    }

    async fn transfer_subtitle(
        &self,
        request: &VideoRequest,
        cancel: &AtomicBool,
        progress: &(dyn Fn(VideoProgress) + Send + Sync),
        manifests: &Manifests<'_>,
        started: Instant,
    ) -> Result<u64, VideoError> {
        let (base, body) = manifests
            .read_body(&request.url, Some((&*self.pacing, request.id)))
            .await?;
        let text = std::str::from_utf8(&body).map_err(|_| VideoError::Invalid)?;
        if subtitles::is_webvtt(text) {
            let size = body.len() as u64;
            progress(VideoProgress {
                downloaded: size,
                total: Some(size),
                completed_parts: 1,
                total_parts: 1,
                active: 0,
                elapsed: started.elapsed(),
                speed: 0,
                finalizing: true,
                restored: true,
            });
            return subtitles::write(&request.output, text, cancel).await;
        }
        let m3u8_rs::Playlist::MediaPlaylist(playlist) = hls::parse(&body)? else {
            return Err(VideoError::Unsupported);
        };
        let track = hls::track(&base, playlist, &body)?;
        if track.segments.iter().any(|segment| segment.key.is_some()) {
            return Err(VideoError::Unsupported);
        }
        let plan = Plan {
            resolution: None,
            video: track,
            audio: None,
        };
        self.staging.prepare(request.id, &plan).await?;
        Work {
            engine: self,
            request,
            cancel,
            stopped: AtomicBool::new(false),
            progress,
            started,
            estimated: None,
        }
        .download(&plan)
        .await?;
        let text = subtitles::assemble(&plan.video, &*self.staging, request.id, cancel).await?;
        subtitles::write(&request.output, &text, cancel).await
    }

    /// Removes staged files for a completed or removed video job.
    ///
    /// # Errors
    ///
    /// Returns an error when the staging directory cannot be deleted.
    pub async fn remove_staging(&self, id: DownloadId) -> Result<(), VideoError> {
        self.staging.remove(id).await
    }
}

struct Work<'a> {
    engine: &'a VideoEngine,
    request: &'a VideoRequest,
    cancel: &'a AtomicBool,
    stopped: AtomicBool,
    progress: &'a (dyn Fn(VideoProgress) + Send + Sync),
    started: Instant,
    estimated: Option<u64>,
}

impl Work<'_> {
    async fn download(&self, plan: &Plan) -> Result<(), VideoError> {
        let mut downloaded = 0_u64;
        let total_parts = resource_count(plan);
        let mut completed_parts = 0_u32;
        let mut missing = Vec::new();
        for (index, resource) in resources(plan).enumerate() {
            check_cancel(self.cancel)?;
            let expected = resource.range.map(|range| range.len());
            if let Some(bytes) = self
                .engine
                .staging
                .completed(self.request.id, index, expected)
                .await?
            {
                downloaded = downloaded.saturating_add(bytes);
                completed_parts = completed_parts.saturating_add(1);
            } else {
                missing.push((index, resource));
            }
        }
        let restored = downloaded;
        self.report(
            downloaded,
            restored,
            completed_parts,
            total_parts,
            0,
            false,
            true,
        );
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
                completed_parts,
                total_parts,
                active.len() as u32,
                active.is_empty(),
                false,
            );
            let Some(result) = active.next().await else {
                return Ok(());
            };
            match result {
                Ok(bytes) => {
                    downloaded = downloaded.saturating_add(bytes);
                    completed_parts = completed_parts.saturating_add(1);
                }
                Err(error) => {
                    self.stopped.store(true, Ordering::Relaxed);
                    // Let in-flight writes and commits finish before cleanup or retry.
                    while let Some(result) = active.next().await {
                        if let Ok(bytes) = result {
                            downloaded = downloaded.saturating_add(bytes);
                            completed_parts = completed_parts.saturating_add(1);
                        }
                    }
                    self.report(
                        downloaded,
                        restored,
                        completed_parts,
                        total_parts,
                        0,
                        false,
                        false,
                    );
                    return Err(error);
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn report(
        &self,
        downloaded: u64,
        resumed: u64,
        completed_parts: u32,
        total_parts: u32,
        active: u32,
        finalizing: bool,
        restored: bool,
    ) {
        let elapsed = self.started.elapsed();
        let speed = if finalizing || elapsed.is_zero() {
            0
        } else {
            (downloaded.saturating_sub(resumed) as f64 / elapsed.as_secs_f64()) as u64
        };
        (self.progress)(VideoProgress {
            downloaded,
            total: self.estimated,
            completed_parts,
            total_parts,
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
        let (writer, length) = self.read_resource(index, resource).await?;
        // Let publication finish before cleanup or retry can start.
        writer.commit().await?;
        Ok(length)
    }

    async fn read_resource(
        &self,
        index: usize,
        resource: &Resource,
    ) -> Result<(Box<dyn ResourceWriter>, u64), VideoError> {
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
        let mut writer = self.engine.staging.open(self.request.id, index).await?;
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
            self.write_paced(&mut *writer, &chunk).await?;
        }
        if length == 0 || expected.is_some_and(|expected| expected != length) {
            let detail = expected.map_or_else(
                || "empty segment body".to_owned(),
                |expected| format!("segment body has {length} of {expected} expected bytes"),
            );
            return Err(read_error(HttpError::Interrupted(detail)));
        }
        Ok((writer, length))
    }

    async fn write_paced(
        &self,
        writer: &mut dyn ResourceWriter,
        mut chunk: &[u8],
    ) -> Result<(), VideoError> {
        while let Some(length) = NonZeroUsize::new(chunk.len()) {
            let granted = self
                .wait(self.engine.pacing.grant(self.request.id, length))
                .await?
                .get()
                .min(chunk.len());
            writer.write(&chunk[..granted]).await?;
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
        .flat_map(super::Track::resources)
}

fn resource_count(plan: &Plan) -> u32 {
    u32::try_from(resources(plan).count()).unwrap_or(u32::MAX)
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::atomic::AtomicUsize;
    use std::sync::Mutex;

    use bytes::Bytes;
    use tokio::fs;

    use super::*;
    use crate::dispatch::BoxFuture;
    use crate::features::video_downloads::{FsVideoStaging, ManifestInspector, VideoFuture};
    use crate::logging::format_error_chain;
    use crate::ports::net::{
        ByteRange, HeadResponse, HttpFuture, HttpResource, HttpResponse, ResponseBody,
    };

    const PLAYLIST: &str = "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:1\n\
        #EXT-X-MAP:URI=\"init\"\n#EXTINF:1,\n#EXT-X-BYTERANGE:8@4\nmedia\n#EXT-X-ENDLIST\n";
    const MASTER: &str = "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=100,RESOLUTION=640x360\n/watch\n\
        #EXT-X-STREAM-INF:BANDWIDTH=200,RESOLUTION=640x360\n/watch\n\
        #EXT-X-STREAM-INF:BANDWIDTH=300,RESOLUTION=1280x720\n/watch\n";
    const MASTER_WITH_AUDIO: &str = "#EXTM3U\n\
        #EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"tracks\",NAME=\"Italian\",URI=\"other.m3u8\"\n\
        #EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"tracks\",NAME=\"English\",DEFAULT=YES,URI=\"audio.m3u8\"\n\
        #EXT-X-STREAM-INF:BANDWIDTH=100,RESOLUTION=640x360,AUDIO=\"tracks\"\nclear.m3u8\n\
        #EXT-X-STREAM-INF:BANDWIDTH=300,RESOLUTION=640x360,AUDIO=\"tracks\"\nother.m3u8\n";
    const MASTER_WITH_RATES: &str = "#EXTM3U\n\
        #EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"tracks\",NAME=\"English\",DEFAULT=YES,URI=\"/preview-audio\"\n\
        #EXT-X-STREAM-INF:BANDWIDTH=1080000,RESOLUTION=854x480,AUDIO=\"tracks\"\n/preview-video\n\
        #EXT-X-STREAM-INF:BANDWIDTH=1800000,AVERAGE-BANDWIDTH=1600000,RESOLUTION=1280x720,AUDIO=\"tracks\"\n/preview-video\n";
    const MASTER_WITH_SUBTITLES: &str = "#EXTM3U\n\
        #EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID=\"s\",NAME=\"English\",LANGUAGE=\"en\",URI=\"subs/playlist\"\n\
        #EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID=\"other\",NAME=\"Spanish\",URI=\"spanish.vtt\"\n\
        #EXT-X-STREAM-INF:BANDWIDTH=100,RESOLUTION=640x360,SUBTITLES=\"s\"\n/preview-video\n\
        #EXT-X-STREAM-INF:BANDWIDTH=200,RESOLUTION=1280x720\n/preview-video\n";
    const SUBTITLE_TEXT: &[u8] = b"WEBVTT\n\n00:00:00.000 --> 00:00:01.000\nhello\n\n";
    const KEYED_MASTER_WITH_AUDIO: &str = "#EXTM3U\n\
        #EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"tracks\",NAME=\"English\",DEFAULT=YES,URI=\"audio.m3u8\"\n\
        #EXT-X-STREAM-INF:BANDWIDTH=100,AUDIO=\"tracks\"\nencrypted.m3u8\n";
    const AUDIO_TS: &str = "#EXTM3U\n#EXT-X-TARGETDURATION:1\n\
        #EXTINF:1,\naudio.ts\n#EXT-X-ENDLIST\n";
    const CLEAR_TS: &str = "#EXTM3U\n#EXT-X-TARGETDURATION:2\n\
        #EXTINF:2,\nclear.ts\n#EXT-X-ENDLIST\n";
    const ENCRYPTED_TS: &str = "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:7\n\
        #EXT-X-KEY:METHOD=AES-128,URI=\"keys/video?token=private\"\n\
        #EXTINF:2,\nencrypted.ts\n#EXT-X-ENDLIST\n";

    #[derive(Default)]
    struct MediaServer {
        inits: AtomicUsize,
        media: AtomicUsize,
        required_origin: Option<HttpOrigin>,
        deny_key: bool,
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
                    "/master-with-audio" => (200, None, MASTER_WITH_AUDIO.as_bytes()),
                    "/playlist/1" => (200, None, MASTER_WITH_RATES.as_bytes()),
                    "/video.mpd" => (200, None, br#"<MPD mediaPresentationDuration="PT4S"><Period/></MPD>"#),
                    "/master-with-subtitles" => (200, None, MASTER_WITH_SUBTITLES.as_bytes()),
                    "/subs/playlist" => {
                        final_url.set_path("/redirected/playlist.m3u8");
                        (
                            200,
                            None,
                            b"#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXTINF:1,\nchunk.vtt\n#EXT-X-ENDLIST\n",
                        )
                    }
                    "/redirected/chunk.vtt" | "/direct.vtt" => (200, None, SUBTITLE_TEXT),
                    "/preview-audio" => (200, None, AUDIO_TS.as_bytes()),
                    "/preview-video" => (
                        200,
                        None,
                        b"#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2,\npreview.ts\n#EXT-X-ENDLIST\n",
                    ),
                    "/keyed-master-with-audio" => (200, None, KEYED_MASTER_WITH_AUDIO.as_bytes()),
                    "/audio.m3u8" => (200, None, AUDIO_TS.as_bytes()),
                    "/audio.ts" if range == Some(ByteRange::new(0, 1)) => (206, range, b"x"),
                    "/audio.ts" => (200, None, include_bytes!("fixtures/audio.ts")),
                    "/denied" => {
                        final_url.set_path("/redirected/master.m3u8");
                        (403, None, b"")
                    }
                    "/watch" => {
                        final_url.set_path("/redirected/playlist");
                        (200, None, PLAYLIST.as_bytes())
                    }
                    "/clear.m3u8" => (200, None, CLEAR_TS.as_bytes()),
                    "/encrypted.m3u8" => {
                        final_url.set_path("/redirected/video.m3u8");
                        (200, None, ENCRYPTED_TS.as_bytes())
                    }
                    "/clear.ts" => (200, None, include_bytes!("fixtures/video.ts")),
                    "/redirected/encrypted.ts" => {
                        (200, None, include_bytes!("fixtures/video.ts.aes"))
                    }
                    "/redirected/keys/video" => {
                        assert_eq!(url.query(), Some("token=private"));
                        assert!(range.is_none());
                        if self.deny_key {
                            (403, None, b"")
                        } else {
                            (200, None, b"synthetic-key-01")
                        }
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
                    total_size: Some(if url.path() == "/audio.ts" && status == 206 {
                        12_000
                    } else {
                        body.len() as u64
                    }),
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

    #[derive(Default)]
    struct MemoryStaging {
        plans: Mutex<HashMap<DownloadId, Plan>>,
        resources: Arc<Mutex<MemoryResources>>,
    }

    type MemoryResources = HashMap<(DownloadId, usize), Vec<u8>>;

    impl VideoStaging for MemoryStaging {
        fn prepare<'a>(&'a self, id: DownloadId, plan: &'a Plan) -> VideoFuture<'a, ()> {
            Box::pin(async move {
                let mut plans = self.plans.lock().unwrap();
                if plans.get(&id) != Some(plan) {
                    self.resources
                        .lock()
                        .unwrap()
                        .retain(|(job, _), _| *job != id);
                    plans.insert(id, plan.clone());
                }
                Ok(())
            })
        }

        fn completed(
            &self,
            id: DownloadId,
            index: usize,
            expected: Option<u64>,
        ) -> VideoFuture<'_, Option<u64>> {
            Box::pin(async move {
                let resources = self.resources.lock().unwrap();
                Ok(resources
                    .get(&(id, index))
                    .map(|bytes| bytes.len() as u64)
                    .filter(|length| expected.is_none_or(|expected| expected == *length)))
            })
        }

        fn open(&self, id: DownloadId, index: usize) -> VideoFuture<'_, Box<dyn ResourceWriter>> {
            Box::pin(async move {
                let writer: Box<dyn ResourceWriter> = Box::new(MemoryWriter {
                    resources: self.resources.clone(),
                    key: (id, index),
                    bytes: Vec::new(),
                });
                Ok(writer)
            })
        }

        fn read(&self, id: DownloadId, index: usize, limit: u64) -> VideoFuture<'_, Vec<u8>> {
            Box::pin(async move {
                let resources = self.resources.lock().unwrap();
                let bytes = resources.get(&(id, index)).ok_or(VideoError::Invalid)?;
                if bytes.len() as u64 > limit {
                    return Err(VideoError::Unsupported);
                }
                Ok(bytes.clone())
            })
        }

        fn remove(&self, id: DownloadId) -> VideoFuture<'_, ()> {
            Box::pin(async move {
                self.plans.lock().unwrap().remove(&id);
                self.resources
                    .lock()
                    .unwrap()
                    .retain(|(job, _), _| *job != id);
                Ok(())
            })
        }
    }

    struct MemoryWriter {
        resources: Arc<Mutex<MemoryResources>>,
        key: (DownloadId, usize),
        bytes: Vec<u8>,
    }

    impl ResourceWriter for MemoryWriter {
        fn write<'a>(&'a mut self, bytes: &'a [u8]) -> VideoFuture<'a, ()> {
            Box::pin(async move {
                self.bytes.extend_from_slice(bytes);
                Ok(())
            })
        }

        fn commit(self: Box<Self>) -> VideoFuture<'static, ()> {
            Box::pin(async move {
                self.resources.lock().unwrap().insert(self.key, self.bytes);
                Ok(())
            })
        }
    }

    #[tokio::test]
    async fn video_options_only_offer_subtitles_from_their_variant_group() {
        let engine = VideoEngine::new(
            Arc::new(MediaServer::default()),
            Arc::new(Meter::default()),
            Arc::new(MemoryStaging::default()),
        );
        let master = Url::parse("https://example.test/master-with-subtitles").unwrap();

        let options = engine
            .options(&master, VideoFormat::Hls, None, None)
            .await
            .unwrap();

        assert_eq!(options[0].subtitles.len(), 1);
        let english = &options[0].subtitles[0];
        assert_eq!(english.language.as_deref(), Some("en"));
        assert_eq!(english.url.as_str(), "https://example.test/subs/playlist");
        assert!(options[1].subtitles.is_empty());
    }

    #[tokio::test]
    async fn standalone_subtitles_transfer_from_playlist_or_direct_url() {
        let directory = tempfile::tempdir().unwrap();
        let origin = HttpOrigin::parse("https://player.example").unwrap();
        let engine = VideoEngine::new(
            Arc::new(MediaServer {
                required_origin: Some(origin.clone()),
                ..MediaServer::default()
            }),
            Arc::new(Meter::default()),
            Arc::new(FsVideoStaging::new(directory.path().join("stage"))),
        );
        for (index, path) in ["/subs/playlist", "/direct.vtt"].into_iter().enumerate() {
            let request = VideoRequest {
                id: DownloadId::from_uuid(uuid::Uuid::from_u128(index as u128 + 1)),
                source: VideoSource::subtitle(Some(origin.clone())),
                url: Url::parse(&format!("https://example.test{path}")).unwrap(),
                output: directory.path().join(format!("{index}.vtt.part")),
                parallelism: 1,
            };

            engine
                .transfer(&request, &Arc::new(AtomicBool::new(false)), &|_| {})
                .await
                .unwrap();

            assert_eq!(fs::read(request.output).await.unwrap(), SUBTITLE_TEXT);
        }
    }

    async fn transfer_ts(
        root: &std::path::Path,
        manifest: &str,
        deny_key: bool,
    ) -> Result<std::path::PathBuf, VideoError> {
        let origin = HttpOrigin::parse("https://player.example").unwrap();
        let engine = VideoEngine::new(
            Arc::new(MediaServer {
                required_origin: Some(origin.clone()),
                deny_key,
                ..MediaServer::default()
            }),
            Arc::new(Meter::default()),
            Arc::new(FsVideoStaging::new(root.join("stage"))),
        );
        let request = VideoRequest {
            id: DownloadId::from_uuid(uuid::Uuid::nil()),
            url: Url::parse(manifest).unwrap(),
            source: VideoSource {
                origin: Some(origin),
                ..VideoSource::new(VideoFormat::Hls)
            },
            output: root.join("video.mp4.part"),
            parallelism: 1,
        };
        engine
            .transfer(&request, &Arc::new(AtomicBool::new(false)), &|_| {})
            .await?;
        Ok(request.output)
    }

    #[tokio::test]
    async fn clear_ts_is_remuxed_to_mp4_without_an_init_segment() {
        let directory = tempfile::tempdir().unwrap();
        let path = transfer_ts(directory.path(), "https://example.test/clear.m3u8", false)
            .await
            .unwrap();

        assert_eq!(&fs::read(path).await.unwrap()[4..8], b"ftyp");
    }

    #[tokio::test]
    async fn audio_only_playlist_is_remuxed_to_mp4() {
        let directory = tempfile::tempdir().unwrap();
        let path = transfer_ts(directory.path(), "https://example.test/audio.m3u8", false)
            .await
            .unwrap();

        let mp4 = fs::read(path).await.unwrap();
        assert!(mp4.windows(4).any(|box_type| box_type == b"mp4a"));
        assert!(!mp4.windows(4).any(|box_type| box_type == b"avc1"));
    }

    #[tokio::test]
    async fn paired_variant_keeps_the_selected_video_and_muxes_default_audio() {
        let directory = tempfile::tempdir().unwrap();
        let engine = VideoEngine::new(
            Arc::new(MediaServer::default()),
            Arc::new(Meter::default()),
            Arc::new(FsVideoStaging::new(directory.path().join("stage"))),
        );
        let url = Url::parse("https://example.test/master-with-audio").unwrap();
        let variant = url.join("clear.m3u8").unwrap();
        // The fake rejects requests for the non-default audio and the higher bandwidth variant.
        let resolutions = engine
            .resolutions(&url, VideoFormat::Hls, None, Some(&variant))
            .await
            .unwrap();
        let request = VideoRequest {
            id: DownloadId::from_uuid(uuid::Uuid::nil()),
            url,
            source: VideoSource {
                resolution: resolutions.last().copied(),
                hls_variant: Some(variant),
                ..VideoSource::new(VideoFormat::Hls)
            },
            output: directory.path().join("paired.mp4.part"),
            parallelism: 2,
        };

        engine
            .transfer(&request, &Arc::new(AtomicBool::new(false)), &|_| {})
            .await
            .unwrap();

        let mp4 = fs::read(request.output).await.unwrap();
        assert!(mp4.windows(4).any(|box_type| box_type == b"avc1"));
        assert!(mp4.windows(4).any(|box_type| box_type == b"mp4a"));
        assert!(!mp4.windows(4).any(|box_type| box_type == b"moof"));
    }

    #[tokio::test]
    async fn progress_counts_completed_and_total_parts() {
        let directory = tempfile::tempdir().unwrap();
        let engine = VideoEngine::new(
            Arc::new(MediaServer::default()),
            Arc::new(Meter::default()),
            Arc::new(FsVideoStaging::new(directory.path().join("stage"))),
        );
        let url = Url::parse("https://example.test/master-with-audio").unwrap();
        let variant = url.join("clear.m3u8").unwrap();
        let request = VideoRequest {
            id: DownloadId::from_uuid(uuid::Uuid::nil()),
            url,
            source: VideoSource {
                resolution: Some(360),
                hls_variant: Some(variant),
                ..VideoSource::new(VideoFormat::Hls)
            },
            output: directory.path().join("video.mp4.part"),
            parallelism: 2,
        };
        let updates = Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = Arc::clone(&updates);

        engine
            .transfer(&request, &Arc::new(AtomicBool::new(false)), &move |value| {
                sink.lock().unwrap().push(value);
            })
            .await
            .unwrap();

        let updates = updates.lock().unwrap();
        assert!(updates
            .iter()
            .any(|value| value.completed_parts == 0 && value.total_parts == 2));
        assert!(updates
            .iter()
            .any(|value| value.completed_parts == 1 && value.total_parts == 2));
        let last = updates.last().unwrap();
        assert_eq!(last.completed_parts, 2);
        assert_eq!(last.total_parts, 2);
        assert!(last.finalizing);
    }

    #[tokio::test]
    async fn paired_variant_cannot_fall_back_to_a_different_child() {
        let engine = VideoEngine::new(
            Arc::new(MediaServer::default()),
            Arc::new(Meter::default()),
            Arc::new(MemoryStaging::default()),
        );
        let url = Url::parse("https://example.test/master-with-audio").unwrap();
        let missing = url.join("missing.m3u8").unwrap();

        let result = engine
            .resolutions(&url, VideoFormat::Hls, None, Some(&missing))
            .await;

        assert!(matches!(result, Err(VideoError::ResolutionUnavailable)));
    }

    #[tokio::test]
    async fn encrypted_ts_is_remuxed_with_the_authorized_key_and_sequence_iv() {
        let directory = tempfile::tempdir().unwrap();
        let path = transfer_ts(
            directory.path(),
            "https://example.test/encrypted.m3u8",
            false,
        )
        .await
        .unwrap();

        assert_eq!(&fs::read(path).await.unwrap()[4..8], b"ftyp");
    }

    #[tokio::test]
    async fn keyed_master_with_separate_audio_writes_a_classic_mp4() {
        let directory = tempfile::tempdir().unwrap();
        let path = transfer_ts(
            directory.path(),
            "https://example.test/keyed-master-with-audio",
            false,
        )
        .await
        .unwrap();

        let mp4 = fs::read(path).await.unwrap();
        assert!(mp4.windows(4).any(|box_type| box_type == b"avc1"));
        assert!(mp4.windows(4).any(|box_type| box_type == b"mp4a"));
        assert!(!mp4.windows(4).any(|box_type| box_type == b"moof"));
    }

    #[tokio::test]
    async fn denied_hls_key_reports_access_error_without_the_query() {
        let directory = tempfile::tempdir().unwrap();
        let error = transfer_ts(
            directory.path(),
            "https://example.test/encrypted.m3u8",
            true,
        )
        .await
        .unwrap_err();

        assert!(matches!(&error, VideoError::KeyAccess {
            endpoint,
            source: HttpError::Status(403),
        } if endpoint == "https://example.test/redirected/keys/video"));
    }

    #[tokio::test]
    async fn retry_keeps_staged_init_and_rejects_a_wrong_response_range() {
        let origin = HttpOrigin::parse("https://player.example").unwrap();
        let http = Arc::new(MediaServer {
            required_origin: Some(origin.clone()),
            ..MediaServer::default()
        });
        let meter = Arc::new(Meter::default());
        let staging = Arc::new(MemoryStaging::default());
        let engine = VideoEngine::new(http.clone(), meter.clone(), staging.clone());
        let request = VideoRequest {
            id: DownloadId::from_uuid(uuid::Uuid::nil()),
            url: Url::parse("https://example.test/master").unwrap(),
            source: VideoSource {
                resolution: Some(720),
                origin: Some(origin),
                ..VideoSource::new(VideoFormat::Hls)
            },
            output: PathBuf::new(),
            parallelism: 1,
        };
        let cancel = Arc::new(AtomicBool::new(false));

        let first = engine.transfer(&request, &cancel, &|_| {}).await;
        assert_eq!(
            *staging.resources.lock().unwrap(),
            HashMap::from([((request.id, 0), b"not fMP4".to_vec())])
        );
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
        let engine = VideoEngine::new(
            Arc::new(MediaServer::default()),
            Arc::new(Meter::default()),
            Arc::new(MemoryStaging::default()),
        );
        let url = Url::parse("https://example.test/master").unwrap();

        let offered = engine
            .resolutions(&url, VideoFormat::Hls, None, None)
            .await
            .unwrap();

        assert_eq!(offered, [360, 720]);
    }

    #[tokio::test]
    async fn preview_estimates_audio_without_playlist_bitrate() {
        let origin = HttpOrigin::parse("https://example.test").unwrap();
        let engine = VideoEngine::new(
            Arc::new(MediaServer {
                required_origin: Some(origin.clone()),
                ..MediaServer::default()
            }),
            Arc::new(Meter::default()),
            Arc::new(MemoryStaging::default()),
        );
        let url = Url::parse("https://example.test/audio.m3u8").unwrap();

        let options = engine
            .options(&url, VideoFormat::Hls, Some(&origin), None)
            .await
            .unwrap();

        assert_eq!(options[0].estimated_bytes, Some(12_000));
    }

    #[tokio::test]
    async fn preview_estimates_each_variant_without_fetching_media() {
        let engine = VideoEngine::new(
            Arc::new(MediaServer::default()),
            Arc::new(Meter::default()),
            Arc::new(MemoryStaging::default()),
        );
        let url = Url::parse("https://example.test/playlist/1").unwrap();

        let options = engine
            .options(&url, VideoFormat::Hls, None, None)
            .await
            .unwrap();

        assert_eq!(
            options,
            [
                VideoOption {
                    resolution: Some(480),
                    estimated_bytes: Some(270_000),
                    duration: Some(Duration::from_secs(2)),
                    subtitles: Vec::new(),
                },
                VideoOption {
                    resolution: Some(720),
                    estimated_bytes: Some(400_000),
                    duration: Some(Duration::from_secs(2)),
                    subtitles: Vec::new(),
                },
            ]
        );
    }

    #[tokio::test]
    async fn master_inspection_derives_duration_from_a_variant() {
        let engine = VideoEngine::new(
            Arc::new(MediaServer::default()),
            Arc::new(Meter::default()),
            Arc::new(MemoryStaging::default()),
        );
        let url = Url::parse("https://example.test/playlist/1").unwrap();

        let inspector: &dyn ManifestInspector = &engine;
        let playlist = inspector.inspect_hls(&url, None).await.unwrap();

        assert_eq!(playlist.duration(), Some(Duration::from_secs(2)));
    }

    #[tokio::test]
    async fn dash_inspection_reads_declared_duration_with_browser_origin() {
        let origin = HttpOrigin::parse("https://player.example").unwrap();
        let engine = VideoEngine::new(
            Arc::new(MediaServer {
                required_origin: Some(origin.clone()),
                ..MediaServer::default()
            }),
            Arc::new(Meter::default()),
            Arc::new(MemoryStaging::default()),
        );
        let inspector: &dyn ManifestInspector = &engine;
        let url = Url::parse("https://example.test/video.mpd").unwrap();

        let duration = inspector.inspect_dash(&url, Some(&origin)).await.unwrap();

        assert_eq!(duration, Some(Duration::from_secs(4)));
    }

    #[tokio::test]
    async fn hls_inspection_returns_manifest_request_error() {
        let engine = VideoEngine::new(
            Arc::new(MediaServer::default()),
            Arc::new(Meter::default()),
            Arc::new(MemoryStaging::default()),
        );
        let inspector: &dyn ManifestInspector = &engine;
        let url = Url::parse("https://example.test/denied").unwrap();

        let result = inspector.inspect_hls(&url, None).await;

        assert!(matches!(
            result,
            Err(VideoError::Http {
                source: HttpError::Status(403),
                ..
            })
        ));
    }

    #[tokio::test]
    async fn protected_preview_requires_the_origin_on_master_and_variant_requests() {
        let origin = HttpOrigin::parse("https://player.example").unwrap();
        let engine = VideoEngine::new(
            Arc::new(MediaServer {
                required_origin: Some(origin.clone()),
                ..MediaServer::default()
            }),
            Arc::new(Meter::default()),
            Arc::new(MemoryStaging::default()),
        );
        let url = Url::parse("https://example.test/master").unwrap();

        let missing_origin = engine.resolutions(&url, VideoFormat::Hls, None, None).await;
        let correct_origin = engine
            .resolutions(&url, VideoFormat::Hls, Some(&origin), None)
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
        let engine = VideoEngine::new(
            Arc::new(MediaServer::default()),
            Arc::new(Meter::default()),
            Arc::new(MemoryStaging::default()),
        );
        let url = Url::parse("https://example.test/denied?token=secret").unwrap();

        let error = engine
            .resolutions(&url, VideoFormat::Hls, None, None)
            .await
            .unwrap_err();

        assert_eq!(
            format_error_chain(&error),
            "could not read video manifest at https://example.test/redirected/master.m3u8: unexpected status: 403"
        );
    }
}
