//! Size, speed, elapsed-time and percentage formatting for the interface.

use time::{Duration, OffsetDateTime, UtcOffset};

/// Unit suffixes, lowest first.
const UNITS: [&str; 6] = ["B", "KB", "MB", "GB", "TB", "PB"];

/// Number of bytes in the next unit.
const UNIT_STEP: f64 = 1024.0;

/// Formats a byte count with binary units.
#[must_use]
pub fn format_size(bytes: u64) -> String {
    if bytes < 1_024 {
        return format!("{bytes} B");
    }
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= UNIT_STEP && unit < UNITS.len() - 1 {
        value /= UNIT_STEP;
        unit += 1;
    }
    let mut rounded = round_hundredths(value);
    if rounded >= UNIT_STEP && unit < UNITS.len() - 1 {
        rounded = round_hundredths(rounded / UNIT_STEP);
        unit += 1;
    }
    format!("{} {}", trim_decimals(rounded), UNITS[unit])
}

/// Rounds a value to two decimal places.
fn round_hundredths(value: f64) -> f64 {
    (value * 100.0).round() / 100.0
}

/// Renders a value with at most two decimals and no trailing zeros.
fn trim_decimals(value: f64) -> String {
    let text = format!("{value:.2}");
    let text = text.trim_end_matches('0');
    text.trim_end_matches('.').to_owned()
}

/// Formats a transfer rate, or a placeholder when no data flows.
#[must_use]
pub fn format_speed(bytes_per_second: u64) -> String {
    if bytes_per_second == 0 {
        "--".to_owned()
    } else {
        format!("{}/s", format_size(bytes_per_second))
    }
}

/// Formats an active transfer duration as `H:MM:SS` or `MM:SS`.
#[must_use]
pub fn format_elapsed(duration: Duration) -> String {
    let seconds = duration.whole_seconds().max(0);
    let hours = seconds / 3_600;
    let minutes = (seconds % 3_600) / 60;
    let seconds = seconds % 60;
    if hours > 0 {
        format!("{hours}:{minutes:02}:{seconds:02}")
    } else {
        format!("{minutes:02}:{seconds:02}")
    }
}

/// Formats a video duration, or an empty value when it is unavailable.
#[must_use]
pub fn format_video_duration(duration: Option<std::time::Duration>) -> String {
    let Some(duration) = duration else {
        return String::new();
    };
    let seconds = duration.as_secs().min(i64::MAX as u64) as i64;
    format_elapsed(Duration::seconds(seconds))
}

/// Formats a visit time as `HH:MM` in the given offset.
#[must_use]
pub fn format_hour_minute(visited_at: OffsetDateTime, offset: UtcOffset) -> String {
    let local = visited_at.to_offset(offset);
    format!("{:02}:{:02}", local.hour(), local.minute())
}

/// Returns the display domain of a URL, without a leading `www.`.
#[must_use]
pub fn domain(url: &str) -> String {
    let Ok(parsed) = url::Url::parse(url) else {
        return url.to_owned();
    };
    let host = parsed.host_str().unwrap_or(url);
    host.strip_prefix("www.").unwrap_or(host).to_owned()
}

/// Returns the completed fraction, clamped to the unit interval.
#[must_use]
pub fn fraction(downloaded: u64, total: Option<u64>) -> f32 {
    match total {
        Some(total) if total > 0 => (downloaded as f32 / total as f32).clamp(0.0, 1.0),
        _ => 0.0,
    }
}

/// Returns the completed video-part fraction, clamped to the unit interval.
#[must_use]
pub fn video_fraction(completed_parts: u32, total_parts: u32) -> f32 {
    if total_parts == 0 {
        return 0.0;
    }
    (completed_parts as f32 / total_parts as f32).clamp(0.0, 1.0)
}

/// Formats the video progress-bar label from parts and downloaded bytes.
#[must_use]
pub fn video_progress_label(
    completed_parts: u32,
    total_parts: u32,
    downloaded: u64,
    unknown: &str,
) -> String {
    if total_parts == 0 {
        return format!("{unknown} \u{00B7} {}", format_size(downloaded));
    }
    let completed = completed_parts.min(total_parts);
    let percent = u64::from(completed).saturating_mul(100) / u64::from(total_parts);
    format!(
        "{percent}% \u{00B7} {completed} / {total_parts} parts \u{00B7} {}",
        format_size(downloaded)
    )
}

