//! Identifies HLS playlist roles from declared master relationships.

use std::collections::{BTreeMap, BTreeSet};

use m3u8_rs::{AlternativeMediaType, MasterPlaylist, Playlist};
use url::Url;

use super::{hls, join, subtitles, video_duration, SubtitleOption, VideoError};

/// The role of a File Finder result among inspected HLS playlists.
pub enum HlsRole<'a> {
    /// Master playlist, with the default audio name when common to its variants.
    Master(Option<&'a str>),
    /// Media playlist, with the observed master URL and exact variant if paired.
    Media(Option<(&'a str, &'a Url)>),
    /// Alternate audio rendition.
    Audio,
    /// Alternate subtitle rendition.
    Subtitles,
    /// No playlist type or relationship could be verified.
    Unknown,
}

impl HlsRole<'_> {
    /// Returns whether File Finder can offer a download for this role.
    #[must_use]
    pub const fn is_downloadable(&self) -> bool {
        !matches!(self, Self::Subtitles)
    }

    /// Returns whether the selected playlist should produce an audio-only download.
    #[must_use]
    pub const fn is_audio_only(&self) -> bool {
        matches!(self, Self::Audio)
    }
}

/// Parsed playlist metadata; never contains media or key bytes.
pub struct HlsPlaylist {
    endpoint: Url,
    master: Option<Master>,
    duration: Option<std::time::Duration>,
}

struct Master {
    audio_name: Option<String>,
    variants: BTreeMap<Url, Option<Url>>,
    audio: BTreeSet<Url>,
    subtitles: Vec<SubtitleOption>,
}

impl HlsPlaylist {
    /// Parses playlist metadata relative to its final HTTP endpoint.
    ///
    /// Returns an error when the body is not a valid HLS playlist.
    pub fn parse(endpoint: Url, body: &[u8]) -> Result<Self, VideoError> {
        let mut duration = None;
        let master = match hls::parse(body)? {
            Playlist::MasterPlaylist(playlist) => Some(Master::new(&endpoint, &playlist, body)),
            Playlist::MediaPlaylist(playlist) => {
                if !playlist.segments.is_empty()
                    && playlist
                        .segments
                        .iter()
                        .all(|segment| segment.duration.is_finite() && segment.duration > 0.0)
                {
                    let seconds = playlist
                        .segments
                        .iter()
                        .map(|segment| f64::from(segment.duration))
                        .sum();
                    duration = video_duration(seconds);
                }
                None
            }
        };
        Ok(Self {
            endpoint,
            master,
            duration,
        })
    }

    /// Returns the media playlist duration when every segment declares one.
    #[must_use]
    pub fn duration(&self) -> Option<std::time::Duration> {
        self.duration
    }

    /// Returns the standalone subtitle resources declared by a master playlist.
    #[must_use]
    pub fn subtitle_options(&self) -> &[SubtitleOption] {
        self.master.as_ref().map_or(&[], |master| &master.subtitles)
    }

    /// Returns one supported variant URL whose media playlist can supply a master duration.
    pub(super) fn duration_source(&self) -> Option<Url> {
        self.master.as_ref()?.variants.keys().next().cloned()
    }

    /// Stores an inspected duration when the playlist does not declare one directly.
    pub(super) fn set_duration(&mut self, duration: Option<std::time::Duration>) {
        if self.duration.is_none() {
            self.duration = duration;
        }
    }

