//! Events published by the downloads feature.

use std::any::Any;

use crate::dispatch::Event;
use crate::ids::DownloadId;

macro_rules! download_event {
    ($name:ident, $event:literal $(, $field:ident : $ty:ty)*) => {
        #[doc = concat!("Event `", $event, "`.")]
        #[derive(Debug, Clone, PartialEq, Eq)]
        pub struct $name {
            $(
                #[doc = concat!("Payload field `", stringify!($field), "`.")]
                pub $field: $ty,
            )*
        }

        impl Event for $name {
            fn name(&self) -> &'static str {
                $event
            }

            fn as_any(&self) -> &dyn Any {
                self
            }
        }
    };
}

download_event!(DownloadQueued, "DownloadQueued", id: DownloadId);
download_event!(DownloadStarted, "DownloadStarted", id: DownloadId);
download_event!(
    DownloadProgress,
    "DownloadProgress",
    id: DownloadId,
    downloaded: u64,
    total: Option<u64>,
    elapsed_seconds: i64,
    speed: u64
);
download_event!(DownloadPaused, "DownloadPaused", id: DownloadId);
download_event!(DownloadResumed, "DownloadResumed", id: DownloadId);
download_event!(DownloadCompleted, "DownloadCompleted", id: DownloadId);
download_event!(
    DownloadFailed,
    "DownloadFailed",
    id: DownloadId,
    message_key: String
);
download_event!(DownloadCancelled, "DownloadCancelled", id: DownloadId);
download_event!(
    QueueChanged,
    "QueueChanged",
    queued: usize,
    running: usize
);
download_event!(DownloadRemoved, "DownloadRemoved", id: DownloadId);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn events_report_stable_names() {
        let id = DownloadId::from_uuid(uuid::Uuid::from_u128(1));

        assert_eq!(DownloadQueued { id }.name(), "DownloadQueued");
        assert_eq!(
            DownloadProgress {
                id,
                downloaded: 1,
                total: Some(2),
                elapsed_seconds: 1,
                speed: 1
            }
            .name(),
            "DownloadProgress"
        );
    }
}
