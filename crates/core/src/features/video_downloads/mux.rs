//! Adapts local staged resources to the in-process fragmented MP4 muxer.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use hls_transmux::{HlsInput, HlsInputs, PrepareOptions, Source, SourceLocation, TextResource};
use tokio::fs::{self, File};
use tokio::io::AsyncWriteExt;

use super::manifest::{cancelled, check_cancel};
use super::staging::{Staging, MAX_RESOURCE_BYTES};
use super::{Plan, Track, VideoError};
use crate::dispatch::BoxFuture;

pub(super) async fn write_mp4(
    plan: &Plan,
    staged: &Staging,
    output: &Path,
    cancel: &Arc<AtomicBool>,
) -> Result<u64, VideoError> {
    check_cancel(cancel)?;
    let (source, primary, audio) = LocalSource::new(plan, staged)?;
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
    let prepared = hls_transmux::prepare_hls(inputs, options).await?;
    if !prepared
        .info()
        .tracks()
        .iter()
        .any(|track| track.track_type == hls_transmux::TrackType::Video)
    {
        return Err(VideoError::Unsupported);
    }
    if let Some(parent) = output
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        fs::create_dir_all(parent).await?;
    }
    let mut output = File::create(output).await?;
    prepared.write_to(&mut output).await?;
    output.flush().await?;
    output.sync_all().await?;
    check_cancel(cancel)?;
    Ok(output.metadata().await?.len())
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

#[derive(Debug)]
struct LocalSource {
    playlists: HashMap<PathBuf, String>,
    resources: HashMap<PathBuf, [u8; 4]>,
}

impl LocalSource {
    fn new(plan: &Plan, staged: &Staging) -> Result<(Self, PathBuf, Option<PathBuf>), VideoError> {
        let primary = staged.dir.join("video.m3u8");
        let mut source = Self {
            playlists: HashMap::new(),
            resources: HashMap::new(),
        };
        source.add_track(staged, primary.clone(), &plan.video, 0)?;
        let audio = if let Some(audio) = &plan.audio {
            let path = staged.dir.join("audio.m3u8");
            source.add_track(staged, path.clone(), audio, plan.video.segments.len() + 1)?;
            Some(path)
        } else {
            None
        };
        Ok((source, primary, audio))
    }

    fn add_track(
        &mut self,
        staged: &Staging,
        playlist: PathBuf,
        track: &Track,
        first: usize,
    ) -> Result<(), VideoError> {
        let maximum = track
            .segments
            .iter()
            .map(|segment| segment.duration)
            .fold(1.0_f64, f64::max)
            .ceil() as u64;
        let mut body = format!("#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:{maximum}\n#EXT-X-PLAYLIST-TYPE:VOD\n#EXT-X-MAP:URI=\"{first}.media\"\n");
        self.resources.insert(staged.path(first), *b"moov");
        for (index, segment) in track.segments.iter().enumerate() {
            let index = first + index + 1;
            self.resources.insert(staged.path(index), *b"moof");
            writeln!(body, "#EXTINF:{},\n{index}.media", segment.duration)
                .map_err(|error| VideoError::Mux(hls_transmux::Error::muxing(error.to_string())))?;
        }
        body.push_str("#EXT-X-ENDLIST\n");
        self.playlists.insert(playlist, body);
        Ok(())
    }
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
            let expected = self
                .resources
                .get(path)
                .ok_or_else(|| hls_transmux::Error::invalid("unknown staged segment"))?;
            if range.is_some() || fs::metadata(path).await?.len() > MAX_RESOURCE_BYTES {
                return Err(hls_transmux::Error::invalid("invalid staged segment"));
            }
            let bytes = fs::read(path).await?;
            if !contains_box(&bytes, expected) {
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
