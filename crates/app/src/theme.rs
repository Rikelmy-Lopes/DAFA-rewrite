//! Theme tokens and the only place that defines colours and visual sizes.

use dafa_core::features::settings::model::Theme as CoreTheme;
use eframe::egui::{self, Color32, CornerRadius, FontFamily, FontId, Stroke, TextStyle, Vec2};

/// Named semantic colours shared by both palettes.
#[derive(Debug, Clone, Copy)]
pub struct Palette {
    pub accent: Color32,
    pub success: Color32,
    pub warning: Color32,
    pub danger: Color32,
    pub surface: Color32,
    pub background: Color32,
    pub text: Color32,
    pub muted: Color32,
    pub border: Color32,
}

/// Spacing scale used by every widget.
#[derive(Debug, Clone, Copy)]
pub struct Spacing {
    pub xs: f32,
    pub sm: f32,
    pub md: f32,
    pub lg: f32,
    pub xl: f32,
}

/// Corner radii and border widths.
#[derive(Debug, Clone, Copy)]
pub struct Shape {
    pub corner: u8,
    pub border: f32,
}

/// Font sizes.
#[derive(Debug, Clone, Copy)]
pub struct Typography {
    pub small: f32,
    pub body: f32,
    pub heading: f32,
    pub title: f32,
}

/// Fixed and proportional sizes of the download row columns.
#[derive(Debug, Clone, Copy)]
pub struct Columns {
    /// Share of the row width reserved for the file name.
    pub name_share: f32,
    /// Smallest file-name column width.
    pub name_min: f32,
    /// Largest file-name column width.
    pub name_max: f32,
    /// Smallest progress-bar width.
    pub progress_min: f32,
    /// Width of the elapsed-time column.
    pub elapsed: f32,
    /// Width of the speed column.
    pub speed: f32,
    /// Width of the state column.
    pub state: f32,
    /// Width of the segment activity column.
    pub segments: f32,
}

/// Sizes of the native dialog windows.
#[derive(Debug, Clone, Copy)]
pub struct Dialogs {
    #[allow(dead_code)]
    pub manual_url: Vec2,
    pub download: Vec2,
    /// Initial size of the file finder window.
    pub file_finder: Vec2,
    /// Extra height for video resolution, duration and manifest status.
    pub download_video_extra_height: f32,
    /// Width of the file-extension field.
    pub download_extension_width: f32,
    /// Smallest width of the file-name field.
    pub download_name_min_width: f32,
}

/// Geometry of the custom-painted toolbar glyphs.
#[derive(Debug, Clone, Copy)]
pub struct Glyphs {
    pub reach: f32,
    pub stroke_scale: f32,
    pub chevron_wing_x: f32,
    pub chevron_wing_y: f32,
    pub reload_radius: f32,
    pub reload_head: f32,
    pub reload_angle: f32,
}

/// Layout sizes consumed by screens and dialogs.
#[derive(Debug, Clone, Copy)]
pub struct Metrics {
    pub columns: Columns,
    pub dialogs: Dialogs,
    pub glyphs: Glyphs,
    /// Width of the browser history column.
    pub history_width: f32,
}

/// Resolved theme consumed by screens.
#[derive(Debug, Clone, Copy)]
pub struct Theme {
    pub palette: Palette,
    pub spacing: Spacing,
    pub shape: Shape,
    pub typography: Typography,
    pub metrics: Metrics,
    pub dark: bool,
}

