//! Bounded native callback slots and scanner wire decoding.

use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};
use std::time::Instant;

use dafa_core::features::file_finder::{DocumentFiles, ScanId, MAX_DOCUMENTS};
use dafa_core::features::settings::model::FileFinderSettings;
use serde::Deserialize;

const COLLECTOR: &str = include_str!("file_scan.js");
const MAX_REPLY_BYTES: usize = 16 * 1024;
const MAX_URLS: usize = 64;

pub(super) struct Document {
    revision: Cell<u64>,
    ready: Cell<bool>,
    evaluating: Cell<bool>,
    evaluations: Rc<Cell<usize>>,
    parent: Option<(Rc<Self>, u64)>,
}

impl Document {
    pub(super) fn new(evaluations: Rc<Cell<usize>>) -> Self {
        Self {
            revision: Cell::new(0),
            ready: Cell::new(false),
            evaluating: Cell::new(false),
            evaluations,
            parent: None,
        }
    }

    pub(super) fn loading(&self) {
        self.revision.set(self.revision.get().wrapping_add(1));
        self.ready.set(false);
    }

    pub(super) fn loaded(&self) {
        self.ready.set(true);
    }

    pub(super) fn attached(&self) -> bool {
        match &self.parent {
            Some((parent, revision)) => parent.is_current(*revision),
            None => true,
        }
    }

    fn is_current(&self, revision: u64) -> bool {
        self.revision.get() == revision && self.attached()
    }

    pub(super) fn begin(self: &Rc<Self>) -> Result<Evaluation, String> {
        let active = self.evaluations.get();
        if !self.ready.get()
            || !self.attached()
            || active >= MAX_DOCUMENTS
            || self.evaluating.replace(true)
        {
            return Err("scanner document is loading or busy".into());
        }
        self.evaluations.set(active + 1);
        Ok(Evaluation(Rc::clone(self)))
    }

    #[cfg(target_os = "windows")]
    pub(super) fn starting(&self) {
        // A same-document or canceled navigation keeps the current frame tree.
        self.ready.set(false);
    }

    #[cfg(target_os = "windows")]
    pub(super) fn child(self: &Rc<Self>) -> Self {
        Self {
            parent: Some((Rc::clone(self), self.revision.get())),
            ..Self::new(Rc::clone(&self.evaluations))
        }
    }
}

pub(super) struct Evaluation(Rc<Document>);

impl Drop for Evaluation {
    fn drop(&mut self) {
        self.0.evaluating.set(false);
        self.0.evaluations.set(self.0.evaluations.get() - 1);
    }
}

pub(super) struct ScriptOptions {
    pub(super) images: bool,
    pub(super) files: bool,
    pub(super) videos: bool,
    pub(super) depth: u32,
}

impl From<FileFinderSettings> for ScriptOptions {
    fn from(settings: FileFinderSettings) -> Self {
        Self {
            images: settings.images,
            files: settings.files,
            videos: settings.videos,
            depth: settings.depth.get(),
        }
    }
}

impl ScriptOptions {
    pub(super) fn script(&self, depth: u32, collector: &str, walk_frames: bool) -> String {
        format!(
            "({collector})({}, {}, {}, {MAX_DOCUMENTS}, {depth}, {walk_frames})",
            self.images, self.files, self.videos
        )
    }
}

#[cfg(target_os = "windows")]
pub(super) fn initialization_script(binding: &str) -> String {
    // A private lexical binding cannot be discovered by enumerating window properties.
    // If WebView2 skipped initialization, the native evaluation fails to resolve it.
    format!("const {binding} = {COLLECTOR};")
}

#[cfg(target_os = "linux")]
pub(super) fn isolated_script(options: &ScriptOptions) -> String {
    options.script(options.depth, COLLECTOR, true)
}

#[derive(Deserialize)]
struct WireReply {
    urls: Vec<String>,
    partial: bool,
    children: Option<usize>,
}

impl WireReply {
    fn decode(raw: &str, expected_children: Option<usize>) -> Option<DocumentFiles> {
        if raw.len() > MAX_REPLY_BYTES {
            return None;
        }
        let reply: Self = serde_json::from_str(raw).ok()?;
        if reply.urls.len() > MAX_URLS {
            return None;
        }
        Some(DocumentFiles {
            urls: reply.urls,
            partial: reply.partial
                || expected_children.is_some_and(|count| reply.children != Some(count)),
        })
    }
}

type RawReply = Option<(Instant, Option<String>)>;

pub(super) struct ReplySlot {
    document: Rc<Document>,
    revision: u64,
    expected_children: Option<usize>,
    raw: Rc<RefCell<RawReply>>,
}

impl ReplySlot {
    pub(super) fn new(document: &Rc<Document>, expected_children: Option<usize>) -> Self {
        Self {
            document: Rc::clone(document),
            revision: document.revision.get(),
            expected_children,
            raw: Rc::default(),
        }
    }

    pub(super) fn callback(&self) -> ReplyCallback {
        ReplyCallback(Rc::downgrade(&self.raw))
    }

    pub(super) fn is_current(&self) -> bool {
        self.document.is_current(self.revision)
    }

    pub(super) fn take(&self) -> Option<(Instant, Option<DocumentFiles>)> {
        let (received, raw) = self.raw.borrow_mut().take()?;
        let files = raw.and_then(|raw| WireReply::decode(&raw, self.expected_children));
        Some((received, files))
    }
}

pub(super) struct ReplyCallback(Weak<RefCell<RawReply>>);

impl ReplyCallback {
    pub(super) fn send(self, raw: Option<String>) {
        if let Some(slot) = self.0.upgrade() {
            *slot.borrow_mut() = Some((
                Instant::now(),
                raw.filter(|raw| raw.len() <= MAX_REPLY_BYTES),
            ));
        }
    }

    #[cfg(target_os = "windows")]
    pub(super) fn send_webview2(self, json: &str) {
        let raw = if json.len() <= MAX_REPLY_BYTES {
            serde_json::from_str::<String>(json).ok()
        } else {
            None
        };
        self.send(raw);
    }
}

pub(super) struct ScanReplies {
    pub(super) id: ScanId,
    pub(super) accepted: Instant,
    pub(super) slots: Vec<ReplySlot>,
}

#[cfg(test)]
mod tests {
    use super::COLLECTOR;

    #[test]
    fn collector_matches_video_and_downloadable_extensions() {
        let file_extensions = pattern_extensions("const filePattern = /\\.(?:");
        let video_extensions = pattern_extensions("const videoPattern = /\\.(?:");

        for extension in ["exe", "zip", "iso"] {
            assert!(
                file_extensions.contains(&extension),
                "missing file extension {extension}"
            );
        }
        for extension in ["mp4", "mkv", "webm", "mov", "avi", "wmv", "flv"] {
            assert!(
                video_extensions.contains(&extension),
                "missing video extension {extension}"
            );
        }
        assert!(!file_extensions.contains(&"mp4"));
        assert!(!file_extensions.contains(&"mkv"));
        assert!(!video_extensions.contains(&"zip"));
        assert!(!file_extensions.contains(&"html"));
    }

    fn pattern_extensions(prefix: &str) -> Vec<&'static str> {
        COLLECTOR
            .split_once(prefix)
            .and_then(|(_, rest)| rest.split_once(")$/i;"))
            .map(|(extensions, _)| extensions.split('|').collect())
            .expect("collector file pattern")
    }
}
