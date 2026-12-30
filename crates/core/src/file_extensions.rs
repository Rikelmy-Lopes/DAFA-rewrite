//! Extension policy shared by File Finder and video URL detection.

/// Broad file type inferred from a result URL.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileKind {
    /// File with no recognized type.
    File,
    /// Plain text.
    Text,
    /// Document, spreadsheet, presentation, or ebook.
    Document,
    /// Compressed archive.
    Archive,
    /// Image.
    Image,
    /// Video or stream manifest.
    Video,
    /// Audio recording.
    Audio,
}

/// File Finder filter that discovers links by extension.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LinkFilter {
    /// Generic downloads.
    Download,
    /// Video files and stream manifests.
    Video,
}

impl LinkFilter {
    /// Lists the lowercase ASCII alphanumeric extensions accepted by this filter.
    pub fn extensions(self) -> impl Iterator<Item = &'static str> {
        EXTENSIONS
            .iter()
            .filter_map(move |&(extension, _, filter)| (filter == Some(self)).then_some(extension))
    }
}

/// Finds the file kind for a bare extension, ignoring ASCII case.
pub(crate) fn extension_kind(extension: &str) -> Option<FileKind> {
    EXTENSIONS
        .iter()
        .find(|&&(suffix, _, _)| suffix.eq_ignore_ascii_case(extension))
        .map(|&(_, kind, _)| kind)
}

use FileKind::{Archive, Audio, Document, File, Image, Text, Video};
use LinkFilter::{Download, Video as VideoLink};

// Classification and discovery differ: some displayable types are never collected as links.
const EXTENSIONS: &[(&str, FileKind, Option<LinkFilter>)] = &[
    ("log", Text, None),
    ("md", Text, None),
    ("srt", Text, None),
    ("txt", Text, Some(Download)),
    ("vtt", Text, None),
    ("csv", Document, Some(Download)),
    ("doc", Document, Some(Download)),
    ("docx", Document, Some(Download)),
    ("epub", Document, Some(Download)),
    ("mobi", Document, Some(Download)),
    ("odp", Document, Some(Download)),
    ("ods", Document, Some(Download)),
    ("odt", Document, Some(Download)),
    ("pdf", Document, Some(Download)),
    ("ppt", Document, Some(Download)),
    ("pptx", Document, Some(Download)),
    ("rtf", Document, Some(Download)),
    ("xls", Document, Some(Download)),
    ("xlsx", Document, Some(Download)),
    ("7z", Archive, Some(Download)),
    ("arj", Archive, Some(Download)),
    ("bz2", Archive, Some(Download)),
    ("cab", Archive, Some(Download)),
    ("gz", Archive, Some(Download)),
    ("lz", Archive, Some(Download)),
    ("lz4", Archive, Some(Download)),
    ("lzma", Archive, Some(Download)),
    ("rar", Archive, Some(Download)),
    ("tar", Archive, Some(Download)),
    ("tbz2", Archive, Some(Download)),
    ("tgz", Archive, Some(Download)),
    ("txz", Archive, Some(Download)),
    ("tzst", Archive, Some(Download)),
    ("xz", Archive, Some(Download)),
    ("zip", Archive, Some(Download)),
    ("zst", Archive, Some(Download)),
    ("avif", Image, None),
    ("bmp", Image, None),
    ("gif", Image, None),
    ("ico", Image, None),
    ("jpeg", Image, None),
    ("jpg", Image, None),
    ("png", Image, None),
    ("svg", Image, None),
    ("webp", Image, None),
    ("aac", Audio, Some(Download)),
    ("flac", Audio, Some(Download)),
    ("m4a", Audio, Some(Download)),
    ("mp3", Audio, Some(Download)),
    ("ogg", Audio, Some(Download)),
    ("opus", Audio, Some(Download)),
    ("wav", Audio, Some(Download)),
    ("wma", Audio, Some(Download)),
    ("3g2", Video, Some(VideoLink)),
    ("3gp", Video, Some(VideoLink)),
    ("asf", Video, Some(VideoLink)),
    ("avi", Video, Some(VideoLink)),
    ("divx", Video, Some(VideoLink)),
    ("f4v", Video, Some(VideoLink)),
    ("flv", Video, Some(VideoLink)),
    ("m2ts", Video, Some(VideoLink)),
    ("m3u8", Video, Some(VideoLink)),
    ("m4v", Video, Some(VideoLink)),
    ("mkv", Video, Some(VideoLink)),
    ("mov", Video, Some(VideoLink)),
    ("mp4", Video, Some(VideoLink)),
    ("mpd", Video, Some(VideoLink)),
    ("mpeg", Video, Some(VideoLink)),
    ("mpg", Video, Some(VideoLink)),
    ("mts", Video, Some(VideoLink)),
    ("ogv", Video, Some(VideoLink)),
    ("rm", Video, Some(VideoLink)),
    ("rmvb", Video, Some(VideoLink)),
    ("ts", Video, Some(VideoLink)),
    ("vob", Video, Some(VideoLink)),
    ("webm", Video, Some(VideoLink)),
    ("wmv", Video, Some(VideoLink)),
    ("apk", File, Some(Download)),
    ("apks", File, Some(Download)),
    ("appimage", File, Some(Download)),
    ("appx", File, Some(Download)),
    ("appxbundle", File, Some(Download)),
    ("bat", File, Some(Download)),
    ("deb", File, Some(Download)),
    ("dmg", File, Some(Download)),
    ("exe", File, Some(Download)),
    ("img", File, Some(Download)),
    ("ipa", File, Some(Download)),
    ("iso", File, Some(Download)),
    ("msi", File, Some(Download)),
    ("msix", File, Some(Download)),
    ("msixbundle", File, Some(Download)),
    ("pkg", File, Some(Download)),
    ("rpm", File, Some(Download)),
    ("sh", File, Some(Download)),
    ("torrent", File, Some(Download)),
    ("vhd", File, Some(Download)),
    ("vhdx", File, Some(Download)),
    ("vmdk", File, Some(Download)),
    ("xapk", File, Some(Download)),
];

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::{LinkFilter, EXTENSIONS};

    #[test]
    fn lists_each_extension_once() {
        let mut seen = HashSet::new();
        for &(extension, _, _) in EXTENSIONS {
            assert!(seen.insert(extension), "duplicate extension {extension}");
        }
    }

    #[test]
    fn extensions_are_safe_to_embed_in_a_regex() {
        for &(extension, _, _) in EXTENSIONS {
            assert!(
                !extension.is_empty()
                    && extension
                        .bytes()
                        .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit()),
                "invalid extension {extension}"
            );
        }
    }

    #[test]
    fn includes_common_downloadable_file_types() {
        let downloadable: HashSet<_> = LinkFilter::Download.extensions().collect();
        for extension in [
            "exe", "zip", "iso", "pdf", "doc", "docx", "xls", "xlsx", "ppt", "pptx", "odt", "ods",
            "odp", "txt", "csv", "rtf", "mp3", "m4a", "aac", "flac", "wav", "ogg", "opus", "wma",
        ] {
            assert!(
                downloadable.contains(extension),
                "missing file extension {extension}"
            );
        }
    }

    #[test]
    fn excludes_links_outside_the_generic_download_filter() {
        let downloadable: HashSet<_> = LinkFilter::Download.extensions().collect();
        for extension in LinkFilter::Video.extensions().chain(["html", "jpg", "srt"]) {
            assert!(
                !downloadable.contains(extension),
                "unexpected file extension {extension}"
            );
        }
    }
}
