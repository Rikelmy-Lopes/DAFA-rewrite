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
        ..Default::default()
    };
    eframe::run_native(
        "DAFA",
        options,
        Box::new(move |creation| Ok(Box::new(app::DafaApp::new(creation, bootstrap)))),
    )?;
    Ok(())
}
