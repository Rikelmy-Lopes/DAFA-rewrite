//! Adapts local staged resources to the in-process MP4 muxer.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Instant;

use hls_transmux::crypto::key::{KeySession, KeySessionOptions};
use hls_transmux::crypto::resource::ResourceOptions;
use hls_transmux::playlist::{InputId, PlaylistContext};
use hls_transmux::{
    parse_playlist_snapshot, FileOutputOptions, HlsInput, HlsInputs, KeyedInput, KeyedInputs,
    KeyedPrepareOptions, KeyedPreparedTransmux, KeyedSessionError, KeyedSessionErrorKind,
    OutputFormat, PrepareOptions, PreparedInfo, PreparedTransmux, Source, SourceLocation,
    TextResource,
};
use tokio::fs;

use super::keys::{Clock, Keys};
use super::manifest::{cancelled, check_cancel};
use super::{Plan, Track, VideoError, VideoStaging, MAX_RESOURCE_BYTES};
use crate::dispatch::BoxFuture;
use crate::ids::DownloadId;

pub(super) async fn write_mp4(
    plan: &Plan,
    staging: Arc<dyn VideoStaging>,
    id: DownloadId,
    output: &Path,
    cancel: &Arc<AtomicBool>,
    keys: Keys,
) -> Result<u64, VideoError> {
    check_cancel(cancel)?;
    let (source, primary, audio) = LocalSource::new(plan, staging, id, &keys)?;
    let requires_audio = audio.is_some();
    let prepared = if keys.is_empty() {
        prepare_clear(source, primary, audio, cancel).await?
    } else {
        prepare_keyed(source, primary, audio, cancel, keys).await?
    };
    let has_track = |kind| {
        prepared
            .info()
            .tracks()
            .iter()
            .any(|track| track.track_type == kind)
    };
    if !has_track(hls_transmux::TrackType::Video)
        && !(plan.audio.is_none() && has_track(hls_transmux::TrackType::Audio))
        || (requires_audio && !has_track(hls_transmux::TrackType::Audio))
    {
        return Err(VideoError::Unsupported);
    }
    prepared.finalize(output, cancel).await
}

enum Prepared {
    Clear(PreparedTransmux),
    Keyed(KeyedPreparedTransmux),
}

impl Prepared {
    fn info(&self) -> &PreparedInfo {
        match self {
            Self::Clear(prepared) => prepared.info(),
            Self::Keyed(prepared) => prepared.info(),
        }
    }

    async fn finalize(self, output: &Path, cancel: &AtomicBool) -> Result<u64, VideoError> {
        let output = std::path::absolute(output)?;
        let parent = output.parent().ok_or(VideoError::Invalid)?;
        let filename = output.file_name().ok_or(VideoError::Invalid)?;
        fs::create_dir_all(parent).await?;

        // The finalizer can leave an intermediate file on failure; keep it out of the destination.
        let scratch = tempfile::tempdir_in(parent)?;
        let path = scratch.path().join(filename);
        // Finalize to a classic MP4 for players that struggle with separate track fragments.
        let options = FileOutputOptions::default().with_format(OutputFormat::StreamingMp4);
        match self {
            Self::Clear(prepared) => {
                prepared.write_to_file(&path, options).await?;
            }
            Self::Keyed(prepared) => {
                prepared.write_to_file(&path, options).await?;
            }
        }
        let file = fs::OpenOptions::new().write(true).open(&path).await?;
        let size = file.metadata().await?.len();
        file.sync_all().await?;
        drop(file);
        check_cancel(cancel)?;
        fs::rename(path, output).await?;
        Ok(size)
    }
}

async fn prepare_clear(
    source: LocalSource,
    primary: PathBuf,
    audio: Option<PathBuf>,
    cancel: &Arc<AtomicBool>,
) -> Result<Prepared, VideoError> {
    let source: Arc<dyn Source> = Arc::new(source);
    let mut inputs = HlsInputs::new(HlsInput::custom(
        source.clone(),
        SourceLocation::File(primary),
    ));
    if let Some(audio) = audio {
        inputs = inputs.with_audio(HlsInput::custom(source, SourceLocation::File(audio)));
    }
    let options = PrepareOptions::default()
        .with_budget(
            hls_transmux::ResourceBudget::default()
                .with_max_in_flight_reads(1)
                .with_max_resource_bytes(MAX_RESOURCE_BYTES),
        )
        .with_cancel(Arc::new(MuxCancel(Arc::clone(cancel))));
    Ok(Prepared::Clear(
        hls_transmux::prepare_hls(inputs, options).await?,
    ))
}

