//! HTTP port used by the transfer engine.

use std::future::Future;
use std::num::NonZeroUsize;
use std::pin::Pin;

use bytes::Bytes;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use url::Url;

use crate::dispatch::BoxFuture;
use crate::ids::DownloadId;

/// Applies backpressure to a running transfer.
pub trait Pacing: Send + Sync {
    /// Waits until `bytes` may be transferred for one download.
    fn pace<'a>(&'a self, id: DownloadId, bytes: u64) -> BoxFuture<'a, ()>;

    /// Waits for permission to transfer a nonzero portion of the requested bytes.
    fn grant<'a>(&'a self, id: DownloadId, requested: NonZeroUsize) -> BoxFuture<'a, NonZeroUsize> {
        Box::pin(async move {
            self.pace(id, u64::try_from(requested.get()).unwrap_or(u64::MAX))
                .await;
            requested
        })
    }
}

/// Boxed future returned by asynchronous HTTP operations.
pub type HttpFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Half-open byte range `[start, end)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ByteRange {
    /// First byte of the range.
    pub start: u64,
    /// Byte after the last byte of the range.
    pub end: u64,
}

impl ByteRange {
    /// Creates a range.
    #[must_use]
    pub const fn new(start: u64, end: u64) -> Self {
        Self { start, end }
    }

    /// Returns the number of bytes in the range.
    #[must_use]
    pub const fn len(&self) -> u64 {
        self.end.saturating_sub(self.start)
    }

    /// Returns whether the range covers no bytes.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.start >= self.end
    }
}

/// Failure from the HTTP adapter.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum HttpError {
    /// The transport failed before a response was received.
    #[error("transport error: {0}")]
    Transport(String),
    /// Reading the response body was interrupted after a partial transfer.
    #[error("interrupted body: {0}")]
    Interrupted(String),
    /// The server answered with an unexpected status.
    #[error("unexpected status: {0}")]
    Status(u16),
    /// The server returned a web page in place of the requested file.
    #[error("server returned a web page instead of the requested file")]
    UnexpectedHtml,
    /// The response body could not be read.
    #[error("body error: {0}")]
    Body(String),
}

/// Streaming response body.
pub trait ResponseBody: Send {
    /// Returns the next chunk, or `None` at the end of the body.
    fn next_chunk(&mut self) -> HttpFuture<'_, Result<Option<Bytes>, HttpError>>;
}

/// A strong ETag scoped to the URL that supplied it.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Representation {
    url: Url,
    etag: String,
}

impl std::fmt::Debug for Representation {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Representation")
            .finish_non_exhaustive()
    }
}

impl Representation {
    /// Accepts only quoted, strong ASCII entity tags.
    #[must_use]
    pub fn new(url: Url, etag: &str) -> Option<Self> {
        let opaque = etag.strip_prefix('"')?.strip_suffix('"')?;
        opaque
            .bytes()
            .all(|byte| byte == 0x21 || (0x23..=0x7e).contains(&byte))
            .then(|| Self {
                url,
                etag: etag.to_owned(),
            })
    }

    /// Returns the value for the `If-Match` header.
    #[must_use]
    pub fn etag(&self) -> &str {
        &self.etag
    }
}

/// Metadata returned by a `HEAD` request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeadResponse {
    /// Total size reported by the server, when known.
    pub total_size: Option<u64>,
    /// Media type reported by the server, when known.
    pub content_type: Option<String>,
    /// Filename supplied by response headers.
    pub filename: Option<String>,
    /// Whether the server advertises byte-range support.
    pub supports_ranges: bool,
    /// Strong validator for this response, when available.
    pub representation: Option<Representation>,
}

/// Response to a ranged or plain `GET` request.
pub struct HttpResponse {
    /// HTTP status code.
    pub status: u16,
    /// Total size reported by the server, when known.
    pub total_size: Option<u64>,
    /// Streaming body.
    pub body: Box<dyn ResponseBody>,
}

impl std::fmt::Debug for HttpResponse {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("HttpResponse")
            .field("status", &self.status)
            .field("total_size", &self.total_size)
            .finish_non_exhaustive()
    }
}

/// A validated HTTP(S) origin for the browser's `Origin` header.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(try_from = "String")]
pub struct HttpOrigin(String);

impl HttpOrigin {
    /// Parses an HTTP(S) origin without credentials, path, query, or fragment.
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        if value.len() > 4096 {
            return None;
        }
        let url = Url::parse(value).ok()?;
        if !matches!(url.scheme(), "http" | "https")
            || !url.username().is_empty()
            || url.password().is_some()
            || url.path() != "/"
            || url.query().is_some()
            || url.fragment().is_some()
        {
            return None;
        }
        Some(Self(url.origin().ascii_serialization()))
    }

    /// Returns the canonical header value, without a trailing slash.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for HttpOrigin {
    type Error = &'static str;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::parse(&value).ok_or("expected an HTTP(S) origin")
    }
}

/// A streamed resource with its final location and returned byte range.
pub struct HttpResource {
    /// Location after following redirects.
    pub final_url: Url,
    /// Range reported by the server, when valid and present.
    pub range: Option<ByteRange>,
    /// Status, length and streaming body.
    pub response: HttpResponse,
}

/// HTTP operations required by the download feature.
pub trait HttpPort: Send + Sync {
    /// Sends a `HEAD` request.
    fn head<'a>(&'a self, url: &'a Url) -> HttpFuture<'a, Result<HeadResponse, HttpError>>;

    /// Sends a `GET` request, optionally restricted to a byte range.
    fn get<'a>(
        &'a self,
        url: &'a Url,
        range: Option<ByteRange>,
    ) -> HttpFuture<'a, Result<HttpResponse, HttpError>>;

    /// Requests bytes only from the specified representation.
    ///
    /// Returns status 412 if the response cannot be verified.
    fn get_matching<'a>(
        &'a self,
        _url: &'a Url,
        _range: Option<ByteRange>,
        _expected: &'a Representation,
    ) -> HttpFuture<'a, Result<HttpResponse, HttpError>> {
        Box::pin(async { Err(HttpError::Status(412)) })
    }

    /// Requests a whole file and reports its strong validator when available.
    fn get_full<'a>(
        &'a self,
        url: &'a Url,
    ) -> HttpFuture<'a, Result<(HttpResponse, Option<Representation>), HttpError>> {
        Box::pin(async move { Ok((self.get(url, None).await?, None)) })
    }

    /// Sends a GET with an optional browser origin and reports the final URL and returned range.
    fn get_resource<'a>(
        &'a self,
        url: &'a Url,
        range: Option<ByteRange>,
        origin: Option<&'a HttpOrigin>,
    ) -> HttpFuture<'a, Result<HttpResource, HttpError>> {
        Box::pin(async move {
            if origin.is_some() {
                return Err(HttpError::Transport(
                    "HTTP adapter does not support an Origin header".to_owned(),
                ));
            }
            Ok(HttpResource {
                final_url: url.clone(),
                range: None,
                response: self.get(url, range).await?,
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn range_length_and_emptiness() {
        let range = ByteRange::new(10, 20);

        assert_eq!(range.len(), 10);
        assert!(!range.is_empty());
        assert!(ByteRange::new(5, 5).is_empty());
    }

    #[test]
    fn origin_uses_browser_serialization() {
        let origin = HttpOrigin::parse("https://Player.Example:443/").unwrap();
        assert_eq!(origin.as_str(), "https://player.example");
        assert_eq!(
            HttpOrigin::parse("http://[::1]:8080").unwrap().as_str(),
            "http://[::1]:8080"
        );
    }

    #[test]
    fn origin_rejects_opaque_and_non_origin_urls() {
        for value in [
            "null",
            "file:///video",
            "https://user@player.example",
            "https://player.example/watch",
            "https://player.example?token=secret",
            "https://player.example#fragment",
        ] {
            assert!(HttpOrigin::parse(value).is_none(), "{value}");
        }
    }
}
