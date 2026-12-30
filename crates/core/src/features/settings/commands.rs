//! Commands owned by the settings feature.

use crate::dispatch::{CommandId, TypedCommand};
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

impl TypedCommand for SetLocale {
    const ID: CommandId = SetLocale::ID;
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

impl TypedCommand for SetTheme {
    const ID: CommandId = SetTheme::ID;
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

impl TypedCommand for SetMaxConcurrentDownloads {
    const ID: CommandId = SetMaxConcurrentDownloads::ID;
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

impl TypedCommand for SetMaxDownloadSpeed {
    const ID: CommandId = SetMaxDownloadSpeed::ID;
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

impl TypedCommand for SetSegmentCount {
    const ID: CommandId = SetSegmentCount::ID;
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

impl TypedCommand for SetWebviewEnabled {
    const ID: CommandId = SetWebviewEnabled::ID;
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

impl TypedCommand for SetFileFinder {
    const ID: CommandId = SetFileFinder::ID;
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

impl TypedCommand for SetLogLevel {
    const ID: CommandId = SetLogLevel::ID;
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

impl TypedCommand for SaveSettings {
    const ID: CommandId = SaveSettings::ID;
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

impl TypedCommand for SetShowLibraryLogs {
    const ID: CommandId = SetShowLibraryLogs::ID;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dispatch::Command;

    #[test]
    fn command_ids_are_unique_and_stable() {
        let expected = [
            (SetLocale::ID, "settings.set_locale"),
            (SetTheme::ID, "settings.set_theme"),
            (
                SetMaxConcurrentDownloads::ID,
                "settings.set_max_concurrent_downloads",
            ),
            (SetMaxDownloadSpeed::ID, "settings.set_max_download_speed"),
            (SetSegmentCount::ID, "settings.set_segment_count"),
            (SetWebviewEnabled::ID, "settings.set_webview_enabled"),
            (SetFileFinder::ID, "settings.set_file_finder"),
            (SetLogLevel::ID, "settings.set_log_level"),
            (SetShowLibraryLogs::ID, "settings.set_show_library_logs"),
            (SaveSettings::ID, "settings.save"),
        ];

        for (id, name) in expected {
            assert_eq!(id.as_str(), name);
        }
    }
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
