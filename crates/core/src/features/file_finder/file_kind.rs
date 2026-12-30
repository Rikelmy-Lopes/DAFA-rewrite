//! File type hints for finder results.

use url::Url;

use crate::file_extensions::{extension_kind, FileKind};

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
    extension_kind(extension).unwrap_or(FileKind::File)
}

#[cfg(test)]
mod tests {
    use super::{file_kind, FileKind};
    use crate::file_extensions::LinkFilter;

    #[test]
    fn classifies_every_shared_video_extension() {
        for extension in LinkFilter::Video.extensions() {
            let url = format!(
                "https://example.test/media.{}?download=1#preview",
                extension.to_ascii_uppercase()
            );

            assert_eq!(file_kind(&url), FileKind::Video, "{url}");
        }
    }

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
            ("https://example.test/captions.srt", FileKind::Text),
            ("https://example.test/installer.exe", FileKind::File),
            ("https://example.test/unknown", FileKind::File),
            ("https://example.test/path/", FileKind::File),
            ("not a url", FileKind::File),
        ] {
            assert_eq!(file_kind(url), expected, "{url}");
        }
    }
}
