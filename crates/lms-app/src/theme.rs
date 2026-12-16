//! Application chrome derived from the canvas [`Palette`].
//!
//! No colour is hardcoded here: switching the theme swaps one [`Palette`] and
//! every panel, menu, widget and canvas element follows it. Light themes use
//! `Visuals::light()` as the base, dark themes `Visuals::dark()`.

use egui::{
    Color32, CornerRadius, FontFamily, FontId, Stroke, TextStyle, Visuals, style::WidgetVisuals,
};
use lms_canvas::Palette;

/// Blend two opaque colours (`t` = 0 gives `a`, `t` = 1 gives `b`).
pub fn mix(a: Color32, b: Color32, t: f32) -> Color32 {
    let channel = |x: u8, y: u8| (f32::from(x) + (f32::from(y) - f32::from(x)) * t).round() as u8;
    Color32::from_rgb(
        channel(a.r(), b.r()),
        channel(a.g(), b.g()),
        channel(a.b(), b.b()),
    )
}

pub fn install(ctx: &egui::Context, palette: &Palette) {
    ctx.set_theme(if palette.dark {
        egui::ThemePreference::Dark
    } else {
        egui::ThemePreference::Light
    });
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

fn visuals(p: &Palette) -> Visuals {
    let mut visuals = if p.dark {
        Visuals::dark()
    } else {
        Visuals::light()
    };

    visuals.dark_mode = p.dark;
    visuals.override_text_color = None;
    // Panels (top bar, status bar, side panels) share one chrome colour.
    visuals.panel_fill = p.chrome_bg;
    // Menus, popups and dialogs are card surfaces.
    visuals.window_fill = p.card_bg;
    visuals.window_stroke = Stroke::new(1.0, p.card_border);
    visuals.window_corner_radius = CornerRadius::same(10);
    visuals.menu_corner_radius = CornerRadius::same(8);
    // Text fields and the terminal body are "wells": the canvas colour.
    visuals.extreme_bg_color = p.canvas_bg;
    visuals.text_edit_bg_color = Some(p.canvas_bg);
    visuals.faint_bg_color = p.card_header;
    visuals.hyperlink_color = p.accent_strong;
    visuals.warn_fg_color = p.highlight;
    visuals.error_fg_color = p.danger;
    visuals.selection.bg_fill = mix(p.card_bg, p.accent, 0.30);
    visuals.selection.stroke = Stroke::new(1.0, p.accent);

    let mut widgets = visuals.widgets;
    widgets.noninteractive = WidgetVisuals {
        bg_fill: p.card_bg,
        weak_bg_fill: p.card_bg,
        bg_stroke: Stroke::new(1.0, p.card_border),
        corner_radius: CornerRadius::same(7),
        fg_stroke: Stroke::new(1.0, p.text),
        expansion: 0.0,
    };
    widgets.inactive = WidgetVisuals {
        bg_fill: p.card_header,
        weak_bg_fill: p.card_bg,
        bg_stroke: Stroke::new(1.0, p.card_border),
        corner_radius: CornerRadius::same(7),
        fg_stroke: Stroke::new(1.0, p.text),
        expansion: 0.0,
    };
    widgets.hovered = WidgetVisuals {
        bg_fill: mix(p.card_header, p.text, 0.10),
        weak_bg_fill: mix(p.card_bg, p.text, 0.07),
        bg_stroke: Stroke::new(1.0, p.card_border_hover),
        corner_radius: CornerRadius::same(7),
        fg_stroke: Stroke::new(1.0, p.text),
        expansion: 1.0,
    };
    widgets.active = WidgetVisuals {
        bg_fill: mix(p.card_header, p.text, 0.16),
        weak_bg_fill: mix(p.card_bg, p.text, 0.12),
        bg_stroke: Stroke::new(1.0, p.accent),
        corner_radius: CornerRadius::same(7),
        fg_stroke: Stroke::new(1.0, p.text),
        expansion: 1.0,
    };
    widgets.open = widgets.active;
    visuals.widgets = widgets;

    // One restrained shadow for floating menus and dialogs.
    let shadow_alpha = if p.dark { 110 } else { 36 };
    visuals.window_shadow = egui::epaint::Shadow {
        offset: [0, 8],
        blur: 24,
        spread: 0,
        color: Color32::from_rgba_unmultiplied(0, 0, 0, shadow_alpha),
    };
    visuals.popup_shadow = visuals.window_shadow;
    visuals
}
