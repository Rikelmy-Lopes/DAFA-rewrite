//! Plans on-demand HLS playlists.

use std::time::Duration;

use hls_transmux::playlist::{EncryptionMethod, InputId, PlaylistContext};
use hls_transmux::{parse_playlist_snapshot, SourceLocation, TextResource};
use m3u8_rs::{AlternativeMedia, AlternativeMediaType, MediaPlaylist, Playlist, VariantStream};
use url::Url;

use super::manifest::{Manifests, PlanRequest};
use super::{
    estimated_bytes, join, plan_duration, ranged_bytes, supported_codecs, track_duration,
    video_duration, Discovery, MediaSegment, Plan, Resource, SegmentKey, Track, VideoError,
    VideoOption, MAX_SEGMENTS,
};
use crate::ports::net::ByteRange;

pub(super) async fn plans(
    manifests: &Manifests<'_>,
    url: &Url,
    selection: PlanRequest,
    required_variant: Option<&Url>,
) -> Result<Discovery, VideoError> {
    let (base, body) = manifests.read(url).await?;
    match parse(&body)? {
        Playlist::MediaPlaylist(playlist) => {
            if required_variant.is_some()
                || matches!(selection, PlanRequest::Select { height: Some(_) })
            {
                return Err(VideoError::ResolutionUnavailable);
            }
            let video = track(&base, playlist, &body)?;
            let mut estimated_bytes = direct_estimate(&video, &body);
            if estimated_bytes.is_none() && matches!(selection, PlanRequest::Discover) {
                estimated_bytes = sampled_estimate(manifests, &video).await;
            }
            let duration = video_duration(track_duration(&video));
            let selected = match selection {
                PlanRequest::Discover => None,
                PlanRequest::Select { .. } => Some(Plan {
                    resolution: None,
                    video,
                    audio: None,
                }),
            };
            Ok(Discovery {
                options: vec![VideoOption {
                    resolution: None,
                    estimated_bytes,
                    duration,
                    subtitles: Vec::new(),
                }],
                selected,
            })
        }
        Playlist::MasterPlaylist(master) => {
            if !supported_master(&master, &body) {
                return Err(VideoError::Unsupported);
            }
            master_plans(manifests, &base, master, selection, required_variant).await
        }
    }
}

async fn master_plans(
    manifests: &Manifests<'_>,
    base: &Url,
    mut master: m3u8_rs::MasterPlaylist,
    selection: PlanRequest,
    required_variant: Option<&Url>,
) -> Result<Discovery, VideoError> {
    master
        .variants
        .sort_by_key(|variant| std::cmp::Reverse(variant.bandwidth));
    let mut discovery = Discovery::default();
    let mut failure = None;
    let mut offered = false;
    for variant in master.variants {
        let resolution = variant
            .resolution
            .and_then(|resolution| u32::try_from(resolution.height).ok())
            .filter(|height| *height > 0);
        let matches_selection = match selection {
            PlanRequest::Discover => true,
            PlanRequest::Select { height } => height == resolution,
        };
        if variant.is_i_frame
            || !matches_selection
            || required_variant
                .is_some_and(|required| join(base, &variant.uri).as_ref().ok() != Some(required))
        {
            continue;
        }
        offered = true;
        if discovery.has_resolution(resolution) || !supported_variant(&variant) {
            continue;
        }
        let audio = match default_audio(&master.alternatives, &variant) {
            Ok(rendition) => rendition.and_then(|entry| entry.uri.as_deref()),
            Err(error) => {
                failure = Some(error);
                continue;
            }
        };
        if required_variant.is_some() && audio.is_none() {
            continue;
        }
        let bandwidth = variant
            .average_bandwidth
            .filter(|value| *value > 0)
            .unwrap_or(variant.bandwidth);
        match variant_plan(manifests, base, &variant.uri, audio, resolution).await {
            Ok(plan) => {
                discovery.options.push(VideoOption {
                    resolution,
                    estimated_bytes: estimate_plan(&plan, bandwidth),
                    duration: plan_duration(&plan),
                    subtitles: variant.subtitles.as_deref().map_or_else(Vec::new, |group| {
                        super::subtitles::renditions(base, &master.alternatives, Some(group))
                    }),
                });
                if matches!(selection, PlanRequest::Select { .. }) {
                    discovery.selected = Some(plan);
                    break;
                }
            }
            Err(VideoError::Cancelled) => return Err(VideoError::Cancelled),
            Err(error) => failure = Some(error),
        }
    }
    if discovery.options.is_empty() {
        return Err(failure.unwrap_or(
            if offered || (matches!(selection, PlanRequest::Discover) && required_variant.is_none())
            {
                VideoError::Unsupported
            } else {
                VideoError::ResolutionUnavailable
            },
        ));
    }
    Ok(discovery)
}

