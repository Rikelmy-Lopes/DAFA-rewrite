//! WebView2 frame discovery and document-bound native script callbacks.

use std::cell::RefCell;
use std::rc::{Rc, Weak};
use std::time::Instant;

use dafa_core::features::file_finder::{ScanId, MAX_DOCUMENTS};
use webview2_com::Microsoft::Web::WebView2::Win32::{
    ICoreWebView2Frame, ICoreWebView2Frame2, ICoreWebView2Frame7,
    ICoreWebView2FrameCreatedEventArgs, ICoreWebView2_4,
};
use webview2_com::{
    ExecuteScriptCompletedHandler, FrameChildFrameCreatedEventHandler,
    FrameContentLoadingEventHandler, FrameCreatedEventHandler, FrameDestroyedEventHandler,
    FrameNavigationCompletedEventHandler, FrameNavigationStartingEventHandler,
};
use windows_core::{Interface, Result, HSTRING};
use wry::{WebView, WebViewExtWindows};

use super::file_scan::{Document, Evaluation, ReplySlot, ScanReplies, ScriptOptions};

#[derive(Clone)]
struct Frame {
    id: u64,
    parent: u64,
    depth: u32,
    view: ICoreWebView2Frame2,
    document: Rc<Document>,
}

#[derive(Default)]
struct Registry {
    frames: Vec<Frame>,
    next_id: u64,
}

#[derive(Default)]
pub(super) struct Frames(Rc<RefCell<Registry>>);

impl Frames {
    pub(super) fn subscribe(&self, view: &WebView, document: &Rc<Document>) -> Result<()> {
        let view = view.webview().cast::<ICoreWebView2_4>()?;
        let registry = Rc::downgrade(&self.0);
        let document = Rc::clone(document);
        let handler = FrameCreatedEventHandler::create(Box::new(move |_, args| {
            register(args, &registry, &document, 0, 2);
            Ok(())
        }));
        // SAFETY: COM retains the handler for the webview's lifetime on the UI thread.
        unsafe { view.add_FrameCreated(&handler, &mut 0) }
    }

    /// Starts separate scans for the main document and tracked frames within the requested depth.
    pub(super) fn scan(
        &self,
        view: &WebView,
        document: &Rc<Document>,
        id: ScanId,
        options: ScriptOptions,
        binding: &str,
    ) -> std::result::Result<ScanReplies, String> {
        // Snapshot the bounded registry before calling into COM.
        let frames: Vec<_> = self
            .0
            .borrow()
            .frames
            .iter()
            .filter(|frame| frame.document.attached())
            .cloned()
            .collect();
        let children = |id| frames.iter().filter(|frame| frame.parent == id).count();
        let main = ReplySlot::new(document, (options.depth > 1).then(|| children(0)));
        let handler = completion(&main, document.begin()?);
        let script = HSTRING::from(options.script(options.depth, binding, false));
        // SAFETY: The webview and handler belong to the UI thread; COM retains the handler.
        unsafe { view.webview().ExecuteScript(&script, &handler) }
            .map_err(|error| error.to_string())?;
        let accepted = Instant::now();
        let mut slots = vec![main];
        for frame in frames.iter().filter(|frame| frame.depth <= options.depth) {
            let inspect_children = frame.depth < options.depth;
            let slot = ReplySlot::new(
                &frame.document,
                inspect_children.then(|| children(frame.id)),
            );
            let script = options.script(if inspect_children { 2 } else { 1 }, binding, false);
            if let Err(error) = frame.evaluate(&slot, &script) {
                tracing::debug!(%error, "file scan frame dispatch failed");
                slot.callback().send(None);
            }
            slots.push(slot);
        }
        Ok(ScanReplies {
            id,
            accepted,
            slots,
        })
    }
}

impl Frame {
    fn evaluate(&self, slot: &ReplySlot, script: &str) -> std::result::Result<(), String> {
        let handler = completion(slot, self.document.begin()?);
        // SAFETY: The frame and handler belong to the UI thread; COM retains the handler.
        unsafe { self.view.ExecuteScript(&HSTRING::from(script), &handler) }
            .map_err(|error| error.to_string())
    }
}

