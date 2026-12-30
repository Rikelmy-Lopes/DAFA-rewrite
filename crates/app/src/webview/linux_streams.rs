//! WebKitGTK resource observation scoped to the committed top-level document.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use dafa_core::features::file_finder::{is_subtitle_json_mime, CaptureId, ManifestCapture};
use webkit2gtk::gio;
use webkit2gtk::{LoadEvent, URIResponseExt, WebResource, WebResourceExt, WebViewExt};
use wry::{WebView, WebViewExtUnix};

/// Starts capture at navigation commit, including the main resource that started before commit.
pub(super) fn subscribe(view: &WebView, capture: &Rc<RefCell<ManifestCapture>>) {
    let view = view.webview();
    let navigation = Rc::clone(capture);
    let provisional = Rc::new(Cell::new(false));
    let loading = Rc::clone(&provisional);
    view.connect_load_changed(move |view, event| match event {
        LoadEvent::Started => loading.set(true),
        LoadEvent::Committed => {
            loading.set(false);
            navigation.borrow_mut().commit_document();
            let document = navigation.borrow().document();
            if let (Some(resource), Some(document)) = (view.main_resource(), document) {
                watch(&resource, document, &navigation);
            }
        }
        LoadEvent::Finished => loading.set(false),
        _ => {}
    });
    let responses = Rc::clone(capture);
    view.connect_resource_load_started(move |_, resource, _| {
        // During provisional navigation, the active capture still belongs to the previous page.
        if provisional.get() {
            return;
        }
        let document = responses.borrow().document();
        if let Some(document) = document {
            watch(resource, document, &responses);
        }
    });
    capture.borrow_mut().set_available(true);
}

fn watch(resource: &WebResource, document: CaptureId, capture: &Rc<RefCell<ManifestCapture>>) {
    let notify = Rc::clone(capture);
    resource.connect_response_notify(move |resource| observe(resource, document, &notify));
    observe(resource, document, capture);
    let finished = Rc::clone(capture);
    resource.connect_finished(move |resource| read_json_body(resource, document, &finished));
}

fn read_json_body(
    resource: &WebResource,
    document: CaptureId,
    capture: &Rc<RefCell<ManifestCapture>>,
) {
    let Some(response) = resource.response() else {
        return;
    };
    if !(200..300).contains(&response.status_code()) && response.status_code() != 304 {
        return;
    }
    if matches!(response.status_code(), 204 | 205)
        || !response
            .mime_type()
            .is_some_and(|mime| is_subtitle_json_mime(&mime))
    {
        return;
    }
    let Some(url) = response.uri() else {
        return;
    };
    if !capture
        .borrow_mut()
        .begin_json_response(document, response.content_length())
    {
        return;
    }
    let capture = Rc::clone(capture);
    resource.data(None::<&gio::Cancellable>, move |result| {
        let mut capture = capture.borrow_mut();
        match result {
            Ok(data) => capture.observe_json(document, url.as_str(), &data, None),
            Err(_) => capture.omit_json_body(document),
        }
    });
}

fn observe(resource: &WebResource, document: CaptureId, capture: &RefCell<ManifestCapture>) {
    let Some(response) = resource.response() else {
        return;
    };
    if !(200..300).contains(&response.status_code()) && response.status_code() != 304 {
        return;
    }
    if let Some(url) = response.uri() {
        let mime = response.mime_type();
        capture
            .borrow_mut()
            .observe(document, url.as_str(), mime.as_deref().unwrap_or_default());
    }
}