pub(super) fn supported_master(master: &m3u8_rs::MasterPlaylist, body: &[u8]) -> bool {
    master.session_key.is_empty() && master.variants.len() <= 128 && !has_keys(body)
}

pub(super) fn supported_variant(variant: &VariantStream) -> bool {
    !variant.is_i_frame
        && variant.video.is_none()
        && variant.codecs.as_deref().is_none_or(supported_codecs)
}

pub(super) fn default_audio<'a>(
    alternatives: &'a [AlternativeMedia],
    variant: &VariantStream,
) -> Result<Option<&'a AlternativeMedia>, VideoError> {
    let Some(group) = &variant.audio else {
        return Ok(None);
    };
    alternatives
        .iter()
        .filter(|entry| entry.media_type == AlternativeMediaType::Audio && entry.group_id == *group)
        .max_by_key(|entry| (entry.default, entry.autoselect))
        .map(Some)
        .ok_or(VideoError::Invalid)
}

async fn variant_plan(
    manifests: &Manifests<'_>,
    base: &Url,
    video: &str,
    audio: Option<&str>,
    resolution: Option<u32>,
) -> Result<Plan, VideoError> {
    let video = read_track(manifests, &join(base, video)?).await?;
    let audio = match audio {
        Some(path) => Some(read_track(manifests, &join(base, path)?).await?),
        None => None,
    };
    Ok(Plan {
        resolution,
        video,
        audio,
    })
}

async fn read_track(manifests: &Manifests<'_>, url: &Url) -> Result<Track, VideoError> {
    let (base, body) = manifests.read(url).await?;
    let Playlist::MediaPlaylist(playlist) = parse(&body)? else {
        return Err(VideoError::Unsupported);
    };
    track(&base, playlist, &body)
}

fn estimate_plan(plan: &Plan, bandwidth: u64) -> Option<u64> {
    let audio_ranges = plan.audio.as_ref().map_or(Some(0), ranged_bytes);
    if let (Some(video), Some(audio)) = (ranged_bytes(&plan.video), audio_ranges) {
        return video.checked_add(audio);
    }
    let duration = track_duration(&plan.video).max(plan.audio.as_ref().map_or(0.0, track_duration));
    estimated_bytes(bandwidth, duration)
}

fn direct_estimate(video: &Track, body: &[u8]) -> Option<u64> {
    if let Some(exact) = ranged_bytes(video) {
        return Some(exact);
    }
    let rates = media_bitrates(body)?;
    if rates.len() != video.segments.len() {
        return None;
    }
    video
        .segments
        .iter()
        .zip(rates)
        .try_fold(0_u64, |total, (segment, rate)| {
            total.checked_add(estimated_bytes(rate, segment.duration)?)
        })
}

async fn sampled_estimate(manifests: &Manifests<'_>, track: &Track) -> Option<u64> {
    // One middle segment keeps preview work bounded and avoids a short trailing segment.
    let segment = track
        .segments
        .get(track.segments.len().saturating_sub(1) / 2)?;
    let bytes = match segment.resource.range {
        Some(range) => range.len(),
        None => {
            let range = ByteRange::new(0, 1);
            let request =
                manifests
                    .http
                    .get_resource(&segment.resource.url, Some(range), manifests.origin);
            let resource = tokio::time::timeout(Duration::from_secs(2), request)
                .await
                .ok()?
                .ok()?;
            let total = resource.response.total_size?;
            match resource.response.status {
                200 => total,
                // A length of one may be the partial response's Content-Length.
                206 if resource.range == Some(range) && total > range.len() => total,
                _ => return None,
            }
        }
    };
    estimated_bytes(
        bytes.checked_mul(8)?,
        track_duration(track) / segment.duration,
    )
}

