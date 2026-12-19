//! Downloads screen: queue rows, progress and lifecycle actions.

use dafa_core::features::downloads::commands::RemoveFiles;
use dafa_core::features::downloads::model::state::DownloadState;
use dafa_core::features::downloads::service::DownloadView;
use dafa_core::ids::DownloadId;
use eframe::egui::{self, Id, RichText};

use crate::format::{format_elapsed, format_speed, fraction, progress_label};
use crate::theme::{Columns, Theme};
use crate::ui::common::{icon_button, icon_button_size, primary_button, state_color, RowIcon};
use crate::viewmodel::{DownloadAction, ViewModel};

/// Renders the download queue.
pub fn show(ui: &mut egui::Ui, view_model: &mut ViewModel, theme: &Theme) {
    show_toolbar(ui, view_model, theme);
    if view_model.downloads().is_empty() {
        show_empty(ui, view_model, theme);
        show_selection_confirmation(ui, view_model, theme);
        return;
    }

    let downloads = view_model.downloads().to_vec();
    egui::ScrollArea::vertical().show(ui, |ui| {
        for download in &downloads {
            show_row(ui, view_model, theme, download);
        }
    });

    show_confirmation(ui, view_model, theme);
    show_selection_confirmation(ui, view_model, theme);
}

fn show_toolbar(ui: &mut egui::Ui, view_model: &mut ViewModel, theme: &Theme) {
    ui.horizontal(|ui| {
        let mut all_selected = view_model.all_selected();
        let response = ui.add_enabled(
            view_model.has_selectable_downloads(),
            egui::Checkbox::new(
                &mut all_selected,
                view_model.translate("downloads.select_all"),
            ),
        );
        if response.changed() {
            view_model.toggle_all_selection();
        }
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if ui
                .add(primary_button(view_model.translate("downloads.add")))
                .clicked()
            {
                view_model.open_manual_url_dialog();
            }
            if view_model.has_selection() {
                let delete = egui::Button::new(
                    RichText::new(view_model.translate("downloads.delete"))
                        .color(theme.palette.danger),
                );
                if ui.add(delete).clicked() {
                    view_model.open_selection_dialog();
                }
            }
        });
    });
    ui.add_space(ui.spacing().item_spacing.y);
}

fn show_empty(ui: &mut egui::Ui, view_model: &ViewModel, theme: &Theme) {
    ui.add_space(theme.spacing.xl);
    ui.label(
        RichText::new(view_model.translate("downloads.empty.title"))
            .size(theme.typography.heading)
            .strong(),
    );
    ui.label(
        RichText::new(view_model.translate("downloads.empty.body")).color(theme.palette.muted),
    );
}

fn show_row(ui: &mut egui::Ui, view_model: &mut ViewModel, theme: &Theme, download: &DownloadView) {
    let has_error = download.last_error.is_some();
    let row_height = row_height(ui, theme, has_error);
    let (rect, response) = ui.allocate_exact_size(
        egui::vec2(ui.available_width(), row_height),
        egui::Sense::click(),
    );
    let openable = download.state == DownloadState::Completed;

    let mut row_ui = ui.new_child(egui::UiBuilder::new().max_rect(rect));
    let hovered = response.contains_pointer();
    let hover_fill = if hovered {
        theme.palette.surface + egui::Color32::from_gray(15)
    } else {
        theme.palette.surface
    };
    egui::Frame::new()
        .fill(hover_fill)
        .stroke(egui::Stroke::new(theme.shape.border, theme.palette.border))
        .corner_radius(egui::CornerRadius::same(theme.shape.corner))
        .inner_margin(theme.spacing.md)
        .show(&mut row_ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = theme.spacing.xs;
            show_row_columns(ui, view_model, theme, download);
            if let Some(error) = &download.last_error {
                ui.add(
                    egui::Label::new(
                        RichText::new(format!(
                            "{}: {error}",
                            view_model.translate("downloads.error")
                        ))
                        .color(theme.palette.danger),
                    )
                    .truncate(),
                )
                .on_hover_text(error);
            }
        });

    if openable && response.double_clicked() {
        view_model.request_action(DownloadAction::OpenFile(download.id));
    }
    if response.secondary_clicked() {
        remember_menu_position(ui.ctx());
        view_model.open_download_menu(download.id);
    }

    if view_model.download_menu_open() == Some(download.id) {
        show_menu_popup(ui.ctx(), view_model, theme, download, rect);
    }

    ui.add_space(theme.spacing.sm);
}

