//! Native DITHER NOIR adapter shared by the canvas and application chrome.

use egui::Color32;
use lms_types::{CanvasNode, NodeType};

/// Physical grayscale level from the LOW design code (g0..g15).
const fn gray(level: u8) -> Color32 {
    Color32::from_gray(level * 17)
}

impl Default for Palette {
    fn default() -> Self {
        let bg = gray(0);
        let panel = gray(2);
        let raised = gray(3);
        let soft = gray(3);
        let fg = gray(15);
        let muted = gray(10);
        let accent = gray(13);
        let selected = gray(4);
        let control_border = gray(8);
        let line = gray(7);
        Self {
            canvas_bg: bg,
            chrome_bg: bg,
            canvas_border: soft,
            grid_dot: soft,
            grid_line: gray(1),
            grid_major: soft,
            line,
            line_soft: soft,
            card_bg: panel,
            card_header: raised,
            card_border: control_border,
            card_border_hover: fg,
            text: fg,
            text_weak: muted,
            text_faint: muted,
            accent,
            accent_strong: accent,
            on_accent: bg,
            selected,
            focus: fg,
            accent_scratch: accent,
            accent_markdown: muted,
            accent_text: muted,
            accent_link: accent,
            accent_group: muted,
            accent_terminal: accent,
            accent_runner: accent,
            success: fg,
            danger: fg,
            group_fill: panel,
            group_stroke: control_border,
            minimap_bg: bg,
            minimap_border: control_border,
            minimap_node: muted,
            minimap_group: selected,
            minimap_viewport: fg,
            // The drag marquee is an overlay, not an opaque card surface.
            marquee_fill: Color32::from_rgba_unmultiplied(fg.r(), fg.g(), fg.b(), 24),
            marquee_stroke: fg,
            highlight: fg,
            scrim: Color32::from_black_alpha(150),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Palette {
    pub canvas_bg: Color32,
    pub chrome_bg: Color32,
    pub canvas_border: Color32,
    pub grid_dot: Color32,
    pub grid_line: Color32,
    pub grid_major: Color32,
    pub line: Color32,
    pub line_soft: Color32,
    pub card_bg: Color32,
    pub card_header: Color32,
    pub card_border: Color32,
    pub card_border_hover: Color32,
    pub text: Color32,
    pub text_weak: Color32,
    pub text_faint: Color32,
    pub accent: Color32,
    pub accent_strong: Color32,
    pub on_accent: Color32,
    pub selected: Color32,
    pub focus: Color32,
    pub accent_scratch: Color32,
    pub accent_markdown: Color32,
    pub accent_text: Color32,
    pub accent_link: Color32,
    pub accent_group: Color32,
    pub accent_terminal: Color32,
    pub accent_runner: Color32,
    pub success: Color32,
    pub danger: Color32,
    pub group_fill: Color32,
    pub group_stroke: Color32,
    pub minimap_bg: Color32,
    pub minimap_border: Color32,
    pub minimap_node: Color32,
    pub minimap_group: Color32,
    pub minimap_viewport: Color32,
    pub marquee_fill: Color32,
    pub marquee_stroke: Color32,
    pub highlight: Color32,
    pub scrim: Color32,
}

impl Palette {
    pub fn accent_for(&self, node: &CanvasNode) -> Color32 {
        if node.is_scratchpad() {
            return self.accent_scratch;
        }
        if node.is_terminal() {
            return self.accent_terminal;
        }
        if node.is_runner() {
            return self.accent_runner;
        }
        match node.node_type {
            NodeType::File => self.accent_markdown,
            NodeType::Link => self.accent_link,
            NodeType::Group => self.accent_group,
            NodeType::Text => self.accent_text,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn luminance(c: Color32) -> f32 {
        assert_eq!(c.r(), c.g());
        assert_eq!(c.r(), c.b());
        assert_eq!(c.a(), 255);
        assert_eq!(c.r() % 17, 0);
        let v = f32::from(c.r()) / 255.0;
        if v <= 0.04045 {
            v / 12.92
        } else {
            ((v + 0.055) / 1.055).powf(2.4)
        }
    }

    fn contrast(a: Color32, b: Color32) -> f32 {
        let (a, b) = (luminance(a), luminance(b));
        (a.max(b) + 0.05) / (a.min(b) + 0.05)
    }

    #[test]
    fn design_roles_keep_text_and_controls_readable() {
        let p = Palette::default();
        assert_eq!(p.canvas_bg, Color32::BLACK);
        assert_eq!(p.text, Color32::WHITE);
        for (fg, bg) in [
            (p.text, p.canvas_bg),
            (p.text, p.card_bg),
            (p.text_weak, p.card_bg),
            (p.text_weak, p.card_header),
            (p.text, p.selected),
            (p.on_accent, p.highlight),
            (p.accent, p.card_bg),
        ] {
            assert!(contrast(fg, bg) >= 4.5, "{fg:?} on {bg:?}");
        }
        for (border, bg) in [
            (p.card_border, p.card_bg),
            (p.card_border, p.card_header),
            (p.focus, p.selected),
            (p.focus, p.canvas_bg),
            (p.line, p.card_bg),
        ] {
            assert!(contrast(border, bg) >= 3.0, "{border:?} on {bg:?}");
        }
    }
}