fn media_bitrates(body: &[u8]) -> Option<Vec<u64>> {
    let text = std::str::from_utf8(body).ok()?;
    let mut current = None;
    let mut segment = false;
    let mut rates = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if let Some(value) = line.strip_prefix("#EXT-X-BITRATE:") {
            current = value
                .trim()
                .parse::<u64>()
                .ok()
                .filter(|rate| *rate > 0)
                .and_then(|kbps| kbps.checked_mul(1_000));
        } else if line.starts_with("#EXTINF:") {
            segment = true;
        } else if segment && !line.is_empty() && !line.starts_with('#') {
            rates.push(current?);
            segment = false;
        }
    }
    Some(rates)
}

pub(super) fn parse(body: &[u8]) -> Result<Playlist, VideoError> {
    const FORCED_NO: &[u8] = b"FORCED=NO";

    // The muxer's snapshot parser owns key handling, including METHOD=NONE and key scope.
    let mut normalized;
    let body = if has_keys(body) || body.windows(FORCED_NO.len()).any(|part| part == FORCED_NO) {
        normalized = Vec::with_capacity(body.len());
        for line in body
            .split_inclusive(|byte| *byte == b'\n')
            .filter(|line| !line.starts_with(b"#EXT-X-KEY:"))
        {
            if let Some(attributes) = audio_attributes_without_forced_no(line) {
                normalized.extend_from_slice(b"#EXT-X-MEDIA:");
                normalized.extend_from_slice(&attributes.join(&b','));
                normalized.extend_from_slice(&line[line.trim_ascii_end().len()..]);
            } else {
                normalized.extend_from_slice(line);
            }
        }
        normalized.as_slice()
    } else {
        body
    };
    let (remaining, playlist) = m3u8_rs::parse_playlist(body).map_err(|_| VideoError::Invalid)?;
    if !remaining.iter().all(u8::is_ascii_whitespace) {
        return Err(VideoError::Invalid);
    }
    Ok(playlist)
}

fn audio_attributes_without_forced_no(line: &[u8]) -> Option<Vec<&[u8]>> {
    let attributes = line.trim_ascii_end().strip_prefix(b"#EXT-X-MEDIA:")?;
    let mut quoted = false;
    let mut fields: Vec<_> = attributes
        .split(|&byte| {
            if byte == b'"' {
                quoted = !quoted;
            }
            byte == b',' && !quoted
        })
        .collect();
    // Some packagers emit the default FORCED=NO for audio; m3u8-rs drops the entire rendition.
    if quoted || !fields.contains(&b"TYPE=AUDIO".as_slice()) {
        return None;
    }
    let forced = fields.iter().position(|field| *field == b"FORCED=NO")?;
    fields.remove(forced);
    Some(fields)
}

fn has_keys(body: &[u8]) -> bool {
    body.split(|byte| *byte == b'\n')
        .any(|line| line.starts_with(b"#EXT-X-KEY:"))
}

fn segment_keys(base: &Url, body: &[u8], track: &mut Track) -> Result<(), VideoError> {
    let snapshot = parse_playlist_snapshot(
        &TextResource {
            content: String::from_utf8(body.to_vec()).map_err(|_| VideoError::Invalid)?,
            location: SourceLocation::Url(base.clone()),
        },
        PlaylistContext::new(InputId::new("media").map_err(|_| VideoError::Invalid)?, 0),
    )
    .map_err(|_| VideoError::Invalid)?;
    if snapshot.segments().len() != track.segments.len() {
        return Err(VideoError::Invalid);
    }
    for (segment, entry) in track.segments.iter_mut().zip(snapshot.segments()) {
        if !matches!(entry.location().location(), SourceLocation::Url(url) if url == &segment.resource.url)
        {
            return Err(VideoError::Invalid);
        }
        if entry.gap() || entry.map().is_some_and(|map| !map.keys().is_clear()) {
            return Err(VideoError::Unsupported);
        }
        let key = match entry.keys().candidates() {
            [] => continue,
            [key]
                if key.method() == &EncryptionMethod::Aes128
                    && key.format() == "identity"
                    && key.versions() == [1] =>
            {
                key
            }
            _ => return Err(VideoError::Unsupported),
        };
        if track.init.is_some() || segment.resource.range.is_some() {
            return Err(VideoError::Unsupported);
        }
        let SourceLocation::Url(url) = key.location().location() else {
            return Err(VideoError::Invalid);
        };
        segment.key = Some(SegmentKey {
            url: join(base, url.as_str())?,
            iv: key
                .explicit_iv()
                .unwrap_or_else(|| u128::from(entry.slot().sequence()).to_be_bytes()),
        });
    }
    Ok(())
}

