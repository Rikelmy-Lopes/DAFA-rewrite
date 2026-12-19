//! Settings presentation and command dispatch.

use dafa_core::dispatch::Command;
use dafa_core::features::settings::commands::{
    SetLogLevel, SetMaxConcurrentDownloads, SetMaxDownloadSpeed, SetSegmentCount,
    SetShowLibraryLogs, SetTheme, SetWebviewEnabled,
};
use dafa_core::features::settings::model::SettingsSnapshot;

use super::{ToastKind, ViewModel};

impl ViewModel {
    /// Returns the loaded configuration.
    #[must_use]
    pub fn current_config(&self) -> &SettingsSnapshot {
        &self.current_config
    }

    /// Returns the editable configuration draft mutably.
    pub fn draft_config_mut(&mut self) -> &mut SettingsSnapshot {
        &mut self.draft_config
    }

    /// Discards draft edits.
    pub fn reset_draft(&mut self) {
        self.draft_config = self.current_config.clone();
    }

    /// Persists every draft field that changed.
    pub fn save_settings(&mut self) {
        let draft = self.draft_config.clone();
        let current = self.current_config.clone();
        let mut commands: Vec<Box<dyn Command>> = Vec::new();
        if draft.theme != current.theme {
            commands.push(Box::new(SetTheme { theme: draft.theme }));
        }
        if draft.webview_enabled != current.webview_enabled {
            commands.push(Box::new(SetWebviewEnabled {
                value: draft.webview_enabled,
            }));
        }
        if draft.max_concurrent_downloads != current.max_concurrent_downloads {
            commands.push(Box::new(SetMaxConcurrentDownloads {
                value: draft.max_concurrent_downloads,
            }));
        }
        if draft.max_download_speed != current.max_download_speed {
            commands.push(Box::new(SetMaxDownloadSpeed {
                value: draft.max_download_speed,
            }));
        }
        if draft.segment_count != current.segment_count {
            commands.push(Box::new(SetSegmentCount {
                value: draft.segment_count,
            }));
        }
        if draft.log_level != current.log_level {
            commands.push(Box::new(SetLogLevel {
                level: draft.log_level,
            }));
        }
        if draft.show_library_logs != current.show_library_logs {
            commands.push(Box::new(SetShowLibraryLogs {
                value: draft.show_library_logs,
            }));
        }
        if commands.is_empty() {
            self.show_toast("settings.saved", ToastKind::Success);
            return;
        }
        let last = commands.len() - 1;
        for (index, command) in commands.into_iter().enumerate() {
            let success_key = (index == last).then_some("settings.saved");
            self.dispatch(command, success_key);
        }
    }

    pub(super) fn apply_snapshot(&mut self, snapshot: SettingsSnapshot) {
        self.current_config = snapshot.clone();
        self.draft_config = snapshot;
    }
}