impl Theme {
    /// Builds the light or dark token set.
    #[must_use]
    pub fn for_dark(dark: bool) -> Self {
        let palette = if dark {
            Palette {
                accent: rgb(0x60, 0xA5, 0xFA),
                success: rgb(0x4A, 0xDE, 0x80),
                warning: rgb(0xFB, 0xBF, 0x24),
                danger: rgb(0xF8, 0x71, 0x71),
                surface: rgb(0x1E, 0x1E, 0x22),
                background: rgb(0x14, 0x14, 0x16),
                text: rgb(0xF3, 0xF4, 0xF6),
                muted: rgb(0xA1, 0xA1, 0xAA),
                border: rgb(0x3F, 0x3F, 0x46),
            }
        } else {
            Palette {
                accent: rgb(0x25, 0x63, 0xEB),
                success: rgb(0x15, 0x80, 0x3D),
                warning: rgb(0xB4, 0x53, 0x09),
                danger: rgb(0xB9, 0x1C, 0x1C),
                surface: rgb(0xFF, 0xFF, 0xFF),
                background: rgb(0xF5, 0xF6, 0xF8),
                text: rgb(0x11, 0x18, 0x27),
                muted: rgb(0x6B, 0x72, 0x80),
                border: rgb(0xD1, 0xD5, 0xDB),
            }
        };
        let spacing = Spacing {
            xs: 4.0,
            sm: 8.0,
            md: 12.0,
            lg: 20.0,
            xl: 32.0,
        };
        Self {
            palette,
            spacing,
            shape: Shape {
                corner: 8,
                border: 1.0,
            },
            typography: Typography {
                small: 12.0,
                body: 15.0,
                heading: 20.0,
                title: 28.0,
            },
            metrics: Metrics {
                columns: Columns {
                    name_share: 0.22,
                    name_min: 120.0,
                    name_max: 320.0,
                    progress_min: 160.0,
                    elapsed: 120.0,
                    speed: 120.0,
                    state: 90.0,
                    segments: 64.0,
                },
                dialogs: Dialogs {
                    manual_url: Vec2::new(520.0, 220.0),
                    download: Vec2::new(560.0, 400.0),
                    file_finder: Vec2::new(600.0, 480.0),
                    download_video_extra_height: 96.0,
                    download_extension_width: 88.0,
                    download_name_min_width: 160.0,
                },
                glyphs: Glyphs {
                    reach: spacing.sm,
                    stroke_scale: 2.0,
                    chevron_wing_x: 0.5,
                    chevron_wing_y: 0.8,
                    reload_radius: 0.9,
                    reload_head: 0.5,
                    reload_angle: -std::f32::consts::FRAC_PI_4,
                },
                history_width: 280.0,
            },
            dark,
        }
    }
}

/// Applies the configured theme preference and installs the named tokens.
pub fn apply(ctx: &egui::Context, preference: CoreTheme) -> Theme {
    let preferred = match preference {
        CoreTheme::System => egui::ThemePreference::System,
        CoreTheme::Light => egui::ThemePreference::Light,
        CoreTheme::Dark => egui::ThemePreference::Dark,
    };
    ctx.options_mut(|options| options.theme_preference = preferred);
    let dark = ctx.global_style().visuals.dark_mode;
    let theme = Theme::for_dark(dark);
    let mut style = (*ctx.global_style()).clone();
    style.visuals = visuals(theme);
    style.spacing.item_spacing = Vec2::new(theme.spacing.sm, theme.spacing.sm);
    style.spacing.button_padding = Vec2::new(theme.spacing.md, theme.spacing.xs);
    style.spacing.indent = theme.spacing.md;
    style.text_styles.insert(
        TextStyle::Small,
        FontId::new(theme.typography.small, FontFamily::Proportional),
    );
    style.text_styles.insert(
        TextStyle::Body,
        FontId::new(theme.typography.body, FontFamily::Proportional),
    );
    style.text_styles.insert(
        TextStyle::Heading,
        FontId::new(theme.typography.heading, FontFamily::Proportional),
    );
    style.text_styles.insert(
        TextStyle::Monospace,
        FontId::new(theme.typography.small, FontFamily::Monospace),
    );
    ctx.set_global_style(style);
    theme
}

fn visuals(theme: Theme) -> egui::Visuals {
    let mut visuals = if theme.dark {
        egui::Visuals::dark()
    } else {
        egui::Visuals::light()
    };
    let palette = theme.palette;
    visuals.panel_fill = palette.background;
    visuals.window_fill = palette.surface;
    visuals.faint_bg_color = palette.surface;
    visuals.extreme_bg_color = palette.surface;
    visuals.override_text_color = Some(palette.text);
    visuals.hyperlink_color = palette.accent;
    visuals.selection.bg_fill = palette.accent;
    visuals.selection.stroke = Stroke::new(theme.shape.border, palette.text);
    visuals.window_stroke = Stroke::new(theme.shape.border, palette.border);
    let corner = CornerRadius::same(theme.shape.corner);
    for widget in [
        &mut visuals.widgets.noninteractive,
        &mut visuals.widgets.inactive,
        &mut visuals.widgets.hovered,
        &mut visuals.widgets.active,
        &mut visuals.widgets.open,
    ] {
        widget.corner_radius = corner;
        widget.bg_stroke = Stroke::new(theme.shape.border, palette.border);
    }
    visuals.widgets.noninteractive.bg_fill = palette.surface;
    visuals.widgets.inactive.bg_fill = palette.surface;
    visuals.widgets.hovered.bg_fill = palette.surface;
    visuals.widgets.active.bg_fill = palette.accent;
    visuals.widgets.active.fg_stroke = Stroke::new(theme.shape.border, palette.text);
    visuals.widgets.open.bg_fill = palette.surface;
    visuals
}

fn rgb(red: u8, green: u8, blue: u8) -> Color32 {
    Color32::from_rgb(red, green, blue)
}
