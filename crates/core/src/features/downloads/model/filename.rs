//! Filename derivation and collision suffixing.

use std::path::{Path, PathBuf};

use percent_encoding::percent_decode_str;
use url::Url;

use crate::features::video_downloads::OUTPUT_EXTENSIONS;

/// Fallback filename when neither headers nor the URL provide one.
pub const FALLBACK_FILENAME: &str = "download";

/// Extension of a file that is still being written.
pub const PART_EXTENSION: &str = "part";

/// Appends the incomplete-download extension to a final filename.
#[must_use]
pub fn part_filename(filename: &str) -> String {
    format!("{filename}.{PART_EXTENSION}")
}

/// Returns the active path of an incomplete download.
#[must_use]
pub fn part_path(path: &Path) -> PathBuf {
    let name = path.file_name().map_or_else(
        || std::ffi::OsString::from("download"),
        std::ffi::OsStr::to_os_string,
    );
    let mut name = name;
    name.push(format!(".{PART_EXTENSION}"));
    path.with_file_name(name)
}

/// Extracts the filename from a `Content-Disposition` header value.
#[must_use]
pub fn filename_from_content_disposition(value: &str) -> Option<String> {
    let mut plain = None;
    let mut encoded = None;
    for parameter in value.split(';').skip(1) {
        let Some((name, raw)) = parameter.split_once('=') else {
            continue;
        };
        let name = name.trim();
        if name.eq_ignore_ascii_case("filename*") {
            encoded = Some(decode_extended(raw.trim()));
        } else if name.eq_ignore_ascii_case("filename") {
            plain = Some(unquote(raw.trim()).to_owned());
        }
    }
    let filename = encoded.or(plain)?;
    sanitize_filename(&filename)
}

/// Extracts the last non-empty path segment of a URL, percent-decoded.
#[must_use]
pub fn filename_from_url(url: &Url) -> Option<String> {
    let segment = url
        .path_segments()
        .and_then(|segments| segments.rev().find(|segment| !segment.is_empty()))?;
    let decoded = percent_decode_str(segment).decode_utf8_lossy();
    sanitize_filename(&decoded)
}

/// Sanitizes a page title for use as a filename stem.
#[must_use]
pub fn filename_from_title(title: &str) -> Option<String> {
    sanitize_filename(title)
}

/// Returns whether the URL path ends in a filename with an extension.
#[must_use]
pub fn url_has_filename(url: &Url) -> bool {
    filename_from_url(url).is_some_and(|name| {
        Path::new(&name)
            .extension()
            .is_some_and(|extension| !extension.is_empty())
    })
}

/// Returns the filename a URL suggests before resolving the download.
#[must_use]
pub fn preview_filename(url: &str) -> String {
    Url::parse(url)
        .ok()
        .and_then(|parsed| filename_from_url(&parsed))
        .unwrap_or_else(|| FALLBACK_FILENAME.to_owned())
}

/// Splits a filename into its stem and extension, ignoring empty parts.
#[must_use]
pub fn split_extension(name: &str) -> (String, String) {
    match name.rsplit_once('.') {
        Some((stem, extension)) if !stem.is_empty() && !extension.is_empty() => {
            (stem.to_owned(), extension.to_owned())
        }
        _ => (name.to_owned(), String::new()),
    }
}

/// Media kind used to select a pending download's filename.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FilenameMedia {
    /// Ordinary file download whose extension comes from a candidate name.
    File,
    /// Video or audio download with its output extension, without a leading dot.
    Video(&'static str),
}

/// Candidate names available while resolving a pending download.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FilenameCandidates<'a> {
    /// Name suggested by the URL path, including the fallback name.
    pub url: &'a str,
    /// Raw page title candidate, when one has arrived.
    pub title: Option<&'a str>,
    /// Filename resolved from response headers or media metadata.
    pub resolved: Option<&'a str>,
    /// Current full filename shown in the dialog.
    pub current: &'a str,
}

/// Filename chosen for a pending download before confirmation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelectedFilename {
    /// Editable name stem, without the extension.
    pub stem: String,
    /// Extension without a leading dot, empty when there is none.
    pub extension: String,
}

impl SelectedFilename {
    /// Returns the complete filename with its extension, when present.
    #[must_use]
    pub fn full(&self) -> String {
        compose_filename(&self.stem, &self.extension)
    }
}

/// Removes surrounding whitespace and leading dots from an edited extension.
#[must_use]
pub fn normalize_extension(extension: &str) -> &str {
    extension.trim().trim_start_matches('.')
}

