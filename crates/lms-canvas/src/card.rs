//! Card rendering for all three LODs.
//!
//! LOD 0 and LOD 1 are painted directly with `epaint` primitives; LOD 2 hosts
//! real egui widgets (text editors, markdown preview) inside a scaled child
//! `Ui`. The function is deliberately free of document/state mutation: it
//! reports interactions back to [`crate::CanvasState`].

use egui::{
    Align, Align2, Color32, CornerRadius, CursorIcon, FontId, Layout, Rect, ScrollArea, Sense,
    Stroke, StrokeKind, TextEdit, TextStyle, Ui, UiBuilder, Vec2, pos2, vec2,
};
use egui_commonmark::{CommonMarkCache, CommonMarkViewer};
use lms_types::{CanvasNode, NodeType};

use crate::camera::Camera;
use crate::lod::Lod;
use crate::palette::Palette;

const HEADER_WORLD: f32 = 30.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CardMode {
    #[default]
    Preview,
    Edit,
}

/// Per-node UI state that is not part of the `.canvas` document.
#[derive(Debug, Clone)]
pub struct CardRuntime {
    /// Loaded markdown body (file nodes only).
    pub text: String,
    pub mode: CardMode,
    pub loaded: bool,
    pub error: Option<String>,
    /// Edited since the last vault write.
    pub dirty: bool,
}

