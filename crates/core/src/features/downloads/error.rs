//! Typed errors for the downloads feature.

use thiserror::Error;

use crate::features::downloads::model::state::{DownloadState, TransitionError};
use crate::ids::DownloadId;

/// Failure from a download use case or model operation.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum DownloadError {
    /// No download has the given identifier.
    #[error("download not found: {0}")]
    NotFound(DownloadId),
    /// The requested transition is illegal.
    #[error(transparent)]
    InvalidTransition(#[from] TransitionError),
    /// A command value is invalid.
    #[error("invalid download value: {0}")]
    InvalidValue(String),
    /// An explicit filename is not a single filename component.
    #[error("the download filename must be one filename without a directory")]
    InvalidFilename,
    /// A storage operation failed.
    #[error("download storage failed: {0}")]
    Storage(String),
    /// A transfer failed.
    #[error("download transfer failed: {0}")]
    Transfer(String),
    /// The download was cancelled.
    #[error("download cancelled")]
    Cancelled,
}

impl DownloadError {
    /// Returns the catalog key that describes the error.
    #[must_use]
    pub fn message_key(&self) -> &'static str {
        match self {
            Self::NotFound(_) => "errors.download.not_found",
            Self::InvalidTransition(_) => "errors.download.invalid_transition",
            Self::InvalidValue(_) => "errors.download.invalid_value",
            Self::InvalidFilename => "errors.download.invalid_filename",
            Self::Storage(_) => "errors.download.storage",
            Self::Transfer(_) => "errors.download.transfer",
            Self::Cancelled => "errors.download.cancelled",
        }
    }

    /// Returns the state pair for an illegal transition.
    #[must_use]
    pub fn transition(&self) -> Option<(DownloadState, DownloadState)> {
        match self {
            Self::InvalidTransition(error) => Some((error.from, error.to)),
            _ => None,
        }
    }
}