/// Joins a filename stem with an optional extension that has no leading dot.
#[must_use]
pub fn compose_filename(stem: &str, extension: &str) -> String {
    if extension.is_empty() {
        stem.to_owned()
    } else {
        format!("{stem}.{extension}")
    }
}

/// Selects the filename for a pending download from available candidates.
#[must_use]
pub fn select_filename(
    media: FilenameMedia,
    candidates: FilenameCandidates<'_>,
    edited: bool,
) -> SelectedFilename {
    let (url_stem, url_extension) = split_extension(candidates.url);
    let title = if url_extension.is_empty() {
        candidates.title.and_then(filename_from_title)
    } else {
        None
    };
    let resolved = candidates.resolved.map(split_extension);
    let current = split_extension(candidates.current);
    match media {
        FilenameMedia::Video(extension) => {
            let stem = if edited {
                current.0
            } else if let Some(title) = title.as_deref() {
                video_title_stem(title).to_owned()
            } else if let Some((resolved_stem, _)) = &resolved {
                resolved_stem.clone()
            } else {
                url_stem
            };
            SelectedFilename {
                stem,
                extension: extension.to_owned(),
            }
        }
        FilenameMedia::File => {
            let extension = resolved
                .as_ref()
                .map(|(_, extension)| extension.as_str())
                .filter(|extension| !extension.is_empty())
                .map(str::to_owned)
                .or_else(|| (!current.1.is_empty()).then_some(current.1.clone()))
                .unwrap_or(url_extension);
            let stem = if edited {
                current.0
            } else if let Some((resolved_stem, resolved_extension)) = resolved {
                if resolved_extension.is_empty() {
                    title.unwrap_or(resolved_stem)
                } else {
                    resolved_stem
                }
            } else {
                title.unwrap_or(url_stem)
            };
            SelectedFilename { stem, extension }
        }
    }
}

fn video_title_stem(title: &str) -> &str {
    for extension in OUTPUT_EXTENSIONS {
        let extension = format!(".{extension}");
        if title.len() < extension.len() || !title.is_char_boundary(title.len() - extension.len()) {
            continue;
        }
        let suffix = &title[title.len() - extension.len()..];
        if !suffix.eq_ignore_ascii_case(&extension) {
            continue;
        }
        let stem = title[..title.len() - extension.len()].trim_end();
        if !stem.is_empty() {
            return stem;
        }
    }
    title
}

/// Returns a filename that does not collide with an existing name.
#[must_use]
pub fn unique_filename(base: &str, exists: &dyn Fn(&str) -> bool) -> String {
    if !exists(base) {
        return base.to_owned();
    }
    let extension = Path::new(base)
        .extension()
        .and_then(std::ffi::OsStr::to_str)
        .map(str::to_owned);
    let stem = extension.as_ref().map_or(base, |extension| {
        base.strip_suffix(&format!(".{extension}")).unwrap_or(base)
    });
    let mut suffix = 1_u32;
    loop {
        let candidate = match &extension {
            Some(extension) => format!("{stem}-{suffix}.{extension}"),
            None => format!("{stem}-{suffix}"),
        };
        if !exists(&candidate) {
            return candidate;
        }
        suffix = suffix.saturating_add(1);
    }
}

/// Resolves the destination filename from headers, URL and existing names.
#[must_use]
pub fn resolve_filename(
    content_disposition: Option<&str>,
    url: &Url,
    exists: &dyn Fn(&str) -> bool,
) -> String {
    let base = content_disposition
        .and_then(filename_from_content_disposition)
        .or_else(|| filename_from_url(url))
        .unwrap_or_else(|| FALLBACK_FILENAME.to_owned());
    unique_filename(&base, exists)
}

fn decode_extended(raw: &str) -> String {
    let raw = unquote(raw);
    let encoded = raw.split_once("''").map_or(raw, |(_, encoded)| encoded);
    percent_decode_str(encoded).decode_utf8_lossy().into_owned()
}

fn unquote(value: &str) -> &str {
    value
        .strip_prefix('"')
        .and_then(|value| value.strip_suffix('"'))
        .unwrap_or(value)
}

/// Checks that an explicit download name is a single portable filename.
pub(crate) fn is_valid_explicit_filename(value: &str) -> bool {
    !value.ends_with('.') && sanitize_filename(value).as_deref() == Some(value)
}

