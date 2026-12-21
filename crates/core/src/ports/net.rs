//! HTTP port used by the transfer engine.

use std::future::Future;
use std::pin::Pin;

use bytes::Bytes;
use thiserror::Error;
use url::Url;

/// Boxed future returned by asynchronous HTTP operations.
pub type HttpFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Half-open byte range `[start, end)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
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

/// Metadata returned by a `HEAD` request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeadResponse {
    /// Total size reported by the server, when known.
    pub total_size: Option<u64>,
    /// Filename supplied by response headers.
    pub filename: Option<String>,
    /// Whether the server advertises byte-range support.
    pub supports_ranges: bool,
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
}