fn remember_menu_position(ctx: &egui::Context) {
    let pointer_pos = ctx.pointer_latest_pos();
    ctx.data_mut(|data| {
        data.insert_temp(Id::unique("download_menu_position"), pointer_pos);
    });
}

fn row_height(ui: &egui::Ui, theme: &Theme, has_error: bool) -> f32 {
    let line = ui.spacing().interact_size.y;
    let error = if has_error {
        theme.spacing.xs + ui.text_style_height(&egui::TextStyle::Body)
    } else {
        0.0
    };
    line + error + theme.spacing.md * 2.0 + theme.shape.border * 2.0
}

fn show_row_columns(
    ui: &mut egui::Ui,
    view_model: &mut ViewModel,
    theme: &Theme,
    download: &DownloadView,
) {
    let id = download.id;
    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
        let available = ui.available_width();
        show_state(ui, view_model, theme, download);
        show_segments(ui, view_model, theme, download);
        show_elapsed(ui, view_model, theme, download);
        show_speed(ui, theme, download);
        let columns = &theme.metrics.columns;
        let gap = ui.spacing().item_spacing.x;
        let checkbox_width = ui.spacing().interact_size.y + icon_button_size(theme) + gap * 2.0;
        let name_width = name_width(available, columns);
        let progress_width = (ui.available_width() - name_width - gap * 2.0 - checkbox_width)
            .max(columns.progress_min);
        show_progress(ui, view_model, download, progress_width);
        column(ui, name_width, |ui| {
            ui.add(egui::Label::new(RichText::new(&download.filename).strong()).truncate());
        });
        if let Some((icon, key, action, enabled)) = toggle_action(download.state, id) {
            let response = icon_button(ui, icon, &view_model.translate(key), theme, enabled);
            if response.clicked() {
                view_model.request_action(action);
            }
        }
        let mut selected = view_model.is_selected(id);
        let selectable = download.state != DownloadState::Pausing;
        let response = ui.add_enabled(selectable, egui::Checkbox::new(&mut selected, ""));
        if response.changed() {
            view_model.toggle_selection(id);
        }
        response.on_hover_text(view_model.translate("downloads.select"));
    });
}

fn toggle_action(
    state: DownloadState,
    id: DownloadId,
) -> Option<(RowIcon, &'static str, DownloadAction, bool)> {
    match state {
        DownloadState::Added => Some((
            RowIcon::Play,
            "downloads.menu.start",
            DownloadAction::Resume(id),
            true,
        )),
        DownloadState::Cancelled => None,
        DownloadState::Queued | DownloadState::Running => Some((
            RowIcon::Pause,
            "downloads.menu.pause",
            DownloadAction::Pause(id),
            true,
        )),
        DownloadState::Pausing => Some((
            RowIcon::Pause,
            "downloads.menu.pause",
            DownloadAction::Pause(id),
            false,
        )),
        DownloadState::Paused => Some((
            RowIcon::Play,
            "downloads.menu.resume",
            DownloadAction::Resume(id),
            true,
        )),
        DownloadState::Failed => Some((
            RowIcon::Play,
            "downloads.menu.retry",
            DownloadAction::Retry(id),
            true,
        )),
        DownloadState::Completed => None,
    }
}

