//! Confirmation dialog shown before a captured URL is queued.

use eframe::egui::{self, RichText};

use crate::theme::Theme;
use crate::ui::common::primary_button;

/// Text shown by the download confirmation dialog.
#[derive(Debug, Clone)]
pub struct DownloadLabels {
    /// Window title.
    pub title: String,
    /// URL field label.
    pub url: String,
    /// File-name field label.
    pub file_name: String,
    /// Destination field label.
    pub location: String,
    /// Hint about the final name.
    pub note: String,
    /// Confirm button label.
    pub confirm: String,
    /// Dismiss button label.
    pub cancel: String,
}

/// What the user chose in the dialog.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DownloadDecision {
    /// The dialog is still open.
    None,
    /// The user confirmed the download.
    Confirm,
    /// The user discarded the download.
    Cancel,
}

/// Renders the dialog content and returns the user's decision.
pub fn show(
    ui: &mut egui::Ui,
    url: &str,
    file_name: &str,
    location: &str,
    labels: &DownloadLabels,
    theme: &Theme,
) -> DownloadDecision {
    let mut decision = DownloadDecision::None;
    egui::Frame::new()
        .fill(theme.palette.surface)
        .inner_margin(theme.spacing.lg)
        .show(ui, |ui| {
            field(ui, &labels.url, theme);
            ui.add(
                egui::Label::new(RichText::new(url).monospace().color(theme.palette.text))
                    .truncate(),
            )
            .on_hover_text(url);
            ui.add_space(theme.spacing.sm);

            field(ui, &labels.file_name, theme);
            ui.add(egui::Label::new(RichText::new(file_name).strong()).truncate());
            ui.add_space(theme.spacing.sm);

            field(ui, &labels.location, theme);
            ui.add(egui::Label::new(RichText::new(location).color(theme.palette.muted)).truncate())
                .on_hover_text(location);
            ui.add_space(theme.spacing.sm);

            ui.label(
                RichText::new(&labels.note)
                    .small()
                    .color(theme.palette.muted),
            );
            ui.add_space(theme.spacing.md);

            ui.horizontal(|ui| {
                if ui.button(&labels.cancel).clicked() {
                    decision = DownloadDecision::Cancel;
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.add(primary_button(&labels.confirm)).clicked() {
                        decision = DownloadDecision::Confirm;
                    }
                });
            });
        });

    decision
}

fn field(ui: &mut egui::Ui, label: &str, theme: &Theme) {
    ui.label(RichText::new(label).small().color(theme.palette.muted));
}
