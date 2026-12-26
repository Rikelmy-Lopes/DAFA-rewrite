//! Action availability for a download row.

use crate::ids::DownloadId;

use super::model::state::DownloadState;

/// An action targeting one download.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DownloadAction {
    /// Pause a queued or running download.
    Pause(DownloadId),
    /// Start an added download or resume a paused one.
    Resume(DownloadId),
    /// Retry a failed download.
    Retry(DownloadId),
    /// Cancel a download and keep its partial data.
    Cancel(DownloadId),
    /// Remove a download and its partial data.
    Remove(DownloadId),
    /// Remove a download and delete its destination file.
    DeleteFiles(DownloadId),
    /// Open the completed file.
    OpenFile(DownloadId),
    /// Reveal the completed file in the file manager.
    OpenFolder(DownloadId),
}

/// An action shown on a row and whether the user can invoke it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ActionAvailability {
    /// The action offered to the user.
    pub action: DownloadAction,
    /// Whether the download's state allows the action.
    pub enabled: bool,
}

/// Actions shown on a download row.
pub struct DownloadRowActions {
    /// The primary transfer action, if the row has one.
    pub toggle: Option<ActionAvailability>,
    /// Context menu actions in display order.
    pub menu: [ActionAvailability; 5],
}

/// Returns the transfer toggle and context menu availability for a download.
#[must_use]
pub fn download_row_actions(state: DownloadState, id: DownloadId) -> DownloadRowActions {
    use DownloadAction::{Cancel, DeleteFiles, OpenFile, OpenFolder, Pause, Remove, Resume, Retry};
    use DownloadState::{Added, Cancelled, Completed, Failed, Paused, Pausing, Queued, Running};

    let availability = |action, enabled| ActionAvailability { action, enabled };
    let pausing = state == Pausing;
    let can_open = state.can_open();
    let can_remove = state.can_remove();
    let toggle = match state {
        Added | Paused => Some(availability(Resume(id), true)),
        Queued | Running | Pausing => Some(availability(Pause(id), !pausing)),
        Failed => Some(availability(Retry(id), true)),
        Cancelled | Completed => None,
    };

    DownloadRowActions {
        toggle,
        menu: [
            availability(OpenFile(id), can_open),
            availability(OpenFolder(id), can_open),
            availability(
                Cancel(id),
                !matches!(state, Pausing | Completed | Cancelled),
            ),
            availability(Remove(id), can_remove),
            availability(DeleteFiles(id), can_remove),
        ],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use DownloadAction::*;
    use DownloadState::*;

    #[test]
    fn transfer_toggle_matches_each_download_state() {
        let id = DownloadId::from_uuid(uuid::Uuid::from_u128(1));
        for (state, expected) in [
            (Added, Some((Resume(id), true))),
            (Queued, Some((Pause(id), true))),
            (Running, Some((Pause(id), true))),
            (Pausing, Some((Pause(id), false))),
            (Paused, Some((Resume(id), true))),
            (Failed, Some((Retry(id), true))),
            (Cancelled, None),
            (Completed, None),
        ] {
            let toggle = download_row_actions(state, id).toggle;

            assert_eq!(
                toggle.map(|item| (item.action, item.enabled)),
                expected,
                "{state:?}"
            );
        }
    }

    #[test]
    fn context_menu_matches_each_download_state() {
        let id = DownloadId::from_uuid(uuid::Uuid::from_u128(1));
        for (state, expected) in [
            (Added, [false, false, true, true, true]),
            (Queued, [false, false, true, true, true]),
            (Running, [false, false, true, true, true]),
            (Pausing, [false, false, false, false, false]),
            (Paused, [false, false, true, true, true]),
            (Failed, [false, false, true, true, true]),
            (Cancelled, [false, false, false, true, true]),
            (Completed, [true, true, false, true, true]),
        ] {
            let menu = download_row_actions(state, id).menu;

            assert_eq!(
                menu.map(|item| item.action),
                [
                    OpenFile(id),
                    OpenFolder(id),
                    Cancel(id),
                    Remove(id),
                    DeleteFiles(id)
                ],
                "{state:?}"
            );
            assert_eq!(menu.map(|item| item.enabled), expected, "{state:?}");
        }
    }
}