    /// Classifies a result by exact URL, using the final URL as an alias after redirects.
    #[must_use]
    pub fn role<'a>(
        url: &str,
        own: Option<&'a Self>,
        inspected: impl IntoIterator<Item = (&'a str, &'a Self)>,
    ) -> HlsRole<'a> {
        if let Some(master) = own.and_then(|playlist| playlist.master.as_ref()) {
            return HlsRole::Master(master.audio_name.as_deref());
        }
        let Ok(url) = Url::parse(url) else {
            return HlsRole::Unknown;
        };
        let matches = |declared: &Url| {
            *declared == url || own.is_some_and(|playlist| playlist.endpoint == *declared)
        };
        let mut audio = false;
        let mut subtitles = false;
        let mut video = false;
        let mut paired = None;
        let mut ambiguous = false;
        for (master_url, playlist) in inspected {
            let Some(master) = &playlist.master else {
                continue;
            };
            audio |= master.audio.iter().any(matches);
            subtitles |= master.subtitles.iter().any(|option| matches(&option.url));
            for (variant, rendition) in master.variants.iter().filter(|(url, _)| matches(url)) {
                video = true;
                if rendition.is_some() && paired.replace((master_url, variant)).is_some() {
                    ambiguous = true;
                }
            }
        }
        match (video, audio, subtitles) {
            (false, true, false) => HlsRole::Audio,
            (false, false, true) => HlsRole::Subtitles,
            (true, false, false) if !ambiguous => HlsRole::Media(paired),
            _ if own.is_some() || video || audio || subtitles => HlsRole::Media(None),
            _ => HlsRole::Unknown,
        }
    }
}

