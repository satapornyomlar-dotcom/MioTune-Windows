//! MioTune dark visual theme matching original `styles.css`
//! (`#030303` primary, `#080808` sidebar, `#121212` surface, `#1c1c1c` player bar, `#1f1f1f` hover, `#ff0033` accent).

use egui::{Color32, CornerRadius, Stroke, Style, Visuals};

pub const BG_PRIMARY: Color32 = Color32::from_rgb(0x03, 0x03, 0x03);
pub const BG_SIDEBAR: Color32 = Color32::from_rgb(0x08, 0x08, 0x08);
pub const BG_SURFACE: Color32 = Color32::from_rgb(0x12, 0x12, 0x12);
pub const BG_PLAYER: Color32 = Color32::from_rgb(0x1C, 0x1C, 0x1C);
pub const BG_SURFACE_ELEVATED: Color32 = Color32::from_rgb(0x1F, 0x1F, 0x1F);
pub const BG_SURFACE_HOVER: Color32 = Color32::from_rgb(0x29, 0x29, 0x29);
pub const BG_SURFACE_ACTIVE: Color32 = Color32::from_rgba_premultiplied(0x2E, 0x00, 0x09, 0xFF);

pub const ACCENT_RED: Color32 = Color32::from_rgb(0xFF, 0x00, 0x33);
pub const ACCENT_RED_HOVER: Color32 = Color32::from_rgb(0xFF, 0x2B, 0x55);
pub const ACCENT_RED_DIM: Color32 = Color32::from_rgb(0x7A, 0x00, 0x1A);
pub const ACCENT_RED_SOFT: Color32 = Color32::from_rgb(0x2E, 0x08, 0x10);

pub const SPOTIFY_GREEN: Color32 = Color32::from_rgb(0x1D, 0xB9, 0x54);
pub const SPOTIFY_GREEN_BRIGHT: Color32 = Color32::from_rgb(0x1E, 0xD7, 0x60);
pub const SPOTIFY_GREEN_SOFT: Color32 = Color32::from_rgb(0x0D, 0x2B, 0x17);

pub const PODCAST_BLUE: Color32 = Color32::from_rgb(0x7D, 0xD3, 0xFC);
pub const PODCAST_BLUE_SOFT: Color32 = Color32::from_rgb(0x10, 0x29, 0x38);

pub const TEXT_PRIMARY: Color32 = Color32::from_rgb(0xFF, 0xFF, 0xFF);
pub const TEXT_SECONDARY: Color32 = Color32::from_rgb(0xAA, 0xAA, 0xAA);
pub const TEXT_MUTED: Color32 = Color32::from_rgb(0x73, 0x73, 0x73);

pub const BORDER_SUBTLE: Color32 = Color32::from_rgb(0x22, 0x22, 0x22);
pub const BORDER_STRONG: Color32 = Color32::from_rgb(0x36, 0x36, 0x36);
pub const ERROR_BG: Color32 = Color32::from_rgb(0x2B, 0x11, 0x16);
pub const ERROR_TEXT: Color32 = Color32::from_rgb(0xFF, 0x6B, 0x81);
pub const WARN_BG: Color32 = Color32::from_rgb(0x2B, 0x21, 0x0E);
pub const WARN_TEXT: Color32 = Color32::from_rgb(0xF5, 0x9E, 0x0B);

/// Applies MioTune's dark palette and clean YouTube Music-style widget geometry to an `egui::Context`.
pub fn apply_miotune_theme(ctx: &egui::Context) {
    let mut visuals = Visuals::dark();
    visuals.dark_mode = true;
    visuals.panel_fill = BG_PRIMARY;
    visuals.window_fill = BG_SURFACE;
    visuals.faint_bg_color = BG_SURFACE;
    visuals.extreme_bg_color = BG_SURFACE_ELEVATED;
    visuals.override_text_color = Some(TEXT_PRIMARY);
    visuals.hyperlink_color = ACCENT_RED;

    visuals.selection.bg_fill = ACCENT_RED;
    visuals.selection.stroke = Stroke::new(1.0, Color32::WHITE);

    visuals.widgets.noninteractive.bg_fill = BG_SURFACE;
    visuals.widgets.noninteractive.weak_bg_fill = BG_SURFACE;
    visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0, BORDER_SUBTLE);
    visuals.widgets.noninteractive.fg_stroke = Stroke::new(1.0, TEXT_SECONDARY);
    visuals.widgets.noninteractive.corner_radius = CornerRadius::same(8);

    visuals.widgets.inactive.bg_fill = BG_SURFACE_ELEVATED;
    visuals.widgets.inactive.weak_bg_fill = BG_SURFACE;
    visuals.widgets.inactive.bg_stroke = Stroke::new(1.0, BORDER_SUBTLE);
    visuals.widgets.inactive.fg_stroke = Stroke::new(1.0, TEXT_PRIMARY);
    visuals.widgets.inactive.corner_radius = CornerRadius::same(8);

    visuals.widgets.hovered.bg_fill = BG_SURFACE_HOVER;
    visuals.widgets.hovered.weak_bg_fill = BG_SURFACE_HOVER;
    visuals.widgets.hovered.bg_stroke = Stroke::new(1.0, BORDER_STRONG);
    visuals.widgets.hovered.fg_stroke = Stroke::new(1.0, Color32::WHITE);
    visuals.widgets.hovered.corner_radius = CornerRadius::same(8);

    visuals.widgets.active.bg_fill = ACCENT_RED;
    visuals.widgets.active.weak_bg_fill = ACCENT_RED;
    visuals.widgets.active.bg_stroke = Stroke::new(1.0, ACCENT_RED_HOVER);
    visuals.widgets.active.fg_stroke = Stroke::new(1.0, Color32::WHITE);
    visuals.widgets.active.corner_radius = CornerRadius::same(8);

    visuals.slider_trailing_fill = true;

    let mut style = Style {
        visuals,
        ..Style::default()
    };
    style.spacing.item_spacing = egui::vec2(8.0, 6.0);
    style.spacing.button_padding = egui::vec2(12.0, 6.0);
    style.spacing.slider_width = 96.0;
    style.spacing.scroll.bar_width = 6.0;

    ctx.set_theme(egui::Theme::Dark);
    ctx.set_style_of(egui::Theme::Dark, style);
}
