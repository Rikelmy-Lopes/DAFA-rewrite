//! File type hints for finder results.

use url::Url;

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

/// Infers a file type from the URL path without inspecting the server response.
#[must_use]
pub fn file_kind(url: &str) -> FileKind {
    let Ok(url) = Url::parse(url) else {
        return FileKind::File;
    };
    let Some(name) = url
        .path_segments()
        .and_then(|mut segments| segments.next_back())
    else {
        return FileKind::File;
    };
    let Some((_, extension)) = name.rsplit_once('.') else {
        return FileKind::File;
    };
    match extension.to_ascii_lowercase().as_str() {
        "txt" | "log" | "md" | "vtt" | "srt" => FileKind::Text,
        "pdf" | "doc" | "docx" | "odt" | "rtf" | "xls" | "xlsx" | "ods" | "csv" | "ppt"
        | "pptx" | "odp" | "epub" | "mobi" => FileKind::Document,
        "7z" | "arj" | "bz2" | "cab" | "gz" | "lz" | "lz4" | "lzma" | "rar" | "tar" | "tbz2"
        | "tgz" | "txz" | "tzst" | "xz" | "zip" | "zst" => FileKind::Archive,
        "avif" | "bmp" | "gif" | "ico" | "jpeg" | "jpg" | "png" | "svg" | "webp" => FileKind::Image,
        "3g2" | "3gp" | "asf" | "avi" | "divx" | "f4v" | "flv" | "m2ts" | "m3u8" | "m4v"
        | "mkv" | "mov" | "mp4" | "mpd" | "mpeg" | "mpg" | "mts" | "ogv" | "rm" | "rmvb" | "ts"
        | "vob" | "webm" | "wmv" => FileKind::Video,
        "aac" | "flac" | "m4a" | "mp3" | "ogg" | "opus" | "wav" | "wma" => FileKind::Audio,
        _ => FileKind::File,
    }
}

#[cfg(test)]
mod tests {
    use super::{file_kind, FileKind};

    #[test]
    fn identifies_types_from_url_paths() {
        for (url, expected) in [
            (
                "https://example.test/read.TXT?name=video.mp4",
                FileKind::Text,
            ),
            (
                "https://example.test/report.pdf#archive.zip",
                FileKind::Document,
            ),
            ("https://example.test/archive.tar.gz", FileKind::Archive),
            ("https://example.test/image.PNG", FileKind::Image),
            ("https://example.test/stream.m3u8", FileKind::Video),
            ("https://example.test/sound.mp3", FileKind::Audio),
            ("https://example.test/unknown", FileKind::File),
            ("https://example.test/path/", FileKind::File),
            ("not a url", FileKind::File),
        ] {
            assert_eq!(file_kind(url), expected, "{url}");
        }
    }
}
