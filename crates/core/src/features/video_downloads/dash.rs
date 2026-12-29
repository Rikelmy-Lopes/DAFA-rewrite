//! Plans static, single-period DASH presentations with fragmented MP4 tracks.

use roxmltree::{Document, Node};
use url::Url;

use super::manifest::PlanRequest;
use super::{
    estimated_bytes, join, supported_codecs, track_duration, video_duration, Discovery,
    MediaSegment, Plan, Resource, Track, VideoError, VideoOption, MAX_MEDIA_URL_BYTES,
    MAX_SEGMENTS,
};
use crate::ports::net::ByteRange;

pub(super) fn plans(
    base: &Url,
    body: &[u8],
    selection: PlanRequest,
) -> Result<Discovery, VideoError> {
    let xml = std::str::from_utf8(body).map_err(|_| VideoError::Invalid)?;
    let doc = Document::parse(xml).map_err(|_| VideoError::Invalid)?;
    let mpd = doc.root_element();
    if !mpd.has_tag_name("MPD") {
        return Err(VideoError::Invalid);
    }
    let mut periods = children(mpd, "Period");
    let period = periods.next().ok_or(VideoError::Invalid)?;
    if mpd.attribute("type").unwrap_or("static") != "static"
        || periods.next().is_some()
        || mpd
            .descendants()
            .any(|node| node.has_tag_name("ContentProtection"))
    {
        return Err(VideoError::Unsupported);
    }
    let base = at_base(&at_base(base, mpd)?, period)?;
    let duration = period
        .attribute("duration")
        .or(mpd.attribute("mediaPresentationDuration"))
        .map(parse_duration)
        .transpose()?;
    let mut videos = Vec::new();
    let mut audio = Vec::new();
    for adaptation in children(period, "AdaptationSet") {
        let base = at_base(&base, adaptation)?;
        for node in children(adaptation, "Representation") {
            let rep = Representation {
                node,
                adaptation,
                period,
                base: at_base(&base, node)?,
                duration,
            };
            match rep.kind() {
                Some("video") => videos.push(rep),
                Some("audio") => audio.push(rep),
                _ => {}
            }
        }
    }
    audio.sort_by_key(|rep| std::cmp::Reverse(rep.bandwidth()));
    let audio_track = audio
        .iter()
        .find_map(|rep| rep.track().ok().map(|track| (track, rep.bandwidth())));
    if !audio.is_empty() && audio_track.is_none() {
        return Err(VideoError::Unsupported);
    }
    video_plans(videos, audio_track, selection)
}

fn video_plans(
    mut videos: Vec<Representation<'_, '_>>,
    audio: Option<(Track, u64)>,
    selection: PlanRequest,
) -> Result<Discovery, VideoError> {
    videos.sort_by_key(|rep| std::cmp::Reverse(rep.bandwidth()));
    if let PlanRequest::Select { height } = selection {
        if !videos.iter().any(|rep| rep.resolution() == height) {
            return Err(VideoError::ResolutionUnavailable);
        }
    }
    let mut discovery = Discovery::default();
    let mut failure = VideoError::Unsupported;
    let audio_estimate = match &audio {
        Some((track, bandwidth)) => estimate_track(track, *bandwidth),
        None => Some(0),
    };
    for rep in videos {
        let resolution = rep.resolution();
        let matches_selection = match selection {
            PlanRequest::Discover => true,
            PlanRequest::Select { height } => height == resolution,
        };
        if !matches_selection || discovery.has_resolution(resolution) {
            continue;
        }
        match rep.track() {
            Ok(video) => {
                let duration = rep
                    .duration
                    .and_then(video_duration)
                    .or_else(|| video_duration(track_duration(&video)));
                discovery.options.push(VideoOption {
                    resolution,
                    estimated_bytes: estimate_track(&video, rep.bandwidth())
                        .and_then(|bytes| bytes.checked_add(audio_estimate?)),
                    duration,
                    subtitles: Vec::new(),
                });
                if matches!(selection, PlanRequest::Select { .. }) {
                    discovery.selected = Some(Plan {
                        resolution,
                        video,
                        audio: audio.as_ref().map(|(track, _)| track.clone()),
                    });
                    break;
                }
            }
            Err(error) => failure = error,
        }
    }
    if discovery.options.is_empty() {
        Err(failure)
    } else {
        Ok(discovery)
    }
}