pub(super) fn track(base: &Url, playlist: MediaPlaylist, body: &[u8]) -> Result<Track, VideoError> {
    if !playlist.end_list
        || playlist.i_frames_only
        || playlist.segments.is_empty()
        || playlist.segments.len() > MAX_SEGMENTS
    {
        return Err(VideoError::Unsupported);
    }
    let mut init = None;
    let mut segments: Vec<MediaSegment> = Vec::with_capacity(playlist.segments.len());
    for segment in playlist.segments {
        if segment.discontinuity || !segment.duration.is_finite() || segment.duration <= 0.0 {
            return Err(VideoError::Unsupported);
        }
        if let Some(map) = segment.map {
            let url = join(base, &map.uri)?;
            let range = map
                .byte_range
                .as_ref()
                .map(|range| byte_range(range, None))
                .transpose()?;
            let new_init = Resource { url, range };
            if init.as_ref().is_some_and(|previous| *previous != new_init)
                || (init.is_none() && !segments.is_empty())
            {
                return Err(VideoError::Unsupported);
            }
            init = Some(new_init);
        }
        let url = join(base, &segment.uri)?;
        let next_offset = segments
            .last()
            .filter(|previous| previous.resource.url == url)
            .and_then(|previous| previous.resource.range.map(|range| range.end));
        let range = segment
            .byte_range
            .as_ref()
            .map(|range| byte_range(range, next_offset))
            .transpose()?;
        segments.push(MediaSegment {
            resource: Resource { url, range },
            duration: f64::from(segment.duration),
            key: None,
        });
    }
    let mut track = Track { init, segments };
    if has_keys(body) {
        segment_keys(base, body, &mut track)?;
    }
    Ok(track)
}

