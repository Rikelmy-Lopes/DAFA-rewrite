//! Manual URL entry dialog.

use eframe::egui::{self, RichText};

use crate::theme::Theme;
use crate::ui::common::primary_button;

/// Text shown by the manual URL dialog.
#[derive(Debug, Clone)]
pub struct ManualUrlLabels {
    /// Window title.
    pub title: String,
    /// URL field label.
    pub url: String,
    /// Placeholder text for the URL field.
    pub placeholder: String,
    /// Confirm button label.
    pub ok: String,
    /// Dismiss button label.
    pub cancel: String,
    /// Validation error shown below the URL field.
    pub invalid: String,
}

/// What the user chose in the dialog.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ManualUrlDecision {
    /// The dialog is still open.
    None,
    /// The user submitted the address.
    Ok,
    /// The user dismissed the dialog.
    Cancel,
}

/// Renders the dialog content and returns the user's decision.
pub fn show(
    ui: &mut egui::Ui,
    url: &mut String,
    labels: &ManualUrlLabels,
    theme: &Theme,
    focus: bool,
    invalid: bool,
) -> ManualUrlDecision {
    let mut decision = ManualUrlDecision::None;
    egui::Frame::new()
        .fill(theme.palette.surface)
        .inner_margin(theme.spacing.lg)
        .show(ui, |ui| {
            ui.label(
                RichText::new(&labels.url)
                    .small()
                    .color(theme.palette.muted),
            );
            let response = ui.add(
                egui::TextEdit::singleline(url)
                    .hint_text(&labels.placeholder)
                    .desired_width(f32::INFINITY)
                    .min_size(egui::vec2(480.0, 0.0)),
            );
            if focus {
                response.request_focus();
            }
            if response.lost_focus() && ui.input(|input| input.key_pressed(egui::Key::Enter)) {
                decision = ManualUrlDecision::Ok;
            }
            if invalid {
                ui.label(
                    RichText::new(&labels.invalid)
                        .small()
                        .color(theme.palette.danger),
                );
            }
            ui.add_space(theme.spacing.md);

            ui.horizontal(|ui| {
                if ui.button(&labels.cancel).clicked() {
                    decision = ManualUrlDecision::Cancel;
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.add(primary_button(&labels.ok)).clicked() {
                        decision = ManualUrlDecision::Ok;
                    }
                });
            });
        });

    decision
}
