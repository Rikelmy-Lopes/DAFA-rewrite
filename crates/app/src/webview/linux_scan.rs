//! WebKitGTK scan evaluation in a script world inaccessible to page scripts.

use std::rc::Rc;
use std::time::Instant;

use dafa_core::features::file_finder::ScanId;
use javascriptcore::ValueExt;
use webkit2gtk::{gio, WebViewExt};
use wry::{WebView, WebViewExtUnix};

use super::file_scan::{isolated_script, Document, ReplySlot, ScanReplies, ScriptOptions};

pub(super) fn scan(
    view: &WebView,
    document: &Rc<Document>,
    id: ScanId,
    options: ScriptOptions,
) -> Result<ScanReplies, String> {
    let evaluation = document.begin()?;
    let slot = ReplySlot::new(document, None);
    let reply = slot.callback();
    view.webview().evaluate_javascript(
        &isolated_script(&options),
        Some("dafa-file-scan"),
        None,
        gio::Cancellable::NONE,
        move |result| {
            drop(evaluation);
            match result {
                Ok(value) if value.is_string() => reply.send(Some(value.to_str().to_string())),
                Ok(_) => reply.send(None),
                Err(error) => {
                    tracing::debug!(%error, "file scan script failed");
                    reply.send(None);
                }
            }
        },
    );
    Ok(ScanReplies {
        id,
        accepted: Instant::now(),
        slots: vec![slot],
    })
}
