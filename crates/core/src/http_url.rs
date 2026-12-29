//! Shared side-effect-free HTTP URL validation.

use url::Url;

/// Returns whether `url` is an absolute `http` or `https` URL with a host.
pub(crate) fn is_http_url(url: &Url) -> bool {
    matches!(url.scheme(), "http" | "https") && url.host_str().is_some()
}

/// Parses trimmed `raw` as an absolute `http` or `https` URL with a host.
pub(crate) fn parse_http_url(raw: &str) -> Option<Url> {
    Url::parse(raw.trim()).ok().filter(is_http_url)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_an_http_url() {
        let url = parse_http_url("  http://example.test/file.bin  ").expect("valid URL");

        assert_eq!(url.as_str(), "http://example.test/file.bin");
    }

    #[test]
    fn parses_an_https_url() {
        let url = parse_http_url("https://example.test/file.bin").expect("valid URL");

        assert_eq!(url.as_str(), "https://example.test/file.bin");
    }

    #[test]
    fn rejects_malformed_input() {
        assert!(parse_http_url("not a url").is_none());
    }

    #[test]
    fn rejects_a_url_without_a_scheme() {
        assert!(parse_http_url("example.test/file.bin").is_none());
    }

    #[test]
    fn rejects_a_non_http_scheme() {
        assert!(parse_http_url("ftp://example.test/file.bin").is_none());
    }

    #[test]
    fn rejects_a_url_without_a_host() {
        assert!(parse_http_url("https://").is_none());
    }

    #[test]
    fn rejects_empty_input() {
        assert!(parse_http_url("   ").is_none());
    }
}
