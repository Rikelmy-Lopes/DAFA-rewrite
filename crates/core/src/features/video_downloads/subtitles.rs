//! Discovers HLS subtitle renditions and assembles standalone WebVTT.

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::path::Path;
use std::sync::atomic::AtomicBool;

use m3u8_rs::{AlternativeMedia, AlternativeMediaType};
use tokio::fs::{self, File};
use tokio::io::AsyncWriteExt;
use url::Url;

use super::manifest::check_cancel;
use super::staging::publish;
use super::{join, Track, VideoError, VideoStaging};
use crate::ids::DownloadId;

/// Extension of a standalone subtitle download.
pub const SUBTITLE_EXTENSION: &str = "vtt";

/// A named subtitle rendition declared by an HLS master.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubtitleOption {
    /// Resolved subtitle resource URL.
    pub url: Url,
    /// Name declared by the manifest.
    pub name: String,
    /// Language tag, when declared.
    pub language: Option<String>,
}

pub(super) fn renditions(
    base: &Url,
    alternatives: &[AlternativeMedia],
    group: Option<&str>,
) -> Vec<SubtitleOption> {
    alternatives
        .iter()
        .filter(|entry| {
            entry.media_type == AlternativeMediaType::Subtitles
                && group.is_none_or(|group| entry.group_id == group)
        })
        .filter_map(|entry| {
            let uri = entry.uri.as_deref().filter(|uri| !uri.trim().is_empty())?;
            Some(SubtitleOption {
                url: join(base, uri).ok()?,
                name: entry.name.clone(),
                language: entry.language.clone(),
            })
        })
        .collect()
}

const MAX_TEXT_BYTES: usize = 16 * 1024 * 1024;
const MPEGTS_WRAP: i64 = 1 << 33;

pub(super) fn is_webvtt(text: &str) -> bool {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    text.lines().next().is_some_and(|line| {
        line == "WEBVTT" || line.starts_with("WEBVTT ") || line.starts_with("WEBVTT\t")
    })
}

pub(super) async fn assemble(
    track: &Track,
    staging: &dyn VideoStaging,
    id: DownloadId,
    cancel: &AtomicBool,
) -> Result<String, VideoError> {
    let mut assembly = Assembly::default();
    let mut remaining = MAX_TEXT_BYTES;
    let mut index = 0;
    let mut header_map = None;
    if track.init.is_some() {
        let header = read_text(staging, id, index, &mut remaining).await?;
        let (head, body) = split_header(&header)?;
        if !body.trim().is_empty() {
            return Err(VideoError::Unsupported);
        }
        header_map = timestamp_map(head)?;
        index += 1;
    }
    for _ in &track.segments {
        check_cancel(cancel)?;
        let text = read_text(staging, id, index, &mut remaining).await?;
        assembly.append(&text, header_map, track.init.is_some())?;
        index += 1;
    }
    assembly.render()
}

async fn read_text(
    staging: &dyn VideoStaging,
    id: DownloadId,
    index: usize,
    remaining: &mut usize,
) -> Result<String, VideoError> {
    let bytes = staging.read(id, index, *remaining as u64).await?;
    let text = String::from_utf8(bytes)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
    *remaining = remaining
        .checked_sub(text.len())
        .ok_or(VideoError::Unsupported)?;
    Ok(text.replace("\r\n", "\n").replace('\r', "\n"))
}

pub(super) async fn write(
    output: &Path,
    text: &str,
    cancel: &AtomicBool,
) -> Result<u64, VideoError> {
    let parent = output.parent().ok_or(VideoError::Invalid)?;
    let name = output.file_name().ok_or(VideoError::Invalid)?;
    fs::create_dir_all(parent).await?;
    let scratch = tempfile::tempdir_in(parent)?;
    let path = scratch.path().join(name);
    let mut file = File::create(&path).await?;
    file.write_all(text.as_bytes()).await?;
    check_cancel(cancel)?;
    publish(file, &path, output).await?;
    Ok(text.len() as u64)
}

#[derive(Default)]
struct Assembly {
    origin: Option<i64>,
    previous_ticks: i64,
    definitions: Vec<String>,
    cues: BTreeSet<(i64, i64, String, String)>,
}

impl Assembly {
    fn append(
        &mut self,
        text: &str,
        header_map: Option<i64>,
        has_init: bool,
    ) -> Result<(), VideoError> {
        let (map, body) = if is_webvtt(text) {
            let (head, body) = split_header(text)?;
            (timestamp_map(head)?.or(header_map), body)
        } else if has_init {
            (header_map, text)
        } else {
            return Err(VideoError::Invalid);
        };
        let offset = self.offset(map);
        for block in body.split("\n\n").map(str::trim).filter(|b| !b.is_empty()) {
            let first = block.lines().next().ok_or(VideoError::Invalid)?;
            if first == "NOTE" || first.starts_with("NOTE ") || first.starts_with("NOTE\t") {
                continue;
            }
            if matches!(first, "STYLE" | "REGION") {
                if !self.definitions.iter().any(|entry| entry == block) {
                    self.definitions.push(block.to_owned());
                }
                continue;
            }
            let cue = parse_cue(block, offset)?;
            if cue.1 > 0 {
                self.cues.insert(cue);
            }
        }
        Ok(())
    }

