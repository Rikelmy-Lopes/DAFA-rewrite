//! Commands owned by the settings feature.

use std::any::Any;

use crate::dispatch::{Command, CommandId};
use crate::features::settings::model::{FileFinderSettings, LogLevel, Theme};

/// Changes the interface language.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SetLocale {
    /// New locale name.
    pub locale: String,
}

impl SetLocale {
    /// Stable command identifier.
    pub const ID: CommandId = CommandId::new("settings.set_locale");
}

impl Command for SetLocale {
    fn id(&self) -> CommandId {
        Self::ID
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// Changes the colour theme.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SetTheme {
    /// New theme.
    pub theme: Theme,
}

impl SetTheme {
    /// Stable command identifier.
    pub const ID: CommandId = CommandId::new("settings.set_theme");
}

impl Command for SetTheme {
    fn id(&self) -> CommandId {
        Self::ID
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// Changes the running download limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SetMaxConcurrentDownloads {
    /// New positive limit.
    pub value: u32,
}

impl SetMaxConcurrentDownloads {
    /// Stable command identifier.
    pub const ID: CommandId = CommandId::new("settings.set_max_concurrent_downloads");
}

impl Command for SetMaxConcurrentDownloads {
    fn id(&self) -> CommandId {
        Self::ID
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// Changes the aggregate bandwidth cap.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SetMaxDownloadSpeed {
    /// New cap in bytes per second; `0` removes the cap.
    pub value: u64,
}

impl SetMaxDownloadSpeed {
    /// Stable command identifier.
    pub const ID: CommandId = CommandId::new("settings.set_max_download_speed");
}

impl Command for SetMaxDownloadSpeed {
    fn id(&self) -> CommandId {
        Self::ID
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// Changes the segment count.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SetSegmentCount {
    /// New positive segment count.
    pub value: u32,
}

impl SetSegmentCount {
    /// Stable command identifier.
    pub const ID: CommandId = CommandId::new("settings.set_segment_count");
}

impl Command for SetSegmentCount {
    fn id(&self) -> CommandId {
        Self::ID
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// Shows or hides the embedded browser.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SetWebviewEnabled {
    /// New visibility.
    pub value: bool,
}

impl SetWebviewEnabled {
    /// Stable command identifier.
    pub const ID: CommandId = CommandId::new("settings.set_webview_enabled");
}

impl Command for SetWebviewEnabled {
    fn id(&self) -> CommandId {
        Self::ID
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// Saves the browser file finder filters and scan depth.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SetFileFinder {
    /// New file finder preferences.
    pub value: FileFinderSettings,
}

impl SetFileFinder {
    /// Stable command identifier.
    pub const ID: CommandId = CommandId::new("settings.set_file_finder");
}

impl Command for SetFileFinder {
    fn id(&self) -> CommandId {
        Self::ID
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// Changes the minimum log level.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SetLogLevel {
    /// New level.
    pub level: crate::features::settings::model::LogLevel,
}

impl SetLogLevel {
    /// Stable command identifier.
    pub const ID: CommandId = CommandId::new("settings.set_log_level");
}

impl Command for SetLogLevel {
    fn id(&self) -> CommandId {
        Self::ID
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// Saves every field edited in the settings form in one operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SaveSettings {
    /// Colour theme.
    pub theme: Theme,
    /// Whether the embedded browser is shown.
    pub webview_enabled: bool,
    /// Limit on running downloads.
    pub max_concurrent_downloads: u32,
    /// Aggregate bandwidth cap in bytes per second; `0` removes the cap.
    pub max_download_speed: u64,
    /// Segments per download.
    pub segment_count: u32,
    /// Minimum log level.
    pub log_level: LogLevel,
    /// Whether dependency logs are included.
    pub show_library_logs: bool,
}

impl SaveSettings {
    /// Stable command identifier.
    pub const ID: CommandId = CommandId::new("settings.save");
}

impl Command for SaveSettings {
    fn id(&self) -> CommandId {
        Self::ID
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// Changes the visibility of dependency logs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SetShowLibraryLogs {
    /// Whether dependency logs are included.
    pub value: bool,
}

impl SetShowLibraryLogs {
    /// Stable command identifier.
    pub const ID: CommandId = CommandId::new("settings.set_show_library_logs");
}

impl Command for SetShowLibraryLogs {
    fn id(&self) -> CommandId {
        Self::ID
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn show_library_logs_command_has_a_stable_id() {
        assert_eq!(
            SetShowLibraryLogs { value: true }.id(),
            CommandId::new("settings.set_show_library_logs")
        );
    }

    #[test]
    fn save_settings_command_has_a_stable_id() {
        let command = SaveSettings {
            theme: Theme::System,
            webview_enabled: true,
            max_concurrent_downloads: 2,
            max_download_speed: 0,
            segment_count: 4,
            log_level: LogLevel::Info,
            show_library_logs: false,
        };

        assert_eq!(command.id(), CommandId::new("settings.save"));
    }
}
