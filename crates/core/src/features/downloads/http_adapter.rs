//! `reqwest` implementation of the HTTP port.

use std::path::Path;
use std::time::Duration;

use bytes::Bytes;
use reqwest::header::{
    HeaderMap, ACCEPT_RANGES, CONTENT_DISPOSITION, CONTENT_LENGTH, CONTENT_RANGE, CONTENT_TYPE,
    ETAG, IF_MATCH, ORIGIN, RANGE, REFERER,
};
use reqwest::StatusCode;
use url::Url;

use crate::features::downloads::model::filename::filename_from_url;
use crate::logging::{format_error_chain, redact_url};
use crate::ports::net::{
    ByteRange, HeadResponse, HttpError, HttpFuture, HttpOrigin, HttpPort, HttpResource,
    HttpResponse, Representation, ResponseBody,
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

    fn resource_request(
        &self,
        url: &Url,
        range: Option<ByteRange>,
        origin: Option<&HttpOrigin>,
    ) -> reqwest::RequestBuilder {
        let mut request = self.client.get(url.as_str());
        if let Some(range) = range {
            request = request.header(
                RANGE,
                format!("bytes={}-{}", range.start, range.end.saturating_sub(1)),
            );
        }
        if let Some(origin) = origin {
            request = request
                .header(ORIGIN, origin.as_str())
                .header(REFERER, origin.as_str());
        }
        request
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
            let content_type = headers
                .get(CONTENT_TYPE)
                .and_then(|value| value.to_str().ok())
                .map(str::to_owned);
            let filename = headers
                .get(CONTENT_DISPOSITION)
                .and_then(|value| value.to_str().ok())
                .and_then(
                    crate::features::downloads::model::filename::filename_from_content_disposition,
                );
            Ok(HeadResponse {
                total_size,
                content_type,
                filename,
                supports_ranges,
                representation: representation(response.url(), headers),
            })
        })
    }

    fn get<'a>(
        &'a self,
        url: &'a Url,
        range: Option<ByteRange>,
    ) -> HttpFuture<'a, Result<HttpResponse, HttpError>> {
        Box::pin(async move {
            let resource = self.get_resource(url, range, None).await?;
            if range.is_some() && resource.response.status == 206 && resource.range != range {
                return Err(HttpError::Status(412));
            }
            Ok(resource.response)
        })
    }

    fn get_resource<'a>(
        &'a self,
        url: &'a Url,
        range: Option<ByteRange>,
        origin: Option<&'a HttpOrigin>,
    ) -> HttpFuture<'a, Result<HttpResource, HttpError>> {
        Box::pin(async move { Ok(self.fetch_resource(url, range, origin, None).await?.0) })
    }

    fn get_matching<'a>(
        &'a self,
        url: &'a Url,
        range: Option<ByteRange>,
        expected: &'a Representation,
    ) -> HttpFuture<'a, Result<HttpResponse, HttpError>> {
        Box::pin(async move {
            Ok(self
                .fetch_resource(url, range, None, Some(expected))
                .await?
                .0
                .response)
        })
    }

    fn get_full<'a>(
        &'a self,
        url: &'a Url,
    ) -> HttpFuture<'a, Result<(HttpResponse, Option<Representation>), HttpError>> {
        Box::pin(async move {
            let (resource, representation) = self.fetch_resource(url, None, None, None).await?;
            Ok((resource.response, representation))
        })
    }
}

