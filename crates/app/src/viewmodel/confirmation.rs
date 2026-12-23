//! Presentation state for a destructive action confirmation.

use super::{action_confirmation, DownloadAction, ViewModel};
use eframe::egui;

#[derive(Default)]
pub(super) struct Confirmation {
    pub(super) action: Option<DownloadAction>,
    pub(super) anchor: Option<eframe::egui::Pos2>,
}

impl ViewModel {
    /// Returns the pending destructive confirmation.
    #[must_use]
    pub fn confirmation(&self) -> Option<DownloadAction> {
        self.downloads.confirmation.action
    }

    /// Returns the screen position of the control that opened the confirmation.
    #[must_use]
    pub fn confirmation_anchor(&self) -> Option<egui::Pos2> {
        self.downloads.confirmation.anchor
    }

    /// Records where the confirmation dialog should be anchored.
    pub fn set_confirmation_anchor(&mut self, anchor: egui::Pos2) {
        self.downloads.confirmation.anchor = Some(anchor);
    }

    /// Confirms the pending destructive action.
    pub fn confirm_action(&mut self) {
        self.downloads.confirmation.anchor = None;
        if let Some(action) = self.downloads.confirmation.action.take() {
            self.perform_action(action);
        }
    }

    /// Dismisses the pending destructive action.
    pub fn dismiss_confirmation(&mut self) {
        self.downloads.confirmation.action = None;
        self.downloads.confirmation.anchor = None;
    }

    /// Runs an action, asking first when it is destructive.
    pub fn request_action(&mut self, action: DownloadAction) {
        match action {
            _ if action_confirmation(action).is_some() => {
                self.downloads.confirmation.action = Some(action);
            }
            _ => self.perform_action(action),
        }
    }
}
