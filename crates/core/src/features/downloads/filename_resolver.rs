//! Destination filename resolution through a `HEAD` request.

use std::cell::RefCell;
use std::collections::HashSet;
use std::path::{Path, PathBuf};

use url::Url;

use crate::features::downloads::error::DownloadError;
use crate::features::downloads::model::filename::{
    filename_from_url, part_filename, unique_filename, FALLBACK_FILENAME,
};
use crate::features::downloads::ports::FileProbe;
use crate::logging::{format_error_chain, redact_url};
use crate::ports::fs::StorageError;
use crate::ports::net::{HeadResponse, HttpPort};

/// Metadata and filename resolved before a transfer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedTarget {
    /// Destination filename inside the download directory.
    pub filename: String,
    /// Total size reported by the server.
    pub total_size: Option<u64>,
    /// Whether the server advertises byte-range support.
    pub supports_ranges: bool,
    /// Strong validator supplied by the server.
    pub representation: Option<crate::ports::net::Representation>,
}

/// Resolves the destination filename from response headers, the URL and the
/// destination directory.
///
/// # Errors
///
/// Returns [`DownloadError::Transfer`] when the `HEAD` request fails and
/// [`DownloadError::Storage`] when the destination cannot be inspected.
pub async fn resolve_target(
    http: &dyn HttpPort,
    url: &Url,
    directory: &Path,
    probe: &dyn FileProbe,
    occupied: &HashSet<PathBuf>,
) -> Result<ResolvedTarget, DownloadError> {
    resolve_target_with_metadata(http, url, directory, probe, occupied, None).await
}

/// Resolves a target using existing metadata when available.
pub(crate) async fn resolve_target_with_metadata(
    http: &dyn HttpPort,
    url: &Url,
    directory: &Path,
    probe: &dyn FileProbe,
    occupied: &HashSet<PathBuf>,
    head: Option<HeadResponse>,
) -> Result<ResolvedTarget, DownloadError> {
    let head = match head {
        Some(head) => head,
        None => http.head(url).await.map_err(|error| {
            DownloadError::Transfer(format!(
                "HEAD {}: {}",
                redact_url(url),
                format_error_chain(&error)
            ))
        })?,
    };
    let filename = resolve_name(&base_filename(&head, url), directory, probe, occupied, None)?;
    Ok(ResolvedTarget {
        filename,
        total_size: head.total_size,
        supports_ranges: head.supports_ranges,
        representation: head.representation,
    })
}

/// Returns a final filename that is free as both the final path and the
/// incomplete-download path.
pub(crate) fn resolve_available_filename(
    base: &str,
    directory: &Path,
    probe: &dyn FileProbe,
    occupied: &HashSet<PathBuf>,
) -> Result<String, DownloadError> {
    resolve_name(base, directory, probe, occupied, None)
}

/// Chooses a common stem whose video and subtitle destinations are both free.
pub(crate) fn resolve_video_with_subtitle(
    base: &str,
    directory: &Path,
    probe: &dyn FileProbe,
    occupied: &HashSet<PathBuf>,
) -> Result<String, DownloadError> {
    resolve_name(
        base,
        directory,
        probe,
        occupied,
        Some(crate::features::video_downloads::SUBTITLE_EXTENSION),
    )
}

fn resolve_name(
    base: &str,
    directory: &Path,
    probe: &dyn FileProbe,
    occupied: &HashSet<PathBuf>,
    companion_extension: Option<&str>,
) -> Result<String, DownloadError> {
    let directory: PathBuf = directory.to_path_buf();
    let probe_error: RefCell<Option<StorageError>> = RefCell::new(None);
    let exists =
        |name: &str| match paths_exist(probe, &directory, name, occupied, companion_extension) {
            Ok(exists) => exists,
            Err(error) => {
                tracing::warn!(
                    path = %directory.join(name).display(),
                    error = %format_error_chain(&error),
                    "destination existence could not be checked"
                );
                probe_error.borrow_mut().get_or_insert(error);
                false
            }
        };
    let filename = unique_filename(base, &exists);
    if let Some(error) = probe_error.into_inner() {
        return Err(DownloadError::Storage(format!(
            "inspect destination directory {}: {}",
            directory.display(),
            format_error_chain(&error)
        )));
    }
    Ok(filename)
}

fn paths_exist(
    probe: &dyn FileProbe,
    directory: &Path,
    name: &str,
    occupied: &HashSet<PathBuf>,
    companion_extension: Option<&str>,
) -> Result<bool, StorageError> {
    if path_exists(probe, directory, name, occupied)? {
        return Ok(true);
    }
    let Some(extension) = companion_extension else {
        return Ok(false);
    };
    let (stem, _) = crate::features::downloads::model::filename::split_extension(name);
    path_exists(probe, directory, &format!("{stem}.{extension}"), occupied)
}

fn base_filename(head: &HeadResponse, url: &Url) -> String {
    head.filename
        .clone()
        .or_else(|| filename_from_url(url))
        .unwrap_or_else(|| FALLBACK_FILENAME.to_owned())
}

