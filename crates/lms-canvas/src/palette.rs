//! Industrial dark palette shared by the canvas and the application chrome.

use egui::Color32;
use lms_types::{CanvasNode, NodeType};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Palette {
    pub canvas_bg: Color32,
    pub canvas_border: Color32,
    pub grid_dot: Color32,
    pub grid_line: Color32,
    pub grid_major: Color32,

    pub card_bg: Color32,
    pub card_header: Color32,
    pub card_border: Color32,
    pub card_border_hover: Color32,
    pub card_shadow: Color32,

    pub text: Color32,
    pub text_weak: Color32,
    pub text_faint: Color32,

    pub accent: Color32,
    pub accent_scratch: Color32,
    pub accent_markdown: Color32,
    pub accent_text: Color32,
    pub accent_link: Color32,
    pub accent_group: Color32,
    pub accent_terminal: Color32,
    pub accent_runner: Color32,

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
}

impl Palette {
    pub fn industrial_dark() -> Self {
        Self {
            canvas_bg: Color32::from_rgb(11, 13, 18),
            canvas_border: Color32::from_rgb(26, 31, 41),
            grid_dot: Color32::from_rgba_unmultiplied(122, 136, 162, 70),
            grid_line: Color32::from_rgba_unmultiplied(122, 136, 162, 34),
            grid_major: Color32::from_rgba_unmultiplied(140, 156, 186, 74),

            card_bg: Color32::from_rgb(20, 25, 34),
            card_header: Color32::from_rgb(27, 33, 44),
            card_border: Color32::from_rgb(38, 46, 60),
            card_border_hover: Color32::from_rgb(58, 70, 92),
            card_shadow: Color32::from_rgba_unmultiplied(0, 0, 0, 90),

            text: Color32::from_rgb(232, 236, 244),
            text_weak: Color32::from_rgb(154, 165, 184),
            text_faint: Color32::from_rgb(104, 115, 134),

            accent: Color32::from_rgb(124, 140, 255),
            accent_scratch: Color32::from_rgb(227, 179, 65),
            accent_markdown: Color32::from_rgb(124, 140, 255),
            accent_text: Color32::from_rgb(143, 163, 200),
            accent_link: Color32::from_rgb(86, 200, 216),
            accent_group: Color32::from_rgb(167, 139, 250),
            accent_terminal: Color32::from_rgb(91, 214, 162),
            accent_runner: Color32::from_rgb(224, 168, 92),

            group_fill: Color32::from_rgba_unmultiplied(124, 140, 255, 16),
            group_stroke: Color32::from_rgba_unmultiplied(124, 140, 255, 72),

            minimap_bg: Color32::from_rgba_unmultiplied(15, 19, 26, 242),
            minimap_border: Color32::from_rgb(42, 51, 66),
            minimap_node: Color32::from_rgb(74, 86, 112),
            minimap_group: Color32::from_rgba_unmultiplied(124, 140, 255, 60),
            minimap_viewport: Color32::from_rgb(124, 140, 255),

            marquee_fill: Color32::from_rgba_unmultiplied(124, 140, 255, 32),
            marquee_stroke: Color32::from_rgb(124, 140, 255),
            highlight: Color32::from_rgb(255, 196, 88),
        }
    }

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

impl Default for Palette {
    fn default() -> Self {
        Self::industrial_dark()
    }
}
