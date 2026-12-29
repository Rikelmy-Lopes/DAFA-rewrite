//! Settings presentation and command dispatch.

use dafa_core::features::settings::commands::SaveSettings;
use dafa_core::features::settings::model::SettingsSnapshot;

use super::ViewModel;

/// Settings tab state.
pub(super) struct SettingsState {
    current: SettingsSnapshot,
    draft: SettingsSnapshot,
}

impl SettingsState {
    pub(super) fn new(current: SettingsSnapshot) -> Self {
        Self {
            draft: current.clone(),
            current,
        }
    }
}

impl ViewModel {
    /// Returns the loaded configuration.
    #[must_use]
    pub fn current_config(&self) -> &SettingsSnapshot {
        &self.settings.current
    }

    /// Returns the editable configuration draft mutably.
    pub fn draft_config_mut(&mut self) -> &mut SettingsSnapshot {
        &mut self.settings.draft
    }

    /// Discards draft edits.
    pub fn reset_draft(&mut self) {
        self.settings.draft = self.settings.current.clone();
    }

    /// Saves the current draft as one settings form update.
    pub fn save_settings(&mut self) {
        let draft = &self.settings.draft;
        let command = SaveSettings {
            theme: draft.theme,
            webview_enabled: draft.webview_enabled,
            max_concurrent_downloads: draft.max_concurrent_downloads,
            max_download_speed: draft.max_download_speed,
            segment_count: draft.segment_count,
            log_level: draft.log_level,
            show_library_logs: draft.show_library_logs,
        };
        self.dispatch(Box::new(command), Some("settings.saved"));
    }

    pub(super) fn apply_snapshot(&mut self, snapshot: SettingsSnapshot) {
        self.settings = SettingsState::new(snapshot);
    }
}