impl CardRuntime {
    pub fn for_node(node: &CanvasNode) -> Self {
        Self {
            text: node.text.clone().unwrap_or_default(),
            mode: CardMode::Preview,
            loaded: !node.is_markdown(),
            error: None,
            dirty: false,
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct CardOutcome {
    pub clicked: bool,
    pub drag_started: bool,
    pub drag_delta: Vec2,
    pub resize_delta: Vec2,
    pub changed_node_text: bool,
    pub changed_runtime_text: bool,
}

/// Render a single card and report interactions.
#[allow(clippy::too_many_arguments)]
pub fn show_card(
    ui: &mut Ui,
    canvas_rect: Rect,
    camera: &Camera,
    node: &mut CanvasNode,
    runtime: &mut CardRuntime,
    cache: &mut CommonMarkCache,
    palette: &Palette,
    lod: Lod,
    selected: bool,
    highlighted: bool,
) -> CardOutcome {
    let screen = camera.world_to_screen_rect(node.world_rect(), canvas_rect);
    if screen.width() < 1.0 || screen.height() < 1.0 || !screen.intersects(canvas_rect) {
        return CardOutcome::default();
    }

    let zoom = camera.zoom();
    let is_group = node.node_type == NodeType::Group;
    let accent = palette.accent_for(node);
    let radius = CornerRadius::same((6.0 * zoom).clamp(2.0, 14.0) as u8);
    let painter = ui.painter_at(canvas_rect);
    let hovered = ui.rect_contains_pointer(screen);

    let header_height = (HEADER_WORLD * zoom).clamp(18.0, 84.0);
    let header = Rect::from_min_size(screen.min, vec2(screen.width(), header_height));
    let stripe_width = (3.0 * zoom).clamp(2.0, 6.0);

    // Card body background + top header.
    if is_group {
        painter.rect_filled(screen, radius, palette.group_fill);
    } else {
        painter.rect_filled(screen.translate(vec2(0.0, 2.0 * zoom)), radius, palette.card_shadow);
        painter.rect_filled(screen, radius, palette.card_bg);
        painter.rect_filled(
            header,
            CornerRadius {
                nw: radius.nw,
                ne: radius.ne,
                sw: 0,
                se: 0,
            },
            palette.card_header,
        );
    }

    // Accent stripe.
    painter.rect_filled(
        Rect::from_min_size(
            pos2(screen.left() + 1.0, screen.top() + radius.nw as f32 * 0.5),
            vec2(stripe_width, (header_height - radius.nw as f32 * 0.5).max(2.0)),
        ),
        0,
        accent,
    );

    if highlighted {
        painter.rect_stroke(
            screen.expand(3.0),
            radius,
            Stroke::new(3.0, palette.highlight),
            StrokeKind::Outside,
        );
    }

    let border_color = if selected || highlighted {
        palette.accent
    } else if hovered {
        palette.card_border_hover
    } else if is_group {
        palette.group_stroke
    } else {
        palette.card_border
    };
    painter.rect_stroke(
        screen,
        radius,
        Stroke::new(if selected { 2.0 } else { 1.0 }, border_color),
        StrokeKind::Inside,
    );

    // Title (clipped to the header).
    let title_font = FontId::proportional((14.0 * zoom).clamp(7.0, 42.0));
    let title = node.title();
    let title_pos = pos2(
        header.left() + stripe_width + (10.0 * zoom).max(6.0),
        header.center().y,
    );
    painter.with_clip_rect(header).text(
        title_pos,
        Align2::LEFT_CENTER,
        title,
        title_font,
        palette.text,
    );

    let mut outcome = CardOutcome::default();
    let space_down = ui.input(|i| i.key_down(egui::Key::Space));

    // Header drag / selection.
    let header_resp = ui.interact(
        header,
        ui.scope_id().with(("lms-card-header", node.id.as_str())),
        Sense::click_and_drag(),
    );
    if header_resp.hovered() {
        ui.ctx().set_cursor_icon(if header_resp.dragged() {
            CursorIcon::Grabbing
        } else {
            CursorIcon::Grab
        });
    }
    if header_resp.clicked() {
        outcome.clicked = true;
    }
    if !space_down && header_resp.drag_started_by(egui::PointerButton::Primary) {
        outcome.drag_started = true;
    }
    if !space_down && header_resp.dragged_by(egui::PointerButton::Primary) {
        outcome.drag_delta = header_resp.drag_delta();
    }

    // Markdown mode pill.
    if node.is_markdown() && lod == Lod::Two && header.width() > 170.0 {
        let button_width = (92.0 * zoom).clamp(58.0, 150.0);
        let button_rect = Rect::from_min_max(
            pos2(
                header.right() - button_width - 6.0,
                header.top() + 2.0,
            ),
            pos2(header.right() - 6.0, header.bottom() - 2.0),
        );
        if button_rect.width() > 20.0 && button_rect.height() > 12.0 {
            let mut header_ui = ui.new_child(
                UiBuilder::new()
                    .id_salt(("lms-card-mode", node.id.as_str()))
                    .max_rect(button_rect)
                    .layout(Layout::right_to_left(Align::Center)),
            );
            header_ui.set_clip_rect(button_rect.intersect(canvas_rect));
            apply_zoom(&mut header_ui, zoom * 0.82);
            let label = if runtime.mode == CardMode::Preview {
                "Правка"
            } else {
                "Просмотр"
            };
            if header_ui
                .button(label)
                .on_hover_text("Переключить режим карточки")
                .clicked()
            {
                runtime.mode = match runtime.mode {
                    CardMode::Preview => CardMode::Edit,
                    CardMode::Edit => CardMode::Preview,
                };
            }
        }
    }

    // Body.
    let pad = (10.0 * zoom).clamp(3.0, 26.0);
    let body_rect = Rect::from_min_max(
        pos2(screen.left() + pad, header.bottom() + pad * 0.6),
        pos2(screen.right() - pad, screen.bottom() - pad),
    );

    // At LOD 0/1 the body is painted, so a body click/drag selects or moves
    // the card. At LOD 2 the body hosts real widgets and must not be stolen.
    if lod != Lod::Two && body_rect.width() > 4.0 && body_rect.height() > 4.0 {
        let body_resp = ui.interact(
            Rect::from_min_max(pos2(screen.left(), header.bottom()), screen.max),
            ui.scope_id().with(("lms-card-body-hit", node.id.as_str())),
            Sense::click_and_drag(),
        );
        if body_resp.clicked() {
            outcome.clicked = true;
        }
        if !space_down && body_resp.drag_started_by(egui::PointerButton::Primary) {
            outcome.drag_started = true;
        }
        if !space_down && body_resp.dragged_by(egui::PointerButton::Primary) {
            outcome.drag_delta = body_resp.drag_delta();
        }
    }

    if lod == Lod::One {
        if !is_group {
            paint_snippet(&painter, node, runtime, body_rect, zoom, palette);
        }
    } else if lod == Lod::Two && body_rect.width() > 12.0 && body_rect.height() > 12.0 {
        let mut child = ui.new_child(
            UiBuilder::new()
                .id_salt(("lms-card-body", node.id.as_str()))
                .max_rect(body_rect)
                .layout(Layout::top_down(Align::Min)),
        );
        child.set_clip_rect(body_rect.intersect(canvas_rect));
        apply_zoom(&mut child, zoom);
        child.style_mut().visuals.text_edit_bg_color = Some(Color32::TRANSPARENT);
        child.style_mut().visuals.extreme_bg_color = Color32::TRANSPARENT;

        match node.node_type {
            NodeType::Group => {}
            NodeType::Link => {
                if let Some(url) = node.url.clone() {
                    child.hyperlink_to(url.clone(), url);
                }
            }
            NodeType::File => {
                if node.is_markdown() {
                    if let Some(error) = runtime.error.clone() {
                        child.colored_label(palette.accent_scratch, error);
                    } else if !runtime.loaded {
                        child
                            .label("Загрузка заметки…")
                            .on_hover_text("Чтение файла выполняется в Tokio worker");
                    } else {
                        match runtime.mode {
                            CardMode::Preview => {
                                ScrollArea::vertical()
                                    .id_salt(("lms-md-preview", node.id.as_str()))
                                    .auto_shrink([false, false])
                                    .show(&mut child, |ui| {
                                        ui.style_mut().url_in_tooltip = true;
                                        CommonMarkViewer::new().show(ui, cache, &runtime.text);
                                    });
                            }
                            CardMode::Edit => {
                                if text_editor(&mut child, &mut runtime.text, true, body_rect) {
                                    runtime.dirty = true;
                                    outcome.changed_runtime_text = true;
                                }
                            }
                        }
                    }
                } else if runtime.text.is_empty() {
                    child.label("Файл");
                } else {
                    child.label(runtime.text.chars().take(2000).collect::<String>());
                }
            }
            NodeType::Text => {
                let text = node.text.get_or_insert_with(String::new);
                if text_editor(&mut child, text, false, body_rect) {
                    outcome.changed_node_text = true;
                }
            }
        }
    }

    // Resize handle (bottom-right corner).
    if lod != Lod::Zero {
        let handle_size = (14.0 * zoom).clamp(10.0, 22.0);
        let handle = Rect::from_min_size(
            pos2(screen.right() - handle_size, screen.bottom() - handle_size),
            Vec2::splat(handle_size),
        );
        let handle_color = if selected {
            palette.accent
        } else {
            palette.text_faint
        };
        for offset in [4.0_f32, 8.0, 12.0] {
            let offset = offset * zoom;
            if offset < handle.width() - 1.0 {
                painter.line_segment(
                    [
                        pos2(handle.right() - offset, handle.bottom() - 1.0),
                        pos2(handle.right() - 1.0, handle.bottom() - offset),
                    ],
                    Stroke::new(1.0, handle_color),
                );
            }
        }
        let resize_resp = ui.interact(
            handle,
            ui.scope_id().with(("lms-card-resize", node.id.as_str())),
            Sense::drag(),
        );
        if resize_resp.hovered() || resize_resp.dragged() {
            ui.ctx().set_cursor_icon(CursorIcon::ResizeNwSe);
        }
        if !space_down && resize_resp.dragged_by(egui::PointerButton::Primary) {
            outcome.resize_delta = resize_resp.drag_delta();
        }
    }

    outcome
}

fn apply_zoom(ui: &mut Ui, zoom: f32) {
    let zoom = zoom.clamp(0.05, 3.0);
    let style = ui.style_mut();
    for font in style.text_styles.values_mut() {
        font.size = (font.size * zoom).clamp(5.0, 96.0);
    }
    style.spacing.item_spacing *= zoom;
    style.spacing.button_padding *= zoom;
    style.spacing.interact_size *= zoom;
}

fn text_editor(ui: &mut Ui, text: &mut String, monospace: bool, body_rect: Rect) -> bool {
    let width = ui.available_width().max(8.0);
    let height = body_rect.height().max(8.0);
    let mut changed = false;
    ScrollArea::vertical()
        .id_salt(("lms-card-editor", ui.scope_id()))
        .auto_shrink([false, false])
        .max_height(height)
        .show(ui, |ui| {
            let mut edit = TextEdit::multiline(text)
                .frame(egui::Frame::NONE)
                .desired_width(width)
                .desired_rows(3)
                .hint_text("Пиши здесь…");
            if monospace {
                edit = edit.font(TextStyle::Monospace);
            }
            if ui.add(edit).changed() {
                changed = true;
            }
        });
    changed
}

fn paint_snippet(
    painter: &egui::Painter,
    node: &CanvasNode,
    runtime: &CardRuntime,
    body_rect: Rect,
    zoom: f32,
    palette: &Palette,
) {
    let source = match node.node_type {
        NodeType::Text => node.text.as_deref().unwrap_or_default(),
        NodeType::File => runtime.text.as_str(),
        NodeType::Link => node.url.as_deref().unwrap_or_default(),
        NodeType::Group => return,
    };
    let trimmed = source.trim();
    if trimmed.is_empty() || body_rect.width() < 20.0 || body_rect.height() < 12.0 {
        return;
    }
    let snippet: String = trimmed.chars().take(420).collect();
    let font = FontId::proportional((12.0 * zoom).clamp(6.0, 28.0));
    let galley = painter.layout(snippet, font, palette.text_weak, body_rect.width());
    painter
        .with_clip_rect(body_rect)
        .galley(body_rect.min, galley, palette.text_weak);
}
