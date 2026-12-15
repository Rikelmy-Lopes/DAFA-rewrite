//! Helpers that keep log fields complete, safe and actionable.
//!
//! Every log site that reports a failure should render the full source chain
//! and a redacted endpoint. These helpers own that formatting so the format is
//! identical across features.

use std::error::Error;

use url::Url;

/// Maximum number of causes rendered from one source chain.
const MAX_CHAIN_DEPTH: usize = 16;

/// Renders an error together with every cause in its source chain.
#[must_use]
pub fn format_error_chain(error: &dyn Error) -> String {
    let mut rendered = error.to_string();
    let mut source = error.source();
    let mut depth = 0;
    while let Some(cause) = source {
        if depth >= MAX_CHAIN_DEPTH {
            rendered.push_str(": ...");
            break;
        }
        let message = cause.to_string();
        if message.is_empty() {
            break;
        }
        rendered.push_str(": ");
        rendered.push_str(&message);
        source = cause.source();
        depth += 1;
    }
    rendered
}

/// Returns a URL safe for logs: no query string, fragment or credentials.
#[must_use]
pub fn redact_url(url: &Url) -> String {
    let mut safe = url.clone();
    safe.set_query(None);
    safe.set_fragment(None);
    let _ = safe.set_username("");
    let _ = safe.set_password(None);
    safe.to_string()
}

#[cfg(test)]
mod tests {
    use std::fmt;

    use super::*;

    #[derive(Debug)]
    struct Leaf;

    impl fmt::Display for Leaf {
        fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("connection reset by peer")
        }
    }

    impl Error for Leaf {}

    #[derive(Debug)]
    struct Middle(Leaf);

    impl fmt::Display for Middle {
        fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("request failed")
        }
    }

    impl Error for Middle {
        fn source(&self) -> Option<&(dyn Error + 'static)> {
            Some(&self.0)
        }
    }

    #[test]
    fn error_chain_keeps_every_cause() {
        let rendered = format_error_chain(&Middle(Leaf));

        assert_eq!(rendered, "request failed: connection reset by peer");
    }

    #[test]
    fn redaction_removes_query_fragment_and_credentials() {
        let url =
            Url::parse("https://user:secret@example.test/file.bin?token=abc#part").expect("url");

        let rendered = redact_url(&url);

        assert_eq!(rendered, "https://example.test/file.bin");
    }
}