fn estimate_track(track: &Track, bandwidth: u64) -> Option<u64> {
    let mut total: u64 = match &track.init {
        Some(init) => init.range.map_or(0, |range| range.len()),
        None => 0,
    };
    for segment in &track.segments {
        let bytes = match segment.resource.range {
            Some(range) => range.len(),
            None => estimated_bytes(bandwidth, segment.duration)?,
        };
        total = total.checked_add(bytes)?;
    }
    Some(total)
}

struct Representation<'a, 'input> {
    node: Node<'a, 'input>,
    adaptation: Node<'a, 'input>,
    period: Node<'a, 'input>,
    base: Url,
    duration: Option<f64>,
}

impl<'a, 'input> Representation<'a, 'input> {
    fn attribute(&self, name: &str) -> Option<&'a str> {
        self.node
            .attribute(name)
            .or_else(|| self.adaptation.attribute(name))
    }

    fn kind(&self) -> Option<&'a str> {
        self.attribute("contentType")
            .or_else(|| {
                self.attribute("mimeType")?
                    .split_once('/')
                    .map(|(kind, _)| kind)
            })
            .or_else(|| match self.attribute("codecs")?.split('.').next()? {
                "avc1" | "avc3" | "hvc1" | "hev1" => Some("video"),
                "mp4a" => Some("audio"),
                _ => None,
            })
    }

    fn bandwidth(&self) -> u64 {
        self.attribute("bandwidth")
            .and_then(|value| value.parse().ok())
            .unwrap_or_default()
    }

    fn resolution(&self) -> Option<u32> {
        self.attribute("height")
            .and_then(|value| value.parse().ok())
            .filter(|height| *height > 0)
    }

    fn track(&self) -> Result<Track, VideoError> {
        if self
            .attribute("mimeType")
            .is_some_and(|mime| !matches!(mime, "audio/mp4" | "video/mp4" | "application/mp4"))
            || self
                .attribute("codecs")
                .is_some_and(|codecs| !supported_codecs(codecs))
        {
            return Err(VideoError::Unsupported);
        }
        let levels = [self.node, self.adaptation, self.period];
        let name = levels
            .iter()
            .find_map(|node| {
                node.children().find(|child| {
                    child.is_element()
                        && matches!(
                            child.tag_name().name(),
                            "SegmentTemplate" | "SegmentList" | "SegmentBase"
                        )
                })
            })
            .ok_or(VideoError::Unsupported)?
            .tag_name()
            .name();
        let settings = Settings(levels.map(|node| child(node, name)));
        if settings.number("presentationTimeOffset", 0)? != 0 {
            return Err(VideoError::Unsupported);
        }
        match name {
            "SegmentTemplate" => self.template_track(&settings),
            "SegmentList" => self.list_track(&settings),
            _ => Err(VideoError::Unsupported),
        }
    }

    fn template_track(&self, settings: &Settings<'_, '_>) -> Result<Track, VideoError> {
        let media = settings.attribute("media").ok_or(VideoError::Invalid)?;
        let init = settings
            .attribute("initialization")
            .ok_or(VideoError::Invalid)?;
        let number = settings.number("startNumber", 1)?;
        let times = settings.times(self.duration, None)?;
        let timescale = settings.timescale()?;
        let init = self.template_resource(init, number, times[0].0)?;
        let segments = times
            .into_iter()
            .enumerate()
            .map(|(index, (time, duration))| {
                let number = number
                    .checked_add(index as u64)
                    .ok_or(VideoError::Invalid)?;
                Ok(MediaSegment {
                    key: None,
                    resource: self.template_resource(media, number, time)?,
                    duration: duration as f64 / timescale as f64,
                })
            })
            .collect::<Result<_, VideoError>>()?;
        Ok(Track {
            init: Some(init),
            segments,
        })
    }

    fn template_resource(
        &self,
        template: &str,
        number: u64,
        time: u64,
    ) -> Result<Resource, VideoError> {
        let path = expand(
            template,
            self.node.attribute("id"),
            self.bandwidth(),
            number,
            time,
        )?;
        Ok(Resource {
            url: join(&self.base, &path)?,
            range: None,
        })
    }

    fn list_track(&self, settings: &Settings<'_, '_>) -> Result<Track, VideoError> {
        let init = settings
            .child("Initialization")
            .ok_or(VideoError::Invalid)?;
        let init = resource(
            &self.base,
            init.attribute("sourceURL"),
            init.attribute("range"),
        )?;
        let urls = settings
            .0
            .iter()
            .flatten()
            .map(|node| {
                children(*node, "SegmentURL")
                    .take(MAX_SEGMENTS + 1)
                    .collect::<Vec<_>>()
            })
            .find(|urls| !urls.is_empty())
            .ok_or(VideoError::Invalid)?;
        let times = settings.times(self.duration, Some(urls.len()))?;
        let timescale = settings.timescale()?;
        let segments = urls
            .into_iter()
            .zip(times)
            .map(|(node, (_, duration))| {
                Ok(MediaSegment {
                    key: None,
                    resource: resource(
                        &self.base,
                        node.attribute("media"),
                        node.attribute("mediaRange"),
                    )?,
                    duration: duration as f64 / timescale as f64,
                })
            })
            .collect::<Result<_, VideoError>>()?;
        Ok(Track {
            init: Some(init),
            segments,
        })
    }
}