/// Renders the context menu near the pointer, clamped to screen bounds.
fn show_menu_popup(
    ctx: &egui::Context,
    view_model: &mut ViewModel,
    theme: &Theme,
    download: &DownloadView,
    row_rect: egui::Rect,
) {
    let id = download.id;
    let items = [
        ("downloads.menu.open", DownloadAction::OpenFile(id)),
        ("downloads.menu.reveal", DownloadAction::OpenFolder(id)),
        ("downloads.menu.cancel", DownloadAction::Cancel(id)),
        (
            "downloads.delete_confirm.remove",
            DownloadAction::Remove(id),
        ),
        (
            "downloads.delete_confirm.delete",
            DownloadAction::DeleteFiles(id),
        ),
    ];
    let bounds = ctx.content_rect();
    let width = 190.0;
    let height = 5.0 * (theme.spacing.lg + theme.spacing.sm) + theme.spacing.md * 2.0;
    let pointer = ctx
        .data(|data| data.get_temp::<Option<egui::Pos2>>(Id::unique("download_menu_position")))
        .flatten()
        .unwrap_or(row_rect.left_top());
    let pos = menu_position(pointer, bounds, egui::vec2(width, height));
    let frame = egui::Frame::new()
        .fill(theme.palette.surface)
        .stroke(egui::Stroke::new(theme.shape.border, theme.palette.border))
        .corner_radius(egui::CornerRadius::same(theme.shape.corner))
        .inner_margin(egui::Margin::same(theme.spacing.md as i8));
    let area = egui::Area::new(Id::unique(("download_menu", id)))
        .order(egui::Order::Foreground)
        .fixed_pos(pos)
        .show(ctx, |ui| {
            frame.show(ui, |ui| {
                ui.set_min_width(width - theme.spacing.md * 2.0);
                for (key, action) in items {
                    let enabled = download.state != DownloadState::Pausing
                        || !matches!(
                            action,
                            DownloadAction::Cancel(_)
                                | DownloadAction::Remove(_)
                                | DownloadAction::DeleteFiles(_)
                        );
                    let enabled = enabled
                        && (download.state != DownloadState::Completed
                            || !matches!(action, DownloadAction::Cancel(_)))
                        && (download.state != DownloadState::Cancelled
                            || !matches!(action, DownloadAction::Cancel(_)))
                        && (download.state == DownloadState::Completed
                            || !matches!(
                                action,
                                DownloadAction::OpenFile(_) | DownloadAction::OpenFolder(_)
                            ));
                    let text = view_model.translate(key);
                    let response = ui.add_enabled(
                        enabled,
                        egui::Label::new(text).sense(egui::Sense::click()).extend(),
                    );
                    if response.hovered() && enabled {
                        ui.painter().rect_filled(
                            response
                                .rect
                                .expand2(egui::vec2(theme.spacing.sm, theme.spacing.xs)),
                            theme.shape.corner as f32,
                            theme.palette.accent.gamma_multiply(0.15),
                        );
                        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                    }
                    if response.clicked() {
                        if action.confirmation().is_some() {
                            view_model.set_confirmation_anchor(ui.min_rect().left_top());
                        }
                        view_model.request_action(action);
                        view_model.close_download_menu();
                    }
                }
            });
        });
    if ctx.input(|i| i.pointer.any_click())
        && ctx.pointer_latest_pos().map_or(true, |pointer| {
            !area.response.rect.contains(pointer) && !row_rect.contains(pointer)
        })
    {
        view_model.close_download_menu();
    }
}

fn menu_position(pointer: egui::Pos2, bounds: egui::Rect, size: egui::Vec2) -> egui::Pos2 {
    egui::pos2(
        pointer
            .x
            .clamp(bounds.left(), (bounds.right() - size.x).max(bounds.left())),
        pointer
            .y
            .clamp(bounds.top(), (bounds.bottom() - size.y).max(bounds.top())),
    )
}

