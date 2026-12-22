//! Background event and outcome handling.

use super::{command_error_key, Screen, ToastKind, ViewModel};
use dafa_core::features::downloads::events::{DownloadCompleted, DownloadFailed, QueueChanged};
use dafa_core::features::downloads::model::state::DownloadState;
use dafa_core::features::settings::events::{ConfigWarning, SettingsChanged};
use dafa_core::logging::format_error_chain;
use std::time::Instant;

impl ViewModel {
    pub(super) fn poll_events(&mut self) {
        while let Some(event) = self.events.try_recv() {
            let any = event.as_any();
            if let Some(changed) = any.downcast_ref::<SettingsChanged>() {
                self.apply_snapshot(changed.snapshot.clone());
            } else if let Some(warning) = any.downcast_ref::<ConfigWarning>() {
                self.show_toast(&warning.key, ToastKind::Error);
            } else if let Some(failed) = any.downcast_ref::<DownloadFailed>() {
                self.show_toast(&failed.message_key, ToastKind::Error);
                self.refresh_downloads();
            } else if any.downcast_ref::<DownloadCompleted>().is_some() {
                self.show_toast("downloads.state.completed", ToastKind::Success);
                self.refresh_downloads();
            } else if any.downcast_ref::<QueueChanged>().is_some() {
                self.refresh_downloads();
            }
        }
    }

    pub(super) fn poll_progress(&mut self) {
        let running = self.screen == Screen::Downloads
            && self.downloads.rows.iter().any(|download| {
                matches!(
                    download.state,
                    DownloadState::Running | DownloadState::Pausing
                )
            });
        if self
            .downloads
            .progress_poll
            .should_refresh(running, Instant::now())
        {
            self.refresh_downloads();
        }
    }

    pub(super) fn poll_outcomes(&mut self) {
        while let Ok(outcome) = self.outcomes.try_recv() {
            match outcome.result {
                Ok(()) => {
                    if let Some(key) = outcome.success_key {
                        self.show_toast(key, ToastKind::Success);
                    }
                }
                Err(error) => {
                    tracing::error!(
                        command = %outcome.command,
                        error = %format_error_chain(&error),
                        "command failed"
                    );
                    let key = command_error_key(&error).to_owned();
                    self.show_toast(&key, ToastKind::Error);
                }
            }
        }
    }

    pub(super) fn poll_previews(&mut self) {
        let mut failures: Vec<String> = Vec::new();
        while let Ok(outcome) = self.preview_outcomes.try_recv() {
            let Some(pending) = self
                .pending
                .iter_mut()
                .find(|pending| pending.token == outcome.token)
            else {
                continue;
            };
            if let Err(error) = outcome
                .result
                .and_then(|preview| pending.apply_preview(preview))
            {
                tracing::warn!(
                    error = %format_error_chain(&error),
                    "download preview failed"
                );
                let key = command_error_key(&error);
                if !pending.is_video() {
                    failures.push(key.to_owned());
                }
                pending.fail_preview(key);
            }
        }
        for key in failures {
            self.show_toast(&key, ToastKind::Error);
        }
    }

    pub(super) fn poll_folder_choices(&mut self) {
        while let Ok((token, choice)) = self.folder_choices.try_recv() {
            self.folder_picker_open = false;
            let Some(directory) = choice else {
                continue;
            };
            let belongs_to_pending = self
                .pending
                .front()
                .is_some_and(|pending| pending.token == token);
            if !belongs_to_pending {
                continue;
            }
            let unchanged = match self.pending.front() {
                Some(pending) => pending.directory == directory,
                None => true,
            };
            if unchanged {
                continue;
            }
            if let Some(pending) = self.pending.front_mut() {
                pending.directory = directory;
            }
        }
    }
}
