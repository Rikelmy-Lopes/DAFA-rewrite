//! Segment model and splitting rules.

use crate::ports::net::ByteRange;

/// Minimum bytes per segment. Segments are never smaller than this.
pub const MIN_SEGMENT_SIZE: u64 = 1_048_576;

/// Lifecycle of one segment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SegmentStatus {
    /// No bytes have been written.
    Pending,
    /// Bytes are being written.
    Running,
    /// Every byte of the range is on disk.
    Complete,
}

/// One byte range of a segmented transfer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Segment {
    /// Zero-based segment index.
    pub index: u32,
    /// Byte range covered by this segment.
    pub range: ByteRange,
    /// Bytes already written at the start of the range.
    pub offset: u64,
    /// Current status.
    pub status: SegmentStatus,
}

impl Segment {
    /// Creates a pending segment.
    #[must_use]
    pub const fn new(index: u32, range: ByteRange) -> Self {
        Self {
            index,
            range,
            offset: 0,
            status: SegmentStatus::Pending,
        }
    }

    /// Returns the bytes already written.
    #[must_use]
    pub const fn written(&self) -> u64 {
        self.offset
    }

    /// Advances the written offset by `bytes`.
    ///
    /// # Errors
    ///
    /// Returns `false` when the advance would pass the end of the range; the
    /// segment is unchanged in that case.
    pub fn advance(&mut self, bytes: u64) -> bool {
        let next = self.offset.saturating_add(bytes);
        if next > self.range.len() {
            return false;
        }
        self.offset = next;
        self.status = if self.offset == self.range.len() {
            SegmentStatus::Complete
        } else {
            SegmentStatus::Running
        };
        true
    }

    /// Returns the absolute file offset of the next byte to write.
    #[must_use]
    pub const fn file_offset(&self) -> u64 {
        self.range.start + self.offset
    }

    /// Returns the remaining byte count.
    #[must_use]
    pub const fn remaining(&self) -> u64 {
        self.range.len().saturating_sub(self.offset)
    }
}

/// Splits a total size into equal segments with a shorter last segment.
///
/// An unknown or zero total produces one segment. The requested count is a
/// target: fewer segments are used when the split would fall below
/// [`MIN_SEGMENT_SIZE`].
#[must_use]
pub fn split(total: Option<u64>, segment_count: u32) -> Vec<Segment> {
    let Some(total) = total.filter(|total| *total > 0) else {
        return vec![Segment::new(0, ByteRange::new(0, 0))];
    };
    let by_size = total / MIN_SEGMENT_SIZE;
    let count = u64::from(segment_count.max(1)).min(by_size.max(1));
    let size = total / count;
    let mut segments = Vec::new();
    let mut start = 0;
    for index in 0..count {
        let end = if index + 1 == count {
            total
        } else {
            start + size
        };
        let Ok(index) = u32::try_from(index) else {
            break;
        };
        segments.push(Segment::new(index, ByteRange::new(start, end)));
        start = end;
    }
    segments
}

/// Selects segmented mode for the chosen layout and available range support.
pub(in crate::features::downloads) fn uses_segmented_mode(
    total: Option<u64>,
    chosen: &[Segment],
    saved: &[Segment],
    supports_ranges: bool,
) -> bool {
    total.is_some() && chosen.len() > 1 && (supports_ranges || saved.len() > 1)
}

/// Result of checking saved segments against the destination file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResumePlan {
    /// Segments to resume with adjusted offsets and statuses.
    pub segments: Vec<Segment>,
    /// Whether the whole download restarts from zero.
    pub restart_all: bool,
}

/// Checks saved segments against the destination file length.
///
/// Ranges must cover `[0, file_len)` without gaps. An offset past its range
/// restarts only that segment. A range mismatch restarts the whole download.
#[must_use]
pub fn resume_plan(saved: &[Segment], file_len: u64) -> ResumePlan {
    if !ranges_are_contiguous(saved, file_len) {
        return ResumePlan {
            segments: Vec::new(),
            restart_all: true,
        };
    }
    let segments = saved
        .iter()
        .map(|segment| {
            let length = segment.range.len();
            let offset = if segment.offset > length {
                0
            } else {
                segment.offset
            };
            let status = if offset == length {
                SegmentStatus::Complete
            } else if offset == 0 {
                SegmentStatus::Pending
            } else {
                SegmentStatus::Running
            };
            Segment {
                offset,
                status,
                ..*segment
            }
        })
        .collect();
    ResumePlan {
        segments,
        restart_all: false,
    }
}

