//! Card rendering for all three LODs.
//!
//! LOD 0 and LOD 1 are painted directly with `epaint` primitives; LOD 2 hosts
//! real egui widgets (text editors, markdown preview) inside a scaled child
//! `Ui`. The function is deliberately free of document/state mutation: it
//! reports interactions back to [`crate::CanvasState`].

use std::sync::Arc;
use std::time::Instant;

use egui::text::LayoutJob;
use egui::{
    Align, Align2, Color32, CursorIcon, FontId, Layout, Rect, RichText, ScrollArea, Sense, Stroke,
    StrokeKind, TextEdit, TextFormat, TextStyle, Ui, UiBuilder, Vec2, pos2, vec2,
};
use egui_commonmark::{CommonMarkCache, CommonMarkScrollOptions, CommonMarkViewer};
use lms_pty::{AgentPreset, TerminalSnapshot};
use lms_types::{CanvasNode, NodeType};

use crate::camera::Camera;
use crate::lod::Lod;
use crate::palette::Palette;

const HEADER_WORLD: f32 = 30.0;
const TERMINAL_FONT_BASE: f32 = 13.0;
const TERMINAL_LINE_HEIGHT: f32 = 1.32;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CardMode {
    #[default]
    Preview,
    Edit,
}

/// Terminal UI state (PTY process lives in the core runtime).
#[derive(Debug, Clone)]
pub struct TerminalView {
    pub snapshot: Option<TerminalSnapshot>,
    pub requested_cols: u16,
    pub requested_rows: u16,
    /// Target grid from the world-size of the card (zoom independent).
    pub target_cols: u16,
    pub target_rows: u16,
    /// Last grid actually sent to the shell with spawn/resize.
    pub grid_sent: Option<(u16, u16)>,
    /// Debounce deadline for `TerminalResize`.
    pub resize_due: Option<Instant>,
    pub spawn_requested: bool,
    pub exited: Option<Option<u32>>,
    pub error: Option<String>,
    pub pid: Option<u32>,
    cache: TerminalRenderCache,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct TerminalCacheKey {
    cols: u16,
    rows: u16,
    font_bits: u32,
    char_width_bits: u32,
}

#[derive(Debug, Clone, Default)]
struct TerminalRowCache {
    hash: u64,
    backgrounds: Vec<(usize, usize, Color32)>,
    galley: Option<Arc<egui::Galley>>,
}

#[derive(Debug, Clone, Default)]
struct TerminalRenderCache {
    key: Option<TerminalCacheKey>,
    rows: Vec<TerminalRowCache>,
}

impl Default for TerminalView {
    fn default() -> Self {
        Self {
            snapshot: None,
            requested_cols: 80,
            requested_rows: 24,
            target_cols: 80,
            target_rows: 24,
            grid_sent: None,
            resize_due: None,
            spawn_requested: false,
            exited: None,
            error: None,
            pid: None,
            cache: TerminalRenderCache::default(),
        }
    }
}

impl TerminalView {
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    pub fn preview_line(&self) -> String {
        self.preview_lines(1).pop().unwrap_or_default()
    }

    /// Last non-empty snapshot lines, oldest first.
    pub fn preview_lines(&self, max: usize) -> Vec<String> {
        self.snapshot
            .as_ref()
            .map(|snapshot| snapshot.last_non_empty_lines(max))
            .unwrap_or_default()
    }
}

/// Headless runner UI state.
#[derive(Debug, Clone)]
pub struct RunnerRuntime {
    pub command: String,
    pub output: String,
    pub running: bool,
    pub exit: Option<i32>,
    pub error: Option<String>,
}

impl Default for RunnerRuntime {
    fn default() -> Self {
        Self {
            command: "echo hello".to_owned(),
            output: String::new(),
            running: false,
            exit: None,
            error: None,
        }
    }
}

/// Workflow status shown on a card.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CardWorkflowState {
    #[default]
    Idle,
    Running,
    Success,
    Error,
}

impl CardWorkflowState {
    pub fn label(self) -> &'static str {
        match self {
            Self::Idle => "Idle",
            Self::Running => "Running",
            Self::Success => "Done",
            Self::Error => "Error",
        }
    }
}

/// Last workflow run of a card (not part of the `.canvas` document).
#[derive(Debug, Clone, Default)]
pub struct WorkflowView {
    pub state: CardWorkflowState,
    pub message: Option<String>,
    pub duration_ms: Option<u64>,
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
    pub terminal: TerminalView,
    pub runner: RunnerRuntime,
    pub workflow: WorkflowView,
}

impl CardRuntime {
    pub fn for_node(node: &CanvasNode) -> Self {
        Self {
            text: node.text.clone().unwrap_or_default(),
            mode: CardMode::Preview,
            loaded: !node.is_markdown(),
            error: None,
            dirty: false,
            terminal: TerminalView::default(),
            runner: RunnerRuntime {
                command: node
                    .lms_command()
                    .filter(|command| !command.trim().is_empty())
                    .map(str::to_owned)
                    .unwrap_or_else(|| "echo hello".to_owned()),
                ..RunnerRuntime::default()
            },
            workflow: WorkflowView::default(),
        }
    }
}

