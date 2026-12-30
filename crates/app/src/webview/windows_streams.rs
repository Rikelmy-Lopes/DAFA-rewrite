//! Chromium response observation with frame and loader attribution.

use std::borrow::Cow;
use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::rc::Rc;

use base64::prelude::{Engine as _, BASE64_STANDARD};
use dafa_core::features::file_finder::{
    is_subtitle_json_mime, CaptureId, FrameTargets, ManifestCapture, ManifestCaptureGap,
    MAX_SUBTITLE_JSON_BYTES,
};
use dafa_core::ports::net::HttpOrigin;
use serde::de::IgnoredAny;
use serde::Deserialize;
use serde_json::from_str;
use webview2_com::Microsoft::Web::WebView2::Win32::{
    ICoreWebView2, ICoreWebView2DevToolsProtocolEventReceivedEventArgs2, ICoreWebView2_11,
};
use webview2_com::{
    take_pwstr, CallDevToolsProtocolMethodCompletedHandler,
    DevToolsProtocolEventReceivedEventHandler,
};
use windows_core::{Interface, Result, HSTRING, PWSTR};
use wry::{WebView, WebViewExtWindows};

const MAX_FRAMES: usize = 128;
const MAX_REQUESTS: usize = 1024;
const MAX_PENDING_JSON: usize = 32;
const MAX_EVENT_BYTES: usize = 128 * 1024;
// shortcut: Early iframe requests can precede Network.enable; coordinate a
// pause/resume handshake if startup requests need guaranteed coverage.
const AUTO_ATTACH: &str = r#"{"autoAttach":true,"waitForDebuggerOnStart":false,"flatten":true,"filter":[{"type":"iframe"}]}"#;

type Capture = Rc<RefCell<ManifestCapture>>;
type Targets = Rc<RefCell<Attributions>>;

#[derive(Default)]
struct Attributions {
    main: Attribution,
    children: FrameTargets<ChildTarget>,
    follows_frames: bool,
}

struct ChildTarget {
    root: String,
    attribution: Attribution,
}

#[derive(Default)]
struct Attribution {
    frames: BTreeMap<String, Frame>,
    requests: BTreeMap<String, RequestOrigin>,
    json_responses: BTreeMap<String, JsonResponse>,
    document: Option<CaptureId>,
}

struct JsonResponse {
    document: CaptureId,
    url: String,
    origin: Option<HttpOrigin>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct JsonBody<'a> {
    #[serde(borrow)]
    body: Cow<'a, str>,
    base64_encoded: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Frame {
    id: String,
    parent_id: Option<String>,
    loader_id: String,
    security_origin: Option<String>,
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
struct AttachedTarget {
    session_id: String,
    target_info: TargetInfo,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TargetInfo {
    target_id: String,
    #[serde(rename = "type")]
    kind: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DetachedTarget<'a> {
    session_id: &'a str,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct FrameTreeReply {
    frame_tree: FrameTree,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct FrameTree {
    frame: Frame,
    #[serde(default)]
    child_frames: Vec<FrameTree>,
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
    #[serde(borrow)]
    request: Request<'a>,
}

#[derive(Deserialize)]
struct Request<'a> {
    #[serde(borrow)]
    headers: RequestHeaders<'a>,
}

#[derive(Deserialize)]
struct RequestHeaders<'a> {
    #[serde(borrow, rename = "Origin", alias = "origin")]
    origin: Option<Cow<'a, str>>,
}

enum RequestOrigin {
    Missing,
    Present(Option<HttpOrigin>),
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
    let targets = Rc::new(RefCell::new(Attributions::default()));
    subscribe_navigation(&view, &targets, capture)?;
    subscribe_requests(&view, &targets, capture)?;
    subscribe_responses(&view, &targets, capture)?;
    if let Err(error) = subscribe_targets(&view, &targets, capture) {
        tracing::debug!(%error, "webview iframe observation is unavailable");
    }
    enable_events(&view, capture)
}

fn subscribe_navigation(view: &ICoreWebView2, targets: &Targets, capture: &Capture) -> Result<()> {
    let navigated = Rc::clone(targets);
    on_event(
        view,
        "Page.frameNavigated",
        capture,
        false,
        move |_, session, json, capture| {
            if let Ok(event) = from_str::<FrameNavigated>(json) {
                navigated
                    .borrow_mut()
                    .navigate(session, event.frame, capture);
            }
        },
    )?;
    let detached = Rc::clone(targets);
    on_event(
        view,
        "Page.frameDetached",
        capture,
        false,
        move |_, session, json, capture| {
            if let Ok(event) = from_str::<FrameDetached<'_>>(json) {
                let mut targets = detached.borrow_mut();
                if let Some(attribution) = targets.get_mut(session) {
                    attribution.remove_frame(event.frame_id);
                }
                if event.reason == Some("swap") && !targets.follows_frames {
                    capture.mark_incomplete(ManifestCaptureGap::FrameSwap);
                }
            }
        },
    )
}

fn subscribe_targets(view: &ICoreWebView2, targets: &Targets, capture: &Capture) -> Result<()> {
    view.cast::<ICoreWebView2_11>()?;
    let attached = Rc::clone(targets);
    let child_capture = Rc::clone(capture);
    on_event(
        view,
        "Target.attachedToTarget",
        capture,
        false,
        move |view, parent, json, capture| {
            let Ok(event) = from_str::<AttachedTarget>(json) else {
                return;
            };
            if event.target_info.kind != "iframe" {
                return;
            }
            let session = event.session_id;
            let registered = attached.borrow_mut().children.attach(
                &session,
                parent,
                ChildTarget {
                    root: event.target_info.target_id,
                    attribution: Attribution::default(),
                },
                capture,
            );
            if !registered {
                return;
            }
            if let Err(error) = enable_child(view, &session, &attached, &child_capture) {
                tracing::debug!(%error, "webview iframe observation could not start");
                capture.mark_incomplete(ManifestCaptureGap::FrameSwap);
            }
        },
    )?;
    let detached = Rc::clone(targets);
    on_event(
        view,
        "Target.detachedFromTarget",
        capture,
        false,
        move |_, _, json, _| {
            if let Ok(event) = from_str::<DetachedTarget<'_>>(json) {
                detached.borrow_mut().children.detach(event.session_id);
            }
        },
    )?;
    let targets = Rc::clone(targets);
    let handler = CallDevToolsProtocolMethodCompletedHandler::create(Box::new(move |status, _| {
        match status {
            Ok(()) => targets.borrow_mut().follows_frames = true,
            Err(error) => tracing::debug!(%error, "webview iframe auto-attach is unavailable"),
        }
        Ok(())
    }));
    // SAFETY: The UI-thread webview retains its completion handler.
    unsafe {
        view.CallDevToolsProtocolMethod(
            &HSTRING::from("Target.setAutoAttach"),
            &HSTRING::from(AUTO_ATTACH),
            &handler,
        )
    }
}