struct Settings<'a, 'input>([Option<Node<'a, 'input>>; 3]);

impl<'a, 'input> Settings<'a, 'input> {
    fn attribute(&self, name: &str) -> Option<&'a str> {
        self.0
            .iter()
            .flatten()
            .find_map(|node| node.attribute(name))
    }

    fn child(&self, name: &str) -> Option<Node<'a, 'input>> {
        self.0.iter().flatten().find_map(|node| child(*node, name))
    }

    fn number(&self, name: &str, default: u64) -> Result<u64, VideoError> {
        self.attribute(name).map_or(Ok(default), |value| {
            value.parse().map_err(|_| VideoError::Invalid)
        })
    }

    fn timescale(&self) -> Result<u64, VideoError> {
        positive(self.number("timescale", 1)?)
    }

    fn times(
        &self,
        duration: Option<f64>,
        count: Option<usize>,
    ) -> Result<Vec<(u64, u64)>, VideoError> {
        let timescale = self.timescale()?;
        let end = duration.map(|duration| (duration * timescale as f64).ceil() as u64);
        let times = if let Some(timeline) = self.child("SegmentTimeline") {
            timeline_times(timeline, end)?
        } else {
            let step = positive(self.number("duration", 0)?)?;
            let count = count
                .map(|n| n as u64)
                .or_else(|| end.map(|end| end.div_ceil(step)))
                .ok_or(VideoError::Unsupported)?;
            let mut times = Vec::new();
            append_times(&mut times, 0, step, count, end)?;
            times
        };
        if times.is_empty() || count.is_some_and(|count| count != times.len()) {
            return Err(VideoError::Invalid);
        }
        Ok(times)
    }
}

fn timeline_times(timeline: Node<'_, '_>, end: Option<u64>) -> Result<Vec<(u64, u64)>, VideoError> {
    let mut entries = children(timeline, "S").peekable();
    let mut times = Vec::new();
    let mut next = 0;
    while let Some(entry) = entries.next() {
        let start = number(entry, "t", next)?;
        let duration = positive(number(entry, "d", 0)?)?;
        let repeat: i64 = entry
            .attribute("r")
            .unwrap_or("0")
            .parse()
            .map_err(|_| VideoError::Invalid)?;
        let count = match repeat {
            -1 => {
                let limit = match entries.peek() {
                    Some(entry) => number(*entry, "t", 0)?,
                    None => end.ok_or(VideoError::Unsupported)?,
                };
                positive(limit.saturating_sub(start))?.div_ceil(duration)
            }
            0.. => repeat as u64 + 1,
            _ => return Err(VideoError::Invalid),
        };
        if start < next {
            return Err(VideoError::Unsupported);
        }
        next = append_times(&mut times, start, duration, count, end)?;
    }
    Ok(times)
}

