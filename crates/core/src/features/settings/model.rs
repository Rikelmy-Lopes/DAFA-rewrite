//! Configuration model and validation.

use std::num::NonZeroU32;
use std::ops::RangeInclusive;

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Supported limits on concurrent downloads.
pub const MAX_CONCURRENT_DOWNLOADS_RANGE: RangeInclusive<u32> = 1..=32;

/// Supported segment counts per download.
pub const SEGMENT_COUNT_RANGE: RangeInclusive<u32> = 1..=32;

/// Preset global speed limits in bytes per second, with unlimited (`0`) last.
pub const SPEED_LIMITS: [u64; 13] = [
    128 * 1024,
    512 * 1024,
    1024 * 1024,
    2 * 1024 * 1024,
    3 * 1024 * 1024,
    4 * 1024 * 1024,
    5 * 1024 * 1024,
    10 * 1024 * 1024,
    20 * 1024 * 1024,
    25 * 1024 * 1024,
    50 * 1024 * 1024,
    100 * 1024 * 1024,
    0,
];

/// Colour theme preference.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum Theme {
    /// Follow the operating system theme.
    #[default]
    System,
    /// Always use the light palette.
    Light,
    /// Always use the dark palette.
    Dark,
}

/// Minimum log level.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum LogLevel {
    /// Errors only.
    Error,
    /// Errors and warnings.
    Warn,
    /// Errors, warnings and lifecycle information.
    #[default]
    Info,
    /// Flow detail.
    Debug,
    /// Everything.
    Trace,
}

impl LogLevel {
    /// All selectable log levels, from least to most verbose.
    pub const ALL: [Self; 5] = [
        Self::Error,
        Self::Warn,
        Self::Info,
        Self::Debug,
        Self::Trace,
    ];

    /// Returns the lowercase catalog and configuration name.
    #[must_use]
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Error => "error",
            Self::Warn => "warn",
            Self::Info => "info",
            Self::Debug => "debug",
            Self::Trace => "trace",
        }
    }

    /// Returns the catalog key for the level label.
    #[must_use]
    pub fn label_key(&self) -> String {
        format!("settings.log_level.{}", self.as_str())
    }
}

/// Failure while reading, validating or saving configuration.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum ConfigError {
    /// The configuration file could not be read.
    #[error("configuration read failed: {0}")]
    Read(String),
    /// The configuration file could not be saved.
    #[error("configuration write failed: {0}")]
    Write(String),
    /// A configuration value failed validation.
    #[error("invalid configuration value: {field}")]
    InvalidValue {
        /// Field name.
        field: String,
        /// Catalog key that describes the problem.
        message_key: String,
    },
}

/// Filters and frame depth for the browser file finder.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct FileFinderSettings {
    /// Whether to look for images.
    pub images: bool,
    /// Whether to look for downloadable files.
    pub files: bool,
    /// Whether to look for video files.
    pub videos: bool,
    /// Number of document levels to scan, including the main page.
    pub depth: NonZeroU32,
}

impl Default for FileFinderSettings {
    fn default() -> Self {
        Self {
            images: true,
            files: true,
            videos: true,
            depth: NonZeroU32::MIN.saturating_add(1),
        }
    }
}

/// Persisted user configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// Interface language.
    pub locale: String,
    /// Colour theme.
    pub theme: Theme,
    /// Limit on running downloads.
    pub max_concurrent_downloads: u32,
    /// Aggregate bandwidth cap in bytes per second; `0` means unlimited.
    pub max_download_speed: u64,
    /// Segments per download when segmentation is available.
    pub segment_count: u32,
    /// Whether the embedded browser is shown.
    pub webview_enabled: bool,
    /// Browser file finder preferences.
    #[serde(default)]
    pub file_finder: FileFinderSettings,
    /// Minimum log level.
    pub log_level: LogLevel,
    /// Whether dependency logs are included.
    #[serde(default = "default_show_library_logs")]
    pub show_library_logs: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            locale: default_locale(),
            theme: Theme::default(),
            max_concurrent_downloads: default_max_concurrent_downloads(),
            max_download_speed: default_max_download_speed(),
            segment_count: default_segment_count(),
            webview_enabled: default_webview_enabled(),
            file_finder: FileFinderSettings::default(),
            log_level: LogLevel::default(),
            show_library_logs: default_show_library_logs(),
        }
    }
}

impl Config {
    /// Validates every field.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError::InvalidValue`] for the first invalid field.
    pub fn validate(&self) -> Result<(), ConfigError> {
        if self.locale.is_empty() {
            return Err(invalid("locale", "errors.config.invalid_value"));
        }
        if !valid_max_concurrent_downloads(self.max_concurrent_downloads) {
            return Err(invalid(
                "max_concurrent_downloads",
                "errors.config.invalid_value",
            ));
        }
        Ok(())
    }

    /// Returns a flat snapshot for the UI.
    #[must_use]
    pub fn snapshot(&self) -> SettingsSnapshot {
        SettingsSnapshot {
            locale: self.locale.clone(),
            theme: self.theme,
            max_concurrent_downloads: self.max_concurrent_downloads,
            max_download_speed: self.max_download_speed,
            segment_count: self.segment_count,
            webview_enabled: self.webview_enabled,
            file_finder: self.file_finder,
            log_level: self.log_level,
            show_library_logs: self.show_library_logs,
        }
    }
}

