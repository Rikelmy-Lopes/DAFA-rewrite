//! Fetches bounded, redirect-aware manifests using the shared HTTP adapter.

use std::future::Future;
use std::num::NonZeroUsize;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use url::Url;

use super::{dash, hls, Discovery, VideoError, VideoFormat};
use crate::ids::DownloadId;
use crate::ports::net::{HttpError, HttpOrigin, HttpPort, Pacing};

const MAX_MANIFEST_BYTES: usize = 4 * 1024 * 1024;

/// Requests either manifest discovery or a concrete stream selection.
#[derive(Clone, Copy)]
pub(super) enum PlanRequest {
    Discover,
    Select { height: Option<u32> },
}

pub(super) struct Manifests<'a> {
    pub(super) http: &'a dyn HttpPort,
    pub(super) cancel: &'a AtomicBool,
    pub(super) origin: Option<&'a HttpOrigin>,
}

impl Manifests<'_> {
    pub(super) async fn plans(
        &self,
        url: &Url,
        format: VideoFormat,
        request: PlanRequest,
        variant: Option<&Url>,
    ) -> Result<Discovery, VideoError> {
        match format {
            VideoFormat::Hls => hls::plans(self, url, request, variant).await,
            VideoFormat::Dash => {
                let (base, body) = self.read(url).await?;
                dash::plans(&base, &body, request)
            }
        }
    }

    pub(super) async fn read(&self, url: &Url) -> Result<(Url, Vec<u8>), VideoError> {
        self.read_body(url, None).await
    }

    pub(super) async fn read_body(
        &self,
        url: &Url,
        pacing: Option<(&dyn Pacing, DownloadId)>,
    ) -> Result<(Url, Vec<u8>), VideoError> {
        interruptible(self.cancel, async {
            let resource = self
                .http
                .get_resource(url, None, self.origin)
                .await
                .map_err(|error| VideoError::http("video manifest", url, error))?;
            let endpoint = resource.final_url;
            let read_error = |error| VideoError::http("video manifest", &endpoint, error);
            let mut response = resource.response;
            if response.status != 200 {
                return Err(read_error(HttpError::Status(response.status)));
            }
            let mut body = Vec::new();
            while let Some(chunk) = response.body.next_chunk().await.map_err(read_error)? {
                if body.len().saturating_add(chunk.len()) > MAX_MANIFEST_BYTES {
                    return Err(VideoError::Invalid);
                }
                if let Some((pacing, id)) = pacing {
                    let mut remaining = chunk.len();
                    while let Some(length) = NonZeroUsize::new(remaining) {
                        remaining = remaining.saturating_sub(pacing.grant(id, length).await.get());
                    }
                }
                body.extend_from_slice(&chunk);
            }
            Ok((endpoint, body))
        })
        .await?
    }
}

pub(super) async fn interruptible<T>(
    cancel: &AtomicBool,
    future: impl Future<Output = T>,
) -> Result<T, VideoError> {
    tokio::select! {
        biased;
        () = cancelled(cancel) => Err(VideoError::Cancelled),
        result = future => Ok(result),
    }
}

pub(super) async fn cancelled(cancel: &AtomicBool) {
    while !cancel.load(Ordering::Relaxed) {
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

pub(super) fn check_cancel(cancel: &AtomicBool) -> Result<(), VideoError> {
    if cancel.load(Ordering::Relaxed) {
        Err(VideoError::Cancelled)
    } else {
        Ok(())
    }
}
