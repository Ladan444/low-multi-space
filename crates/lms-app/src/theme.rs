//! Industrial dark theme (Obsidian / Linear inspired).

use egui::{
    Color32, CornerRadius, FontFamily, FontId, Stroke, TextStyle, Visuals, style::WidgetVisuals,
};
use lms_canvas::Palette;

pub fn install(ctx: &egui::Context, palette: &Palette) {
    ctx.set_theme(egui::ThemePreference::Dark);
    ctx.all_styles_mut(|style| {
        style.visuals = visuals(palette);
        style.animation_time = 0.12;
        style.url_in_tooltip = true;
        style.text_styles = text_styles();
        style.spacing.item_spacing = egui::vec2(8.0, 6.0);
        style.spacing.button_padding = egui::vec2(10.0, 5.0);
        style.spacing.interact_size = egui::vec2(26.0, 24.0);
        style.spacing.scroll.bar_width = 8.0;
        style.spacing.scroll.floating = false;
    });
}

fn text_styles() -> std::collections::BTreeMap<TextStyle, FontId> {
    [
        (
            TextStyle::Small,
            FontId::new(11.0, FontFamily::Proportional),
        ),
        (TextStyle::Body, FontId::new(14.0, FontFamily::Proportional)),
        (
            TextStyle::Button,
            FontId::new(13.0, FontFamily::Proportional),
        ),
        (
            TextStyle::Heading,
            FontId::new(19.0, FontFamily::Proportional),
        ),
        (
            TextStyle::Monospace,
            FontId::new(13.0, FontFamily::Monospace),
        ),
    ]
    .into()
}

fn visuals(palette: &Palette) -> Visuals {
    let mut visuals = Visuals::dark();

    visuals.dark_mode = true;
    visuals.override_text_color = None;
    visuals.panel_fill = Color32::from_rgb(13, 16, 22);
    visuals.window_fill = Color32::from_rgb(17, 21, 28);
    visuals.window_stroke = Stroke::new(1.0, Color32::from_rgb(38, 46, 60));
    visuals.window_corner_radius = CornerRadius::same(10);
    visuals.menu_corner_radius = CornerRadius::same(8);
    visuals.extreme_bg_color = Color32::from_rgb(9, 12, 17);
    visuals.text_edit_bg_color = Some(Color32::from_rgb(12, 15, 21));
    visuals.faint_bg_color = Color32::from_rgb(20, 25, 34);
    visuals.hyperlink_color = Color32::from_rgb(143, 168, 255);
    visuals.warn_fg_color = Color32::from_rgb(227, 179, 65);
    visuals.error_fg_color = Color32::from_rgb(255, 107, 107);
    visuals.selection.bg_fill = Color32::from_rgba_unmultiplied(124, 140, 255, 72);
    visuals.selection.stroke = Stroke::new(1.0, palette.accent);

    let mut widgets = visuals.widgets;
    widgets.noninteractive = WidgetVisuals {
        bg_fill: Color32::from_rgb(17, 21, 28),
        weak_bg_fill: Color32::from_rgb(17, 21, 28),
        bg_stroke: Stroke::new(1.0, Color32::from_rgb(34, 41, 54)),
        corner_radius: CornerRadius::same(7),
        fg_stroke: Stroke::new(1.0, palette.text),
        expansion: 0.0,
    };
    widgets.inactive = WidgetVisuals {
        bg_fill: Color32::from_rgb(24, 30, 40),
        weak_bg_fill: Color32::from_rgb(21, 26, 35),
        bg_stroke: Stroke::new(1.0, Color32::from_rgb(42, 51, 66)),
        corner_radius: CornerRadius::same(7),
        fg_stroke: Stroke::new(1.0, palette.text),
        expansion: 0.0,
    };
    widgets.hovered = WidgetVisuals {
        bg_fill: Color32::from_rgb(31, 39, 52),
        weak_bg_fill: Color32::from_rgb(28, 35, 46),
        bg_stroke: Stroke::new(1.0, Color32::from_rgb(62, 76, 100)),
        corner_radius: CornerRadius::same(7),
        fg_stroke: Stroke::new(1.0, Color32::WHITE),
        expansion: 1.0,
    };
    widgets.active = WidgetVisuals {
        bg_fill: Color32::from_rgb(38, 48, 64),
        weak_bg_fill: Color32::from_rgb(34, 43, 58),
        bg_stroke: Stroke::new(1.0, palette.accent),
        corner_radius: CornerRadius::same(7),
        fg_stroke: Stroke::new(1.0, Color32::WHITE),
        expansion: 1.0,
    };
    widgets.open = widgets.active;
    visuals.widgets = widgets;

    // Avoid an oversized default shadow on our own panels.
    visuals.window_shadow = egui::epaint::Shadow {
        offset: [0, 8],
        blur: 24,
        spread: 0,
        color: Color32::from_rgba_unmultiplied(0, 0, 0, 110),
    };
    visuals.popup_shadow = visuals.window_shadow;
    visuals
}
