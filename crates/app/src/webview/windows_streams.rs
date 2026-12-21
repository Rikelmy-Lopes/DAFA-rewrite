//! Chromium response observation with frame and loader attribution.

use std::borrow::Cow;
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;

use dafa_core::features::file_finder::{CaptureId, ManifestCapture, ManifestCaptureGap};
use serde::de::IgnoredAny;
use serde::Deserialize;
use serde_json::from_str;
use webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2;
use webview2_com::{
    take_pwstr, CallDevToolsProtocolMethodCompletedHandler,
    DevToolsProtocolEventReceivedEventHandler,
};
use windows_core::{Result, HSTRING, PWSTR};
use wry::{WebView, WebViewExtWindows};

const MAX_FRAMES: usize = 128;
const MAX_REQUESTS: usize = 1024;
const MAX_EVENT_BYTES: usize = 128 * 1024;

type Capture = Rc<RefCell<ManifestCapture>>;

#[derive(Default)]
struct Attribution {
    frames: BTreeMap<String, Frame>,
    requests: BTreeSet<String>,
    document: Option<CaptureId>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Frame {
    id: String,
    parent_id: Option<String>,
    loader_id: String,
}

#[derive(Deserialize)]
struct FrameNavigated {
    frame: Frame,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct FrameDetached<'a> {
    frame_id: &'a str,
    reason: Option<&'a str>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RequestEvent<'a> {
    request_id: &'a str,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RequestStarted<'a> {
    request_id: &'a str,
    redirect_response: Option<IgnoredAny>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ResponseReceived<'a> {
    request_id: &'a str,
    frame_id: Option<&'a str>,
    loader_id: &'a str,
    #[serde(rename = "type")]
    resource_type: &'a str,
    #[serde(borrow)]
    response: Response<'a>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Response<'a> {
    #[serde(borrow)]
    url: Cow<'a, str>,
    mime_type: &'a str,
    status: u16,
}

pub(super) fn subscribe(view: &WebView, capture: &Capture) -> Result<Rc<Cell<u8>>> {
    // The WebView2 response event has no loader ID. Chromium events identify
    // late responses without guessing which page owns a URL.
    let view = view.webview();
    let attribution = Rc::new(RefCell::new(Attribution::default()));
    subscribe_navigation(&view, &attribution, capture)?;
    subscribe_requests(&view, &attribution, capture)?;
    subscribe_responses(&view, &attribution, capture)?;
    enable_events(&view, capture)
}

fn subscribe_navigation(
    view: &ICoreWebView2,
    attribution: &Rc<RefCell<Attribution>>,
    capture: &Capture,
) -> Result<()> {
    let navigated = Rc::clone(attribution);
    on_event(
        view,
        "Page.frameNavigated",
        capture,
        false,
        move |json, capture| {
            if let Ok(event) = from_str::<FrameNavigated>(json) {
                navigated.borrow_mut().navigate(event.frame, capture);
            }
        },
    )?;
    let detached = Rc::clone(attribution);
    on_event(
        view,
        "Page.frameDetached",
        capture,
        false,
        move |json, capture| {
            if let Ok(event) = from_str::<FrameDetached<'_>>(json) {
                detached.borrow_mut().remove_frame(event.frame_id);
                if event.reason == Some("swap") {
                    capture.mark_incomplete(ManifestCaptureGap::FrameSwap);
                }
            }
        },
    )
}

impl Attribution {
    fn navigate(&mut self, frame: Frame, capture: &mut ManifestCapture) {
        if let Some(parent) = &frame.parent_id {
            if !self.frames.contains_key(parent) {
                return;
            }
            self.remove_frame(&frame.id);
        } else {
            self.frames.clear();
            capture.commit_document();
        }
        if self.frames.len() >= MAX_FRAMES {
            capture.mark_incomplete(ManifestCaptureGap::FrameLimit);
            return;
        }
        self.frames.insert(frame.id.clone(), frame);
    }

    fn remove_frame(&mut self, id: &str) {
        if self.frames.remove(id).is_none() {
            return;
        }
        // Drop descendants when an ancestor navigates or detaches.
        let children: Vec<_> = self
            .frames
            .values()
            .filter(|frame| frame.parent_id.as_deref() == Some(id))
            .map(|frame| frame.id.clone())
            .collect();
        for child in children {
            self.remove_frame(&child);
        }
    }

    fn update_document(&mut self, capture: &ManifestCapture) {
        if self.document != capture.document() {
            self.document = capture.document();
            self.requests.clear();
        }
    }

    fn response(&mut self, event: ResponseReceived<'_>, capture: &mut ManifestCapture) {
        self.update_document(capture);
        let Some(document) = capture.document() else {
            return;
        };
        if !self.requests.remove(event.request_id) {
            return;
        }
        let response = event.response;
        if !(200..300).contains(&response.status) && response.status != 304 {
            return;
        }
        let loader = event.frame_id.and_then(|frame| self.frames.get(frame));
        if !event.loader_id.is_empty()
            && loader.is_some_and(|frame| frame.loader_id == event.loader_id)
        {
            capture.observe(document, &response.url, response.mime_type);
        } else if (loader.is_none() || event.loader_id.is_empty())
            && event.resource_type != "Document"
        {
            capture.omit_response(&response.url, response.mime_type);
        }
    }
}

fn subscribe_requests(
    view: &ICoreWebView2,
    attribution: &Rc<RefCell<Attribution>>,
    capture: &Capture,
) -> Result<()> {
    let starting = Rc::clone(attribution);
    on_event(
        view,
        "Network.requestWillBeSent",
        capture,
        true,
        move |json, capture| {
            if let Ok(event) = from_str::<RequestStarted<'_>>(json) {
                let mut starting = starting.borrow_mut();
                starting.update_document(capture);
                if event.redirect_response.is_some() {
                    return;
                }
                if starting.requests.len() < MAX_REQUESTS {
                    starting.requests.insert(event.request_id.to_owned());
                } else {
                    capture.mark_incomplete(ManifestCaptureGap::RequestLimit);
                }
            }
        },
    )?;
    for event in ["Network.loadingFinished", "Network.loadingFailed"] {
        let finished = Rc::clone(attribution);
        on_event(view, event, capture, true, move |json, _| {
            if let Ok(event) = from_str::<RequestEvent<'_>>(json) {
                finished.borrow_mut().requests.remove(event.request_id);
            }
        })?;
    }
    Ok(())
}

fn subscribe_responses(
    view: &ICoreWebView2,
    attribution: &Rc<RefCell<Attribution>>,
    capture: &Capture,
) -> Result<()> {
    let attribution = Rc::clone(attribution);
    on_event(
        view,
        "Network.responseReceived",
        capture,
        true,
        move |json, capture| {
            if let Ok(event) = from_str::<ResponseReceived<'_>>(json) {
                attribution.borrow_mut().response(event, capture);
            }
        },
    )
}