/// Subscribes an iframe session to events and fetches its initial frame tree.
fn enable_child(
    view: &ICoreWebView2,
    session: &str,
    targets: &Targets,
    capture: &Capture,
) -> Result<()> {
    let view = view.cast::<ICoreWebView2_11>()?;
    let network = network_params();
    for (method, params) in [
        ("Page.enable", "{}"),
        ("Network.enable", network.as_str()),
        ("Target.setAutoAttach", AUTO_ATTACH),
    ] {
        let capture = Rc::clone(capture);
        let targets = Rc::clone(targets);
        let child = session.to_owned();
        call_child(&view, session, method, params, move |status, _| {
            if let Err(error) = status {
                tracing::debug!(%error, method, "webview iframe observation is incomplete");
                if targets.borrow_mut().children.get_mut(&child).is_some() {
                    capture
                        .borrow_mut()
                        .mark_incomplete(ManifestCaptureGap::FrameSwap);
                }
            }
            Ok(())
        })?;
    }
    let targets = Rc::clone(targets);
    let child = session.to_owned();
    call_child(
        &view,
        session,
        "Page.getFrameTree",
        "{}",
        move |status, json| {
            if status.is_ok() && json.len() <= MAX_EVENT_BYTES {
                if let Ok(reply) = from_str::<FrameTreeReply>(&json) {
                    if let Some(child) = targets.borrow_mut().children.get_mut(&child) {
                        if reply.frame_tree.frame.id == child.root {
                            child.attribution.seed(reply.frame_tree);
                        }
                    }
                }
            }
            Ok(())
        },
    )
}

fn call_child(
    view: &ICoreWebView2_11,
    session: &str,
    method: &str,
    params: &str,
    completed: impl Fn(windows_core::Result<()>, String) -> Result<()> + 'static,
) -> Result<()> {
    let handler = CallDevToolsProtocolMethodCompletedHandler::create(Box::new(completed));
    // SAFETY: The UI-thread webview retains its completion handler.
    unsafe {
        view.CallDevToolsProtocolMethodForSession(
            &HSTRING::from(session),
            &HSTRING::from(method),
            &HSTRING::from(params),
            &handler,
        )
    }
}

impl Attributions {
    fn get_mut(&mut self, session: &str) -> Option<&mut Attribution> {
        if session.is_empty() {
            return Some(&mut self.main);
        }
        self.children
            .get_mut(session)
            .map(|child| &mut child.attribution)
    }

