//! Ports owned by the settings feature.

use crate::features::settings::model::{Config, ConfigError, LogLevel};

/// Reason a configuration warning was raised.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigWarningKind {
    /// The file was not valid JSON or not a JSON object.
    Malformed,
    /// The file declared an unsupported schema version.
    UnsupportedVersion,
    /// A single known field was invalid and its default was used.
    InvalidField(String),
}

impl ConfigWarningKind {
    /// Returns the catalog key that describes the warning.
    #[must_use]
    pub fn message_key(&self) -> &'static str {
        match self {
            Self::Malformed => "config.warning.malformed",
            Self::UnsupportedVersion => "config.warning.unsupported_version",
            Self::InvalidField(_) => "config.warning.invalid_field",
        }
    }
}

/// Result of loading configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigLoad {
    /// Loaded or defaulted configuration.
    pub config: Config,
    /// Recoverable problems found while loading.
    pub warnings: Vec<ConfigWarningKind>,
}

/// Loads and saves configuration.
pub trait ConfigStore: Send + Sync {
    /// Loads the configuration, creating defaults when the file is missing.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError`] when the file cannot be read or created.
    fn load(&self) -> Result<ConfigLoad, ConfigError>;

    /// Saves the configuration atomically.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError`] when validation or the write fails.
    fn save(&self, config: &Config) -> Result<(), ConfigError>;
}

/// Applies logging settings to a running logger.
pub trait LogLevelSink: Send + Sync {
    /// Changes the level and dependency visibility of the running subscriber.
    fn set_filter(&self, level: LogLevel, show_library_logs: bool) -> Result<(), String>;
}

/// Applies the global download speed limit to running transfers.
pub trait SpeedLimitSink: Send + Sync {
    /// Replaces the aggregate limit in bytes per second; `0` means unlimited.
    fn set_limit(&self, bytes_per_second: u64);
}

/// Applies the maximum concurrent downloads limit to the running queue.
pub trait ConcurrencyLimitSink: Send + Sync {
    /// Replaces the running download limit; values below one are clamped to one.
    fn set_limit(&self, max_concurrent: u32);
}

/// Applies the segment count to downloads created after the change.
pub trait SegmentCountSink: Send + Sync {
    /// Replaces the segment count for new downloads; values below one are clamped to one.
    fn set_limit(&self, segment_count: u32);
}