/// Validated checkpoint data for planning a transfer.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(in crate::features::downloads) struct ResumeState {
    /// Length of the usable partial file.
    pub file_len: u64,
    /// Saved segments with validated ranges and offsets.
    pub segments: Vec<Segment>,
}

/// Selected transfer layout and its starting byte count.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(in crate::features::downloads) struct TransferPlan {
    /// Segmented layout, or empty for a single stream.
    pub segments: Vec<Segment>,
    /// Sequential start offset or the sum of offsets in the segmented layout.
    pub start_offset: u64,
}

impl ResumeState {
    /// Chooses which checkpoint bytes the transfer can reuse.
    pub fn plan_transfer(
        self,
        total: Option<u64>,
        segment_count: u32,
        supports_ranges: bool,
        can_resume: bool,
    ) -> TransferPlan {
        let Some(total) = total.filter(|_| can_resume) else {
            return TransferPlan::default();
        };
        let saved = self.segments;
        let matches_total = saved.last().is_some_and(|last| last.range.end == total);
        let saved_layout = if matches_total { saved.as_slice() } else { &[] };
        let fresh = saved_layout
            .iter()
            .all(|segment| segment.remaining() == 0)
            .then(|| split(Some(total), segment_count));
        let chosen = fresh.as_deref().unwrap_or(saved_layout);
        if uses_segmented_mode(Some(total), chosen, saved_layout, supports_ranges) {
            let start_offset = chosen.iter().map(Segment::written).sum();
            return TransferPlan {
                segments: fresh.unwrap_or(saved),
                start_offset,
            };
        }

        // A preallocated segmented file does not represent a contiguous prefix.
        let prefix = match saved.as_slice() {
            [] => self.file_len,
            [single] if matches_total => single.written(),
            _ => 0,
        };
        TransferPlan {
            segments: Vec::new(),
            start_offset: if prefix < total { prefix } else { 0 },
        }
    }
}

fn ranges_are_contiguous(segments: &[Segment], file_len: u64) -> bool {
    if segments.is_empty() {
        return file_len == 0;
    }
    let mut expected = 0;
    for segment in segments {
        if segment.range.start != expected {
            return false;
        }
        expected = segment.range.end;
    }
    expected == file_len
}

#[cfg(test)]
mod tests {
    use super::*;

    fn segment(index: u32, start: u64, end: u64, offset: u64) -> Segment {
        Segment {
            index,
            range: ByteRange::new(start, end),
            offset,
            status: if offset == 0 {
                SegmentStatus::Pending
            } else {
                SegmentStatus::Running
            },
        }
    }

    #[test]
    fn segmented_mode_uses_the_chosen_layout_and_saved_range_support() {
        let total = Some(2 * MIN_SEGMENT_SIZE);
        let fresh = split(total, 2);
        let single = split(total, 1);
        let mut saved = fresh.clone();
        assert!(saved[0].advance(1));
        let mut completed = fresh.clone();
        for segment in &mut completed {
            assert!(segment.advance(segment.range.len()));
        }
        let cases: [(_, _, &[Segment], &[Segment], _, _); 7] = [
            ("fresh with ranges", total, &fresh, &[], true, true),
            ("fresh without ranges", total, &fresh, &[], false, false),
            ("saved ranges", total, &saved, &saved, false, true),
            (
                "completed, kept layout",
                total,
                &completed,
                &completed,
                false,
                true,
            ),
            (
                "completed, split again",
                total,
                &fresh,
                &completed,
                false,
                true,
            ),
            (
                "completed, one new segment",
                total,
                &single,
                &completed,
                true,
                false,
            ),
            ("unknown total", None, &saved, &saved, true, false),
        ];

        for (name, total, chosen, saved, supports_ranges, expected) in cases {
            assert_eq!(
                uses_segmented_mode(total, chosen, saved, supports_ranges),
                expected,
                "{name}"
            );
        }
    }