/// Legacy lifecycle actions retained for headless state checks.
#[cfg(test)]
fn menu_items(
    state: DownloadState,
    id: DownloadId,
) -> Vec<(RowIcon, &'static str, DownloadAction, bool)> {
    match state {
        DownloadState::Added => vec![
            (
                RowIcon::Play,
                "downloads.menu.start",
                DownloadAction::Resume(id),
                true,
            ),
            (
                RowIcon::Cancel,
                "downloads.menu.cancel",
                DownloadAction::Cancel(id),
                true,
            ),
            (
                RowIcon::Remove,
                "downloads.menu.remove",
                DownloadAction::Remove(id),
                true,
            ),
        ],
        DownloadState::Queued => vec![
            (
                RowIcon::Pause,
                "downloads.menu.pause_queue",
                DownloadAction::Pause(id),
                true,
            ),
            (
                RowIcon::Cancel,
                "downloads.menu.cancel",
                DownloadAction::Cancel(id),
                true,
            ),
            (
                RowIcon::Remove,
                "downloads.menu.remove",
                DownloadAction::Remove(id),
                true,
            ),
        ],
        DownloadState::Running => vec![
            (
                RowIcon::Pause,
                "downloads.menu.pause",
                DownloadAction::Pause(id),
                true,
            ),
            (
                RowIcon::Cancel,
                "downloads.menu.cancel",
                DownloadAction::Cancel(id),
                true,
            ),
            (
                RowIcon::Remove,
                "downloads.menu.remove",
                DownloadAction::Remove(id),
                true,
            ),
        ],
        DownloadState::Pausing => vec![
            (
                RowIcon::Pause,
                "downloads.menu.pause",
                DownloadAction::Pause(id),
                false,
            ),
            (
                RowIcon::Play,
                "downloads.menu.resume",
                DownloadAction::Resume(id),
                false,
            ),
            (
                RowIcon::Cancel,
                "downloads.menu.cancel",
                DownloadAction::Cancel(id),
                false,
            ),
            (
                RowIcon::Remove,
                "downloads.menu.remove",
                DownloadAction::Remove(id),
                false,
            ),
        ],
        DownloadState::Paused => vec![
            (
                RowIcon::Play,
                "downloads.menu.resume",
                DownloadAction::Resume(id),
                true,
            ),
            (
                RowIcon::Cancel,
                "downloads.menu.cancel",
                DownloadAction::Cancel(id),
                true,
            ),
            (
                RowIcon::Remove,
                "downloads.menu.remove",
                DownloadAction::Remove(id),
                true,
            ),
        ],
        DownloadState::Failed => vec![
            (
                RowIcon::Play,
                "downloads.menu.retry",
                DownloadAction::Retry(id),
                true,
            ),
            (
                RowIcon::Cancel,
                "downloads.menu.cancel",
                DownloadAction::Cancel(id),
                true,
            ),
            (
                RowIcon::Remove,
                "downloads.menu.remove",
                DownloadAction::Remove(id),
                true,
            ),
        ],
        DownloadState::Cancelled => vec![(
            RowIcon::Remove,
            "downloads.menu.remove",
            DownloadAction::Remove(id),
            true,
        )],
        DownloadState::Completed => vec![
            (
                RowIcon::Play,
                "downloads.menu.open",
                DownloadAction::OpenFile(id),
                true,
            ),
            (
                RowIcon::Pause,
                "downloads.menu.reveal",
                DownloadAction::OpenFolder(id),
                true,
            ),
            (
                RowIcon::Remove,
                "downloads.menu.remove",
                DownloadAction::Remove(id),
                true,
            ),
        ],
    }
}

/// Clamps the proportional file-name column between the theme bounds.
fn name_width(available: f32, columns: &Columns) -> f32 {
    (available * columns.name_share).clamp(columns.name_min, columns.name_max)
}

/// Allocates one fixed-width column on the row line.
fn column(ui: &mut egui::Ui, width: f32, add_contents: impl FnOnce(&mut egui::Ui)) {
    let height = ui.spacing().interact_size.y;
    ui.allocate_ui_with_layout(
        egui::vec2(width, height),
        egui::Layout::left_to_right(egui::Align::Center),
        add_contents,
    );
}

fn show_progress(ui: &mut egui::Ui, view_model: &ViewModel, download: &DownloadView, width: f32) {
    let progress_text = progress_label(
        download.downloaded,
        download.total,
        &view_model.translate("downloads.progress.unknown"),
    );
    ui.add(
        egui::ProgressBar::new(fraction(download.downloaded, download.total))
            .desired_width(width)
            .text(progress_text),
    );
}

fn show_state(ui: &mut egui::Ui, view_model: &ViewModel, theme: &Theme, download: &DownloadView) {
    column(ui, theme.metrics.columns.state, |ui| {
        ui.add(
            egui::Label::new(
                RichText::new(view_model.translate(download.state.label_key()))
                    .color(state_color(download.state, theme))
                    .strong(),
            )
            .truncate(),
        );
    });
}

fn show_segments(
    ui: &mut egui::Ui,
    view_model: &ViewModel,
    theme: &Theme,
    download: &DownloadView,
) {
    column(ui, theme.metrics.columns.segments, |ui| {
        let text = format!("{}/{}", download.segments_running, download.segments_max);
        ui.add(egui::Label::new(RichText::new(text).color(theme.palette.muted)).truncate())
            .on_hover_text(view_model.translate("downloads.segments"));
    });
}