fn path_exists(
    probe: &dyn FileProbe,
    directory: &Path,
    name: &str,
    occupied: &HashSet<PathBuf>,
) -> Result<bool, StorageError> {
    let destination = directory.join(name);
    if occupied.contains(&destination) || probe.exists(&destination)? {
        return Ok(true);
    }
    let part = directory.join(part_filename(name));
    if occupied.contains(&part) {
        return Ok(true);
    }
    probe.exists(&part)
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;
    use crate::ports::fs::StorageError;
    use crate::ports::net::{ByteRange, HeadResponse, HttpError, HttpFuture, HttpResponse};

    struct HeadOnly {
        response: Result<HeadResponse, HttpError>,
        seen: Mutex<Vec<Url>>,
    }

    impl HttpPort for HeadOnly {
        fn head(&self, url: &Url) -> HttpFuture<'_, Result<HeadResponse, HttpError>> {
            self.seen.lock().expect("lock").push(url.clone());
            let response = self.response.clone();
            Box::pin(async move { response })
        }

        fn get(
            &self,
            _url: &Url,
            _range: Option<ByteRange>,
        ) -> HttpFuture<'_, Result<HttpResponse, HttpError>> {
            Box::pin(async { Err(HttpError::Transport("unused".to_owned())) })
        }
    }

    #[derive(Debug, Default)]
    struct ExistingFiles(Vec<&'static str>);

    impl FileProbe for ExistingFiles {
        fn exists(&self, path: &Path) -> Result<bool, StorageError> {
            let name = path.file_name().and_then(std::ffi::OsStr::to_str);
            Ok(self.0.iter().any(|existing| Some(*existing) == name))
        }
    }

    #[tokio::test]
    async fn header_filename_wins_and_collisions_are_suffixed() {
        let http = HeadOnly {
            response: Ok(HeadResponse {
                total_size: Some(10),
                content_type: None,
                filename: Some("report.pdf".to_owned()),
                supports_ranges: true,
                representation: None,
            }),
            seen: Mutex::new(Vec::new()),
        };
        let url = Url::parse("https://example.test/other.bin").expect("url");
        let probe = ExistingFiles(vec!["report.pdf"]);
        let occupied = HashSet::new();

        let target = resolve_target(&http, &url, Path::new("downloads"), &probe, &occupied)
            .await
            .expect("resolve");

        assert_eq!(target.filename, "report-1.pdf");
        assert_eq!(target.total_size, Some(10));
        assert!(target.supports_ranges);
        assert_eq!(http.seen.lock().expect("lock").len(), 1);
    }

    #[tokio::test]
    async fn existing_part_file_causes_the_final_name_to_be_suffixed() {
        let http = HeadOnly {
            response: Ok(HeadResponse {
                total_size: Some(10),
                content_type: None,
                filename: Some("report.pdf".to_owned()),
                supports_ranges: true,
                representation: None,
            }),
            seen: Mutex::new(Vec::new()),
        };
        let url = Url::parse("https://example.test/other.bin").expect("url");
        let probe = ExistingFiles(vec!["report.pdf.part"]);
        let occupied = HashSet::new();

        let target = resolve_target(&http, &url, Path::new("downloads"), &probe, &occupied)
            .await
            .expect("resolve");

        assert_eq!(target.filename, "report-1.pdf");
    }

    #[tokio::test]
    async fn url_filename_is_used_without_a_header_filename() {
        let http = HeadOnly {
            response: Ok(HeadResponse {
                total_size: None,
                content_type: None,
                filename: None,
                supports_ranges: false,
                representation: None,
            }),
            seen: Mutex::new(Vec::new()),
        };
        let url = Url::parse("https://example.test/my%20file.bin").expect("url");
        let occupied = HashSet::new();

        let target = resolve_target(
            &http,
            &url,
            Path::new("downloads"),
            &ExistingFiles::default(),
            &occupied,
        )
        .await
        .expect("resolve");

        assert_eq!(target.filename, "my file.bin");
    }

    #[derive(Debug)]
    struct FailingProbe;

    impl FileProbe for FailingProbe {
        fn exists(&self, _path: &Path) -> Result<bool, StorageError> {
            Err(StorageError::Io("metadata denied".to_owned()))
        }
    }

    #[tokio::test]
    async fn probe_failure_is_a_typed_error_that_names_the_directory() {
        let http = HeadOnly {
            response: Ok(HeadResponse {
                total_size: Some(10),
                content_type: None,
                filename: Some("report.pdf".to_owned()),
                supports_ranges: false,
                representation: None,
            }),
            seen: Mutex::new(Vec::new()),
        };
        let url = Url::parse("https://example.test/report.pdf").expect("url");
        let occupied = HashSet::new();

        let result = resolve_target(
            &http,
            &url,
            Path::new("downloads"),
            &FailingProbe,
            &occupied,
        )
        .await;

        match result {
            Err(DownloadError::Storage(detail)) => {
                assert!(detail.contains("downloads"), "detail: {detail}");
                assert!(detail.contains("metadata denied"), "detail: {detail}");
            }
            other => panic!("expected a storage error, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn head_failure_is_a_typed_error() {
        let http = HeadOnly {
            response: Err(HttpError::Transport("offline".to_owned())),
            seen: Mutex::new(Vec::new()),
        };
        let url = Url::parse("https://example.test/file.bin").expect("url");
        let occupied = HashSet::new();

        let result = resolve_target(
            &http,
            &url,
            Path::new("downloads"),
            &ExistingFiles::default(),
            &occupied,
        )
        .await;

        assert!(matches!(result, Err(DownloadError::Transfer(_))));
    }

    #[tokio::test]
    async fn queued_destination_causes_the_final_name_to_be_suffixed() {
        let http = HeadOnly {
            response: Ok(HeadResponse {
                total_size: Some(10),
                content_type: None,
                filename: Some("report.pdf".to_owned()),
                supports_ranges: true,
                representation: None,
            }),
            seen: Mutex::new(Vec::new()),
        };
        let url = Url::parse("https://example.test/other.bin").expect("url");
        let occupied: HashSet<PathBuf> = [PathBuf::from("downloads").join("report.pdf")]
            .into_iter()
            .collect();

        let target = resolve_target(
            &http,
            &url,
            Path::new("downloads"),
            &ExistingFiles::default(),
            &occupied,
        )
        .await
        .expect("resolve");

        assert_eq!(target.filename, "report-1.pdf");
    }
}
