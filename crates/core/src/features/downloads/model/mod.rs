//! Downloads domain models.

/// Download entity.
pub mod download;
/// Filename derivation and collision suffixing.
pub mod filename;
/// Monotonic transfer progress.
pub mod progress;
/// Queue ordering and membership.
pub mod queue;
/// Segment model and splitting.
pub mod segment;
/// Sliding-window transfer speed measurement.
pub mod speed;
/// Download state machine.
pub mod state;

pub use download::Download;
pub use filename::{
    filename_from_content_disposition, filename_from_url, resolve_filename, unique_filename,
    FALLBACK_FILENAME,
};
pub use progress::{Progress, ProgressError};
pub use queue::Queue;
pub use segment::{split, Segment, SegmentStatus, MIN_SEGMENT_SIZE};
pub use speed::{SpeedMeter, DEFAULT_SPEED_WINDOW};
pub use state::{DownloadState, TransitionError};
