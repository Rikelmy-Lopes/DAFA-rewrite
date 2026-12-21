//! Source URL validation for downloads.
//!
//! Only absolute `http` and `https` URLs with a host are valid download
//! sources. The same rule guards the manual URL dialog and the service.

use url::Url;

use crate::dispatch::CommandError;
use crate::logging::{format_error_chain, redact_url};

/// Parses a download source URL, rejecting anything that is not an absolute
/// `http` or `https` URL with a host.
pub fn parse_source(raw: &str) -> Result<Url, CommandError> {
    let url = Url::parse(raw.trim()).map_err(|error| {
        tracing::warn!(
            error = %format_error_chain(&error),
            "download was rejected because the link is malformed"
        );
        CommandError::rejected("errors.download.invalid_value", error.to_string())
    })?;
    if !is_http_source(&url) {
        tracing::warn!(
            url = %redact_url(&url),
            "download was rejected because the link is not an absolute http or https URL"
        );
        return Err(CommandError::rejected(
            "errors.download.invalid_value",
            "only absolute http and https links can be downloaded",
        ));
    }
    Ok(url)
}

pub(crate) fn is_http_source(url: &Url) -> bool {
    matches!(url.scheme(), "http" | "https") && url.host_str().is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_an_https_url() {
        let url = parse_source("https://example.test/file.bin").expect("valid URL");

        assert_eq!(url.as_str(), "https://example.test/file.bin");
    }

    #[test]
    fn accepts_an_http_url_and_trims_whitespace() {
        let url = parse_source("  http://example.test/file.bin  ").expect("valid URL");

        assert_eq!(url.as_str(), "http://example.test/file.bin");
    }

    #[test]
    fn rejects_plain_text() {
        assert!(parse_source("not a url").is_err());
    }

    #[test]
    fn rejects_a_url_without_a_scheme() {
        assert!(parse_source("example.test/file.bin").is_err());
    }

    #[test]
    fn rejects_a_non_http_scheme() {
        assert!(parse_source("ftp://example.test/file.bin").is_err());
    }

    #[test]
    fn rejects_a_url_without_a_host() {
        assert!(parse_source("https://").is_err());
    }

    #[test]
    fn rejects_empty_input() {
        assert!(parse_source("   ").is_err());
    }
}