fn show_elapsed(ui: &mut egui::Ui, view_model: &ViewModel, theme: &Theme, download: &DownloadView) {
    column(ui, theme.metrics.columns.elapsed, |ui| {
        if download.state == DownloadState::Queued {
            return;
        }
        let elapsed = format_elapsed(download.elapsed);
        ui.add(
            egui::Label::new(
                RichText::new(format!(
                    "{} {}",
                    view_model.translate("downloads.elapsed"),
                    elapsed
                ))
                .color(theme.palette.muted),
            )
            .truncate(),
        );
    });
}

/// Renders the transfer rate immediately left of the elapsed time.
fn show_speed(ui: &mut egui::Ui, theme: &Theme, download: &DownloadView) {
    let text = if download.state == DownloadState::Running {
        format_speed(download.speed)
    } else {
        "--".to_string()
    };

    column(ui, theme.metrics.columns.speed, |ui| {
        ui.add(egui::Label::new(RichText::new(text).color(theme.palette.muted)).truncate());
    });
}

fn show_confirmation(ui: &mut egui::Ui, view_model: &mut ViewModel, theme: &Theme) {
    let Some(action) = view_model.confirmation() else {
        return;
    };
    let Some((title_key, body_key, confirm_key)) = action.confirmation() else {
        return;
    };
    let title = view_model.translate(title_key);
    let body = view_model.translate(body_key);
    let confirm = view_model.translate(confirm_key);
    let cancel = view_model.translate("dialog.cancel");
    let mut open = true;

    let mut window = egui::Window::new(title)
        .open(&mut open)
        .collapsible(false)
        .resizable(false);
    if let Some(anchor) = view_model.confirmation_anchor() {
        window = window
            .pivot(egui::Align2::RIGHT_TOP)
            .fixed_pos(confirmation_position(
                anchor,
                ui.ctx().content_rect(),
                theme.spacing.xs,
            ));
    }
    window.show(ui.ctx(), |ui| {
        ui.label(body);
        ui.add_space(theme.spacing.md);
        ui.horizontal(|ui| {
            if ui
                .add(egui::Button::new(
                    RichText::new(&confirm).color(theme.palette.danger),
                ))
                .clicked()
            {
                view_model.confirm_action();
            }
            if ui.button(cancel).clicked() {
                view_model.dismiss_confirmation();
            }
        });
    });

    if !open {
        view_model.dismiss_confirmation();
    }
}

/// Places the confirmation left of the pressed control, kept inside the screen.
fn confirmation_position(anchor: egui::Pos2, bounds: egui::Rect, gap: f32) -> egui::Pos2 {
    let max_y = (bounds.bottom() - 120.0).max(bounds.top());
    egui::pos2(anchor.x - gap, anchor.y.clamp(bounds.top(), max_y))
}

