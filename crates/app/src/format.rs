//! Size, speed, elapsed-time and percentage formatting for the interface.

use time::Duration;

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
    let mut rounded = (value * 10.0).round() / 10.0;
    if rounded >= UNIT_STEP && unit < UNITS.len() - 1 {
        rounded /= UNIT_STEP;
        unit += 1;
    }
    if (rounded - rounded.round()).abs() < 0.05 {
        format!("{:.0} {}", rounded, UNITS[unit])
    } else {
        format!("{:.1} {}", rounded, UNITS[unit])
    }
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

/// Returns the completed fraction, clamped to the unit interval.
#[must_use]
pub fn fraction(downloaded: u64, total: Option<u64>) -> f32 {
    match total {
        Some(total) if total > 0 => (downloaded as f32 / total as f32).clamp(0.0, 1.0),
        _ => 0.0,
    }
}

/// Formats the progress-bar label with percentage and byte counts.
#[must_use]
pub fn progress_label(downloaded: u64, total: Option<u64>, unknown: &str) -> String {
    match total {
        Some(total) if total > 0 => {
            let percent = downloaded.saturating_mul(100) / total;
            format!(
                "{percent}% \u{00B7} {} / {}",
                format_size(downloaded),
                format_size(total)
            )
        }
        _ => format!("{unknown} \u{00B7} {}", format_size(downloaded)),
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
    fn sizes_use_binary_units_with_one_decimal() {
        assert_eq!(format_size(1_500), "1.5 KB");
        assert_eq!(format_size(12_000_000), "11.4 MB");
    }

    #[test]
    fn rounding_at_the_unit_boundary_promotes_the_value() {
        assert_eq!(format_size(1_048_525), "1 MB");
    }

    #[test]
    fn speed_appends_per_second_or_shows_placeholder() {
        assert_eq!(format_speed(0), "--");
        assert_eq!(format_speed(1_500), "1.5 KB/s");
    }

    #[test]
    fn elapsed_hides_the_hour_field_below_one_hour() {
        assert_eq!(format_elapsed(Duration::seconds(65)), "01:05");
        assert_eq!(format_elapsed(Duration::seconds(3_665)), "1:01:05");
    }

    #[test]
    fn fraction_is_clamped_and_zero_without_a_total() {
        assert_eq!(fraction(50, Some(100)), 0.5);
        assert_eq!(fraction(200, Some(100)), 1.0);
        assert_eq!(fraction(50, None), 0.0);
    }

    #[test]
    fn progress_label_reports_percentage_or_an_unknown_total() {
        assert_eq!(
            progress_label(500, Some(1_000), "?"),
            "50% \u{00B7} 500 B / 1000 B"
        );
        assert_eq!(progress_label(500, None, "?"), "? \u{00B7} 500 B");
    }
}