/// One-shot action requested from a card's right-click menu.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CardMenuCommand {
    Rename,
    Duplicate,
    Delete,
    TerminalRestart,
    TerminalClose,
    TerminalCopy,
    TerminalPaste,
    TerminalClear,
    SendToTerminal,
    SendToAgent,
}

#[derive(Debug, Clone, Default)]
pub struct CardOutcome {
    pub clicked: bool,
    pub drag_started: bool,
    pub drag_delta: Vec2,
    pub resize_delta: Vec2,
    pub changed_node_text: bool,
    pub changed_runtime_text: bool,
    pub terminal_clicked: bool,
    pub terminal_restart: bool,
    pub terminal_scroll: i32,
    pub terminal_grid: Option<(u16, u16)>,
    pub runner_run: bool,
    pub runner_stop: bool,
    pub runner_command_changed: bool,
    pub terminal_preset: Option<String>,
    pub send_to_agent: bool,
    pub menu: Option<CardMenuCommand>,
    pub workflow_run: bool,
    pub workflow_stop: bool,
    /// Node snapshot taken *before* the card edited the document, used as the
    /// `before` of a text edit history record.
    pub node_before: Option<CanvasNode>,
    /// Runner command before the edit (the command lives in `extra`).
    pub command_before: Option<String>,
    pub resize_started: bool,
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
    terminal_focused: bool,
    agents: &[AgentPreset],
) -> CardOutcome {
    let screen = camera.world_to_screen_rect(node.world_rect(), canvas_rect);
    if screen.width() < 1.0 || screen.height() < 1.0 || !screen.intersects(canvas_rect) {
        return CardOutcome::default();
    }

    let zoom = camera.zoom();
    let is_group = node.node_type == NodeType::Group;
    let painter = ui.painter_at(canvas_rect);
    let hovered = ui.rect_contains_pointer(screen);

    let header_height = (HEADER_WORLD * zoom).clamp(18.0, 84.0);
    let header = Rect::from_min_size(screen.min, vec2(screen.width(), header_height));
    let header_surface = header.intersect(screen);
    let marker_half = (4.0 * zoom).clamp(2.0, 9.0);
    let marker_center = pos2(screen.left() + (16.0 * zoom).max(9.0), header.center().y);

    // Groups frame a region without covering the cards and links inside it.
    if !is_group {
        painter.rect_filled(screen, 0, palette.card_bg);
    }
    let header_color = if highlighted {
        palette.highlight
    } else if selected {
        palette.selected
    } else if hovered {
        palette.card_header
    } else {
        palette.card_bg
    };
    let title_color = if highlighted {
        palette.on_accent
    } else {
        palette.text
    };
    painter.rect_filled(header_surface, 0, header_color);
    if header.bottom() < screen.bottom() {
        painter.line_segment(
            [header_surface.left_bottom(), header_surface.right_bottom()],
            Stroke::new(
                1.0,
                if highlighted {
                    palette.focus
                } else {
                    palette.line_soft
                },
            ),
        );
    }

    // Marker shapes distinguish capture, interactive and content cards without hue.
    let header_painter = painter.with_clip_rect(header_surface);
    let marker = Rect::from_center_size(marker_center, Vec2::splat(marker_half * 2.0));
    if node.is_scratchpad() {
        header_painter.rect_filled(
            marker.shrink2(vec2(0.0, marker_half * 0.65)),
            0,
            title_color,
        );
    } else if node.is_terminal() || node.is_runner() || node.node_type == NodeType::Link {
        header_painter.rect_filled(marker, 0, title_color);
    } else {
        header_painter.rect_stroke(marker, 0, Stroke::new(1.0, title_color), StrokeKind::Inside);
    }

    let border_color = if selected || highlighted || hovered || terminal_focused {
        palette.focus
    } else if is_group {
        palette.line
    } else {
        palette.card_border
    };
    painter.rect_stroke(
        screen,
        0,
        Stroke::new(if selected { 2.0 } else { 1.0 }, border_color),
        StrokeKind::Inside,
    );
    if terminal_focused || highlighted {
        painter.rect_stroke(
            screen.expand(3.0),
            0,
            Stroke::new(2.0, palette.focus),
            StrokeKind::Outside,
        );
    }

    // Title (clipped to the header).
    let title_font = FontId::monospace(quantize_font(13.0 * zoom).clamp(7.0, 42.0));
    let title = node.title();
    let title_pos = pos2(
        marker_center.x + marker_half + (8.0 * zoom).max(5.0),
        header.center().y,
    );
    let title_galley = header_painter.layout_no_wrap(title, title_font.clone(), title_color);
    let title_height = title_galley.size().y;
    let title_y = header.center().y - title_height * 0.5;
    header_painter.galley(
        pos2(title_pos.x, title_y),
        title_galley.clone(),
        title_color,
    );

    // Workflow status right after the title, without extra chrome.
    if let Some((label, color)) = workflow_chip(node, runtime, palette) {
        let color = if selected || highlighted {
            title_color
        } else {
            color
        };
        let suffix = header_painter.layout_no_wrap(
            format!("· {label}"),
            FontId::monospace(quantize_font(title_font.size * 11.0 / 13.0).max(6.0)),
            color,
        );
        header_painter.galley(
            pos2(
                title_pos.x + title_galley.size().x + 6.0 * zoom.max(0.6),
                header.center().y - suffix.size().y * 0.5,
            ),
            suffix,
            color,
        );
    }

    let mut outcome = CardOutcome::default();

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
    if header_resp.drag_started_by(egui::PointerButton::Primary) {
        outcome.drag_started = true;
    }
    if header_resp.dragged_by(egui::PointerButton::Primary) {
        outcome.drag_delta = header_resp.drag_delta();
    }
    header_resp.context_menu(|ui| card_menu_items(ui, node, &mut outcome.menu));

    // "Send to Terminal / Agent" for note-like cards.
    let mut right_offset = 6.0f32;
    let send_visible =
        (node.is_scratchpad() || node.is_markdown()) && lod == Lod::Two && header.width() > 220.0;
    if send_visible {
        let send_width = (78.0 * zoom).clamp(54.0, 120.0);
        let send_rect = Rect::from_min_max(
            pos2(
                header.right() - send_width - right_offset,
                header.top() + 2.0,
            ),
            pos2(header.right() - right_offset, header.bottom() - 2.0),
        );
        if send_rect.width() > 24.0 {
            let mut header_ui = ui.new_child(
                UiBuilder::new()
                    .id_salt(("lms-send-agent", node.id.as_str()))
                    .max_rect(send_rect)
                    .layout(Layout::right_to_left(Align::Center)),
            );
            header_ui.set_clip_rect(send_rect.intersect(canvas_rect));
            apply_zoom(&mut header_ui, zoom * 0.82);
            if header_ui
                .button("Send")
                .on_hover_text("Send to Terminal / Agent")
                .clicked()
            {
                outcome.send_to_agent = true;
            }
            right_offset += send_width + 6.0;
        }
    }

    // Markdown mode pill.
    if node.is_markdown() && lod == Lod::Two && header.width() > 170.0 {
        let button_width = (92.0 * zoom).clamp(58.0, 150.0);
        let button_rect = Rect::from_min_max(
            pos2(
                header.right() - button_width - right_offset,
                header.top() + 2.0,
            ),
            pos2(header.right() - right_offset, header.bottom() - 2.0),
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

    // Terminal restart pill.
    if node.is_terminal()
        && lod == Lod::Two
        && (runtime.terminal.exited.is_some() || runtime.terminal.error.is_some())
        && header.width() > 120.0
    {
        let button_width = (58.0 * zoom).clamp(42.0, 90.0);
        let button_rect = Rect::from_min_max(
            pos2(
                header.right() - button_width - right_offset,
                header.top() + 2.0,
            ),
            pos2(header.right() - right_offset, header.bottom() - 2.0),
        );
        if button_rect.width() > 20.0 && button_rect.height() > 12.0 {
            let mut header_ui = ui.new_child(
                UiBuilder::new()
                    .id_salt(("lms-terminal-restart", node.id.as_str()))
                    .max_rect(button_rect)
                    .layout(Layout::right_to_left(Align::Center)),
            );
            header_ui.set_clip_rect(button_rect.intersect(canvas_rect));
            apply_zoom(&mut header_ui, zoom * 0.82);
            if header_ui
                .button("Заново")
                .on_hover_text("Перезапустить терминал")
                .clicked()
            {
                outcome.terminal_restart = true;
            }
            right_offset += button_width + 6.0;
        }
    }

    // Terminal agent preset menu.
    if node.is_terminal() && lod == Lod::Two && header.width() > 230.0 {
        let menu_width = (126.0 * zoom).clamp(84.0, 190.0);
        let menu_rect = Rect::from_min_max(
            pos2(
                header.right() - menu_width - right_offset,
                header.top() + 2.0,
            ),
            pos2(header.right() - right_offset, header.bottom() - 2.0),
        );
        if menu_rect.width() > 40.0 && menu_rect.height() > 12.0 {
            let command = node.lms_command().unwrap_or("");
            let current = agents
                .iter()
                .find(|preset| preset.command == command)
                .map(|preset| preset.name.as_str())
                .unwrap_or("Custom");
            let mut header_ui = ui.new_child(
                UiBuilder::new()
                    .id_salt(("lms-terminal-preset", node.id.as_str()))
                    .max_rect(menu_rect)
                    .layout(Layout::right_to_left(Align::Center)),
            );
            header_ui.set_clip_rect(menu_rect.intersect(canvas_rect));
            apply_zoom(&mut header_ui, zoom * 0.82);
            header_ui.menu_button(current, |ui| {
                for preset in agents {
                    if ui
                        .selectable_label(preset.command == command, &preset.name)
                        .on_hover_text(if preset.command.is_empty() {
                            "Default shell"
                        } else {
                            preset.command.as_str()
                        })
                        .clicked()
                    {
                        outcome.terminal_preset = Some(preset.command.clone());
                        ui.close();
                    }
                }
            });
        }
    }

    // Body.
    let pad = (10.0 * zoom).clamp(3.0, 26.0);
    let body_rect = Rect::from_min_max(
        pos2(screen.left() + pad, header.bottom() + pad * 0.6),
        pos2(screen.right() - pad, screen.bottom() - pad),
    );

    // At LOD 0/1 the body is painted, so a body click/drag selects or moves
    // the card. At LOD 2 the body hosts real widgets and must not be stolen —
    // except for groups, whose body is always empty.
    if (lod != Lod::Two || is_group) && body_rect.width() > 4.0 && body_rect.height() > 4.0 {
        let body_resp = ui.interact(
            Rect::from_min_max(pos2(screen.left(), header.bottom()), screen.max),
            ui.scope_id().with(("lms-card-body-hit", node.id.as_str())),
            Sense::click_and_drag(),
        );
        if body_resp.clicked() {
            outcome.clicked = true;
        }
        if body_resp.drag_started_by(egui::PointerButton::Primary) {
            outcome.drag_started = true;
        }
        if body_resp.dragged_by(egui::PointerButton::Primary) {
            outcome.drag_delta = body_resp.drag_delta();
        }
        body_resp.context_menu(|ui| card_menu_items(ui, node, &mut outcome.menu));
    }

    if lod == Lod::One {
        if !is_group {
            if node.is_terminal() {
                paint_terminal_preview(&painter, node, runtime, body_rect, zoom, palette);
            } else {
                paint_snippet(&painter, node, runtime, body_rect, zoom, palette);
            }
        }
    } else if lod == Lod::Zero {
        if node.is_terminal() {
            paint_terminal_state(&painter, runtime, body_rect, palette);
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

        if node.is_trigger() {
            show_trigger(&mut child, runtime, palette, &mut outcome);
        } else if node.is_vault_write() {
            let before = node.clone();
            if show_vault_write(&mut child, node, runtime, palette) {
                outcome.changed_node_text = true;
                outcome.node_before = Some(before);
            }
        } else if node.is_terminal() {
            show_terminal(
                &mut child,
                &painter,
                body_rect,
                runtime,
                palette,
                zoom,
                terminal_focused,
                &mut outcome,
            );
        } else if node.is_runner() {
            show_runner(&mut child, runtime, palette, body_rect, &mut outcome);
        } else {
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
                            child.colored_label(palette.danger, error);
                        } else if !runtime.loaded {
                            child
                                .label("Загрузка заметки…")
                                .on_hover_text("Чтение файла выполняется в Tokio worker");
                        } else {
                            let preview_resp = child.interact(
                                body_rect,
                                child.scope_id().with("lms-md-menu"),
                                Sense::click(),
                            );
                            if preview_resp.clicked() {
                                outcome.clicked = true;
                            }
                            preview_resp
                                .context_menu(|ui| card_menu_items(ui, node, &mut outcome.menu));
                            match runtime.mode {
                                CardMode::Preview => {
                                    child.style_mut().url_in_tooltip = true;
                                    let options =
                                        CommonMarkScrollOptions::default().viewport_cache(true);
                                    CommonMarkViewer::new().show_scrollable(
                                        child.scope_id().with(("lms-md-preview", node.id.as_str())),
                                        &mut child,
                                        cache,
                                        &options,
                                        &runtime.text,
                                    );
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
                    let before = node.text.clone().unwrap_or_default();
                    let changed = {
                        let text = node.text.get_or_insert_with(String::new);
                        text_editor(&mut child, text, false, body_rect)
                    };
                    if changed {
                        outcome.changed_node_text = true;
                        if outcome.node_before.is_none() {
                            let mut snapshot = node.clone();
                            snapshot.text = Some(before);
                            outcome.node_before = Some(snapshot);
                        }
                    }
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
        let handle_color = if selected || hovered {
            palette.focus
        } else {
            palette.card_border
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
        if resize_resp.drag_started_by(egui::PointerButton::Primary) {
            outcome.resize_started = true;
        }
        if resize_resp.dragged_by(egui::PointerButton::Primary) {
            outcome.resize_delta = resize_resp.drag_delta();
        }
    }

    outcome
}

/// Right-click menu shared by the card header, the LOD 0/1 body and the
/// markdown preview. Every entry only records a [`CardMenuCommand`]; the
/// canvas applies it after the card loop, once the document borrow is free.
fn card_menu_items(ui: &mut Ui, node: &CanvasNode, command: &mut Option<CardMenuCommand>) {
    if ui
        .button("Переименовать…")
        .on_hover_text("Задать явный заголовок карточки (файл не переименовывается)")
        .clicked()
    {
        *command = Some(CardMenuCommand::Rename);
        ui.close();
    }
    if ui
        .button("Дублировать")
        .on_hover_text("Копия со смещением; файл/команда сохраняются")
        .clicked()
    {
        *command = Some(CardMenuCommand::Duplicate);
        ui.close();
    }

    if node.is_markdown() || node.is_scratchpad() {
        ui.separator();
        if ui
            .button("Отправить в терминал")
            .on_hover_text("Ввести текст в активный терминал")
            .clicked()
        {
            *command = Some(CardMenuCommand::SendToTerminal);
            ui.close();
        }
        if ui
            .button("Отправить агенту")
            .on_hover_text("Терминал с агентом, если активного нет")
            .clicked()
        {
            *command = Some(CardMenuCommand::SendToAgent);
            ui.close();
        }
    }

    ui.separator();
    if ui.button("Удалить").clicked() {
        *command = Some(CardMenuCommand::Delete);
        ui.close();
    }
}

/// Right-click menu inside a terminal body; it never shows the canvas menu.
fn terminal_menu_items(ui: &mut Ui, command: &mut Option<CardMenuCommand>) {
    if ui
        .button("Копировать")
        .on_hover_text("Скопировать видимый текст терминала")
        .clicked()
    {
        *command = Some(CardMenuCommand::TerminalCopy);
        ui.close();
    }
    if ui
        .button("Вставить")
        .on_hover_text("Отправить содержимое буфера обмена в PTY")
        .clicked()
    {
        *command = Some(CardMenuCommand::TerminalPaste);
        ui.close();
    }
    if ui
        .button("Очистить")
        .on_hover_text("Очистить экран терминала (ESC[2J)")
        .clicked()
    {
        *command = Some(CardMenuCommand::TerminalClear);
        ui.close();
    }
    ui.separator();
    if ui.button("Перезапустить").clicked() {
        *command = Some(CardMenuCommand::TerminalRestart);
        ui.close();
    }
    if ui.button("Закрыть терминал").clicked() {
        *command = Some(CardMenuCommand::TerminalClose);
        ui.close();
    }
}

/// Snap a zoom-derived font size to half-pixel steps.
///
/// Fractional sizes would otherwise mint a new glyph set and a new text
/// layout on every frame while zooming, which bloats the glyph atlas and
/// invalidates the terminal/markdown caches continuously.
fn quantize_font(px: f32) -> f32 {
    (px.clamp(5.0, 96.0) * 2.0).round() / 2.0
}

/// Status chip shown after the title of workflow cards.
fn workflow_chip(
    node: &CanvasNode,
    runtime: &CardRuntime,
    palette: &Palette,
) -> Option<(String, Color32)> {
    lms_types::ports_for(node)?;
    let state = runtime.workflow.state;
    let color = match state {
        CardWorkflowState::Idle => palette.text_weak,
        CardWorkflowState::Running => palette.accent,
        CardWorkflowState::Success => palette.success,
        CardWorkflowState::Error => palette.danger,
    };
    let mut label = state.label().to_owned();
    match state {
        CardWorkflowState::Success => {
            if let Some(ms) = runtime.workflow.duration_ms {
                label = format!("{label} · {ms} ms");
            }
        }
        CardWorkflowState::Error => {
            if let Some(message) = &runtime.workflow.message {
                let short: String = message.chars().take(36).collect();
                label = format!("{label}: {short}");
            }
        }
        _ => {}
    }
    Some((label, color))
}

/// Trigger body: manual Run/Stop plus the last status.
fn show_trigger(ui: &mut Ui, runtime: &CardRuntime, palette: &Palette, outcome: &mut CardOutcome) {
    let running = runtime.workflow.state == CardWorkflowState::Running;
    ui.horizontal(|ui| {
        if ui
            .add_enabled(!running, egui::Button::new("Run"))
            .on_hover_text("Запустить подграф от этого триггера")
            .clicked()
        {
            outcome.workflow_run = true;
        }
        if ui
            .add_enabled(running, egui::Button::new("Stop"))
            .on_hover_text("Отменить прогон и убить дочерние процессы")
            .clicked()
        {
            outcome.workflow_stop = true;
        }
    });
    if let Some(message) = &runtime.workflow.message {
        ui.label(
            RichText::new(message.chars().take(160).collect::<String>())
                .small()
                .color(workflow_message_color(runtime, palette)),
        );
    }
}

/// Colour of a workflow message: errors stand out, everything else is body text.
fn workflow_message_color(runtime: &CardRuntime, palette: &Palette) -> Color32 {
    if runtime.workflow.state == CardWorkflowState::Error {
        palette.danger
    } else {
        palette.text_weak
    }
}

/// Vault Write body: destination template and the card placement option.
fn show_vault_write(
    ui: &mut Ui,
    node: &mut CanvasNode,
    runtime: &CardRuntime,
    palette: &Palette,
) -> bool {
    let mut changed = false;
    ui.label(
        RichText::new("Путь в vault")
            .small()
            .color(palette.text_weak),
    );
    let mut path = node.lms_vault_path().unwrap_or("").to_owned();
    let edit = ui.add(
        TextEdit::singleline(&mut path)
            .desired_width(f32::INFINITY)
            .hint_text("inbox/{{date}} note.md"),
    );
    if edit.changed() {
        node.set_lms_vault_path(path);
        changed = true;
    }
    let mut place = node.lms_place_card();
    if ui
        .checkbox(&mut place, RichText::new("Карточка справа").small())
        .changed()
    {
        node.set_lms_place_card(place);
        changed = true;
    }
    if let Some(message) = &runtime.workflow.message {
        ui.label(
            RichText::new(message.chars().take(160).collect::<String>())
                .small()
                .color(workflow_message_color(runtime, palette)),
        );
    }
    changed
}

fn apply_zoom(ui: &mut Ui, zoom: f32) {
    let zoom = zoom.clamp(0.05, 3.0);
    let style = ui.style_mut();
    for font in style.text_styles.values_mut() {
        font.size = quantize_font(font.size * zoom);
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

fn show_terminal(
    ui: &mut Ui,
    painter: &egui::Painter,
    body_rect: Rect,
    runtime: &mut CardRuntime,
    palette: &Palette,
    zoom: f32,
    focused: bool,
    outcome: &mut CardOutcome,
) {
    painter.rect_filled(body_rect, 0, palette.canvas_bg);
    let font_size = quantize_font(TERMINAL_FONT_BASE * zoom).clamp(8.0, 34.0);
    let font = FontId::monospace(font_size);
    let char_width = painter
        .layout_no_wrap("M".to_owned(), font.clone(), palette.text)
        .size()
        .x
        .max(1.0);
    let row_height = (font_size * TERMINAL_LINE_HEIGHT).max(1.0);
    // The shell grid follows the world size at zoom 1, so zooming never
    // reflows the program. The visible area still follows the zoomed body.
    let base_font = FontId::monospace(TERMINAL_FONT_BASE);
    let base_char_width = painter
        .layout_no_wrap("M".to_owned(), base_font, palette.text)
        .size()
        .x
        .max(1.0);
    let base_row_height = (TERMINAL_FONT_BASE * TERMINAL_LINE_HEIGHT).max(1.0);
    let scale = zoom.max(0.01);
    let world_width = f64::from(body_rect.width() / scale);
    let world_height = f64::from(body_rect.height() / scale);
    let target_cols =
        ((world_width / f64::from(base_char_width)).floor() as usize).clamp(20, 400) as u16;
    let target_rows =
        ((world_height / f64::from(base_row_height)).floor() as usize).clamp(5, 200) as u16;
    outcome.terminal_grid = Some((target_cols, target_rows));

    let screen_cols = ((body_rect.width() / char_width).floor() as usize).clamp(2, 400) as u16;
    let screen_rows = ((body_rect.height() / row_height).floor() as usize).clamp(1, 200) as u16;

    let response = ui.interact(
        body_rect,
        ui.scope_id().with("lms-terminal-body"),
        Sense::click(),
    );
    if response.hovered() {
        ui.ctx().set_cursor_icon(CursorIcon::Text);
        let scroll = ui.input(|input| input.smooth_scroll_delta.y);
        if scroll.abs() > 0.5 {
            outcome.terminal_scroll = (scroll / row_height).round() as i32;
        }
    }
    if response.clicked() {
        outcome.terminal_clicked = true;
    }
    response.context_menu(|ui| terminal_menu_items(ui, &mut outcome.menu));

    let Some(snapshot) = runtime.terminal.snapshot.as_ref() else {
        let message = runtime
            .terminal
            .error
            .clone()
            .unwrap_or_else(|| "Запуск PTY…".to_owned());
        painter.text(
            body_rect.center(),
            Align2::CENTER_CENTER,
            message,
            FontId::monospace(quantize_font(12.0 * zoom).clamp(8.0, 26.0)),
            if runtime.terminal.error.is_some() {
                palette.danger
            } else {
                palette.text_weak
            },
        );
        return;
    };

    let painter = painter.with_clip_rect(body_rect);
    let background = palette.canvas_bg;
    let visible_rows = usize::from(screen_rows).min(snapshot.rows);
    let visible_cols = usize::from(screen_cols).min(snapshot.cols);
    let default_cell = TerminalCellColors {
        fg: palette.text,
        bg: background,
    };

    let cache_key = TerminalCacheKey {
        cols: screen_cols,
        rows: screen_rows,
        font_bits: font_size.to_bits(),
        char_width_bits: char_width.to_bits(),
    };
    if runtime.terminal.cache.key != Some(cache_key) {
        runtime.terminal.cache.key = Some(cache_key);
        runtime.terminal.cache.rows.clear();
        runtime
            .terminal
            .cache
            .rows
            .resize_with(visible_rows, TerminalRowCache::default);
    } else if runtime.terminal.cache.rows.len() != visible_rows {
        runtime
            .terminal
            .cache
            .rows
            .resize_with(visible_rows, TerminalRowCache::default);
    }

    for row in 0..visible_rows {
        let y = body_rect.top() + row as f32 * row_height;
        let row_hash = snapshot.row_hashes.get(row).copied().unwrap_or(0);
        let cached = &mut runtime.terminal.cache.rows[row];
        if cached.hash != row_hash || cached.galley.is_none() {
            let (backgrounds, job) =
                build_terminal_row(snapshot, row, visible_cols, &font, default_cell, background);
            cached.backgrounds = backgrounds;
            cached.hash = row_hash;
            cached.galley = if job.text.is_empty() {
                None
            } else {
                Some(ui.fonts_mut(|fonts| fonts.layout_job(job)))
            };
        }

        for (start, end, color) in &cached.backgrounds {
            painter.rect_filled(
                Rect::from_min_size(
                    pos2(body_rect.left() + *start as f32 * char_width, y),
                    vec2((*end - *start) as f32 * char_width, row_height),
                ),
                0,
                *color,
            );
        }
        if let Some(galley) = &cached.galley {
            painter.galley(pos2(body_rect.left(), y), Arc::clone(galley), palette.text);
        }
    }

    if snapshot.display_offset == 0 {
        if let Some((row, col)) = snapshot.cursor {
            if row < visible_rows && col < visible_cols {
                let cursor_rect = Rect::from_min_size(
                    pos2(
                        body_rect.left() + col as f32 * char_width,
                        body_rect.top() + row as f32 * row_height,
                    ),
                    vec2(char_width, row_height),
                );
                // Outline the cursor without replacing the glyph or its ANSI colors.
                let stroke = if focused {
                    Stroke::new(2.0, palette.focus)
                } else {
                    Stroke::new(1.0, palette.line)
                };
                painter.rect_stroke(cursor_rect, 0, stroke, StrokeKind::Inside);
            }
        }
    } else {
        painter.text(
            pos2(body_rect.right() - 6.0, body_rect.top() + 4.0),
            Align2::RIGHT_TOP,
            format!("↑ {}", snapshot.display_offset),
            FontId::monospace(9.0),
            palette.text_weak,
        );
    }

    if let Some(error) = &runtime.terminal.error {
        painter.text(
            pos2(body_rect.left() + 6.0, body_rect.bottom() - 4.0),
            Align2::LEFT_BOTTOM,
            error,
            FontId::monospace(quantize_font(10.0 * zoom).clamp(7.0, 16.0)),
            palette.danger,
        );
    } else if let Some(code) = runtime.terminal.exited {
        let label = match code {
            Some(code) => format!("процесс завершён · код {code}"),
            None => "процесс завершён".to_owned(),
        };
        painter.text(
            pos2(body_rect.left() + 6.0, body_rect.bottom() - 4.0),
            Align2::LEFT_BOTTOM,
            label,
            FontId::monospace(quantize_font(10.0 * zoom).clamp(7.0, 16.0)),
            palette.text_weak,
        );
    }
}

fn build_terminal_row(
    snapshot: &TerminalSnapshot,
    row: usize,
    visible_cols: usize,
    font: &FontId,
    default_cell: TerminalCellColors,
    background: Color32,
) -> (Vec<(usize, usize, Color32)>, LayoutJob) {
    if visible_cols == 0 {
        return (Vec::new(), LayoutJob::default());
    }
    let mut backgrounds = Vec::new();
    let mut run_start = 0usize;
    let mut run_bg = cell_colors(snapshot, row, 0, default_cell).bg;
    for col in 1..=visible_cols {
        let bg = if col < visible_cols {
            cell_colors(snapshot, row, col, default_cell).bg
        } else {
            background
        };
        if bg != run_bg {
            if run_bg != background {
                backgrounds.push((run_start, col, run_bg));
            }
            run_start = col;
            run_bg = bg;
        }
    }

    let mut job = LayoutJob::default();
    job.wrap.max_width = f32::INFINITY;
    let mut run = String::new();
    let mut run_fg = cell_colors(snapshot, row, 0, default_cell).fg;
    for col in 0..visible_cols {
        let cell = snapshot.cell(row, col);
        let colors = cell_colors(snapshot, row, col, default_cell);
        if colors.fg != run_fg {
            if !run.is_empty() {
                job.append(
                    &run,
                    0.0,
                    TextFormat {
                        font_id: font.clone(),
                        color: run_fg,
                        ..Default::default()
                    },
                );
                run.clear();
            }
            run_fg = colors.fg;
        }
        if let Some(cell) = cell {
            if !cell.spacer {
                run.push(if cell.hidden { ' ' } else { cell.ch });
            }
        } else {
            run.push(' ');
        }
    }
    if !run.is_empty() {
        job.append(
            &run,
            0.0,
            TextFormat {
                font_id: font.clone(),
                color: run_fg,
                ..Default::default()
            },
        );
    }
    (backgrounds, job)
}

#[derive(Debug, Clone, Copy)]
struct TerminalCellColors {
    fg: Color32,
    bg: Color32,
}

fn cell_colors(
    snapshot: &TerminalSnapshot,
    row: usize,
    col: usize,
    default_cell: TerminalCellColors,
) -> TerminalCellColors {
    let Some(cell) = snapshot.cell(row, col) else {
        return default_cell;
    };
    let fg = rgb(cell.fg);
    let bg = rgb(cell.bg);
    if cell.inverse {
        TerminalCellColors { fg: bg, bg: fg }
    } else {
        TerminalCellColors { fg, bg }
    }
}

fn rgb(color: lms_pty::RgbColor) -> Color32 {
    Color32::from_rgb(color.r, color.g, color.b)
}

fn show_runner(
    ui: &mut Ui,
    runtime: &mut CardRuntime,
    palette: &Palette,
    body_rect: Rect,
    outcome: &mut CardOutcome,
) {
    ui.horizontal(|ui| {
        ui.label(RichText::new("$").monospace().color(palette.accent));
        let width = (ui.available_width() - 64.0).max(60.0);
        let before = runtime.runner.command.clone();
        let command = ui.add(
            TextEdit::singleline(&mut runtime.runner.command)
                .font(TextStyle::Monospace)
                .desired_width(width)
                .hint_text("команда…"),
        );
        if command.changed() {
            outcome.runner_command_changed = true;
            if outcome.command_before.is_none() {
                outcome.command_before = Some(before);
            }
        }
        if runtime.runner.running {
            if ui.button("Стоп").on_hover_text("Остановить").clicked() {
                outcome.runner_stop = true;
            }
        } else if ui.button("Пуск").on_hover_text("Выполнить").clicked() {
            outcome.runner_run = true;
        }
    });

    if runtime.runner.running {
        ui.horizontal(|ui| {
            ui.spinner();
            ui.label(
                RichText::new("выполняется…")
                    .small()
                    .color(palette.text_weak),
            );
        });
    }
    if let Some(error) = &runtime.runner.error {
        ui.colored_label(palette.danger, error);
    }
    if let Some(exit) = runtime.runner.exit {
        let color = if exit == 0 {
            palette.success
        } else {
            palette.danger
        };
        ui.label(
            RichText::new(format!("exit {exit}"))
                .small()
                .monospace()
                .color(color),
        );
    }

    let output_height = (body_rect.height() - 52.0).max(40.0);
    ScrollArea::vertical()
        .id_salt(("lms-runner-output", ui.scope_id()))
        .max_height(output_height)
        .auto_shrink([false, false])
        .show(ui, |ui| {
            let text = if runtime.runner.output.is_empty() {
                "Нет вывода"
            } else {
                &runtime.runner.output
            };
            ui.add(
                egui::Label::new(RichText::new(text).size(11.5).color(palette.text_weak)).wrap(),
            );
        });
}

fn paint_terminal_preview(
    painter: &egui::Painter,
    node: &CanvasNode,
    runtime: &CardRuntime,
    body_rect: Rect,
    zoom: f32,
    palette: &Palette,
) {
    if body_rect.width() < 20.0 || body_rect.height() < 12.0 {
        return;
    }
    let font_size = quantize_font(11.0 * zoom).clamp(6.0, 24.0);
    let row_height = (font_size * TERMINAL_LINE_HEIGHT).max(1.0);
    let max_lines = ((body_rect.height() / row_height).floor() as usize).clamp(1, 3);
    let mut lines = runtime.terminal.preview_lines(max_lines);
    if lines.is_empty() {
        let fallback = node
            .lms_command()
            .filter(|command| !command.trim().is_empty())
            .unwrap_or("Terminal");
        lines.push(fallback.to_owned());
    }
    let text = lines.join("\n");
    let font = FontId::monospace(font_size);
    let galley = painter.layout(text, font, palette.text_weak, body_rect.width());
    painter
        .with_clip_rect(body_rect)
        .galley(body_rect.min, galley, palette.text_weak);
}

fn paint_terminal_state(
    painter: &egui::Painter,
    runtime: &CardRuntime,
    body_rect: Rect,
    palette: &Palette,
) {
    if body_rect.width() < 4.0 || body_rect.height() < 4.0 {
        return;
    }
    let (label, fill, border) = if runtime.terminal.error.is_some() {
        ("Ошибка", palette.selected, Stroke::new(2.0, palette.focus))
    } else if runtime.terminal.exited.is_some() {
        (
            "Завершён",
            palette.card_header,
            Stroke::new(1.0, palette.line),
        )
    } else {
        ("PTY", palette.card_bg, Stroke::new(1.0, palette.accent))
    };
    painter.rect(body_rect, 0, fill, border, StrokeKind::Inside);
    if body_rect.height() >= 14.0 {
        let galley = painter.layout_no_wrap(label.to_owned(), FontId::monospace(9.0), palette.text);
        if galley.size().x + 4.0 <= body_rect.width() {
            let offset = galley.size() * 0.5;
            painter.galley(body_rect.center() - offset, galley, palette.text);
        }
    }
}

fn paint_snippet(
    painter: &egui::Painter,
    node: &CanvasNode,
    runtime: &CardRuntime,
    body_rect: Rect,
    zoom: f32,
    palette: &Palette,
) {
    let source: String = if node.is_terminal() {
        let line = runtime.terminal.preview_line();
        if line.trim().is_empty() {
            node.lms_command()
                .filter(|command| !command.trim().is_empty())
                .unwrap_or("Terminal")
                .to_owned()
        } else {
            line
        }
    } else if node.is_runner() {
        let last = runtime
            .runner
            .output
            .lines()
            .rev()
            .find(|line| !line.trim().is_empty())
            .unwrap_or("");
        format!("$ {}\n{last}", runtime.runner.command)
    } else {
        match node.node_type {
            NodeType::Text => node.text.clone().unwrap_or_default(),
            NodeType::File => runtime.text.clone(),
            NodeType::Link => node.url.clone().unwrap_or_default(),
            NodeType::Group => return,
        }
    };
    let trimmed = source.trim();
    if trimmed.is_empty() || body_rect.width() < 20.0 || body_rect.height() < 12.0 {
        return;
    }
    let snippet: String = trimmed.chars().take(420).collect();
    let font = FontId::monospace(quantize_font(12.0 * zoom).clamp(6.0, 28.0));
    let galley = painter.layout(snippet, font, palette.text_weak, body_rect.width());
    painter
        .with_clip_rect(body_rect)
        .galley(body_rect.min, galley, palette.text_weak);
}