/// Formats the progress-bar label with percentage and byte counts.
#[must_use]
pub fn progress_label(
    downloaded: u64,
    total: Option<u64>,
    estimated: bool,
    unknown: &str,
) -> String {
    match total {
        Some(total) if total > 0 => {
            let percent = downloaded.saturating_mul(100) / total;
            let total = format_total_size(total, estimated);
            format!("{percent}% \u{00B7} {} / {total}", format_size(downloaded),)
        }
        _ => format!("{unknown} \u{00B7} {}", format_size(downloaded)),
    }
}

/// Formats a total byte count, marking manifest-derived estimates.
pub fn format_total_size(bytes: u64, estimated: bool) -> String {
    let size = format_size(bytes);
    if estimated {
        format!("~{size}")
    } else {
        size
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bytes_below_one_thousand_have_no_unit_prefix() {
        assert_eq!(format_size(0), "0 B");
        assert_eq!(format_size(1_023), "1023 B");
    }

    #[test]
    fn sizes_use_binary_units_with_two_decimals() {
        assert_eq!(format_size(1_500), "1.46 KB");
        assert_eq!(format_size(12_000_000), "11.44 MB");
    }

    #[test]
    fn large_sizes_keep_two_decimals() {
        assert_eq!(format_size(5_790_000_000), "5.39 GB");
    }

    #[test]
    fn whole_sizes_drop_the_decimal_part() {
        assert_eq!(format_size(1_048_576), "1 MB");
        assert_eq!(format_size(2_048), "2 KB");
    }

    #[test]
    fn rounding_at_the_unit_boundary_promotes_the_value() {
        assert_eq!(format_size(1_048_575), "1 MB");
    }

    #[test]
    fn speed_appends_per_second_or_shows_placeholder() {
        assert_eq!(format_speed(0), "--");
        assert_eq!(format_speed(1_500), "1.46 KB/s");
    }

    #[test]
    fn elapsed_hides_the_hour_field_below_one_hour() {
        assert_eq!(format_elapsed(Duration::seconds(65)), "01:05");
        assert_eq!(format_elapsed(Duration::seconds(3_665)), "1:01:05");
    }

    #[test]
    fn video_duration_is_empty_when_unavailable() {
        assert_eq!(format_video_duration(None), "");
        assert_eq!(
            format_video_duration(Some(std::time::Duration::from_secs(65))),
            "01:05"
        );
    }

    #[test]
    fn fraction_is_clamped_and_zero_without_a_total() {
        assert_eq!(fraction(50, Some(100)), 0.5);
        assert_eq!(fraction(200, Some(100)), 1.0);
        assert_eq!(fraction(50, None), 0.0);
    }

    #[test]
    fn hour_minute_uses_the_given_offset() {
        let visited_at = OffsetDateTime::from_unix_timestamp(3_600 + 38 * 60).expect("time");

        assert_eq!(format_hour_minute(visited_at, UtcOffset::UTC), "01:38");
        assert_eq!(
            format_hour_minute(visited_at, UtcOffset::from_hms(1, 0, 0).expect("offset")),
            "02:38"
        );
    }

    #[test]
    fn domain_drops_the_www_prefix() {
        assert_eq!(domain("https://www.google.com/search?q=rust"), "google.com");
        assert_eq!(domain("https://chatgpt.com/"), "chatgpt.com");
        assert_eq!(domain("https://github.com/user/repo"), "github.com");
    }

    #[test]
    fn progress_label_reports_percentage_or_an_unknown_total() {
        assert_eq!(
            progress_label(500, Some(1_000), false, "?"),
            "50% \u{00B7} 500 B / 1000 B"
        );
        assert_eq!(
            progress_label(500, Some(1_000), true, "?"),
            "50% \u{00B7} 500 B / ~1000 B"
        );
        assert_eq!(progress_label(500, None, false, "?"), "? \u{00B7} 500 B");
    }

    #[test]
    fn video_progress_uses_completed_parts_and_omits_the_total_size() {
        assert_eq!(video_fraction(1, 4), 0.25);
        assert_eq!(video_fraction(5, 4), 1.0);
        assert_eq!(video_fraction(1, 0), 0.0);
        assert_eq!(
            video_progress_label(1, 4, 500, "?"),
            "25% \u{00B7} 1 / 4 parts \u{00B7} 500 B"
        );
        assert_eq!(
            video_progress_label(5, 4, 500, "?"),
            "100% \u{00B7} 4 / 4 parts \u{00B7} 500 B"
        );
        assert_eq!(
            video_progress_label(3, 8, 500, "?"),
            "37% \u{00B7} 3 / 8 parts \u{00B7} 500 B"
        );
        assert_eq!(video_progress_label(0, 0, 500, "?"), "? \u{00B7} 500 B");
    }
}