    #[test]
    fn single_stream_resumes_only_from_a_prefix_below_a_known_total() {
        for (total, can_resume, expected) in [
            (Some(5), true, 3),
            (Some(3), true, 0),
            (Some(2), true, 0),
            (None, true, 0),
            (Some(5), false, 0),
        ] {
            let state = ResumeState {
                file_len: 3,
                ..ResumeState::default()
            };

            let plan = state.plan_transfer(total, 1, false, can_resume);

            assert_eq!(plan.start_offset, expected, "{total:?}, {can_resume}");
            assert!(plan.segments.is_empty());
        }
    }

    #[test]
    fn segmented_checkpoint_for_a_different_total_cannot_supply_a_prefix() {
        let saved = [segment(0, 0, 4, 1), segment(1, 4, 8, 2)];
        let state = ResumeState {
            file_len: 8,
            segments: resume_plan(&saved, 8).segments,
        };

        let plan = state.plan_transfer(Some(10), 1, true, true);

        assert_eq!(plan, TransferPlan::default());
    }

    #[test]
    fn completed_checkpoint_uses_the_fresh_layout_baseline() {
        let total = 2 * MIN_SEGMENT_SIZE;
        let mut complete = split(Some(total), 2);
        for segment in &mut complete {
            assert!(segment.advance(segment.range.len()));
        }
        let state = ResumeState {
            file_len: total,
            segments: complete,
        };

        let plan = state.plan_transfer(Some(total), 2, true, true);

        assert_eq!(
            plan,
            TransferPlan {
                segments: split(Some(total), 2),
                start_offset: 0,
            }
        );
    }

    #[test]
    fn exact_division_splits_evenly() {
        let segments = split(Some(4 * MIN_SEGMENT_SIZE), 4);

        assert_eq!(segments.len(), 4);
        for segment in &segments {
            assert_eq!(segment.range.len(), MIN_SEGMENT_SIZE);
        }
    }

    #[test]
    fn remainder_lands_in_the_last_segment() {
        let segments = split(Some(4 * MIN_SEGMENT_SIZE + 3), 4);

        assert_eq!(segments.len(), 4);
        assert_eq!(segments[3].range.len(), MIN_SEGMENT_SIZE + 3);
        assert_eq!(segments[3].range.end, 4 * MIN_SEGMENT_SIZE + 3);
    }

    #[test]
    fn fewer_segments_are_used_below_the_minimum_size() {
        let segments = split(Some(MIN_SEGMENT_SIZE / 2), 4);

        assert_eq!(segments.len(), 1);
        assert_eq!(segments[0].range, ByteRange::new(0, MIN_SEGMENT_SIZE / 2));
    }

    #[test]
    fn unknown_total_produces_a_single_segment() {
        assert_eq!(split(None, 8).len(), 1);
        assert_eq!(split(Some(0), 8).len(), 1);
    }

    #[test]
    fn advancing_past_the_range_is_rejected() {
        let mut segment = Segment::new(0, ByteRange::new(0, 10));

        assert!(segment.advance(4));
        assert_eq!(segment.status, SegmentStatus::Running);
        assert!(!segment.advance(7));
        assert_eq!(segment.offset, 4);
        assert!(segment.advance(6));
        assert_eq!(segment.status, SegmentStatus::Complete);
        assert_eq!(segment.file_offset(), 10);
    }

    #[test]
    fn mismatched_range_restarts_the_whole_download() {
        let plan = resume_plan(&[segment(0, 0, 10, 5)], 11);

        assert!(plan.restart_all);
        assert!(plan.segments.is_empty());
    }

    #[test]
    fn offset_past_its_range_restarts_only_that_segment() {
        let saved = vec![segment(0, 0, 10, 4), segment(1, 10, 20, 20)];

        let plan = resume_plan(&saved, 20);

        assert!(!plan.restart_all);
        assert_eq!(plan.segments[0].offset, 4);
        assert_eq!(plan.segments[1].offset, 0);
        assert_eq!(plan.segments[1].status, SegmentStatus::Pending);
    }

    #[test]
    fn complete_offsets_are_marked_complete() {
        let saved = vec![segment(0, 0, 10, 10), segment(1, 10, 20, 3)];

        let plan = resume_plan(&saved, 20);

        assert_eq!(plan.segments[0].status, SegmentStatus::Complete);
        assert_eq!(plan.segments[1].status, SegmentStatus::Running);
    }
}