impl Master {
    fn new(base: &Url, playlist: &MasterPlaylist, body: &[u8]) -> Self {
        let renditions = |kind| {
            playlist
                .alternatives
                .iter()
                .filter(move |entry| entry.media_type == kind)
                .filter_map(|entry| join(base, entry.uri.as_deref()?).ok())
                .collect()
        };
        let mut master = Self {
            audio_name: None,
            variants: BTreeMap::new(),
            audio: renditions(AlternativeMediaType::Audio),
            subtitles: subtitles::renditions(base, &playlist.alternatives, None),
        };
        if !hls::supported_master(playlist, body) {
            return master;
        }
        let mut names = BTreeSet::new();
        for variant in playlist
            .variants
            .iter()
            .filter(|v| hls::supported_variant(v))
        {
            let Ok(url) = join(base, &variant.uri) else {
                continue;
            };
            let audio = hls::default_audio(&playlist.alternatives, variant)
                .ok()
                .flatten();
            names.insert(
                audio
                    .map(|entry| entry.name.trim())
                    .filter(|name| !name.is_empty()),
            );
            let rendition = audio.and_then(|entry| join(base, entry.uri.as_deref()?).ok());
            master
                .variants
                .entry(url)
                .and_modify(|existing| {
                    if *existing != rendition {
                        *existing = None;
                    }
                })
                .or_insert(rendition);
        }
        if names.len() == 1 {
            master.audio_name = names.first().copied().flatten().map(str::to_owned);
        }
        master
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MASTER: &[u8] = b"#EXTM3U\n\
        #EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"a\",NAME=\"Italian\",AUTOSELECT=YES,URI=\"it.m3u8\"\n\
        #EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"a\",NAME=\"English\",DEFAULT=YES,URI=\"en.m3u8\"\n\
        #EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID=\"s\",NAME=\"English\",URI=\"subs.m3u8\"\n\
        #EXT-X-STREAM-INF:BANDWIDTH=500,RESOLUTION=640x360,AUDIO=\"a\",SUBTITLES=\"s\"\n\
        video.m3u8?token=right\n";
    const MEDIA: &[u8] = b"#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXTINF:1,\nseg.ts\n#EXT-X-ENDLIST\n";
    const CAPTURED_MASTER: &str = "https://example.test/master";

    fn master() -> HlsPlaylist {
        HlsPlaylist::parse(
            Url::parse("https://cdn.example/stream/master.m3u8").unwrap(),
            MASTER,
        )
        .unwrap()
    }

    #[test]
    fn only_subtitles_are_excluded_from_downloads() {
        assert!(!HlsRole::Subtitles.is_downloadable());
        assert!(HlsRole::Audio.is_downloadable());
        assert!(HlsRole::Media(None).is_downloadable());
        assert!(HlsRole::Master(None).is_downloadable());
        assert!(HlsRole::Unknown.is_downloadable());
    }

    #[test]
    fn only_audio_renditions_are_marked_audio_only() {
        assert!(HlsRole::Audio.is_audio_only());
        assert!(!HlsRole::Media(None).is_audio_only());
        assert!(!HlsRole::Master(None).is_audio_only());
        assert!(!HlsRole::Subtitles.is_audio_only());
        assert!(!HlsRole::Unknown.is_audio_only());
    }

    #[test]
    fn identifies_an_oversized_master_without_offering_paired_downloads() {
        let mut body = MASTER.to_vec();
        body.extend(
            b"#EXT-X-STREAM-INF:BANDWIDTH=100,RESOLUTION=320x180\nother.m3u8\n".repeat(128),
        );
        let master = HlsPlaylist::parse(
            Url::parse("https://cdn.example/stream/master.m3u8").unwrap(),
            &body,
        )
        .unwrap();

        assert!(matches!(
            HlsPlaylist::role(CAPTURED_MASTER, Some(&master), []),
            HlsRole::Master(None)
        ));
        assert!(matches!(
            HlsPlaylist::role(
                "https://cdn.example/stream/video.m3u8?token=right",
                None,
                [(CAPTURED_MASTER, &master)]
            ),
            HlsRole::Unknown
        ));
    }

    #[test]
    fn labels_master_default_audio_and_alternate_renditions() {
        let master = master();
        let inspected = [(CAPTURED_MASTER, &master)];
        let audio = HlsPlaylist::role("https://cdn.example/stream/it.m3u8", None, inspected);
        let subtitles = HlsPlaylist::role("https://cdn.example/stream/subs.m3u8", None, inspected);

        assert!(matches!(
            HlsPlaylist::role(CAPTURED_MASTER, Some(&master), inspected),
            HlsRole::Master(Some("English"))
        ));
        assert!(matches!(audio, HlsRole::Audio));
        assert!(matches!(subtitles, HlsRole::Subtitles));
    }

    #[test]
    fn matches_a_redirected_child_without_discarding_its_query() {
        let master = master();
        let declared = Url::parse("https://cdn.example/stream/video.m3u8?token=right").unwrap();
        let child = HlsPlaylist::parse(declared.clone(), MEDIA).unwrap();
        let inspected = [(CAPTURED_MASTER, &master)];

        let redirected = HlsPlaylist::role("https://example.test/variant", Some(&child), inspected);
        let different_query = HlsPlaylist::role(
            "https://cdn.example/stream/video.m3u8?token=wrong",
            None,
            inspected,
        );

        assert!(
            matches!(redirected, HlsRole::Media(Some((CAPTURED_MASTER, variant))) if *variant == declared)
        );
        assert!(matches!(different_query, HlsRole::Unknown));
    }

    #[test]
    fn does_not_offer_audio_when_the_parent_is_missing_or_ambiguous() {
        let master = master();
        let url = "https://cdn.example/stream/video.m3u8?token=right";
        let child = HlsPlaylist::parse(Url::parse(url).unwrap(), MEDIA).unwrap();

        assert!(matches!(
            HlsPlaylist::role(url, Some(&child), []),
            HlsRole::Media(None)
        ));
        assert!(matches!(
            HlsPlaylist::role(
                url,
                Some(&child),
                [
                    (CAPTURED_MASTER, &master),
                    ("https://example.test/other", &master)
                ]
            ),
            HlsRole::Media(None)
        ));
    }

    #[test]
    fn exposes_media_playlist_duration_only() {
        let master = master();
        let child = HlsPlaylist::parse(
            Url::parse("https://cdn.example/stream/video.m3u8").unwrap(),
            MEDIA,
        )
        .unwrap();

        assert_eq!(master.duration(), None);
        assert_eq!(child.duration(), Some(std::time::Duration::from_secs(1)));
    }
}