    /// Routes navigation to its session's frame tree; only top-level commits reset capture.
    fn navigate(&mut self, session: &str, mut frame: Frame, capture: &mut ManifestCapture) {
        if session.is_empty() && frame.parent_id.is_none() {
            self.children.clear();
            capture.commit_document();
        } else if let Some(child) = self.children.get_mut(session) {
            if frame.id == child.root {
                // Chromium may report a parent in another session. This frame is the local root.
                frame.parent_id = None;
            } else if frame.parent_id.is_none() {
                return;
            }
        }
        if let Some(attribution) = self.get_mut(session) {
            attribution.navigate(frame, capture);
        }
    }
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
        }
        if self.frames.len() >= MAX_FRAMES {
            capture.mark_incomplete(ManifestCaptureGap::FrameLimit);
            return;
        }
        self.frames.insert(frame.id.clone(), frame);
    }

    /// Fills gaps from a snapshot without replacing frames already seen in navigation events.
    fn seed(&mut self, tree: FrameTree) {
        if self.frames.len() >= MAX_FRAMES {
            return;
        }
        let id = tree.frame.id.clone();
        let loader = tree.frame.loader_id.clone();
        let frame = self.frames.entry(id).or_insert(tree.frame);
        if frame.loader_id == loader {
            for child in tree.child_frames {
                self.seed(child);
            }
        }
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
            self.json_responses.clear();
        }
    }

    /// Records responses from the frame's current loader so late responses cannot cross navigations.
    fn response(&mut self, event: ResponseReceived<'_>, capture: &mut ManifestCapture) {
        self.update_document(capture);
        let Some(document) = capture.document() else {
            return;
        };
        let Some(request_origin) = self.requests.remove(event.request_id) else {
            return;
        };
        let response = event.response;
        if !(200..300).contains(&response.status) && response.status != 304 {
            return;
        }
        let frame = event.frame_id.and_then(|frame| self.frames.get(frame));
        if let Some(frame) =
            frame.filter(|frame| !event.loader_id.is_empty() && frame.loader_id == event.loader_id)
        {
            let origin = match request_origin {
                RequestOrigin::Present(origin) => origin,
                // Same-origin manifest requests can omit Origin, while CDN media needs it.
                RequestOrigin::Missing if event.resource_type != "Document" => {
                    frame.security_origin.as_deref().and_then(HttpOrigin::parse)
                }
                RequestOrigin::Missing => None,
            };
            capture.observe_with_origin(
                document,
                &response.url,
                response.mime_type,
                origin.clone(),
            );
            if matches!(event.resource_type, "Fetch" | "XHR")
                && !matches!(response.status, 204 | 205)
                && is_subtitle_json_mime(response.mime_type)
            {
                if self.json_responses.len() < MAX_PENDING_JSON {
                    self.json_responses.insert(
                        event.request_id.to_owned(),
                        JsonResponse {
                            document,
                            url: response.url.into_owned(),
                            origin,
                        },
                    );
                } else {
                    capture.omit_json_body(document);
                }
            }
        } else if (frame.is_none() || event.loader_id.is_empty())
            && event.resource_type != "Document"
        {
            capture.omit_response(&response.url, response.mime_type);
        }
    }
}

fn subscribe_requests(view: &ICoreWebView2, targets: &Targets, capture: &Capture) -> Result<()> {
    let starting = Rc::clone(targets);
    on_event(
        view,
        "Network.requestWillBeSent",
        capture,
        true,
        move |_, session, json, capture| {
            if let Ok(event) = from_str::<RequestStarted<'_>>(json) {
                let mut targets = starting.borrow_mut();
                let Some(starting) = targets.get_mut(session) else {
                    return;
                };
                starting.update_document(capture);
                let origin = event
                    .request
                    .headers
                    .origin
                    .as_deref()
                    .map_or(RequestOrigin::Missing, |raw| {
                        RequestOrigin::Present(HttpOrigin::parse(raw))
                    });
                if event.redirect_response.is_some() {
                    if let RequestOrigin::Present(_) = origin {
                        if let Some(previous) = starting.requests.get_mut(event.request_id) {
                            *previous = origin;
                        }
                    }
                    return;
                }
                if starting.requests.len() < MAX_REQUESTS {
                    starting
                        .requests
                        .insert(event.request_id.to_owned(), origin);
                } else {
                    capture.mark_incomplete(ManifestCaptureGap::RequestLimit);
                }
            }
        },
    )?;
    for event in ["Network.loadingFinished", "Network.loadingFailed"] {
        let finished = Rc::clone(targets);
        let loaded = event == "Network.loadingFinished";
        let body_capture = Rc::clone(capture);
        on_event(
            view,
            event,
            capture,
            true,
            move |view, session, json, capture| {
                let Ok(request) = from_str::<RequestEvent<'_>>(json) else {
                    return;
                };
                let response = finished.borrow_mut().get_mut(session).and_then(|target| {
                    target.requests.remove(request.request_id);
                    target.json_responses.remove(request.request_id)
                });
                let Some(response) = response.filter(|_| loaded) else {
                    return;
                };
                let document = response.document;
                if capture.begin_json_response(document, 0)
                    && read_json_body(view, session, request.request_id, response, &body_capture)
                        .is_err()
                {
                    capture.omit_json_body(document);
                }
            },
        )?;
    }
    Ok(())
}

