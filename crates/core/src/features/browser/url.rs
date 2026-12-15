//! Browser address resolution: turns address-bar input into an absolute URL.

use url::Url;

/// Returns an absolute `http` or `https` URL for an address-bar input.
///
/// Input without a scheme gets `https://` prepended. Input that does not parse
/// as `http` or `https` with a host is rejected.
#[must_use]
pub fn resolve_address(input: &str) -> Option<String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return None;
    }
    let candidate: String = match trimmed.find("://") {
        Some(index) if is_http_scheme(&trimmed[..index]) => trimmed.to_owned(),
        Some(_) => return None,
        None => format!("https://{trimmed}"),
    };
    Url::parse(&candidate)
        .ok()
        .filter(is_http_url)
        .map(|url| url.to_string())
}

fn is_http_scheme(scheme: &str) -> bool {
    scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https")
}

fn is_http_url(url: &Url) -> bool {
    matches!(url.scheme(), "http" | "https") && url.host_str().is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adds_https_when_the_input_has_no_scheme() {
        assert_eq!(
            resolve_address("youtube.com"),
            Some("https://youtube.com/".to_owned())
        );
    }

    #[test]
    fn keeps_an_explicit_http_url() {
        assert_eq!(
            resolve_address("http://example.test/file.bin"),
            Some("http://example.test/file.bin".to_owned())
        );
    }

    #[test]
    fn keeps_an_explicit_https_url() {
        assert_eq!(
            resolve_address("https://example.test/file.bin"),
            Some("https://example.test/file.bin".to_owned())
        );
    }

    #[test]
    fn trims_surrounding_whitespace() {
        assert_eq!(
            resolve_address("  example.test/page  "),
            Some("https://example.test/page".to_owned())
        );
    }

    #[test]
    fn rejects_a_non_http_scheme() {
        assert_eq!(resolve_address("ftp://example.test/file.bin"), None);
    }

    #[test]
    fn rejects_text_that_is_not_a_url() {
        assert_eq!(resolve_address("not a url"), None);
    }
}
