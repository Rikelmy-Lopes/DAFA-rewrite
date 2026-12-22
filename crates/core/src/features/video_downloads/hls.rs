//! Plans unencrypted fragmented MP4 HLS playlists.

use m3u8_rs::{AlternativeMediaType, MediaPlaylist, Playlist};
use url::Url;

use super::manifest::Manifests;
use super::{
    join, supported_codecs, Discovery, MediaSegment, Plan, Resource, Track, VideoError,
    MAX_SEGMENTS,
};
use crate::ports::net::ByteRange;

pub(super) async fn plans(
    manifests: &Manifests<'_>,
    url: &Url,
    selection: Option<Option<u32>>,
) -> Result<Discovery, VideoError> {
    let (base, body) = manifests.read(url).await?;
    match parse(&body)? {
        Playlist::MediaPlaylist(playlist) => {
            if matches!(selection, Some(Some(_))) {
                return Err(VideoError::ResolutionUnavailable);
            }
            let video = track(&base, playlist)?;
            Ok(Discovery {
                resolutions: vec![None],
                selected: selection.map(|_| Plan {
                    resolution: None,
                    video,
                    audio: None,
                }),
            })
        }
        Playlist::MasterPlaylist(master) => {
            if !master.session_key.is_empty() || master.variants.len() > 128 {
                return Err(VideoError::Unsupported);
            }
            master_plans(manifests, &base, master, selection).await
        }
    }
}

async fn master_plans(
    manifests: &Manifests<'_>,
    base: &Url,
    mut master: m3u8_rs::MasterPlaylist,
    selection: Option<Option<u32>>,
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
        if variant.is_i_frame || selection.is_some_and(|selected| selected != resolution) {
            continue;
        }
        offered = true;
        if discovery.resolutions.contains(&resolution)
            || variant.video.is_some()
            || variant
                .codecs
                .as_deref()
                .is_some_and(|codecs| !supported_codecs(codecs))
        {
            continue;
        }
        let audio = if let Some(group) = &variant.audio {
            let rendition = master
                .alternatives
                .iter()
                .filter(|entry| {
                    entry.media_type == AlternativeMediaType::Audio && entry.group_id == *group
                })
                .max_by_key(|entry| (entry.default, entry.autoselect));
            let Some(rendition) = rendition else {
                failure = Some(VideoError::Invalid);
                continue;
            };
            rendition.uri.as_deref()
        } else {
            None
        };
        match variant_plan(manifests, base, &variant.uri, audio, resolution).await {
            Ok(plan) => {
                discovery.resolutions.push(resolution);
                if selection.is_some() {
                    discovery.selected = Some(plan);
                    break;
                }
            }
            Err(VideoError::Cancelled) => return Err(VideoError::Cancelled),
            Err(error) => failure = Some(error),
        }
    }
    if discovery.resolutions.is_empty() {
        return Err(failure.unwrap_or(if offered || selection.is_none() {
            VideoError::Unsupported
        } else {
            VideoError::ResolutionUnavailable
        }));
    }
    Ok(discovery)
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
    track(&base, playlist)
}

fn parse(body: &[u8]) -> Result<Playlist, VideoError> {
    if body.split(|byte| *byte == b'\n').any(|line| {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        line.starts_with(b"#EXT-X-KEY:") && line != b"#EXT-X-KEY:METHOD=NONE"
    }) {
        return Err(VideoError::Unsupported);
    }
    let (remaining, playlist) = m3u8_rs::parse_playlist(body).map_err(|_| VideoError::Invalid)?;
    if !remaining.iter().all(u8::is_ascii_whitespace) {
        return Err(VideoError::Invalid);
    }
    Ok(playlist)
}

fn track(base: &Url, playlist: MediaPlaylist) -> Result<Track, VideoError> {
    if !playlist.end_list || playlist.i_frames_only || playlist.segments.len() > MAX_SEGMENTS {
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
            if init.as_ref().is_some_and(|previous| *previous != new_init) {
                return Err(VideoError::Unsupported);
            }
            init = Some(new_init);
        }
        if init.is_none() {
            return Err(VideoError::Unsupported);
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
        });
    }
    let init = init.ok_or(VideoError::Unsupported)?;
    Ok(Track { init, segments })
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
    fn resolves_implicit_range_against_previous_segment() {
        let input = b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:4,\n#EXT-X-BYTERANGE:10@20\nmedia.mp4\n#EXTINF:4,\n#EXT-X-BYTERANGE:10\nmedia.mp4\n#EXT-X-ENDLIST\n";
        let Playlist::MediaPlaylist(playlist) = parse(input).unwrap() else {
            panic!("media playlist expected")
        };
        let plan = track(
            &Url::parse("https://example.test/redirect/playlist.m3u8").unwrap(),
            playlist,
        )
        .unwrap();
        assert_eq!(
            plan.segments[1].resource.range,
            Some(ByteRange::new(30, 40))
        );
    }
}
