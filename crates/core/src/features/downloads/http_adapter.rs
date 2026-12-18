//! `reqwest` implementation of the HTTP port.

use std::time::Duration;

use bytes::Bytes;
use reqwest::header::{ACCEPT_RANGES, CONTENT_DISPOSITION, CONTENT_LENGTH, CONTENT_RANGE, RANGE};
use reqwest::StatusCode;
use url::Url;

use crate::logging::{format_error_chain, redact_url};
use crate::ports::net::{
    ByteRange, HeadResponse, HttpError, HttpFuture, HttpPort, HttpResponse, ResponseBody,
};

/// Upper bound for establishing a connection.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);

/// Upper bound for waiting on response headers and for each body read.
///
/// There is deliberately no total request timeout: a healthy download may take
/// hours, but a stalled read must fail so its slot is released.
const READ_TIMEOUT: Duration = Duration::from_secs(30);

/// HTTP adapter backed by `reqwest`.
#[derive(Debug, Clone)]
pub struct ReqwestHttp {
    client: reqwest::Client,
}

impl ReqwestHttp {
    /// Builds the adapter.
    ///
    /// # Errors
    ///
    /// Returns [`HttpError::Transport`] when the client cannot be built.
    pub fn new() -> Result<Self, HttpError> {
        let client = reqwest::Client::builder()
            .connect_timeout(CONNECT_TIMEOUT)
            .read_timeout(READ_TIMEOUT)
            .build()
            .map_err(|error| HttpError::Transport(format_error_chain(&error)))?;
        Ok(Self { client })
    }
}

impl HttpPort for ReqwestHttp {
    fn head<'a>(&'a self, url: &'a Url) -> HttpFuture<'a, Result<HeadResponse, HttpError>> {
        Box::pin(async move {
            let response = self
                .client
                .head(url.as_str())
                .send()
                .await
                .map_err(|error| {
                    HttpError::Transport(format!(
                        "HEAD {}: {}",
                        redact_url(url),
                        format_error_chain(&error)
                    ))
                })?;
            let status = response.status();
            if !status.is_success() {
                return Err(HttpError::Status(status.as_u16()));
            }
            let headers = response.headers();
            let total_size = header_u64(headers, CONTENT_LENGTH);
            let supports_ranges = headers
                .get(ACCEPT_RANGES)
                .and_then(|value| value.to_str().ok())
                .is_some_and(|value| value.eq_ignore_ascii_case("bytes"));
            let filename = headers
                .get(CONTENT_DISPOSITION)
                .and_then(|value| value.to_str().ok())
                .and_then(
                    crate::features::downloads::model::filename::filename_from_content_disposition,
                );
            Ok(HeadResponse {
                total_size,
                filename,
                supports_ranges,
            })
        })
    }

    fn get<'a>(
        &'a self,
        url: &'a Url,
        range: Option<ByteRange>,
    ) -> HttpFuture<'a, Result<HttpResponse, HttpError>> {
        Box::pin(async move {
            let mut request = self.client.get(url.as_str());
            if let Some(range) = range {
                request = request.header(
                    RANGE,
                    format!("bytes={}-{}", range.start, range.end.saturating_sub(1)),
                );
            }
            let response = request.send().await.map_err(|error| {
                HttpError::Transport(format!(
                    "GET {}: {}",
                    redact_url(url),
                    format_error_chain(&error)
                ))
            })?;
            let status = response.status().as_u16();
            let total_size = response
                .headers()
                .get(CONTENT_RANGE)
                .and_then(|value| value.to_str().ok())
                .and_then(parse_content_range_total)
                .or_else(|| header_u64(response.headers(), CONTENT_LENGTH));
            let body: Box<dyn ResponseBody> = Box::new(TimedBody {
                inner: ReqwestBody { response },
            });
            Ok(HttpResponse {
                status,
                total_size,
                body,
            })
        })
    }
}

/// Wraps a response body so a stalled read fails instead of hanging forever.
struct TimedBody<B> {
    inner: B,
}

impl<B: ResponseBody> ResponseBody for TimedBody<B> {
    fn next_chunk(&mut self) -> HttpFuture<'_, Result<Option<Bytes>, HttpError>> {
        Box::pin(async move {
            match tokio::time::timeout(READ_TIMEOUT, self.inner.next_chunk()).await {
                Ok(result) => result,
                Err(_) => Err(HttpError::Interrupted(format!(
                    "response body read timed out after {}s",
                    READ_TIMEOUT.as_secs()
                ))),
            }
        })
    }
}

struct ReqwestBody {
    response: reqwest::Response,
}

impl std::fmt::Debug for ReqwestBody {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("ReqwestBody")
    }
}

impl ResponseBody for ReqwestBody {
    fn next_chunk(&mut self) -> HttpFuture<'_, Result<Option<Bytes>, HttpError>> {
        Box::pin(async move {
            let endpoint = redact_url(self.response.url());
            self.response.chunk().await.map_err(|error| {
                HttpError::Interrupted(format!("{endpoint}: {}", format_error_chain(&error)))
            })
        })
    }
}

fn header_u64(
    headers: &reqwest::header::HeaderMap,
    name: reqwest::header::HeaderName,
) -> Option<u64> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse().ok())
}

/// Parses the total size from a `Content-Range: bytes 0-9/100` value.
#[must_use]
pub fn parse_content_range_total(value: &str) -> Option<u64> {
    let (_, total) = value.rsplit_once('/')?;
    if total.trim() == "*" {
        return None;
    }
    total.trim().parse().ok()
}

/// Returns whether a status code represents success for a transfer.
#[must_use]
pub fn is_transfer_status(status: u16) -> bool {
    StatusCode::from_u16(status).is_ok_and(|status| status.is_success())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_range_total_is_parsed() {
        assert_eq!(parse_content_range_total("bytes 0-9/100"), Some(100));
        assert_eq!(parse_content_range_total("bytes 0-9/*"), None);
        assert_eq!(parse_content_range_total("junk"), None);
    }

    #[test]
    fn transfer_status_accepts_only_success_codes() {
        assert!(is_transfer_status(200));
        assert!(is_transfer_status(206));
        assert!(!is_transfer_status(416));
        assert!(!is_transfer_status(404));
    }

    struct StalledBody;

    impl ResponseBody for StalledBody {
        fn next_chunk(&mut self) -> HttpFuture<'_, Result<Option<Bytes>, HttpError>> {
            Box::pin(std::future::pending())
        }
    }

    #[tokio::test(start_paused = true)]
    async fn stalled_body_read_times_out() {
        let mut body = TimedBody { inner: StalledBody };

        let result = body.next_chunk().await;

        assert!(matches!(result, Err(HttpError::Interrupted(_))));
    }
}