fn append_times(
    times: &mut Vec<(u64, u64)>,
    mut start: u64,
    duration: u64,
    count: u64,
    end: Option<u64>,
) -> Result<u64, VideoError> {
    if count > (MAX_SEGMENTS - times.len()) as u64 {
        return Err(VideoError::Unsupported);
    }
    for _ in 0..count {
        let length = end.map_or(duration, |end| duration.min(end.saturating_sub(start)));
        times.push((start, positive(length)?));
        start = start.checked_add(duration).ok_or(VideoError::Invalid)?;
    }
    Ok(start)
}

fn expand(
    template: &str,
    id: Option<&str>,
    bandwidth: u64,
    number: u64,
    time: u64,
) -> Result<String, VideoError> {
    if template.len() > MAX_MEDIA_URL_BYTES || id.is_some_and(|id| id.len() > MAX_MEDIA_URL_BYTES) {
        return Err(VideoError::Unsupported);
    }
    let mut rest = template;
    let mut result = String::new();
    while let Some((literal, tail)) = rest.split_once('$') {
        result.push_str(literal);
        let (token, after) = tail.split_once('$').ok_or(VideoError::Invalid)?;
        rest = after;
        match token {
            "" => result.push('$'),
            "RepresentationID" => result.push_str(id.ok_or(VideoError::Invalid)?),
            _ => {
                let (name, format) = token.split_once('%').unwrap_or((token, ""));
                let value = match name {
                    "Bandwidth" => bandwidth,
                    "Number" => number,
                    "Time" => time,
                    _ => return Err(VideoError::Unsupported),
                };
                let width = if format.is_empty() {
                    0
                } else {
                    format
                        .strip_prefix('0')
                        .and_then(|value| value.strip_suffix('d'))
                        .and_then(|value| value.parse::<usize>().ok())
                        .filter(|width| *width <= 20)
                        .ok_or(VideoError::Unsupported)?
                };
                result.push_str(&format!("{value:0width$}"));
            }
        }
        if result.len() > MAX_MEDIA_URL_BYTES {
            return Err(VideoError::Unsupported);
        }
    }
    result.push_str(rest);
    Ok(result)
}

/// Reads the static presentation duration from a DASH manifest.
pub(super) fn duration(body: &[u8]) -> Result<Option<std::time::Duration>, VideoError> {
    let xml = std::str::from_utf8(body).map_err(|_| VideoError::Invalid)?;
    let doc = Document::parse(xml).map_err(|_| VideoError::Invalid)?;
    let mpd = doc.root_element();
    if !mpd.has_tag_name("MPD") {
        return Err(VideoError::Invalid);
    }
    let period = children(mpd, "Period").next().ok_or(VideoError::Invalid)?;
    let seconds = period
        .attribute("duration")
        .or(mpd.attribute("mediaPresentationDuration"))
        .map(parse_duration)
        .transpose()?;
    Ok(seconds.and_then(video_duration))
}

fn parse_duration(value: &str) -> Result<f64, VideoError> {
    let mut rest = value.strip_prefix("PT").ok_or(VideoError::Unsupported)?;
    let mut duration = 0.0;
    for (unit, multiplier) in [('H', 3600.0), ('M', 60.0), ('S', 1.0)] {
        if let Some((number, after)) = rest.split_once(unit) {
            duration += number.parse::<f64>().map_err(|_| VideoError::Invalid)? * multiplier;
            rest = after;
        }
    }
    if !rest.is_empty() || !duration.is_finite() || duration <= 0.0 {
        return Err(VideoError::Invalid);
    }
    Ok(duration)
}