/// Holds the evaluation slot until WebView2 finishes the script.
fn completion(
    slot: &ReplySlot,
    evaluation: Evaluation,
) -> webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2ExecuteScriptCompletedHandler {
    let reply = slot.callback();
    ExecuteScriptCompletedHandler::create(Box::new(move |status, json| {
        drop(evaluation);
        match status {
            Ok(()) => reply.send_webview2(&json),
            Err(error) => {
                tracing::debug!(%error, "file scan script failed");
                reply.send(None);
            }
        }
        Ok(())
    }))
}

fn register(
    args: Option<ICoreWebView2FrameCreatedEventArgs>,
    registry: &Weak<RefCell<Registry>>,
    parent_document: &Rc<Document>,
    parent: u64,
    depth: u32,
) {
    let (Some(args), Some(registry)) = (args, registry.upgrade()) else {
        return;
    };
    if !parent_document.attached() {
        return;
    }
    let id = {
        let mut registry = registry.borrow_mut();
        registry.frames.retain(|frame| frame.document.attached());
        if registry.frames.len() >= MAX_DOCUMENTS - 1 {
            return;
        }
        registry.next_id = registry.next_id.wrapping_add(1);
        registry.next_id
    };
    // SAFETY: The event supplies live frame arguments on the UI thread.
    let result = unsafe { args.Frame() }
        .and_then(|view| track(&view, &registry, parent_document, id, parent, depth));
    if let Err(error) = result {
        tracing::debug!(%error, "webview frame could not be tracked");
    }
}

fn track(
    view: &ICoreWebView2Frame,
    registry: &Rc<RefCell<Registry>>,
    parent_document: &Rc<Document>,
    id: u64,
    parent: u64,
    depth: u32,
) -> Result<()> {
    let frame = view.cast::<ICoreWebView2Frame2>()?;
    let document = Rc::new(parent_document.child());
    document.loaded();
    track_lifetime(view, &frame, &document, Rc::downgrade(registry), id)?;
    registry.borrow_mut().frames.push(Frame {
        id,
        parent,
        depth,
        view: frame,
        document: Rc::clone(&document),
    });

    if depth < MAX_DOCUMENTS as u32 {
        if let Ok(children) = view.cast::<ICoreWebView2Frame7>() {
            let registry = Rc::downgrade(registry);
            let handler = FrameChildFrameCreatedEventHandler::create(Box::new(move |_, args| {
                register(args, &registry, &document, id, depth + 1);
                Ok(())
            }));
            // SAFETY: COM retains the handler for the frame's lifetime on the UI thread.
            unsafe { children.add_FrameCreated(&handler, &mut 0) }?;
        }
    }
    Ok(())
}

fn track_lifetime(
    view: &ICoreWebView2Frame,
    frame: &ICoreWebView2Frame2,
    document: &Rc<Document>,
    registry: Weak<RefCell<Registry>>,
    id: u64,
) -> Result<()> {
    let destroyed = Rc::clone(document);
    let on_destroyed = FrameDestroyedEventHandler::create(Box::new(move |_, _| {
        destroyed.loading();
        if let Some(registry) = registry.upgrade() {
            registry.borrow_mut().frames.retain(|frame| frame.id != id);
        }
        Ok(())
    }));
    let starting = Rc::clone(document);
    let on_starting = FrameNavigationStartingEventHandler::create(Box::new(move |_, _| {
        starting.starting();
        Ok(())
    }));
    let loading = Rc::clone(document);
    let on_loading = FrameContentLoadingEventHandler::create(Box::new(move |_, _| {
        loading.loading();
        Ok(())
    }));
    let completed = Rc::clone(document);
    let on_completed = FrameNavigationCompletedEventHandler::create(Box::new(move |_, _| {
        completed.loaded();
        Ok(())
    }));
    // SAFETY: COM retains these handlers for the frame's lifetime on the UI thread.
    unsafe {
        view.add_Destroyed(&on_destroyed, &mut 0)?;
        frame.add_NavigationStarting(&on_starting, &mut 0)?;
        frame.add_ContentLoading(&on_loading, &mut 0)?;
        frame.add_NavigationCompleted(&on_completed, &mut 0)
    }
}
