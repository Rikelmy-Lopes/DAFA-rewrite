//! Lifetimes of nested frame targets for network capture.

use std::collections::BTreeMap;

use super::{ManifestCapture, ManifestCaptureGap};

const MAX_TARGETS: usize = 128;

/// Keeps frame observations scoped to targets attached to the current page.
pub struct FrameTargets<T>(BTreeMap<String, (String, T)>);

impl<T> Default for FrameTargets<T> {
    fn default() -> Self {
        Self(BTreeMap::new())
    }
}

impl<T> FrameTargets<T> {
    /// Registers a frame target if its parent is still attached.
    pub fn attach(
        &mut self,
        session: &str,
        parent: &str,
        state: T,
        capture: &mut ManifestCapture,
    ) -> bool {
        if session.is_empty()
            || (!parent.is_empty() && !self.0.contains_key(parent))
            || self.0.contains_key(session)
        {
            return false;
        }
        if self.0.len() >= MAX_TARGETS {
            capture.mark_incomplete(ManifestCaptureGap::FrameLimit);
            return false;
        }
        self.0
            .insert(session.to_owned(), (parent.to_owned(), state));
        true
    }

    /// Returns state only for a live frame target.
    pub fn get_mut(&mut self, session: &str) -> Option<&mut T> {
        self.0.get_mut(session).map(|(_, state)| state)
    }

    /// Discards a target and all of its descendants.
    pub fn detach(&mut self, session: &str) {
        if self.0.remove(session).is_none() {
            return;
        }
        let children: Vec<_> = self
            .0
            .iter()
            .filter(|(_, (parent, _))| parent == session)
            .map(|(session, _)| session.clone())
            .collect();
        for child in children {
            self.detach(&child);
        }
    }

    /// Discards targets from the previous page.
    pub fn clear(&mut self) {
        self.0.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detached_frames_cannot_supply_results_or_attach_descendants() {
        let mut capture = ManifestCapture::default();
        let mut targets = FrameTargets::default();
        assert!(targets.attach("player", "", 1, &mut capture));
        assert!(targets.attach("nested", "player", 2, &mut capture));
        assert!(targets.attach("sibling", "", 3, &mut capture));
        assert_eq!(targets.get_mut("nested"), Some(&mut 2));

        targets.detach("player");

        assert_eq!(targets.get_mut("nested"), None);
        assert!(!targets.attach("late", "player", 4, &mut capture));
        assert_eq!(targets.get_mut("sibling"), Some(&mut 3));
    }

    #[test]
    fn new_page_discards_an_old_frame_and_its_pending_requests() {
        let mut capture = ManifestCapture::default();
        let mut targets = FrameTargets::default();
        assert!(targets.attach("old-player", "", vec!["request"], &mut capture));

        targets.clear();
        assert!(targets.attach("new-player", "", Vec::new(), &mut capture));

        assert_eq!(targets.get_mut("old-player"), None);
        assert_eq!(targets.get_mut("new-player"), Some(&mut Vec::new()));
    }
}