fn resource(base: &Url, path: Option<&str>, range: Option<&str>) -> Result<Resource, VideoError> {
    let url = join(base, path.unwrap_or_default())?;
    let range = range
        .map(|value| {
            let (start, end) = value.split_once('-').ok_or(VideoError::Invalid)?;
            let start = start.parse().map_err(|_| VideoError::Invalid)?;
            let end = end
                .parse::<u64>()
                .ok()
                .and_then(|end| end.checked_add(1))
                .filter(|end| *end > start)
                .ok_or(VideoError::Invalid)?;
            Ok::<_, VideoError>(ByteRange::new(start, end))
        })
        .transpose()?;
    Ok(Resource { url, range })
}

fn positive(value: u64) -> Result<u64, VideoError> {
    if value == 0 {
        Err(VideoError::Invalid)
    } else {
        Ok(value)
    }
}

fn number(node: Node<'_, '_>, name: &str, default: u64) -> Result<u64, VideoError> {
    node.attribute(name).map_or(Ok(default), |value| {
        value.parse().map_err(|_| VideoError::Invalid)
    })
}

fn at_base(base: &Url, node: Node<'_, '_>) -> Result<Url, VideoError> {
    let Some(path) = child(node, "BaseURL").and_then(|base| base.text()) else {
        return Ok(base.clone());
    };
    join(base, path.trim())
}

fn children<'a, 'input>(
    node: Node<'a, 'input>,
    name: &'static str,
) -> impl Iterator<Item = Node<'a, 'input>> {
    node.children()
        .filter(move |child| child.has_tag_name(name))
}

fn child<'a, 'input>(node: Node<'a, 'input>, name: &str) -> Option<Node<'a, 'input>> {
    node.children().find(|child| child.has_tag_name(name))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inherits_timeline_and_selects_resolution() {
        let xml = br#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" mediaPresentationDuration="PT6S">
          <Period><AdaptationSet mimeType="video/mp4">
            <SegmentTemplate timescale="10" initialization="$RepresentationID$/init.mp4"
              media="$RepresentationID$/$Number%03d$-$Time$.m4s">
              <SegmentTimeline><S t="0" d="20" r="-1"/></SegmentTimeline>
            </SegmentTemplate>
            <Representation id="low" height="480" bandwidth="1000"/>
            <Representation id="high" height="1080" bandwidth="2000"/>
          </AdaptationSet></Period>
        </MPD>"#;
        let base = Url::parse("https://example.test/redir/manifest").unwrap();
        let result = plans(&base, xml, PlanRequest::Select { height: Some(480) })
            .unwrap()
            .selected
            .unwrap();
        assert_eq!(
            result.video.segments[2].resource.url.as_str(),
            "https://example.test/redir/low/003-40.m4s"
        );
    }

    #[test]
    fn estimates_video_and_audio_from_representation_bandwidth() {
        let xml = br#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" mediaPresentationDuration="PT6S">
          <Period>
            <AdaptationSet mimeType="video/mp4">
              <SegmentTemplate timescale="1" duration="3" initialization="v/init.mp4"
                media="v/$Number$.m4s"/>
              <Representation id="v" height="720" bandwidth="2000"/>
            </AdaptationSet>
            <AdaptationSet mimeType="audio/mp4">
              <SegmentTemplate timescale="1" duration="3" initialization="a/init.mp4"
                media="a/$Number$.m4s"/>
              <Representation id="a" bandwidth="1000"/>
            </AdaptationSet>
          </Period>
        </MPD>"#;
        let base = Url::parse("https://example.test/manifest.mpd").unwrap();

        let discovery = plans(&base, xml, PlanRequest::Discover).unwrap();

        assert_eq!(discovery.options[0].estimated_bytes, Some(2_250));
        assert_eq!(
            discovery.options[0].duration,
            Some(std::time::Duration::from_secs(6))
        );
        assert_eq!(
            duration(xml).unwrap(),
            Some(std::time::Duration::from_secs(6))
        );
    }
}
