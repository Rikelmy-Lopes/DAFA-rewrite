//! Commands owned by the downloads feature.

use std::any::Any;

use crate::dispatch::{Command, CommandId};
use crate::ids::DownloadId;

/// Adds a download to the queue.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnqueueDownload {
    /// Source URL.
    pub url: String,
}

impl EnqueueDownload {
    /// Stable command identifier.
    pub const ID: CommandId = CommandId::new("downloads.enqueue");
}

impl Command for EnqueueDownload {
    fn id(&self) -> CommandId {
        Self::ID
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// Pauses a queued or running download.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PauseDownload {
    /// Download identifier.
    pub id: DownloadId,
}

impl PauseDownload {
    /// Stable command identifier.
    pub const ID: CommandId = CommandId::new("downloads.pause");
}

impl Command for PauseDownload {
    fn id(&self) -> CommandId {
        Self::ID
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// Resumes a paused download.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResumeDownload {
    /// Download identifier.
    pub id: DownloadId,
}

impl ResumeDownload {
    /// Stable command identifier.
    pub const ID: CommandId = CommandId::new("downloads.resume");
}

impl Command for ResumeDownload {
    fn id(&self) -> CommandId {
        Self::ID
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// Cancels a download and keeps partial data.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CancelDownload {
    /// Download identifier.
    pub id: DownloadId,
}

impl CancelDownload {
    /// Stable command identifier.
    pub const ID: CommandId = CommandId::new("downloads.cancel");
}

impl Command for CancelDownload {
    fn id(&self) -> CommandId {
        Self::ID
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// Retries a failed download from the beginning.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetryDownload {
    /// Download identifier.
    pub id: DownloadId,
}

impl RetryDownload {
    /// Stable command identifier.
    pub const ID: CommandId = CommandId::new("downloads.retry");
}

impl Command for RetryDownload {
    fn id(&self) -> CommandId {
        Self::ID
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// Removes a download and deletes its partial data.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RemoveDownload {
    /// Download identifier.
    pub id: DownloadId,
}

impl RemoveDownload {
    /// Stable command identifier.
    pub const ID: CommandId = CommandId::new("downloads.remove");
}

impl Command for RemoveDownload {
    fn id(&self) -> CommandId {
        Self::ID
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// Changes the optional per-download bandwidth limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SetDownloadBandwidthLimit {
    /// Download identifier.
    pub id: DownloadId,
    /// New limit in bytes per second; `None` removes the limit.
    pub limit: Option<u64>,
}

impl SetDownloadBandwidthLimit {
    /// Stable command identifier.
    pub const ID: CommandId = CommandId::new("downloads.set_bandwidth_limit");
}

impl Command for SetDownloadBandwidthLimit {
    fn id(&self) -> CommandId {
        Self::ID
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// Returns every download command identifier.
#[must_use]
pub fn command_ids() -> [CommandId; 7] {
    [
        EnqueueDownload::ID,
        PauseDownload::ID,
        ResumeDownload::ID,
        CancelDownload::ID,
        RetryDownload::ID,
        RemoveDownload::ID,
        SetDownloadBandwidthLimit::ID,
    ]
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;

    #[test]
    fn command_ids_are_unique_and_stable() {
        let ids = command_ids();
        let unique: HashSet<_> = ids.iter().copied().collect();

        assert_eq!(unique.len(), ids.len());
        assert_eq!(EnqueueDownload::ID.as_str(), "downloads.enqueue");
        assert_eq!(
            SetDownloadBandwidthLimit::ID.as_str(),
            "downloads.set_bandwidth_limit"
        );
    }
}
