//! Presentation state for selected downloads.

use std::collections::HashSet;

use super::{all_selected, selectable_ids, toggle_all, ViewModel};
use dafa_core::features::downloads::commands::{RemoveDownloads, RemoveFiles};
use dafa_core::ids::DownloadId;
use std::path::PathBuf;

#[derive(Default)]
pub(super) struct Selection {
    pub(super) selected: HashSet<DownloadId>,
    pub(super) dialog_open: bool,
}

impl ViewModel {
    /// Returns whether one download is selected.
    #[must_use]
    pub fn is_selected(&self, id: DownloadId) -> bool {
        self.downloads.selection.selected.contains(&id)
    }

    /// Adds or removes one download from the selection.
    pub fn toggle_selection(&mut self, id: DownloadId) {
        let selection = &mut self.downloads.selection;
        if !selection.selected.remove(&id) {
            selection.selected.insert(id);
        }
        if selection.selected.is_empty() {
            selection.dialog_open = false;
        }
    }

    /// Returns whether at least one download is selected.
    #[must_use]
    pub fn has_selection(&self) -> bool {
        !self.downloads.selection.selected.is_empty()
    }

    /// Returns whether every selectable download is selected.
    #[must_use]
    pub fn all_selected(&self) -> bool {
        all_selected(&self.downloads.selection.selected, &self.selectable_ids())
    }

    /// Returns whether any download can be selected.
    #[must_use]
    pub fn has_selectable_downloads(&self) -> bool {
        !self.selectable_ids().is_empty()
    }

    /// Selects every selectable download, or deselects all of them.
    pub fn toggle_all_selection(&mut self) {
        let selectable = self.selectable_ids();
        let selection = &mut self.downloads.selection;
        toggle_all(&mut selection.selected, &selectable);
        if selection.selected.is_empty() {
            selection.dialog_open = false;
        }
    }

    pub(super) fn selectable_ids(&self) -> HashSet<DownloadId> {
        selectable_ids(
            self.downloads
                .rows
                .iter()
                .map(|download| (download.id, download.state)),
        )
    }

    /// Returns full destination paths for selected downloads in display order.
    #[must_use]
    pub fn selected_paths(&self) -> Vec<PathBuf> {
        self.downloads
            .rows
            .iter()
            .filter(|download| self.downloads.selection.selected.contains(&download.id))
            .map(|download| download.destination.clone())
            .collect()
    }

    /// Opens the removal confirmation for the current selection.
    pub fn open_selection_dialog(&mut self) {
        if !self.has_selection() {
            return;
        }
        self.downloads.confirmation.action = None;
        self.downloads.confirmation.anchor = None;
        self.downloads.selection.dialog_open = true;
    }

    /// Returns whether the selection removal dialog is open.
    #[must_use]
    pub fn selection_dialog_open(&self) -> bool {
        self.downloads.selection.dialog_open
    }

    /// Closes the selection removal dialog.
    pub fn dismiss_selection_dialog(&mut self) {
        self.downloads.selection.dialog_open = false;
    }

    /// Removes every selected download with the chosen file policy.
    pub fn confirm_selection(&mut self, files: RemoveFiles) {
        self.downloads.selection.dialog_open = false;
        let ids: Vec<DownloadId> = self
            .downloads
            .rows
            .iter()
            .filter(|download| self.downloads.selection.selected.contains(&download.id))
            .map(|download| download.id)
            .collect();
        self.downloads.selection.selected.clear();
        if ids.is_empty() {
            return;
        }
        self.dispatch(Box::new(RemoveDownloads { ids, files }), None);
    }
}
