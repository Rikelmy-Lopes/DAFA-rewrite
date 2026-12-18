//! Transient notifications shown by the interface.

use std::time::{Duration, Instant};

use super::ViewModel;

/// Transient feedback lifetime.
const TOAST_LIFETIME: Duration = Duration::from_secs(4);

/// One transient message shown in the navigation bar.
#[derive(Debug, Clone)]
pub struct Toast {
    /// Catalog key of the message.
    pub key: String,
    /// Message severity.
    pub kind: ToastKind,
    shown_at: Instant,
}

/// Message severity for transient feedback.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToastKind {
    /// Positive outcome.
    Success,
    /// Failure or warning.
    Error,
}

impl ViewModel {
    /// Returns the transient message, if any.
    #[must_use]
    pub fn toast(&self) -> Option<&Toast> {
        self.toast.as_ref()
    }

    pub(super) fn show_toast(&mut self, key: &str, kind: ToastKind) {
        self.toast = Some(Toast {
            key: key.to_owned(),
            kind,
            shown_at: Instant::now(),
        });
    }

    pub(super) fn expire_toast(&mut self) {
        let expired = self
            .toast
            .as_ref()
            .is_some_and(|toast| toast.shown_at.elapsed() > TOAST_LIFETIME);
        if expired {
            self.toast = None;
        }
    }
}
