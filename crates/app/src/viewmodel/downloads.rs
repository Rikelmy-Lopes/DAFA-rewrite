//! Downloads tab state.

use super::{confirmation::Confirmation, selection::Selection, ManualUrl, ProgressPoll};
use super::{DownloadId, DownloadView, PROGRESS_REFRESH_INTERVAL};

/// Queue presentation and dialog state for the Downloads tab.
pub(super) struct DownloadsState {
    pub(super) rows: Vec<DownloadView>,
    pub(super) progress_poll: ProgressPoll,
    pub(super) manual_url: ManualUrl,
    pub(super) menu: Option<DownloadId>,
    pub(super) selection: Selection,
    pub(super) confirmation: Confirmation,
}

impl DownloadsState {
    pub(super) fn new(rows: Vec<DownloadView>) -> Self {
        Self {
            rows,
            progress_poll: ProgressPoll::new(PROGRESS_REFRESH_INTERVAL),
            manual_url: ManualUrl::default(),
            menu: None,
            selection: Selection::default(),
            confirmation: Confirmation::default(),
        }
    }
}