fn byte_range(
    range: &m3u8_rs::ByteRange,
    next_offset: Option<u64>,
) -> Result<ByteRange, VideoError> {
    let start = range.offset.or(next_offset).ok_or(VideoError::Invalid)?;
    let end = start
        .checked_add(range.length)
        .filter(|end| *end > start)
        .ok_or(VideoError::Invalid)?;
    Ok(ByteRange::new(start, end))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_redundant_forced_no_on_audio_renditions() {
        let input = b"#EXTM3U\r\n\
            #EXT-X-MEDIA:FORCED=NO,TYPE=AUDIO,GROUP-ID=\"a\",NAME=\"English, Main\",DEFAULT=YES,URI=\"audio.m3u8?q=a,FORCED=NO,b\"\r\n\
            #EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID=\"s\",NAME=\"English\",FORCED=YES,URI=\"subs.m3u8\"\r\n\
            #EXT-X-STREAM-INF:BANDWIDTH=1800000,RESOLUTION=1280x720,AUDIO=\"a\",SUBTITLES=\"s\"\r\n\
            video.m3u8";
        let Playlist::MasterPlaylist(master) = parse(input).unwrap() else {
            panic!("master playlist expected");
        };
        let audio = default_audio(&master.alternatives, &master.variants[0])
            .unwrap()
            .unwrap();

        assert_eq!(audio.uri.as_deref(), Some("audio.m3u8?q=a,FORCED=NO,b"));
        assert!(master.alternatives.iter().any(|entry| entry.forced));
    }

    #[test]
    fn resolves_implicit_range_against_previous_segment() {
        let input = b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:4,\n#EXT-X-BYTERANGE:10@20\nmedia.mp4\n#EXTINF:4,\n#EXT-X-BYTERANGE:10\nmedia.mp4\n#EXT-X-ENDLIST\n";
        let Playlist::MediaPlaylist(playlist) = parse(input).unwrap() else {
            panic!("media playlist expected")
        };
        let plan = track(
            &Url::parse("https://example.test/redirect/playlist.m3u8").unwrap(),
            playlist,
            input,
        )
        .unwrap();
        assert_eq!(
            plan.segments[1].resource.range,
            Some(ByteRange::new(30, 40))
        );
    }

    #[test]
    fn master_bandwidth_estimates_total_duration() {
        let input = b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXTINF:4,\none.ts\n#EXTINF:4,\ntwo.ts\n#EXT-X-ENDLIST\n";
        let base = Url::parse("https://example.test/playlist.m3u8").unwrap();
        let Playlist::MediaPlaylist(playlist) = parse(input).unwrap() else {
            panic!("media playlist expected")
        };
        let track = track(&base, playlist, input).unwrap();
        let plan = Plan {
            resolution: Some(720),
            video: track,
            audio: None,
        };

        assert_eq!(estimate_plan(&plan, 8_000), Some(8_000));
    }

    #[test]
    fn byte_ranges_replace_the_bitrate_estimate() {
        let input = b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MAP:URI=\"init.mp4\",BYTERANGE=\"2@0\"\n#EXTINF:4,\n#EXT-X-BYTERANGE:10@20\nmedia.mp4\n#EXTINF:4,\n#EXT-X-BYTERANGE:20\nmedia.mp4\n#EXT-X-ENDLIST\n";
        let base = Url::parse("https://example.test/playlist.m3u8").unwrap();
        let Playlist::MediaPlaylist(playlist) = parse(input).unwrap() else {
            panic!("media playlist expected")
        };
        let track = track(&base, playlist, input).unwrap();

        assert_eq!(direct_estimate(&track, input), Some(32));
    }

    #[test]
    fn media_bitrate_tag_estimates_direct_playlists() {
        let input = b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXTINF:4,\n#EXT-X-BITRATE:8\none.ts\n#EXTINF:2,\ntwo.ts\n#EXT-X-ENDLIST\n";
        let base = Url::parse("https://example.test/playlist.m3u8").unwrap();
        let Playlist::MediaPlaylist(playlist) = parse(input).unwrap() else {
            panic!("media playlist expected")
        };
        let track = track(&base, playlist, input).unwrap();

        assert_eq!(direct_estimate(&track, input), Some(6_000));
    }

    #[test]
    fn tracks_key_rotation_and_the_switch_back_to_clear_ts() {
        let input = b"#EXTM3U\n#EXT-X-TARGETDURATION:8\n#EXT-X-MEDIA-SEQUENCE:17\n\
            #EXT-X-KEY:METHOD=AES-128,URI=\"/storage/one.key\",IV=0x43A6D967D5C17290D98322F5C8F6660B\n\
            #EXTINF:8,\none.ts\n#EXTINF:8,\ntwo.ts\n\
            #EXT-X-KEY:METHOD=AES-128,URI=\"two.key\"\n#EXTINF:8,\nthree.ts\n\
            #EXT-X-KEY:METHOD=NONE\n#EXTINF:8,\nfour.ts\n#EXT-X-ENDLIST\n";
        let base = Url::parse("https://example.test/redirect/playlist.m3u8").unwrap();
        let Playlist::MediaPlaylist(playlist) = parse(input).unwrap() else {
            panic!("media playlist expected")
        };

        let plan = track(&base, playlist, input).unwrap();

        let first = plan.segments[0].key.as_ref().unwrap();
        assert_eq!(first.url.as_str(), "https://example.test/storage/one.key");
        assert_eq!(
            first.iv,
            0x43A6D967D5C17290D98322F5C8F6660B_u128.to_be_bytes()
        );
        assert_eq!(plan.segments[1].key.as_ref(), Some(first));
        let rotated = plan.segments[2].key.as_ref().unwrap();
        assert_eq!(
            rotated.url.as_str(),
            "https://example.test/redirect/two.key"
        );
        assert_eq!(rotated.iv, 19_u128.to_be_bytes());
        assert!(plan.segments[3].key.is_none());
    }
}