fn read_json_body(
    view: &ICoreWebView2,
    session: &str,
    request_id: &str,
    response: JsonResponse,
    capture: &Capture,
) -> Result<()> {
    let method = "Network.getResponseBody";
    let params = serde_json::json!({ "requestId": request_id }).to_string();
    let capture = Rc::clone(capture);
    let complete = move |status: Result<()>, reply: String| {
        let mut capture = capture.borrow_mut();
        if capture.accepts(response.document) {
            let body = status.ok().and_then(|()| decode_json_body(&reply));
            if let Some(body) = body {
                capture.observe_json(
                    response.document,
                    &response.url,
                    &body,
                    response.origin.clone(),
                );
            } else {
                capture.omit_json_body(response.document);
            }
        }
        Ok(())
    };
    if !session.is_empty() {
        return call_child(&view.cast()?, session, method, &params, complete);
    }
    let handler = CallDevToolsProtocolMethodCompletedHandler::create(Box::new(complete));
    // SAFETY: The UI-thread webview retains its completion handler.
    unsafe {
        view.CallDevToolsProtocolMethod(&HSTRING::from(method), &HSTRING::from(params), &handler)
    }
}

fn decode_json_body(reply: &str) -> Option<Cow<'_, [u8]>> {
    // A byte in the decoded body can take up to six bytes in the CDP JSON envelope.
    if reply.len() > MAX_SUBTITLE_JSON_BYTES * 6 + 128 {
        return None;
    }
    let body: JsonBody<'_> = from_str(reply).ok()?;
    if body.base64_encoded {
        if body.body.len() > MAX_SUBTITLE_JSON_BYTES.div_ceil(3) * 4 {
            return None;
        }
        return BASE64_STANDARD.decode(&*body.body).ok().map(Cow::Owned);
    }
    Some(match body.body {
        Cow::Borrowed(text) => Cow::Borrowed(text.as_bytes()),
        Cow::Owned(text) => Cow::Owned(text.into_bytes()),
    })
}

fn subscribe_responses(view: &ICoreWebView2, targets: &Targets, capture: &Capture) -> Result<()> {
    let targets = Rc::clone(targets);
    on_event(
        view,
        "Network.responseReceived",
        capture,
        true,
        move |_, session, json, capture| {
            if let Ok(event) = from_str::<ResponseReceived<'_>>(json) {
                if let Some(target) = targets.borrow_mut().get_mut(session) {
                    target.response(event, capture);
                }
            }
        },
    )
}

fn on_event(
    view: &ICoreWebView2,
    event: &str,
    capture: &Capture,
    recording_only: bool,
    read: impl Fn(&ICoreWebView2, &str, &str, &mut ManifestCapture) + 'static,
) -> Result<()> {
    let capture = Rc::clone(capture);
    let handler =
        DevToolsProtocolEventReceivedEventHandler::create(Box::new(move |sender, args| {
            let (Some(view), Some(args)) = (sender, args) else {
                return Ok(());
            };
            if recording_only && capture.borrow().document().is_none() {
                return Ok(());
            }
            let mut json = PWSTR::null();
            let mut session = PWSTR::null();
            if let Ok(args) = args.cast::<ICoreWebView2DevToolsProtocolEventReceivedEventArgs2>() {
                // SAFETY: The callback args are live and return an owned session ID.
                unsafe { args.SessionId(&mut session) }?;
            }
            let session = take_pwstr(session);
            // SAFETY: The callback args are live on the UI thread and return an owned string.
            unsafe { args.ParameterObjectAsJson(&mut json) }?;
            let json = take_pwstr(json);
            let mut capture = capture.borrow_mut();
            if json.len() > MAX_EVENT_BYTES {
                capture.mark_incomplete(ManifestCaptureGap::EventSizeLimit);
            } else {
                read(&view, &session, &json, &mut capture);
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
    let network = network_params();
    let commands = [("Page.enable", "{}"), ("Network.enable", network.as_str())];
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

fn network_params() -> String {
    serde_json::json!({
        "maxTotalBufferSize": MAX_SUBTITLE_JSON_BYTES * MAX_PENDING_JSON,
        "maxResourceBufferSize": MAX_SUBTITLE_JSON_BYTES,
        "maxPostDataSize": 0
    })
    .to_string()
}