impl ReqwestHttp {
    fn fetch_resource<'a>(
        &'a self,
        url: &'a Url,
        range: Option<ByteRange>,
        origin: Option<&'a HttpOrigin>,
        expected: Option<&'a Representation>,
    ) -> HttpFuture<'a, Result<(HttpResource, Option<Representation>), HttpError>> {
        Box::pin(async move {
            let mut request = self.resource_request(url, range, origin);
            if let Some(expected) = expected {
                request = request.header(IF_MATCH, expected.etag());
            }
            let response = request.send().await.map_err(|error| {
                HttpError::Transport(format!(
                    "GET {}: {}",
                    redact_url(url),
                    format_error_chain(&error.without_url())
                ))
            })?;
            let status = response.status();
            let headers = response.headers();
            let final_url = response.url().clone();
            let representation = representation(&final_url, headers);
            let actual_range = headers
                .get(CONTENT_RANGE)
                .and_then(|value| value.to_str().ok())
                .and_then(response_range);
            if let Some(expected) = expected {
                verify_representation(
                    status,
                    (expected, range),
                    (representation.as_ref(), actual_range),
                )?;
            }
            validate_download_response(status, headers, url)?;
            let range_total = headers
                .get(CONTENT_RANGE)
                .and_then(|value| value.to_str().ok())
                .and_then(parse_content_range_total);
            let total_size = match status {
                StatusCode::PARTIAL_CONTENT => range_total,
                StatusCode::OK => header_u64(headers, CONTENT_LENGTH),
                _ => range_total.or_else(|| header_u64(headers, CONTENT_LENGTH)),
            };
            let body: Box<dyn ResponseBody> = Box::new(TimedBody {
                inner: ReqwestBody { response },
            });
            Ok((
                HttpResource {
                    final_url,
                    range: actual_range,
                    response: HttpResponse {
                        status: status.as_u16(),
                        total_size,
                        body,
                    },
                },
                representation,
            ))
        })
    }
}

fn representation(url: &Url, headers: &HeaderMap) -> Option<Representation> {
    let mut tags = headers.get_all(ETAG).iter();
    let tag = tags.next()?.to_str().ok()?;
    if tags.next().is_some() {
        return None;
    }
    Representation::new(url.clone(), tag)
}

fn verify_representation(
    status: StatusCode,
    (expected, requested_range): (&Representation, Option<ByteRange>),
    (actual, actual_range): (Option<&Representation>, Option<ByteRange>),
) -> Result<(), HttpError> {
    let expected_status = if requested_range.is_some() {
        StatusCode::PARTIAL_CONTENT
    } else {
        StatusCode::OK
    };
    if status == StatusCode::RANGE_NOT_SATISFIABLE
        || (status.is_success()
            && (status != expected_status
                || actual != Some(expected)
                || actual_range != requested_range))
    {
        return Err(HttpError::Status(412));
    }
    Ok(())
}

fn response_range(value: &str) -> Option<ByteRange> {
    let (span, total) = value.strip_prefix("bytes ")?.split_once('/')?;
    let (start, end) = span.split_once('-')?;
    let start = start.parse().ok()?;
    let end = end.parse::<u64>().ok()?.checked_add(1)?;
    if total != "*" && end > total.parse::<u64>().ok()? {
        return None;
    }
    (start < end).then_some(ByteRange::new(start, end))
}

fn validate_download_response(
    status: StatusCode,
    headers: &HeaderMap,
    source: &Url,
) -> Result<(), HttpError> {
    if !status.is_success() {
        return Ok(());
    }
    let content_type = header_kind(headers, CONTENT_TYPE);
    if !["text/html", "application/xhtml+xml"]
        .iter()
        .any(|kind| content_type.eq_ignore_ascii_case(kind))
    {
        return Ok(());
    }
    // Use the original URL: a redirect can turn a file URL into a landing page.
    let explicit_html = filename_from_url(source).is_some_and(|filename| {
        Path::new(&filename)
            .extension()
            .and_then(|extension| extension.to_str())
            .is_some_and(|extension| {
                ["html", "htm", "xhtml", "xht"]
                    .iter()
                    .any(|kind| extension.eq_ignore_ascii_case(kind))
            })
    });
    if explicit_html || header_kind(headers, CONTENT_DISPOSITION).eq_ignore_ascii_case("attachment")
    {
        return Ok(());
    }
    Err(HttpError::UnexpectedHtml)
}