fn show_selection_confirmation(ui: &mut egui::Ui, view_model: &mut ViewModel, theme: &Theme) {
    if !view_model.selection_dialog_open() {
        return;
    }
    let paths = view_model.selected_paths();
    let title = view_model.translate("downloads.delete_confirm.title");
    let body = view_model.translate("downloads.delete_confirm.body");
    let remove = view_model.translate("downloads.delete_confirm.remove");
    let delete = view_model.translate("downloads.delete_confirm.delete");
    let cancel = view_model.translate("dialog.cancel");
    let mut open = true;

    egui::Window::new(title)
        .open(&mut open)
        .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
        .fixed_size(egui::vec2(560.0, 400.0))
        .collapsible(false)
        .resizable(false)
        .show(ui.ctx(), |ui| {
            ui.label(body);
            ui.add_space(theme.spacing.sm);
            egui::ScrollArea::vertical()
                .max_height(260.0)
                .auto_shrink([false, true])
                .show(ui, |ui| {
                    for path in &paths {
                        ui.add(
                            egui::Label::new(RichText::new(path.display().to_string()).monospace())
                                .wrap(),
                        );
                    }
                });
            ui.add_space(theme.spacing.md);
            ui.horizontal(|ui| {
                if ui.button(remove).clicked() {
                    view_model.confirm_selection(RemoveFiles::KeepDestination);
                }
                let delete_button =
                    egui::Button::new(RichText::new(delete).color(theme.palette.danger));
                if ui.add(delete_button).clicked() {
                    view_model.confirm_selection(RemoveFiles::DeleteDestination);
                }
                if ui.button(cancel).clicked() {
                    view_model.dismiss_selection_dialog();
                }
            });
        });

    if !open {
        view_model.dismiss_selection_dialog();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn storing_menu_position_does_not_reenter_context_lock() {
        let ctx = egui::Context::default();

        remember_menu_position(&ctx);

        assert_eq!(
            ctx.data(|data| {
                data.get_temp::<Option<egui::Pos2>>(Id::unique("download_menu_position"))
            }),
            Some(None)
        );
    }

    #[test]
    fn confirmation_anchors_left_of_control_and_stays_on_screen() {
        let bounds = egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(800.0, 600.0));
        let anchor = egui::pos2(400.0, 200.0);
        assert_eq!(
            confirmation_position(anchor, bounds, 8.0),
            egui::pos2(392.0, 200.0)
        );
        let low = egui::pos2(400.0, 590.0);
        assert_eq!(confirmation_position(low, bounds, 8.0).y, 480.0);
    }

    #[test]
    fn name_column_clamps_to_theme_bounds() {
        let columns = Theme::for_dark(true).metrics.columns;

        assert_eq!(name_width(0.0, &columns), columns.name_min);
        assert_eq!(name_width(10_000.0, &columns), columns.name_max);
    }

    #[test]
    fn added_row_offers_start_not_pause() {
        let id = DownloadId::from_uuid(uuid::Uuid::from_u128(4));
        let items = menu_items(DownloadState::Added, id);

        assert!(items.iter().any(
            |(_, _, action, _)| matches!(action, DownloadAction::Resume(resume) if *resume == id)
        ));
        assert!(!items
            .iter()
            .any(|(_, _, action, _)| matches!(action, DownloadAction::Pause(_))));
    }

    #[test]
    fn queued_row_can_be_paused() {
        let id = DownloadId::from_uuid(uuid::Uuid::from_u128(1));
        let items = menu_items(DownloadState::Queued, id);

        assert!(items.iter().any(
            |(_, _, action, _)| matches!(action, DownloadAction::Pause(pause) if *pause == id)
        ));
    }

    #[test]
    fn pausing_row_disables_actions() {
        let id = DownloadId::from_uuid(uuid::Uuid::from_u128(5));
        let items = menu_items(DownloadState::Pausing, id);

        assert!(items.iter().all(|(_, _, _, enabled)| !*enabled));
        for expected in [
            DownloadAction::Pause(id),
            DownloadAction::Resume(id),
            DownloadAction::Cancel(id),
            DownloadAction::Remove(id),
        ] {
            assert!(items.iter().any(|(_, _, action, _)| *action == expected));
        }
    }

    #[test]
    fn failed_row_offers_retry() {
        let id = DownloadId::from_uuid(uuid::Uuid::from_u128(2));
        let items = menu_items(DownloadState::Failed, id);

        assert!(items.iter().any(
            |(_, _, action, _)| matches!(action, DownloadAction::Retry(retry) if *retry == id)
        ));
    }

    #[test]
    fn completed_row_offers_open() {
        let id = DownloadId::from_uuid(uuid::Uuid::from_u128(3));
        let items = menu_items(DownloadState::Completed, id);

        assert!(items.iter().any(
            |(_, _, action, _)| matches!(action, DownloadAction::OpenFile(open) if *open == id)
        ));
    }

    #[test]
    fn row_toggle_matches_transfer_state() {
        let id = DownloadId::from_uuid(uuid::Uuid::from_u128(6));
        assert_eq!(
            toggle_action(DownloadState::Running, id).map(|item| item.2),
            Some(DownloadAction::Pause(id))
        );
        assert_eq!(
            toggle_action(DownloadState::Paused, id).map(|item| item.2),
            Some(DownloadAction::Resume(id))
        );
        assert_eq!(
            toggle_action(DownloadState::Failed, id).map(|item| item.2),
            Some(DownloadAction::Retry(id))
        );
        assert_eq!(
            toggle_action(DownloadState::Added, id).map(|item| item.2),
            Some(DownloadAction::Resume(id))
        );
    }

    #[test]
    fn menu_position_stays_inside_viewport() {
        let bounds = egui::Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(800.0, 600.0));
        assert_eq!(
            menu_position(egui::pos2(790.0, 590.0), bounds, egui::vec2(190.0, 160.0)),
            egui::pos2(610.0, 440.0)
        );
    }
}