fn sanitize_filename(value: &str) -> Option<String> {
    let replaced: String = value
        .chars()
        .map(|character| match character {
            '/' | '\\' | ':' | '<' | '>' | '"' | '|' | '?' | '*' | '\0' => '_',
            character if character.is_control() => '_',
            character => character,
        })
        .collect();
    let trimmed = replaced.trim();
    if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
        None
    } else {
        Some(trimmed.to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_content_disposition_filename_is_used() {
        let result = filename_from_content_disposition("attachment; filename=\"report.pdf\"");

        assert_eq!(result.as_deref(), Some("report.pdf"));
    }

    #[test]
    fn encoded_content_disposition_filename_wins() {
        let result = filename_from_content_disposition(
            "attachment; filename=\"fallback.pdf\"; filename*=UTF-8''my%20report.pdf",
        );

        assert_eq!(result.as_deref(), Some("my report.pdf"));
    }

    #[test]
    fn unquoted_content_disposition_filename_is_accepted() {
        let result = filename_from_content_disposition("attachment; filename=plain.txt");

        assert_eq!(result.as_deref(), Some("plain.txt"));
    }

    #[test]
    fn url_fallback_uses_decoded_last_segment() {
        let url = Url::parse("https://example.test/files/my%20archive.zip?token=secret#part")
            .expect("url");

        assert_eq!(filename_from_url(&url).as_deref(), Some("my archive.zip"));
    }

    #[test]
    fn url_without_a_path_segment_has_no_filename() {
        let url = Url::parse("https://example.test/").expect("url");

        assert_eq!(filename_from_url(&url), None);
    }

    #[test]
    fn title_is_sanitized_for_use_as_a_filename() {
        assert_eq!(
            filename_from_title("  My / Video: Part 1  ").as_deref(),
            Some("My _ Video_ Part 1")
        );
        assert_eq!(
            filename_from_title("Movie | Site? <HD> \"x\" *").as_deref(),
            Some("Movie _ Site_ _HD_ _x_ _")
        );
        assert_eq!(filename_from_title("   "), None);
        assert_eq!(filename_from_title(".."), None);
    }

    #[test]
    fn url_filename_requires_an_extension() {
        let stream = Url::parse("https://example.test/video/stream.m3u8").expect("url");
        let extensionless = Url::parse("https://example.test/playlist/794326").expect("url");
        let root = Url::parse("https://example.test/").expect("url");

        assert!(url_has_filename(&stream));
        assert!(!url_has_filename(&extensionless));
        assert!(!url_has_filename(&root));
    }

    #[test]
    fn collision_suffix_goes_before_the_extension() {
        let exists = |name: &str| matches!(name, "report.pdf" | "report-1.pdf");

        assert_eq!(unique_filename("report.pdf", &exists), "report-2.pdf");
    }

    #[test]
    fn collision_suffix_goes_after_a_name_without_extension() {
        let exists = |name: &str| name == "README";

        assert_eq!(unique_filename("README", &exists), "README-1");
    }

    #[test]
    fn missing_metadata_falls_back_to_a_constant_name() {
        let url = Url::parse("https://example.test/").expect("url");

        let result = resolve_filename(None, &url, &|_| false);

        assert_eq!(result, FALLBACK_FILENAME);
    }

    #[test]
    fn path_separators_are_removed_from_header_names() {
        let result = filename_from_content_disposition("attachment; filename=\"../evil.sh\"");

        assert_eq!(result.as_deref(), Some(".._evil.sh"));
    }

    #[test]
    fn part_extension_is_appended_after_the_full_name() {
        assert_eq!(part_filename("archive.tar.gz"), "archive.tar.gz.part");
    }

    #[test]
    fn part_path_keeps_the_directory() {
        let path = Path::new("downloads/archive.tar.gz");

        assert_eq!(part_path(path), Path::new("downloads/archive.tar.gz.part"));
    }

    #[test]
    fn preview_uses_the_last_path_segment() {
        assert_eq!(
            preview_filename("https://example.test/files/report.pdf"),
            "report.pdf"
        );
    }

    #[test]
    fn preview_falls_back_when_the_url_has_no_file_name() {
        assert_eq!(preview_filename("not a url"), FALLBACK_FILENAME);
        assert_eq!(preview_filename("https://example.test/"), FALLBACK_FILENAME);
    }

    #[test]
    fn extension_is_split_from_the_stem() {
        assert_eq!(
            split_extension("archive.rar"),
            ("archive".to_owned(), "rar".to_owned())
        );
        assert_eq!(
            split_extension("archive.tar.gz"),
            ("archive.tar".to_owned(), "gz".to_owned())
        );
    }

    #[test]
    fn names_without_an_extension_stay_whole() {
        assert_eq!(
            split_extension("archive"),
            ("archive".to_owned(), String::new())
        );
        assert_eq!(
            split_extension(".hidden"),
            (".hidden".to_owned(), String::new())
        );
        assert_eq!(
            split_extension("archive."),
            ("archive.".to_owned(), String::new())
        );
    }

    fn select(
        media: FilenameMedia,
        url: &str,
        title: Option<&str>,
        resolved: Option<&str>,
        current: &str,
        edited: bool,
    ) -> String {
        select_filename(
            media,
            FilenameCandidates {
                url,
                title,
                resolved,
                current,
            },
            edited,
        )
        .full()
    }

    #[test]
    fn page_title_names_a_video_when_the_url_has_no_filename() {
        let selected = select(
            FilenameMedia::Video("mp4"),
            "1",
            Some("My / Video"),
            None,
            "1",
            false,
        );
        assert_eq!(selected, "My _ Video.mp4");

        let selected = select(
            FilenameMedia::Video("mp4"),
            "1",
            Some("My / Video"),
            Some("1.mp4"),
            "My _ Video.mp4",
            false,
        );

        assert_eq!(selected, "My _ Video.mp4");
    }

    #[test]
    fn url_filename_wins_over_the_page_title() {
        let selected = select(
            FilenameMedia::Video("mp4"),
            "stream.m3u8",
            Some("Page Title"),
            None,
            "stream.mp4",
            false,
        );

        assert_eq!(selected, "stream.mp4");
    }

    #[test]
    fn page_title_strips_an_existing_mp4_suffix() {
        let selected = select(
            FilenameMedia::Video("mp4"),
            "1",
            Some("Movie.MP4"),
            None,
            "1.mp4",
            false,
        );

        assert_eq!(selected, "Movie.mp4");
    }

    #[test]
    fn audio_only_source_uses_the_m4a_extension() {
        let selected = select(
            FilenameMedia::Video("m4a"),
            "1",
            Some("Song.M4A"),
            None,
            "1.m4a",
            false,
        );
        assert_eq!(selected, "Song.m4a");

        let selected = select(
            FilenameMedia::Video("m4a"),
            "1",
            Some("Song.M4A"),
            Some("1.m4a"),
            "Song.m4a",
            false,
        );

        assert_eq!(selected, "Song.m4a");
    }

    #[test]
    fn late_page_title_updates_a_video_pending() {
        let before_title = select(
            FilenameMedia::Video("mp4"),
            "1",
            None,
            Some("1.mp4"),
            "1.mp4",
            false,
        );
        assert_eq!(before_title, "1.mp4");

        let after_title = select(
            FilenameMedia::Video("mp4"),
            "1",
            Some("My Video"),
            Some("1.mp4"),
            "1.mp4",
            false,
        );

        assert_eq!(after_title, "My Video.mp4");
    }

    #[test]
    fn late_page_title_does_not_overwrite_an_edited_name() {
        let selected = select(
            FilenameMedia::Video("mp4"),
            "1",
            Some("My Video"),
            None,
            "Custom.mp4",
            true,
        );

        assert_eq!(selected, "Custom.mp4");
    }

    #[test]
    fn file_preview_extension_wins_over_the_page_title() {
        let before_preview = select(
            FilenameMedia::File,
            "123",
            Some("Page Title"),
            None,
            "Page Title",
            false,
        );
        assert_eq!(before_preview, "Page Title");

        let after_preview = select(
            FilenameMedia::File,
            "123",
            Some("Page Title"),
            Some("report.pdf"),
            "Page Title",
            false,
        );

        assert_eq!(after_preview, "report.pdf");
    }

    #[test]
    fn file_preview_without_an_extension_keeps_the_page_title() {
        let selected = select(
            FilenameMedia::File,
            "123",
            Some("Page Title"),
            Some("123"),
            "Page Title",
            false,
        );

        assert_eq!(selected, "Page Title");
    }

    #[test]
    fn file_preview_extension_does_not_overwrite_an_edited_name() {
        let selected = select(
            FilenameMedia::File,
            "123",
            Some("Page Title"),
            Some("report.pdf"),
            "Custom",
            true,
        );

        assert_eq!(selected, "Custom.pdf");
    }

    #[test]
    fn edited_name_and_extension_form_the_filename() {
        assert_eq!(
            compose_filename("renamed", normalize_extension(" .rar ")),
            "renamed.rar"
        );
    }

    #[test]
    fn empty_extension_leaves_the_name_unchanged() {
        assert_eq!(compose_filename("renamed", ""), "renamed");
    }

    #[test]
    fn video_preview_filename_preserves_an_edited_stem() {
        let selected = select(
            FilenameMedia::Video("mp4"),
            "1",
            None,
            Some("1.mp4"),
            "Custom.mp4",
            true,
        );

        assert_eq!(selected, "Custom.mp4");
    }
}
