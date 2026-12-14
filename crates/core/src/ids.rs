//! Download identifiers and the identifier source port.

use std::fmt;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Stable identifier of one download.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct DownloadId(Uuid);

impl DownloadId {
    /// Wraps an existing UUID.
    #[must_use]
    pub fn from_uuid(value: Uuid) -> Self {
        Self(value)
    }

    /// Returns the inner UUID.
    #[must_use]
    pub fn as_uuid(&self) -> Uuid {
        self.0
    }
}

impl fmt::Display for DownloadId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}", self.0)
    }
}

/// Produces unique download identifiers.
pub trait IdSource: Send + Sync {
    /// Returns an identifier that was never returned before.
    fn next_id(&self) -> DownloadId;
}

/// Identifier source backed by random UUID v4 values.
#[derive(Debug, Clone, Copy, Default)]
pub struct UuidIdSource;

impl IdSource for UuidIdSource {
    fn next_id(&self) -> DownloadId {
        DownloadId::from_uuid(Uuid::new_v4())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn download_id_round_trips_through_json() {
        let id = DownloadId::from_uuid(Uuid::from_u128(42));

        let encoded = serde_json::to_string(&id).expect("serializes");
        let decoded: DownloadId = serde_json::from_str(&encoded).expect("deserializes");

        assert_eq!(decoded, id);
    }

    #[test]
    fn generated_ids_are_unique() {
        let source = UuidIdSource;

        let first = source.next_id();
        let second = source.next_id();

        assert_ne!(first, second);
    }

    #[test]
    fn display_matches_uuid_text() {
        let uuid = Uuid::from_u128(7);
        let id = DownloadId::from_uuid(uuid);

        assert_eq!(id.to_string(), uuid.to_string());
    }
}
