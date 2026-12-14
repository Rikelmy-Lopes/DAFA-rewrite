//! Dialog window geometry.

use eframe::egui;

/// Builds a dialog window centred on the main window and above the webview.
///
/// A native child webview always paints above the egui surface, so a dialog
/// drawn in the main window would be covered by it. A separate native window
/// is composed above the child and needs no webview hiding.
///
/// The dialog uses `WindowLevel::Normal` so it stays above the main window
/// but never above other applications.
pub fn dialog_viewport(
    context: &egui::Context,
    title: &str,
    size: egui::Vec2,
) -> egui::ViewportBuilder {
    let builder = egui::ViewportBuilder::default()
        .with_title(title.to_owned())
        .with_inner_size(size)
        .with_window_level(egui::WindowLevel::Normal);
    let anchor = context.input(|input| {
        input
            .raw
            .viewports
            .get(&egui::ViewportId::ROOT)
            .and_then(|viewport| viewport.outer_rect)
            .or_else(|| input.viewport().outer_rect)
    });
    match anchor {
        Some(parent) => builder.with_position(parent.center() - size * 0.5),
        None => builder,
    }
}