fn on_event(
    view: &ICoreWebView2,
    event: &str,
    capture: &Capture,
    recording_only: bool,
    read: impl Fn(&str, &mut ManifestCapture) + 'static,
) -> Result<()> {
    let capture = Rc::clone(capture);
    let handler = DevToolsProtocolEventReceivedEventHandler::create(Box::new(move |_, args| {
        let Some(args) = args else {
            return Ok(());
        };
        if recording_only && capture.borrow().document().is_none() {
            return Ok(());
        }
        let mut json = PWSTR::null();
        // SAFETY: The callback args are live on the UI thread and return an owned string.
        unsafe { args.ParameterObjectAsJson(&mut json) }?;
        let json = take_pwstr(json);
        let mut capture = capture.borrow_mut();
        if json.len() > MAX_EVENT_BYTES {
            capture.mark_incomplete(ManifestCaptureGap::EventSizeLimit);
        } else {
            read(&json, &mut capture);
        }
        Ok(())
    }));
    // SAFETY: The receiver belongs to this UI-thread webview and retains the handler.
    unsafe {
        view.GetDevToolsProtocolEventReceiver(&HSTRING::from(event))?
            .add_DevToolsProtocolEventReceived(&handler, &mut 0)
    }
}

fn enable_events(view: &ICoreWebView2, capture: &Capture) -> Result<Rc<Cell<u8>>> {
    let commands = [
        ("Page.enable", "{}"),
        (
            "Network.enable",
            r#"{"maxTotalBufferSize":0,"maxResourceBufferSize":0,"maxPostDataSize":0}"#,
        ),
    ];
    let pending = Rc::new(Cell::new(2u8));
    for (method, params) in commands {
        let pending = Rc::clone(&pending);
        let capture = Rc::clone(capture);
        let handler =
            CallDevToolsProtocolMethodCompletedHandler::create(Box::new(move |status, _| {
                if let Err(error) = status {
                    tracing::warn!(%error, method, "webview stream observation is unavailable");
                    pending.set(0);
                } else if pending.get() > 0 {
                    pending.set(pending.get() - 1);
                    if pending.get() == 0 {
                        capture.borrow_mut().set_available(true);
                    }
                }
                Ok(())
            }));
        // SAFETY: The webview and the retained completion handler belong to the UI thread.
        unsafe {
            view.CallDevToolsProtocolMethod(
                &HSTRING::from(method),
                &HSTRING::from(params),
                &handler,
            )
        }?;
    }
    Ok(pending)
}