async fn prepare_keyed(
    source: LocalSource,
    primary: PathBuf,
    audio: Option<PathBuf>,
    cancel: &Arc<AtomicBool>,
    keys: Keys,
) -> Result<Prepared, VideoError> {
    let source = Arc::new(source);
    let input = |path, name| {
        let content = source
            .playlists
            .get(&path)
            .ok_or(VideoError::Invalid)?
            .clone();
        let id = InputId::new(name).map_err(|_| VideoError::Invalid)?;
        let snapshot = parse_playlist_snapshot(
            &TextResource {
                content,
                location: SourceLocation::File(path),
            },
            PlaylistContext::new(id, 0),
        )
        .map_err(|_| VideoError::Invalid)?;
        Ok::<_, VideoError>(KeyedInput::new(snapshot, source.clone()))
    };
    let mut inputs = KeyedInputs::new(input(primary, "primary")?);
    if let Some(audio) = audio {
        inputs = inputs.with_audio(input(audio, "audio")?);
    }
    let session = KeySession::new(
        "video",
        "download",
        Arc::new(keys),
        Arc::new(Clock(Instant::now())),
        KeySessionOptions::default(),
    )
    .map_err(|_| VideoError::Invalid)?;
    let options = KeyedPrepareOptions::default()
        .with_resources(ResourceOptions::default().with_limits(
            MAX_RESOURCE_BYTES,
            MAX_RESOURCE_BYTES,
            1,
        ))
        .with_parallel_reads(1)
        .with_cancel(Arc::new(MuxCancel(Arc::clone(cancel))));
    Ok(Prepared::Keyed(
        hls_transmux::prepare_hls_with_keys(inputs, session, options).await?,
    ))
}

impl From<KeyedSessionError> for VideoError {
    fn from(error: KeyedSessionError) -> Self {
        match error.kind() {
            KeyedSessionErrorKind::Cancelled => Self::Cancelled,
            KeyedSessionErrorKind::UnsupportedPlaylist => Self::Unsupported,
            _ => Self::KeyedMux(Box::new(error)),
        }
    }
}

impl From<hls_transmux::SessionError> for VideoError {
    fn from(error: hls_transmux::SessionError) -> Self {
        match error.into_error() {
            error @ hls_transmux::Error::Unsupported(_) => Self::UnsupportedMux(error),
            hls_transmux::Error::Cancelled => Self::Cancelled,
            hls_transmux::Error::Io(error) => Self::Storage(error),
            error => Self::Mux(error),
        }
    }
}

#[derive(Debug)]
struct MuxCancel(Arc<AtomicBool>);

impl hls_transmux::CancelToken for MuxCancel {
    fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }

    fn cancelled(&self) -> BoxFuture<'_, ()> {
        Box::pin(cancelled(&self.0))
    }
}

struct LocalSource {
    staging: Arc<dyn VideoStaging>,
    id: DownloadId,
    playlists: HashMap<PathBuf, String>,
    resources: HashMap<PathBuf, (usize, Option<[u8; 4]>)>,
}

impl std::fmt::Debug for LocalSource {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("LocalSource")
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}

impl LocalSource {
    fn new(
        plan: &Plan,
        staging: Arc<dyn VideoStaging>,
        id: DownloadId,
        keys: &Keys,
    ) -> Result<(Self, PathBuf, Option<PathBuf>), VideoError> {
        // The muxer resolves playlist-relative names; these paths never touch disk.
        let primary = PathBuf::from("video.m3u8");
        let mut source = Self {
            staging,
            id,
            playlists: HashMap::new(),
            resources: HashMap::new(),
        };
        source.add_track(primary.clone(), &plan.video, 0, keys)?;
        let audio = if let Some(audio) = &plan.audio {
            let path = PathBuf::from("audio.m3u8");
            source.add_track(path.clone(), audio, plan.video.resources().count(), keys)?;
            Some(path)
        } else {
            None
        };
        Ok((source, primary, audio))
    }

    fn add_track(
        &mut self,
        playlist: PathBuf,
        track: &Track,
        first: usize,
        keys: &Keys,
    ) -> Result<(), VideoError> {
        let maximum = track
            .segments
            .iter()
            .map(|segment| segment.duration)
            .fold(1.0_f64, f64::max)
            .ceil() as u64;
        let mut body = format!("#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:{maximum}\n#EXT-X-PLAYLIST-TYPE:VOD\n");
        let has_init = track.init.is_some();
        if has_init {
            self.resources.insert(
                PathBuf::from(format!("{first}.media")),
                (first, Some(*b"moov")),
            );
            writeln!(body, "#EXT-X-MAP:URI=\"{first}.media\"").map_err(format_error)?;
        }
        let mut previous_key = None;
        for (index, segment) in track.segments.iter().enumerate() {
            let index = first + index + usize::from(has_init);
            self.resources.insert(
                PathBuf::from(format!("{index}.media")),
                (index, has_init.then_some(*b"moof")),
            );
            if segment.key.as_ref() != previous_key {
                if let Some(key) = &segment.key {
                    let id = keys.id(&key.url)?;
                    let iv = u128::from_be_bytes(key.iv);
                    writeln!(
                        body,
                        "#EXT-X-KEY:METHOD=AES-128,URI=\"{id}.key\",IV=0x{iv:032x}"
                    )
                    .map_err(format_error)?;
                } else {
                    body.push_str("#EXT-X-KEY:METHOD=NONE\n");
                }
                previous_key = segment.key.as_ref();
            }
            // The staged playlist parser accepts up to nine fractional digits.
            let duration = segment.duration;
            writeln!(body, "#EXTINF:{duration:.9},\n{index}.media").map_err(format_error)?;
        }
        body.push_str("#EXT-X-ENDLIST\n");
        self.playlists.insert(playlist, body);
        Ok(())
    }
}

