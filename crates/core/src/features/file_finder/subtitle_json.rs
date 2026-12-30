//! Finds subtitle tracks in JSON without depending on an API's schema.

use serde_json::{Map, Value};
use url::Url;

use crate::features::video_downloads::SubtitleOption;
use crate::http_url::{is_http_url, parse_http_url};
use crate::ports::net::HttpOrigin;

/// Largest decoded JSON response the scanner inspects.
pub const MAX_SUBTITLE_JSON_BYTES: usize = 256 * 1024;

/// Returns whether a response declares a JSON media type.
pub fn is_subtitle_json_mime(content_type: &str) -> bool {
    let mime = content_type.split(';').next().unwrap_or_default().trim();
    mime.eq_ignore_ascii_case("application/json")
        || mime.eq_ignore_ascii_case("text/json")
        || mime
            .rsplit_once('+')
            .is_some_and(|(_, suffix)| suffix.eq_ignore_ascii_case("json"))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct JsonSubtitle {
    pub(super) option: SubtitleOption,
    pub(super) origin: Option<HttpOrigin>,
    pub(super) format: SubtitleFormat,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SubtitleFormat {
    WebVtt,
    SubRip,
}

impl SubtitleFormat {
    fn parse(value: &str) -> Option<Self> {
        match value
            .split(';')
            .next()?
            .trim()
            .trim_start_matches('.')
            .to_ascii_lowercase()
            .as_str()
        {
            "vtt" | "webvtt" | "text/vtt" => Some(Self::WebVtt),
            "srt" | "subrip" | "application/x-subrip" | "text/srt" => Some(Self::SubRip),
            _ => None,
        }
    }
}

pub(super) fn visit_tracks(
    base: &str,
    body: &[u8],
    mut found: impl FnMut(SubtitleOption, SubtitleFormat),
) {
    let Some(base) = parse_http_url(base) else {
        return;
    };
    let body = body.strip_prefix(b"\xef\xbb\xbf").unwrap_or(body);
    if let Ok(value) = serde_json::from_slice(body) {
        visit(&base, &value, &mut found);
    }
}

fn visit(base: &Url, value: &Value, found: &mut impl FnMut(SubtitleOption, SubtitleFormat)) {
    match value {
        Value::Array(items) => {
            for item in items {
                visit(base, item, found);
            }
        }
        Value::Object(entry) => {
            for (key, value) in entry {
                if let Some(raw) = value.as_str() {
                    if let Some((option, format)) = track(base, raw, Some((key, entry))) {
                        found(option, format);
                    }
                } else {
                    visit(base, value, found);
                }
            }
        }
        Value::String(raw) => {
            if let Some((option, format)) = track(base, raw, None) {
                found(option, format);
            }
        }
        _ => {}
    }
}

fn track(
    base: &Url,
    raw: &str,
    context: Option<(&str, &Map<String, Value>)>,
) -> Option<(SubtitleOption, SubtitleFormat)> {
    let raw = raw.trim();
    if raw.is_empty() || raw.len() > 4096 || raw.starts_with(['?', '#']) {
        return None;
    }
    let url_field = context.is_some_and(|(key, _)| {
        matches!(
            key,
            "url" | "src" | "file" | "href" | "uri" | "link" | "downloadUrl" | "download_url"
        )
    });
    let mut url = if url_field || raw.starts_with('/') {
        base.join(raw).ok().filter(is_http_url)?
    } else {
        parse_http_url(raw)?
    };
    url.set_fragment(None);
    if !url.username().is_empty() || url.password().is_some() || url.as_str().len() > 4096 {
        return None;
    }
    let entry = context.map(|(_, entry)| entry);
    let filename = url
        .path_segments()?
        .next_back()
        .filter(|name| !name.is_empty());
    let format = filename
        .and_then(|name| name.rsplit_once('.'))
        .and_then(|(_, extension)| SubtitleFormat::parse(extension))
        .or_else(|| {
            url_field
                .then(|| field(entry, &["format", "mimeType", "mime", "type"]))
                .flatten()
                .and_then(SubtitleFormat::parse)
        })?;
    let language = field(entry, &["language", "lang", "srclang"]).map(str::to_owned);
    let name = field(entry, &["display", "label", "name", "title"])
        .or(language.as_deref())
        .or(filename)
        .unwrap_or_else(|| url.host_str().unwrap_or_default())
        .to_owned();
    Some((
        SubtitleOption {
            url,
            name,
            language,
        },
        format,
    ))
}

fn field<'a>(entry: Option<&'a Map<String, Value>>, keys: &[&str]) -> Option<&'a str> {
    let entry = entry?;
    keys.iter()
        .filter_map(|key| entry.get(*key)?.as_str().map(str::trim))
        .find(|value| !value.is_empty() && value.len() <= 256)
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASE: &str = "https://player.example/api/subtitles/search";

    #[test]
    fn recognizes_tracks_in_different_shapes_without_language_based_deduplication() {
        let mut tracks = Vec::new();
        visit_tracks(
            BASE,
            br#"{"nested":{"builtInSubtitles":[
                {"url":"//cdn.example/pt.vtt?token=1","language":"pt","display":"Portuguese"},
                {"src":"pt-eu.VTT","lang":"pt","label":"European Portuguese"},
                {"downloadUrl":"/captions/123","type":"text/vtt; charset=utf-8"},
                {"href":"https://cdn.example/en.SRT"},
                {"url":"/not-a-subtitle","language":"pt"},
                {"url":"file:///local.vtt"},
                "https://cdn.example/ja.vtt"
            ]}}"#,
            |option, format| tracks.push((option.url.to_string(), option.name, format)),
        );

        assert_eq!(
            tracks,
            [
                (
                    "https://cdn.example/pt.vtt?token=1",
                    "Portuguese",
                    SubtitleFormat::WebVtt
                ),
                (
                    "https://player.example/api/subtitles/pt-eu.VTT",
                    "European Portuguese",
                    SubtitleFormat::WebVtt
                ),
                (
                    "https://player.example/captions/123",
                    "123",
                    SubtitleFormat::WebVtt
                ),
                (
                    "https://cdn.example/en.SRT",
                    "en.SRT",
                    SubtitleFormat::SubRip
                ),
                (
                    "https://cdn.example/ja.vtt",
                    "ja.vtt",
                    SubtitleFormat::WebVtt
                ),
            ]
            .map(|(url, name, format)| (url.to_owned(), name.to_owned(), format)),
        );
    }

    #[test]
    fn malformed_json_does_not_publish_partial_tracks() {
        let mut count = 0;
        visit_tracks(BASE, br#"["https://cdn.example/sub.vtt","#, |_, _| {
            count += 1
        });
        assert_eq!(count, 0);
    }
}
