//! DITHER NOIR styling for native egui widgets and application chrome.

use egui::{
    CornerRadius, CursorIcon, FontId, Margin, Stroke, TextStyle, Visuals, style::WidgetVisuals,
};
use lms_canvas::Palette;

pub fn install(ctx: &egui::Context, palette: &Palette) {
    ctx.set_theme(egui::ThemePreference::Dark);
    ctx.all_styles_mut(|style| {
        style.visuals = visuals(palette);
        style.animation_time = 0.0;
        style.url_in_tooltip = true;
        style.text_styles = [
            (TextStyle::Small, FontId::monospace(11.0)),
            (TextStyle::Body, FontId::monospace(14.0)),
            (TextStyle::Button, FontId::monospace(13.0)),
            (TextStyle::Heading, FontId::monospace(22.0)),
            (TextStyle::Monospace, FontId::monospace(13.0)),
        ]
        .into();
        style.spacing.window_margin = Margin::same(16);
        style.spacing.menu_margin = Margin::same(4);
        style.spacing.item_spacing = egui::vec2(8.0, 4.0);
        style.spacing.button_padding = egui::vec2(8.0, 4.0);
        style.spacing.interact_size = egui::vec2(34.0, 34.0);
        style.spacing.scroll.bar_width = 8.0;
        style.spacing.scroll.floating = false;
    });
}

fn visuals(p: &Palette) -> Visuals {
    let mut visuals = Visuals::dark();
    visuals.weak_text_color = Some(p.text_weak);
    visuals.panel_fill = p.chrome_bg;
    visuals.window_fill = p.card_bg;
    visuals.window_stroke = Stroke::new(1.0, p.card_border);
    visuals.window_corner_radius = CornerRadius::ZERO;
    visuals.menu_corner_radius = CornerRadius::ZERO;
    visuals.window_shadow = egui::epaint::Shadow::NONE;
    visuals.popup_shadow = egui::epaint::Shadow::NONE;
    visuals.extreme_bg_color = p.canvas_bg;
    visuals.text_edit_bg_color = Some(p.card_bg);
    visuals.faint_bg_color = p.card_header;
    visuals.code.bg_color = p.card_header;
    visuals.code.corner_radius = CornerRadius::ZERO;
    visuals.hyperlink_color = p.accent;
    visuals.warn_fg_color = p.highlight;
    visuals.error_fg_color = p.danger;
    // egui uses the same selection style for selectable rows and text ranges.
    visuals.selection.bg_fill = p.selected;
    visuals.selection.stroke = Stroke::new(2.0, p.focus);
    visuals.text_cursor.stroke = Stroke::new(2.0, p.focus);
    visuals.interact_cursor = Some(CursorIcon::PointingHand);

    let widget = |fill, width, border| WidgetVisuals {
        bg_fill: fill,
        weak_bg_fill: fill,
        bg_stroke: Stroke::new(width, border),
        corner_radius: CornerRadius::ZERO,
        fg_stroke: Stroke::new(1.0, p.text),
        expansion: 0.0,
    };
    visuals.widgets.noninteractive = widget(p.card_bg, 1.0, p.line_soft);
    visuals.widgets.inactive = widget(p.card_bg, 1.0, p.card_border);
    visuals.widgets.hovered = widget(p.card_header, 1.0, p.focus);
    visuals.widgets.active = widget(p.selected, 2.0, p.focus);
    visuals.widgets.open = visuals.widgets.active;
    visuals
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_widgets_install_dark_noir_even_from_light_mode() {
        let ctx = egui::Context::default();
        ctx.set_theme(egui::ThemePreference::Light);
        let palette = Palette::default();
        install(&ctx, &palette);
        assert_eq!(ctx.theme(), egui::Theme::Dark);
        let style = ctx.style_of(ctx.theme());
        assert!(style.visuals.dark_mode);
        assert_eq!(style.visuals.panel_fill, palette.canvas_bg);
        assert_eq!(style.visuals.selection.bg_fill, palette.selected);
        assert_eq!(
            style.visuals.widgets.active.bg_stroke,
            Stroke::new(2.0, palette.focus)
        );
        assert_eq!(style.visuals.window_shadow, egui::epaint::Shadow::NONE);
        assert_eq!(
            style.visuals.widgets.hovered.corner_radius,
            CornerRadius::ZERO
        );
        assert_eq!(
            style.text_styles[&TextStyle::Heading],
            FontId::monospace(22.0)
        );
        assert_eq!(style.spacing.interact_size.y, 34.0);
    }
}