    fn offset(&mut self, map: Option<i64>) -> i64 {
        let Some(ticks) = map else {
            return 0;
        };
        // A standalone rendition has no video clock. Use its first map as the
        // presentation origin; subsequent maps keep relative offsets and wrap.
        let origin = *self.origin.get_or_insert(ticks);
        let delta = ticks - origin;
        let half = MPEGTS_WRAP / 2;
        let unwrapped = self.previous_ticks
            + (delta - self.previous_ticks + half).rem_euclid(MPEGTS_WRAP)
            - half;
        self.previous_ticks = unwrapped;
        unwrapped / 90
    }

    fn render(self) -> Result<String, VideoError> {
        let mut output = String::from("WEBVTT\n\n");
        for definition in self.definitions {
            writeln!(output, "{definition}\n").map_err(|_| VideoError::Invalid)?;
        }
        for (start, end, settings, payload) in self.cues {
            let start = format_time(start.max(0));
            let end = format_time(end);
            writeln!(output, "{start} --> {end}{settings}\n{payload}\n")
                .map_err(|_| VideoError::Invalid)?;
            if output.len() > MAX_TEXT_BYTES {
                return Err(VideoError::Unsupported);
            }
        }
        Ok(output)
    }
}

fn split_header(text: &str) -> Result<(&str, &str), VideoError> {
    if !is_webvtt(text) {
        return Err(VideoError::Invalid);
    }
    Ok(text.split_once("\n\n").unwrap_or((text, "")))
}

fn timestamp_map(header: &str) -> Result<Option<i64>, VideoError> {
    let Some(map) = header
        .lines()
        .find_map(|line| line.strip_prefix("X-TIMESTAMP-MAP="))
    else {
        return Ok(None);
    };
    let mut local = None;
    let mut ticks = None;
    for field in map.split(',').map(str::trim) {
        if let Some(value) = field.strip_prefix("LOCAL:") {
            local = parse_time(value).and_then(|time| time.checked_mul(90));
        }
        if let Some(value) = field.strip_prefix("MPEGTS:") {
            ticks = value
                .parse::<i64>()
                .ok()
                .filter(|t| (0..MPEGTS_WRAP).contains(t));
        }
    }
    Ok(Some(
        ticks.ok_or(VideoError::Invalid)? - local.ok_or(VideoError::Invalid)?,
    ))
}

fn parse_cue(block: &str, offset: i64) -> Result<(i64, i64, String, String), VideoError> {
    let (first, rest) = block.split_once('\n').unwrap_or((block, ""));
    let (timing, payload) = if first.contains("-->") {
        (first, rest)
    } else {
        rest.split_once('\n').unwrap_or((rest, ""))
    };
    let (start, end) = timing.split_once("-->").ok_or(VideoError::Invalid)?;
    let end = end.trim_start();
    let split = end.find(char::is_whitespace).unwrap_or(end.len());
    let time = |value: &str| {
        parse_time(value)
            .and_then(|ms| ms.checked_add(offset))
            .ok_or(VideoError::Invalid)
    };
    let start = time(start.trim())?;
    let end_time = time(&end[..split])?;
    if end_time <= start {
        return Err(VideoError::Invalid);
    }
    Ok((start, end_time, end[split..].to_owned(), payload.to_owned()))
}

fn parse_time(value: &str) -> Option<i64> {
    let (time, millis) = value.split_once('.')?;
    if millis.len() != 3
        || !value
            .bytes()
            .all(|b| b.is_ascii_digit() || b == b':' || b == b'.')
    {
        return None;
    }
    let (minutes, seconds) = time.rsplit_once(':')?;
    let (hours, minutes) = minutes.rsplit_once(':').unwrap_or(("0", minutes));
    let seconds = seconds.parse::<i64>().ok().filter(|s| *s < 60)?;
    let minutes = minutes.parse::<i64>().ok().filter(|m| *m < 60)?;
    let hours = hours.parse::<i64>().ok()?;
    let millis = millis.parse::<i64>().ok()?;
    hours
        .checked_mul(3_600_000)?
        .checked_add(minutes * 60_000 + seconds * 1_000 + millis)
        .filter(|ms| *ms < MPEGTS_WRAP * 1_000)
}

fn format_time(ms: i64) -> String {
    let hours = ms / 3_600_000;
    let minutes = ms / 60_000 % 60;
    let seconds = ms / 1_000 % 60;
    let millis = ms % 1_000;
    format!("{hours:02}:{minutes:02}:{seconds:02}.{millis:03}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merges_segments_and_deduplicates_cues_without_offsetting_absolute_times() {
        let mut vtt = Assembly::default();
        let segment = "WEBVTT\n\n00:02.000 --> 00:03.000 line:90%\nhello\n";
        vtt.append(segment, None, false).unwrap();
        vtt.append(segment, None, false).unwrap();
        assert_eq!(
            vtt.render().unwrap(),
            "WEBVTT\n\n00:00:02.000 --> 00:00:03.000 line:90%\nhello\n\n"
        );
    }

    #[test]
    fn maps_relative_cues_across_mpeg_timestamp_wrap() {
        let mut vtt = Assembly::default();
        let first = format!(
            "WEBVTT\nX-TIMESTAMP-MAP=LOCAL:00:00.000,MPEGTS:{}\n\n00:00.000 --> 00:01.000\nfirst",
            MPEGTS_WRAP - 90_000
        );
        let second = "WEBVTT\nX-TIMESTAMP-MAP=MPEGTS:90000,LOCAL:00:00.000\n\n00:00.000 --> 00:01.000\nsecond";
        vtt.append(&first, None, false).unwrap();
        vtt.append(second, None, false).unwrap();
        assert!(vtt
            .render()
            .unwrap()
            .contains("00:00:02.000 --> 00:00:03.000\nsecond"));
    }
}