fn format_error(error: std::fmt::Error) -> VideoError {
    VideoError::Mux(hls_transmux::Error::muxing(error.to_string()))
}

impl Source for LocalSource {
    fn read_text<'a>(
        &'a self,
        location: &'a SourceLocation,
    ) -> BoxFuture<'a, hls_transmux::Result<TextResource>> {
        Box::pin(async move {
            let SourceLocation::File(path) = location else {
                return Err(hls_transmux::Error::invalid("expected a staged playlist"));
            };
            let content = self
                .playlists
                .get(path)
                .ok_or_else(|| hls_transmux::Error::invalid("unknown staged playlist"))?;
            Ok(TextResource {
                content: content.clone(),
                location: location.clone(),
            })
        })
    }

    fn read_bytes<'a>(
        &'a self,
        location: &'a SourceLocation,
        range: Option<&'a hls_transmux::ByteRange>,
    ) -> BoxFuture<'a, hls_transmux::Result<Vec<u8>>> {
        Box::pin(async move {
            let SourceLocation::File(path) = location else {
                return Err(hls_transmux::Error::invalid("expected a staged segment"));
            };
            let (index, expected) = self
                .resources
                .get(path)
                .ok_or_else(|| hls_transmux::Error::invalid("unknown staged segment"))?;
            if range.is_some() {
                return Err(hls_transmux::Error::invalid("invalid staged segment"));
            }
            let bytes = self
                .staging
                .read(self.id, *index, MAX_RESOURCE_BYTES)
                .await
                .map_err(|error| match error {
                    VideoError::Storage(error) => hls_transmux::Error::Io(error),
                    _ => hls_transmux::Error::invalid("invalid staged segment"),
                })?;
            if expected
                .as_ref()
                .is_some_and(|expected| !contains_box(&bytes, expected))
            {
                return Err(hls_transmux::Error::Unsupported(
                    "expected fragmented MP4".to_owned(),
                ));
            }
            Ok(bytes)
        })
    }
}

fn contains_box(mut bytes: &[u8], expected: &[u8; 4]) -> bool {
    while let Some(header) = bytes.first_chunk::<8>() {
        let size = u32::from_be_bytes([header[0], header[1], header[2], header[3]]);
        let (length, minimum) = match size {
            0 => (bytes.len(), 8),
            1 => {
                let Some(extended) = bytes.get(8..).and_then(<[u8]>::first_chunk::<8>) else {
                    return false;
                };
                let Ok(length) = usize::try_from(u64::from_be_bytes(*extended)) else {
                    return false;
                };
                (length, 16)
            }
            size => (size as usize, 8),
        };
        if length < minimum || length > bytes.len() {
            return false;
        }
        if &header[4..] == expected {
            return true;
        }
        bytes = &bytes[length..];
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::features::video_downloads::{FsVideoStaging, MediaSegment, Resource};

    #[test]
    fn staged_playlist_duration_can_be_read_by_the_muxer() {
        let playlist = PathBuf::from("audio.m3u8");
        let track = Track {
            init: None,
            segments: vec![MediaSegment {
                resource: Resource {
                    url: "https://example.test/audio.ts".parse().unwrap(),
                    range: None,
                },
                duration: f64::from(1.557333_f32),
                key: None,
            }],
        };
        let mut source = LocalSource {
            staging: Arc::new(FsVideoStaging::new(PathBuf::new())),
            id: DownloadId::from_uuid(uuid::Uuid::nil()),
            playlists: HashMap::new(),
            resources: HashMap::new(),
        };
        source
            .add_track(playlist.clone(), &track, 0, &Keys::default())
            .unwrap();
        let content = source.playlists.remove(&playlist).unwrap();

        parse_playlist_snapshot(
            &TextResource {
                content,
                location: SourceLocation::File(playlist),
            },
            PlaylistContext::new(InputId::new("audio").unwrap(), 0),
        )
        .unwrap();
    }
}
