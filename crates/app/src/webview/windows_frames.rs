//! WebView2 exposes iframe messages through each native frame.

use tokio::sync::mpsc::UnboundedSender;
use webview2_com::Microsoft::Web::WebView2::Win32::{
    ICoreWebView2Frame, ICoreWebView2Frame2, ICoreWebView2Frame7,
    ICoreWebView2FrameCreatedEventArgs, ICoreWebView2_4,
};
use webview2_com::{
    take_pwstr, FrameChildFrameCreatedEventHandler, FrameCreatedEventHandler,
    FrameWebMessageReceivedEventHandler,
};
use windows_core::{Interface, Result, PWSTR};
use wry::{WebView, WebViewExtWindows};

use crate::viewmodel::ScanInput;

pub(super) fn subscribe(view: &WebView, input: UnboundedSender<ScanInput>) -> Result<()> {
    let view = view.webview().cast::<ICoreWebView2_4>()?;
    let handler = FrameCreatedEventHandler::create(Box::new(move |_, args| {
        frame_created(args, &input);
        Ok(())
    }));
    // SAFETY: The UI thread owns the view; COM retains the handler for its lifetime.
    unsafe { view.add_FrameCreated(&handler, &mut 0) }
}

fn frame_created(
    args: Option<ICoreWebView2FrameCreatedEventArgs>,
    input: &UnboundedSender<ScanInput>,
) {
    let Some(args) = args else {
        return;
    };
    // SAFETY: The event supplies live frame arguments on the UI thread.
    let result = unsafe { args.Frame() }.and_then(|frame| subscribe_frame(&frame, input));
    if let Err(error) = result {
        tracing::debug!(%error, "webview frame messages could not be subscribed");
    }
}

fn subscribe_frame(frame: &ICoreWebView2Frame, input: &UnboundedSender<ScanInput>) -> Result<()> {
    if let Ok(children) = frame.cast::<ICoreWebView2Frame7>() {
        let child_input = input.clone();
        let handler = FrameChildFrameCreatedEventHandler::create(Box::new(move |_, args| {
            frame_created(args, &child_input);
            Ok(())
        }));
        // SAFETY: COM retains the handler for the frame's lifetime on the UI thread.
        if let Err(error) = unsafe { children.add_FrameCreated(&handler, &mut 0) } {
            tracing::debug!(%error, "webview child frame events could not be subscribed");
        }
    }

    let frame = frame.cast::<ICoreWebView2Frame2>()?;
    let input = input.clone();
    let handler = FrameWebMessageReceivedEventHandler::create(Box::new(move |_, args| {
        if let Some(args) = args {
            let mut raw = PWSTR::null();
            // SAFETY: The out pointer is writable and take_pwstr frees COM's allocation.
            if unsafe { args.TryGetWebMessageAsString(&mut raw) }.is_ok() {
                let _ = input.send(ScanInput::Message(take_pwstr(raw)));
            }
        }
        Ok(())
    }));
    // SAFETY: COM retains the handler for the frame's lifetime on the UI thread.
    unsafe { frame.add_WebMessageReceived(&handler, &mut 0) }
}
