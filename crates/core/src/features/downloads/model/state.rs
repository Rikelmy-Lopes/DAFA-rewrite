//! Download state machine.

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Lifecycle state of a download.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DownloadState {
    /// Accepted by the user, not yet started. Never persisted.
    Added,
    /// Waiting for a concurrency slot.
    Queued,
    /// Transferring.
    Running,
    /// Waiting for the active transfer to stop before becoming paused.
    Pausing,
    /// Stopped at a checkpoint, resumable.
    Paused,
    /// Finished successfully.
    Completed,
    /// Stopped by an error, retryable.
    Failed,
    /// Stopped by the user. Terminal.
    Cancelled,
}

/// Illegal state transition.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
#[error("illegal transition from {from:?} to {to:?}")]
pub struct TransitionError {
    /// Current state.
    pub from: DownloadState,
    /// Requested state.
    pub to: DownloadState,
}

impl DownloadState {
    /// Returns the catalog key for the state label.
    #[must_use]
    pub const fn label_key(&self) -> &'static str {
        match self {
            Self::Added => "downloads.state.added",
            Self::Queued => "downloads.state.queued",
            Self::Running => "downloads.state.running",
            Self::Pausing => "downloads.state.pausing",
            Self::Paused => "downloads.state.paused",
            Self::Completed => "downloads.state.completed",
            Self::Failed => "downloads.state.failed",
            Self::Cancelled => "downloads.state.cancelled",
        }
    }

    /// Returns whether a transition to `next` is allowed.
    #[must_use]
    pub const fn can_transition_to(&self, next: Self) -> bool {
        match self {
            Self::Added => matches!(next, Self::Queued | Self::Cancelled),
            Self::Queued => matches!(next, Self::Running | Self::Paused | Self::Cancelled),
            Self::Running => matches!(
                next,
                Self::Pausing | Self::Completed | Self::Failed | Self::Cancelled
            ),
            Self::Pausing => matches!(next, Self::Completed | Self::Paused),
            Self::Paused => matches!(next, Self::Queued | Self::Failed | Self::Cancelled),
            Self::Failed => matches!(next, Self::Queued | Self::Cancelled),
            Self::Completed | Self::Cancelled => false,
        }
    }

    /// Applies a transition.
    ///
    /// # Errors
    ///
    /// Returns [`TransitionError`] and changes nothing for an illegal
    /// transition.
    pub fn transition_to(&mut self, next: Self) -> Result<(), TransitionError> {
        if self.can_transition_to(next) {
            *self = next;
            Ok(())
        } else {
            Err(TransitionError {
                from: *self,
                to: next,
            })
        }
    }

    /// Returns the state restored from persistence, or `None` when the entry
    /// is dropped.
    #[must_use]
    pub const fn restored(&self) -> Option<Self> {
        match self {
            Self::Added => None,
            Self::Queued | Self::Running | Self::Pausing | Self::Paused => Some(Self::Paused),
            Self::Completed => Some(Self::Completed),
            Self::Failed => Some(Self::Failed),
            Self::Cancelled => Some(Self::Cancelled),
        }
    }

    /// Returns whether no further transition is possible.
    #[must_use]
    pub const fn is_terminal(&self) -> bool {
        matches!(self, Self::Completed | Self::Cancelled)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL: [DownloadState; 8] = [
        DownloadState::Added,
        DownloadState::Queued,
        DownloadState::Running,
        DownloadState::Pausing,
        DownloadState::Paused,
        DownloadState::Completed,
        DownloadState::Failed,
        DownloadState::Cancelled,
    ];

    #[test]
    fn every_allowed_transition_succeeds() {
        for from in ALL {
            for to in ALL {
                if !from.can_transition_to(to) {
                    continue;
                }
                let mut state = from;
                state.transition_to(to).expect("allowed transition");
                assert_eq!(state, to);
            }
        }
    }

    #[test]
    fn every_forbidden_transition_is_rejected_and_changes_nothing() {
        for from in ALL {
            for to in ALL {
                if from.can_transition_to(to) {
                    continue;
                }
                let mut state = from;
                let result = state.transition_to(to);
                assert!(result.is_err());
                assert_eq!(state, from);
            }
        }
    }

    #[test]
    fn added_is_dropped_on_restore() {
        assert_eq!(DownloadState::Added.restored(), None);
    }

    #[test]
    fn queued_running_pausing_and_paused_restore_as_paused() {
        for state in [
            DownloadState::Queued,
            DownloadState::Running,
            DownloadState::Pausing,
            DownloadState::Paused,
        ] {
            assert_eq!(state.restored(), Some(DownloadState::Paused));
        }
    }

    #[test]
    fn pausing_only_finishes_as_paused_or_completed() {
        for next in ALL {
            assert_eq!(
                DownloadState::Pausing.can_transition_to(next),
                matches!(next, DownloadState::Paused | DownloadState::Completed),
                "unexpected transition from Pausing to {next:?}"
            );
        }
    }

    #[test]
    fn terminal_states_stay_terminal() {
        assert!(DownloadState::Completed.is_terminal());
        assert!(DownloadState::Cancelled.is_terminal());
        assert!(!DownloadState::Failed.is_terminal());
        assert_eq!(
            DownloadState::Failed.restored(),
            Some(DownloadState::Failed)
        );
        assert_eq!(
            DownloadState::Cancelled.restored(),
            Some(DownloadState::Cancelled)
        );
    }

    #[test]
    fn state_labels_have_catalog_keys() {
        for state in ALL {
            assert!(state.label_key().starts_with("downloads.state."));
        }
    }
}