fn header_kind(headers: &HeaderMap, name: reqwest::header::HeaderName) -> &str {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .unwrap_or_default()
        .trim()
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
                HttpError::Interrupted(format!(
                    "{endpoint}: {}",
                    format_error_chain(&error.without_url())
                ))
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
    fn correct_range_cannot_verify_a_different_etag() {
        let url = Url::parse("https://cdn.example/file").unwrap();
        let range = Some(ByteRange::new(4, 12));
        let expected = Representation::new(url.clone(), "\"old\"").unwrap();
        let replacement = Representation::new(url, "\"new\"").unwrap();

        assert_eq!(
            verify_representation(
                StatusCode::PARTIAL_CONTENT,
                (&expected, range),
                (Some(&replacement), range)
            ),
            Err(HttpError::Status(412))
        );
    }

    #[test]
    fn weak_or_ambiguous_etags_are_not_validators() {
        let url = Url::parse("https://cdn.example/file").unwrap();
        let mut headers = HeaderMap::new();
        headers.insert(ETAG, reqwest::header::HeaderValue::from_static("W/\"old\""));
        assert!(representation(&url, &headers).is_none());

        headers.insert(ETAG, reqwest::header::HeaderValue::from_static("\"old\""));
        headers.append(ETAG, reqwest::header::HeaderValue::from_static("\"new\""));
        assert!(representation(&url, &headers).is_none());
    }

    #[test]
    fn origin_header_is_optional_and_preserves_the_requested_range() {
        let adapter = ReqwestHttp::new().unwrap();
        let url = Url::parse("https://cdn.example/media").unwrap();
        let origin = HttpOrigin::parse("https://player.example/").unwrap();
        let range = Some(ByteRange::new(4, 12));

        let file = adapter.resource_request(&url, range, None).build().unwrap();
        let video = adapter
            .resource_request(&url, range, Some(&origin))
            .build()
            .unwrap();

        assert!(!file.headers().contains_key(ORIGIN));
        assert_eq!(video.headers()[ORIGIN], "https://player.example");
        assert_eq!(video.headers()[RANGE], file.headers()[RANGE]);
    }

    #[test]
    fn referer_matches_the_browser_origin_when_present() {
        let adapter = ReqwestHttp::new().unwrap();
        let url = Url::parse("https://cdn.example/master.m3u8").unwrap();
        let origin = HttpOrigin::parse("https://player.example/").unwrap();

        let manifest = adapter
            .resource_request(&url, None, Some(&origin))
            .build()
            .unwrap();
        let direct = adapter.resource_request(&url, None, None).build().unwrap();

        assert_eq!(
            manifest.headers().get(REFERER),
            manifest.headers().get(ORIGIN)
        );
        assert!(!direct.headers().contains_key(REFERER));
    }

    #[test]
    fn content_range_total_is_parsed() {
        assert_eq!(parse_content_range_total("bytes 0-9/100"), Some(100));
        assert_eq!(parse_content_range_total("bytes 0-9/*"), None);
        assert_eq!(parse_content_range_total("junk"), None);
    }

    #[test]
    fn response_range_cannot_extend_past_the_resource() {
        assert_eq!(response_range("bytes 4-11/12"), Some(ByteRange::new(4, 12)));
        assert_eq!(response_range("bytes 4-11/10"), None);
    }

    #[test]
    fn transfer_status_accepts_only_success_codes() {
        assert!(is_transfer_status(200));
        assert!(is_transfer_status(206));
        assert!(!is_transfer_status(416));
        assert!(!is_transfer_status(404));
    }

    #[test]
    fn successful_html_page_is_rejected_for_a_file_url() {
        let source = Url::parse("https://example.test/download/file.apk").expect("url");
        let mut headers = HeaderMap::new();
        headers.insert(
            CONTENT_TYPE,
            "Text/HTML; charset=iso-8859-1".parse().expect("header"),
        );

        assert_eq!(
            validate_download_response(StatusCode::OK, &headers, &source),
            Err(HttpError::UnexpectedHtml)
        );
    }

    #[test]
    fn html_attachments_and_explicit_html_urls_are_allowed() {
        let download = Url::parse("https://example.test/download").expect("url");
        let document = Url::parse("https://example.test/index.HTML").expect("url");
        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_TYPE, "text/html".parse().expect("header"));
        assert_eq!(
            validate_download_response(StatusCode::OK, &headers, &document),
            Ok(())
        );

        headers.insert(
            CONTENT_DISPOSITION,
            "attachment; filename=\"index.html\""
                .parse()
                .expect("header"),
        );
        assert_eq!(
            validate_download_response(StatusCode::OK, &headers, &download),
            Ok(())
        );
    }

    #[test]
    fn html_error_page_preserves_the_http_status() {
        let source = Url::parse("https://example.test/file.apk").expect("url");
        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_TYPE, "text/html".parse().expect("header"));

        assert_eq!(
            validate_download_response(StatusCode::TOO_MANY_REQUESTS, &headers, &source),
            Ok(())
        );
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
