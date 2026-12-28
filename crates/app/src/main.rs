//! Desktop entry point and composition root for the DAFA front end.

mod app;
mod compose;
mod format;
mod open;
mod theme;
mod ui;
mod viewmodel;
mod webview;

use std::error::Error;

use dafa_core::logging::format_error_chain;
#[cfg(target_os = "linux")]
use winit::platform::x11::EventLoopBuilderExtX11;

fn main() {
    if let Err(error) = run() {
        eprintln!(
            "DAFA failed to start: {}",
            format_error_chain(error.as_ref())
        );
        std::process::exit(1);
    }
}

fn run() -> Result<(), Box<dyn Error>> {
    let bootstrap = compose::bootstrap()?;
    let title = bootstrap
        .catalog
        .translate("app.title")
        .map(str::to_owned)
        .unwrap_or_else(|error| {
            tracing::warn!(%error, "window title key is missing");
            "DAFA".to_owned()
        });
    let options = eframe::NativeOptions {
        viewport: eframe::egui::ViewportBuilder::default()
            .with_title(title)
            .with_inner_size([1280.0, 820.0])
            .with_min_inner_size([900.0, 600.0]),
        #[cfg(target_os = "linux")]
        event_loop_builder: Some(Box::new(|builder| {
            // Wry can attach a child webview only to an X11 window on Linux.
            gtk::gdk::set_allowed_backends("x11");
            if std::env::var_os("DISPLAY").is_some_and(|display| !display.is_empty()) {
                builder.with_x11();
            }
        })),
        ..Default::default()
    };
    eframe::run_native(
        "DAFA",
        options,
        Box::new(move |creation| Ok(Box::new(app::DafaApp::new(creation, bootstrap)))),
    )?;
    Ok(())
}
