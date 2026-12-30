//! Interfaces for manifest inspection and queued video transfers.

use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Duration;

use url::Url;

use super::{
    HlsPlaylist, VideoEngine, VideoError, VideoFormat, VideoOption, VideoProgress, VideoRequest,
};
use crate::ids::DownloadId;
use crate::ports::net::HttpOrigin;

/// Asynchronous result of a video operation.
pub type VideoFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T, VideoError>> + Send + 'a>>;

/// Reads manifest metadata without queueing a download.
pub trait ManifestInspector: Send + Sync {
    /// Reads HLS playlist metadata without queueing a transfer.
    fn inspect_hls<'a>(
        &'a self,
        url: &'a Url,
        origin: Option<&'a HttpOrigin>,
    ) -> VideoFuture<'a, HlsPlaylist>;

    /// Reads the declared DASH presentation duration.
    fn inspect_dash<'a>(
        &'a self,
        url: &'a Url,
        origin: Option<&'a HttpOrigin>,
    ) -> VideoFuture<'a, Option<Duration>>;
}

/// Resolves options, runs transfers and cleans up staging for the download queue.
pub trait VideoTransfer: Send + Sync {
    /// Lists download options sorted by resolution.
    fn options<'a>(
        &'a self,
        url: &'a Url,
        format: VideoFormat,
        origin: Option<&'a HttpOrigin>,
        variant: Option<&'a Url>,
    ) -> VideoFuture<'a, Vec<VideoOption>>;

    /// Transfers video into the incomplete output path.
    fn transfer<'a>(
        &'a self,
        request: &'a VideoRequest,
        cancel: &'a Arc<AtomicBool>,
        progress: &'a (dyn Fn(VideoProgress) + Send + Sync),
    ) -> VideoFuture<'a, u64>;

    /// Removes staged media for the download.
    fn remove_staging(&self, id: DownloadId) -> VideoFuture<'_, ()>;
}

impl ManifestInspector for VideoEngine {
    fn inspect_hls<'a>(
        &'a self,
        url: &'a Url,
        origin: Option<&'a HttpOrigin>,
    ) -> VideoFuture<'a, HlsPlaylist> {
        Box::pin(VideoEngine::inspect_hls(self, url, origin))
    }

    fn inspect_dash<'a>(
        &'a self,
        url: &'a Url,
        origin: Option<&'a HttpOrigin>,
    ) -> VideoFuture<'a, Option<Duration>> {
        Box::pin(VideoEngine::inspect_dash(self, url, origin))
    }
}

impl VideoTransfer for VideoEngine {
    fn options<'a>(
        &'a self,
        url: &'a Url,
        format: VideoFormat,
        origin: Option<&'a HttpOrigin>,
        variant: Option<&'a Url>,
    ) -> VideoFuture<'a, Vec<VideoOption>> {
        Box::pin(VideoEngine::options(self, url, format, origin, variant))
    }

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