/// Returns whether a concurrent download limit is within the supported range.
pub(super) fn valid_max_concurrent_downloads(value: u32) -> bool {
    MAX_CONCURRENT_DOWNLOADS_RANGE.contains(&value)
}

/// Returns whether a segment count is within the supported range.
pub(super) fn valid_segment_count(value: u32) -> bool {
    SEGMENT_COUNT_RANGE.contains(&value)
}

/// Plain data view of the configuration for the UI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettingsSnapshot {
    /// Interface language.
    pub locale: String,
    /// Colour theme.
    pub theme: Theme,
    /// Limit on running downloads.
    pub max_concurrent_downloads: u32,
    /// Aggregate bandwidth cap in bytes per second; `0` means unlimited.
    pub max_download_speed: u64,
    /// Segments per download.
    pub segment_count: u32,
    /// Whether the embedded browser is shown.
    pub webview_enabled: bool,
    /// Browser file finder preferences.
    pub file_finder: FileFinderSettings,
    /// Minimum log level.
    pub log_level: LogLevel,
    /// Whether dependency logs are included.
    pub show_library_logs: bool,
}

fn invalid(field: &str, message_key: &str) -> ConfigError {
    ConfigError::InvalidValue {
        field: field.to_owned(),
        message_key: message_key.to_owned(),
    }
}

/// Default interface language.
#[must_use]
pub fn default_locale() -> String {
    "en".to_owned()
}

/// Default running download limit.
#[must_use]
pub const fn default_max_concurrent_downloads() -> u32 {
    2
}

/// Default aggregate bandwidth cap.
#[must_use]
pub const fn default_max_download_speed() -> u64 {
    0
}

/// Default segment count.
#[must_use]
pub const fn default_segment_count() -> u32 {
    4
}

/// Default embedded browser visibility.
#[must_use]
pub const fn default_webview_enabled() -> bool {
    true
}

/// Default visibility of dependency logs.
#[must_use]
pub const fn default_show_library_logs() -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::i18n::Catalog;

    #[test]
    fn speed_options_are_sorted_with_unlimited_last() {
        assert_eq!(SPEED_LIMITS.last(), Some(&0));

        let mut limits = SPEED_LIMITS[..SPEED_LIMITS.len() - 1].to_vec();
        limits.sort_unstable();
        limits.dedup();

        assert_eq!(limits.as_slice(), &SPEED_LIMITS[..SPEED_LIMITS.len() - 1]);
        assert_eq!(SPEED_LIMITS.len(), 13);
    }

    #[test]
    fn round_trip_preserves_every_field() {
        let config = Config {
            locale: "en".to_owned(),
            theme: Theme::Dark,
            max_concurrent_downloads: 3,
            max_download_speed: 1024,
            segment_count: 8,
            webview_enabled: false,
            file_finder: FileFinderSettings {
                images: false,
                files: false,
                videos: false,
                depth: NonZeroU32::MIN,
            },
            log_level: LogLevel::Trace,
            show_library_logs: true,
        };

        let encoded = serde_json::to_string(&config).expect("serializes");
        let decoded: Config = serde_json::from_str(&encoded).expect("deserializes");

        assert_eq!(decoded, config);
    }

    #[test]
    fn missing_fields_use_defaults() {
        let decoded: Config = serde_json::from_str("{}").expect("deserializes");

        assert_eq!(decoded, Config::default());
    }

    #[test]
    fn segment_count_must_be_within_the_supported_range() {
        let max = *SEGMENT_COUNT_RANGE.end();

        assert!(!valid_segment_count(0));
        assert!(valid_segment_count(1));
        assert!(valid_segment_count(max));
        assert!(!valid_segment_count(max + 1));
    }

    #[test]
    fn concurrent_downloads_cannot_exceed_the_supported_maximum() {
        let max = *MAX_CONCURRENT_DOWNLOADS_RANGE.end();

        assert!(valid_max_concurrent_downloads(max));
        assert!(!valid_max_concurrent_downloads(max + 1));
    }

    #[test]
    fn zero_concurrent_downloads_is_rejected() {
        let config = Config {
            max_concurrent_downloads: 0,
            ..Config::default()
        };

        assert!(matches!(
            config.validate(),
            Err(ConfigError::InvalidValue { field, .. }) if field == "max_concurrent_downloads"
        ));
    }

    #[test]
    fn empty_locale_is_rejected() {
        let config = Config {
            locale: String::new(),
            ..Config::default()
        };

        assert!(matches!(
            config.validate(),
            Err(ConfigError::InvalidValue { field, .. }) if field == "locale"
        ));
    }

    #[test]
    fn log_level_labels_have_catalog_keys() {
        assert_eq!(LogLevel::Warn.label_key(), "settings.log_level.warn");
        assert_eq!(LogLevel::Trace.as_str(), "trace");
    }

    #[test]
    fn all_selectable_log_levels_have_translations() {
        let catalog = Catalog::english().expect("English catalog loads");

        for level in LogLevel::ALL {
            catalog
                .translate(&level.label_key())
                .expect("log level label resolves");
        }
    }
}
