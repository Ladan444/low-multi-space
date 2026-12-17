//! The interactive infinite canvas.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::time::{Duration, Instant};

use egui::{
    Align2, Color32, CursorIcon, Event, FontId, Key, Modifiers, PointerButton, Pos2, Rect,
    RichText, Sense, Stroke, StrokeKind, Ui, Vec2, ViewportCommand, pos2, vec2,
};
use egui_commonmark::CommonMarkCache;
use lms_pty::{AgentPreset, TerminalSnapshot};
use lms_types::{
    CanvasEdge, CanvasFile, CanvasNode, LmsKind, MIN_NODE_HEIGHT, MIN_NODE_WIDTH, NodeId, NodeSide,
    NodeType, WorldPos, WorldRect,
};

use crate::camera::Camera;
use crate::card::{self, CardMenuCommand, CardRuntime};
use crate::grid;
use crate::history::{
    self, Change, Direction, EditKind, History, HistoryReport, NUDGE_MERGE_WINDOW,
    TEXT_MERGE_WINDOW,
};
use crate::links::{self, PortKind};
use crate::lod::Lod;
use crate::minimap;
use crate::palette::Palette;

const HEADER_WORLD: f32 = 30.0;
/// One `TerminalResize` is sent 300 ms after the last grid change.
const TERMINAL_RESIZE_DEBOUNCE: Duration = Duration::from_millis(300);
const AUTOSAVE_HINT: &str = "Зажмите колесо — панорама · ЛКМ по пустому — рамка · Колесо — зум к курсору · 2×ЛКМ — карточка · Alt+S — блокнот";

/// Requests produced by terminal/runner cards; consumed by the app core.
#[derive(Debug, Clone)]
pub enum CanvasRequest {
    TerminalSpawn {
        id: NodeId,
        command: String,
        cols: u16,
        rows: u16,
    },
    TerminalInput {
        id: NodeId,
        bytes: Vec<u8>,
    },
    TerminalResize {
        id: NodeId,
        cols: u16,
        rows: u16,
    },
    TerminalScroll {
        id: NodeId,
        delta: i32,
    },
    TerminalClose {
        id: NodeId,
    },
    RunnerRun {
        id: NodeId,
        command: String,
    },
    RunnerStop {
        id: NodeId,
    },
    SendToAgent {
        source: NodeId,
        text: String,
    },
    /// Feed a note/scratchpad body into the active (or a fresh) terminal.
    SendToTerminal {
        source: NodeId,
        text: String,
    },
    /// Start a workflow run from a Trigger card.
    WorkflowRun {
        trigger: NodeId,
    },
    /// Cancel the run started by this Trigger.
    WorkflowStop {
        trigger: NodeId,
    },
    /// Insert the built-in demo pipeline (Trigger → Input → CLI → Vault Write).
    InsertDemoWorkflow {
        at: WorldPos,
    },
}

/// In-memory clipboard for cards and the links between them.
///
/// The OS clipboard only carries a human-readable summary plus a JSON copy with
/// the `lms:cards` marker; the internal buffer is authoritative for paste.
#[derive(Debug, Clone, Default)]
pub struct CanvasClipboard {
    pub nodes: Vec<CanvasNode>,
    pub edges: Vec<CanvasEdge>,
}

impl CanvasClipboard {
    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }

    pub fn summary(&self) -> String {
        format!(
            "LOW-MULTI-SPACE: {} карточек, {} связей",
            self.nodes.len(),
            self.edges.len()
        )
    }

    /// Human summary first, then a JSON payload tagged with `lms:cards`.
    pub fn external_text(&self) -> String {
        let payload = serde_json::json!({
            "lms:cards": 1,
            "nodes": self.nodes,
            "edges": self.edges,
        });
        format!("{}\n{}", self.summary(), payload)
    }
}

#[derive(Debug, Default, Clone, Copy)]
pub struct CanvasStats {
    pub total_nodes: usize,
    pub visible_nodes: usize,
    pub selected_nodes: usize,
    pub edges: usize,
    pub lod: Lod,
    pub zoom: f32,
    pub fps: f32,
    pub grid_ms: f32,
    pub cards_ms: f32,
    pub terminal_ms: f32,
    pub markdown_ms: f32,
    pub minimap_ms: f32,
    pub links_ms: f32,
}

#[derive(Debug, Clone)]
struct Highlight {
    id: NodeId,
    since: Instant,
}

#[derive(Debug, Clone, Copy)]
enum BgDrag {
    Marquee { start: WorldPos, additive: bool },
}

/// Everything the canvas needs to render and edit the workspace.
pub struct CanvasState {
    pub doc: CanvasFile,
    pub camera: Camera,
    pub palette: Palette,
    pub selection: BTreeSet<NodeId>,
    pub runtime: HashMap<NodeId, CardRuntime>,
    pub cache: CommonMarkCache,
    pub show_grid: bool,
    pub minimap_enabled: bool,
    pub agents: Vec<AgentPreset>,
    pub dirty: bool,
    pub stats: CanvasStats,
    last_viewport: Rect,
    bg_drag: Option<BgDrag>,
    marquee_current: Option<WorldPos>,
    highlight: Option<Highlight>,
    fps_smoothed: f32,
    terminal_focus: Option<NodeId>,
    requests: Vec<CanvasRequest>,
    rename: Option<RenameDialog>,
    pending_paste: Option<(NodeId, Instant)>,
    edge_drag: Option<EdgeDrag>,
    edge_menu: Option<EdgeMenu>,
    selected_edge: Option<NodeId>,
    card_drag: Option<CardDrag>,
    bg_menu_at: Option<WorldPos>,
    notice: Option<String>,
    history: History,
    clipboard: CanvasClipboard,
}

/// In-progress link drag. `anchor` is the card the gesture started from and
/// `kind` is the port that was grabbed: an output drags `anchor → target`, an
/// input drags `target → anchor`.
#[derive(Debug, Clone)]
struct EdgeDrag {
    anchor: NodeId,
    kind: PortKind,
    cursor: Pos2,
    pressed_at: Pos2,
    moved: bool,
    /// The gesture was a click, not a drag: the line follows the cursor until
    /// the next click picks a card.
    armed: bool,
}

/// Fixed-position context menu of a selected link.
#[derive(Debug, Clone)]
struct EdgeMenu {
    edge: NodeId,
    anchor: Pos2,
    opened_pass: u64,
}

/// Snapshot of a card drag, used to undo it with Escape.
#[derive(Debug, Clone)]
struct CardDrag {
    ids: BTreeSet<NodeId>,
}

/// Inline title editor opened from the card context menu.
#[derive(Debug, Clone)]
struct RenameDialog {
    id: NodeId,
    buffer: String,
    focus: bool,
}

impl Default for CanvasState {
    fn default() -> Self {
        Self::new()
    }
}

impl CanvasState {
    pub fn new() -> Self {
        Self {
            doc: CanvasFile::new_empty(),
            camera: Camera::default(),
            palette: Palette::default(),
            selection: BTreeSet::new(),
            runtime: HashMap::new(),
            cache: CommonMarkCache::default(),
            show_grid: true,
            minimap_enabled: true,
            agents: AgentPreset::defaults(),
            dirty: false,
            stats: CanvasStats::default(),
            last_viewport: Rect::from_min_size(Pos2::ZERO, vec2(1280.0, 800.0)),
            bg_drag: None,
            marquee_current: None,
            highlight: None,
            fps_smoothed: 0.0,
            terminal_focus: None,
            requests: Vec::new(),
            rename: None,
            pending_paste: None,
            edge_drag: None,
            edge_menu: None,
            selected_edge: None,
            card_drag: None,
            bg_menu_at: None,
            notice: None,
            history: History::default(),
            clipboard: CanvasClipboard::default(),
        }
    }

    /// Replace the document (loaded from disk). Runtime state is rebuilt.
    pub fn set_doc(&mut self, mut doc: CanvasFile) {
        doc.sanitize();
        self.runtime.clear();
        for node in &doc.nodes {
            self.runtime
                .insert(node.id.clone(), CardRuntime::for_node(node));
        }
        self.stats.total_nodes = doc.nodes.len();
        self.doc = doc;
        self.selection.clear();
        self.bg_drag = None;
        self.marquee_current = None;
        self.terminal_focus = None;
        self.requests.clear();
        self.dirty = false;
        self.rename = None;
        self.pending_paste = None;
        self.edge_drag = None;
        self.edge_menu = None;
        self.selected_edge = None;
        self.card_drag = None;
        self.bg_menu_at = None;
        self.history.clear();
    }

    /// Whether an undo record can be applied.
    pub fn can_undo(&self) -> bool {
        self.history.can_undo()
    }

    pub fn can_redo(&self) -> bool {
        self.history.can_redo()
    }

    pub fn undo_label(&self) -> Option<&'static str> {
        self.history.undo_label()
    }

    pub fn redo_label(&self) -> Option<&'static str> {
        self.history.redo_label()
    }

    /// Start a gesture. Consecutive gestures of the same kind and field merge.
    pub fn history_begin(&mut self, kind: EditKind, label: &'static str, focus: Option<NodeId>) {
        self.history
            .begin(&self.doc, &self.selection, kind, label, focus);
    }

    /// Mark activity of the merged text/command gesture.
    pub fn history_touch(&mut self) {
        self.history.touch();
    }

    /// Commit the pending gesture into one undo record.
    pub fn history_commit(&mut self) {
        self.history.commit(&self.doc, &self.selection);
    }

    /// Abort the pending gesture (Escape during a drag).
    pub fn history_cancel(&mut self) -> bool {
        self.history.cancel(&mut self.doc)
    }

    /// Start/refresh the merged record of a text edit.
    ///
    /// `before` is the card payload from *before* this frame's keystroke, so
    /// the first character is not lost from the record.
    fn begin_text_history(&mut self, id: &NodeId, before: Option<CanvasNode>) {
        if self.history.pending_matches(EditKind::Text, Some(id)) {
            self.history_touch();
            return;
        }
        self.history_commit();
        let Some(before) = before else {
            self.history_begin(EditKind::Text, "Текст", Some(id.clone()));
            return;
        };
        let mut snapshot = self.doc.clone();
        if let Some(slot) = snapshot.node_mut(id) {
            *slot = before;
        }
        self.history.begin_with_snapshot(
            snapshot,
            &self.selection,
            EditKind::Text,
            "Текст",
            Some(id.clone()),
        );
    }

    /// Start/refresh the merged record of a runner command edit.
    fn begin_command_history(&mut self, id: &NodeId, before: Option<String>) {
        if self.history.pending_matches(EditKind::Command, Some(id)) {
            self.history_touch();
            return;
        }
        self.history_commit();
        let Some(before) = before else {
            self.history_begin(EditKind::Command, "Команда", Some(id.clone()));
            return;
        };
        let mut snapshot = self.doc.clone();
        if let Some(slot) = snapshot.node_mut(id) {
            slot.set_lms_command(before);
        }
        self.history.begin_with_snapshot(
            snapshot,
            &self.selection,
            EditKind::Command,
            "Команда",
            Some(id.clone()),
        );
    }

    pub fn history_pending(&self) -> bool {
        self.history.pending().is_some()
    }

    /// Run a mutation that must not appear in the undo history.
    pub fn without_history<R>(&mut self, f: impl FnOnce(&mut Self) -> R) -> R {
        self.history.mute();
        let result = f(self);
        self.history.unmute();
        result
    }

    /// Group several discrete edits into a single undo record.
    pub fn start_transaction(&mut self, label: &'static str) {
        self.history
            .begin_transaction(&self.doc, &self.selection, label);
    }

    pub fn end_transaction(&mut self) {
        self.history.end_transaction(&self.doc, &self.selection);
    }

    /// Send the debounced terminal grid after the card stopped resizing.
    fn flush_terminal_resizes(&mut self, ctx: &egui::Context) {
        let now = Instant::now();
        let mut requests = Vec::new();
        for (id, runtime) in self.runtime.iter_mut() {
            let Some(due) = runtime.terminal.resize_due else {
                continue;
            };
            if now >= due {
                let target = (runtime.terminal.target_cols, runtime.terminal.target_rows);
                if runtime.terminal.grid_sent != Some(target) {
                    runtime.terminal.grid_sent = Some(target);
                    requests.push(CanvasRequest::TerminalResize {
                        id: id.clone(),
                        cols: target.0,
                        rows: target.1,
                    });
                }
                runtime.terminal.resize_due = None;
            } else {
                ctx.request_repaint_after(due - now);
            }
        }
        self.requests.extend(requests);
    }

    /// Apply one undo record and resynchronise the card runtime.
    pub fn undo(&mut self) -> Option<HistoryReport> {
        self.history_commit();
        let entry = self.history.pop_undo()?;
        let mut doc = std::mem::take(&mut self.doc);
        history::apply(&mut doc, &entry.changes, Direction::Backward);
        self.doc = doc;
        let report = self.sync_history(&entry, Direction::Backward);
        self.history.push_redo(entry.clone());
        self.dirty = true;
        Some(HistoryReport {
            label: entry.label,
            ..report
        })
    }

    /// Apply one redo record.
    pub fn redo(&mut self) -> Option<HistoryReport> {
        self.history_commit();
        let entry = self.history.pop_redo()?;
        let mut doc = std::mem::take(&mut self.doc);
        history::apply(&mut doc, &entry.changes, Direction::Forward);
        self.doc = doc;
        let report = self.sync_history(&entry, Direction::Forward);
        self.history.push_undo(entry.clone());
        self.dirty = true;
        Some(HistoryReport {
            label: entry.label,
            ..report
        })
    }

    /// Rebuild/stop card runtime after a history step and restore the selection.
    fn sync_history(&mut self, entry: &history::Entry, direction: Direction) -> HistoryReport {
        let mut report = HistoryReport::default();
        for change in &entry.changes {
            let (node, appears) = match (direction, change) {
                (Direction::Backward, Change::NodeAdded(node)) => (node, false),
                (Direction::Backward, Change::NodeRemoved(node)) => (node, true),
                (Direction::Forward, Change::NodeAdded(node)) => (node, true),
                (Direction::Forward, Change::NodeRemoved(node)) => (node, false),
                _ => continue,
            };
            if appears {
                if self.runtime.get(&node.id).is_none() {
                    self.runtime
                        .insert(node.id.clone(), CardRuntime::for_node(node));
                }
                if node.is_markdown() {
                    if let Some(file) = node.file.clone() {
                        report.notes.push(file);
                    }
                }
                report.restored.push(node.id.clone());
            } else {
                if node.is_terminal() {
                    self.requests.push(CanvasRequest::TerminalClose {
                        id: node.id.clone(),
                    });
                } else if node.is_runner() {
                    self.requests.push(CanvasRequest::RunnerStop {
                        id: node.id.clone(),
                    });
                }
                if self.terminal_focus.as_ref() == Some(&node.id) {
                    self.terminal_focus = None;
                }
                self.runtime.remove(&node.id);
                report.removed.push(node.id.clone());
            }
        }

        // Restore the selection that belongs to this history state.
        let target = match direction {
            Direction::Backward => &entry.selection_before,
            Direction::Forward => &entry.selection_after,
        };
        self.selection = target
            .iter()
            .filter(|id| self.doc.node(id).is_some())
            .cloned()
            .collect();
        report
    }

    pub fn add_card(&mut self, node: CanvasNode, select: bool) -> NodeId {
        self.history_begin(EditKind::Discrete, "Новая карточка", None);
        let id = node.id.clone();
        self.runtime
            .insert(id.clone(), CardRuntime::for_node(&node));
        self.doc.nodes.push(node);
        if select {
            self.selection.clear();
            self.selection.insert(id.clone());
        }
        self.dirty = true;
        self.history_commit();
        id
    }

    pub fn add_markdown_card(&mut self, rel_path: impl Into<String>, at: WorldPos) -> NodeId {
        let node = CanvasNode::new_markdown(
            NodeId::new_random(),
            rel_path,
            at.x - 210.0,
            at.y - 170.0,
            420.0,
            340.0,
        );
        self.add_card(node, true)
    }

    pub fn add_text_card_at(&mut self, world: WorldPos) -> NodeId {
        let node = CanvasNode::new_text(
            NodeId::new_random(),
            world.x - 160.0,
            world.y - 110.0,
            320.0,
            220.0,
            "",
        );
        self.add_card(node, true)
    }

    /// Standalone scratchpad card at a world position (canvas context menu).
    pub fn add_scratchpad_card_at(&mut self, world: WorldPos) -> NodeId {
        let node = CanvasNode::new_scratchpad(
            NodeId::new_random(),
            world.x - 190.0,
            world.y - 150.0,
            380.0,
            300.0,
            "",
        );
        self.add_card(node, true)
    }

    pub fn add_terminal_card(&mut self, at: WorldPos) -> NodeId {
        self.add_terminal_card_with_command(at, "")
    }

    pub fn add_terminal_card_with_command(&mut self, at: WorldPos, command: &str) -> NodeId {
        let node = CanvasNode::new_terminal(
            NodeId::new_random(),
            command,
            at.x - 380.0,
            at.y - 240.0,
            760.0,
            480.0,
        );
        self.add_card(node, true)
    }

    pub fn focus_terminal(&mut self, id: &NodeId) {
        if self.doc.node(id).is_some_and(|node| node.is_terminal()) {
            self.terminal_focus = Some(id.clone());
            self.selection.clear();
            self.selection.insert(id.clone());
        }
    }

    pub fn terminal_focus_id(&self) -> Option<NodeId> {
        self.terminal_focus.clone()
    }

    pub fn add_runner_card(&mut self, at: WorldPos) -> NodeId {
        let node = CanvasNode::new_runner(
            NodeId::new_random(),
            "cargo test",
            at.x - 320.0,
            at.y - 220.0,
            640.0,
            440.0,
        );
        self.add_card(node, true)
    }

    pub fn add_text_card_centered(&mut self) -> NodeId {
        let center = self
            .camera
            .screen_to_world(self.last_viewport.center(), self.last_viewport);
        self.add_text_card_at(center)
    }

    pub fn add_terminal_centered(&mut self) -> NodeId {
        let center = self.viewport_center_world();
        self.add_terminal_card(center)
    }

    pub fn add_runner_centered(&mut self) -> NodeId {
        let center = self.viewport_center_world();
        self.add_runner_card(center)
    }

    pub fn take_requests(&mut self) -> Vec<CanvasRequest> {
        std::mem::take(&mut self.requests)
    }

    pub fn terminal_focused(&self) -> bool {
        self.terminal_focus.is_some()
    }

    pub fn set_terminal_snapshot(&mut self, id: &NodeId, snapshot: TerminalSnapshot) {
        if let Some(runtime) = self.runtime.get_mut(id) {
            runtime.terminal.snapshot = Some(snapshot);
            runtime.terminal.exited = None;
            runtime.terminal.error = None;
            runtime.terminal.spawn_requested = true;
            runtime.terminal.pid = runtime.terminal.pid.take();
        }
    }

    pub fn set_terminal_exited(&mut self, id: &NodeId, code: Option<u32>) {
        if let Some(runtime) = self.runtime.get_mut(id) {
            runtime.terminal.exited = Some(code);
            runtime.terminal.resize_due = None;
        }
        if self.terminal_focus.as_ref() == Some(id) {
            self.terminal_focus = None;
        }
    }

    pub fn set_terminal_spawned(&mut self, id: &NodeId, pid: Option<u32>) {
        if let Some(runtime) = self.runtime.get_mut(id) {
            runtime.terminal.pid = pid;
            runtime.terminal.spawn_requested = true;
        }
    }

    pub fn set_terminal_error(&mut self, id: &NodeId, message: impl Into<String>) {
        if let Some(runtime) = self.runtime.get_mut(id) {
            runtime.terminal.error = Some(message.into());
            runtime.terminal.exited = None;
        }
        if self.terminal_focus.as_ref() == Some(id) {
            self.terminal_focus = None;
        }
    }

    pub fn set_runner_started(&mut self, id: &NodeId) {
        if let Some(runtime) = self.runtime.get_mut(id) {
            runtime.runner.running = true;
            runtime.runner.output.clear();
            runtime.runner.exit = None;
            runtime.runner.error = None;
        }
    }

    pub fn set_runner_finished(
        &mut self,
        id: &NodeId,
        output: String,
        success: bool,
        code: Option<i32>,
    ) {
        if let Some(runtime) = self.runtime.get_mut(id) {
            runtime.runner.running = false;
            runtime.runner.output = output;
            runtime.runner.exit = code;
            if !success {
                runtime.runner.error = Some("команда завершилась с ошибкой".to_owned());
            }
        }
    }

    pub fn append_runner_output(&mut self, id: &NodeId, line: &str, _stderr: bool) {
        const LIMIT: usize = 200_000;
        if let Some(runtime) = self.runtime.get_mut(id) {
            if !runtime.runner.output.is_empty() {
                runtime.runner.output.push('\n');
            }
            runtime.runner.output.push_str(line);
            if runtime.runner.output.len() > LIMIT {
                let cut = runtime.runner.output.len() - LIMIT;
                let boundary = runtime
                    .runner
                    .output
                    .char_indices()
                    .find(|(index, _)| *index >= cut)
                    .map(|(index, _)| index)
                    .unwrap_or(cut);
                runtime.runner.output.drain(..boundary);
                runtime.runner.output.insert_str(0, "…\n");
            }
        }
    }

    pub fn finish_runner(&mut self, id: &NodeId, success: bool, code: Option<i32>) {
        if let Some(runtime) = self.runtime.get_mut(id) {
            runtime.runner.running = false;
            runtime.runner.exit = code;
            if !success && runtime.runner.error.is_none() {
                runtime.runner.error = Some("команда завершилась с ошибкой".to_owned());
            }
        }
    }

    pub fn set_runner_error(&mut self, id: &NodeId, message: impl Into<String>) {
        if let Some(runtime) = self.runtime.get_mut(id) {
            runtime.runner.running = false;
            runtime.runner.error = Some(message.into());
        }
    }

    pub fn set_runner_cancelled(&mut self, id: &NodeId) {
        if let Some(runtime) = self.runtime.get_mut(id) {
            runtime.runner.running = false;
        }
    }

    /// Return the scratchpad node, creating it next to existing content.
    pub fn ensure_scratchpad(&mut self) -> NodeId {
        if let Some(node) = self.doc.scratchpad() {
            return node.id.clone();
        }
        let anchor = self
            .doc
            .bounds()
            .map(|bounds| WorldPos::new(bounds.min.x - 380.0, bounds.min.y))
            .unwrap_or_else(|| WorldPos::new(-420.0, -260.0));
        let node =
            CanvasNode::new_scratchpad(NodeId::new_random(), anchor.x, anchor.y, 340.0, 320.0, "");
        // An implicit card is not a user action: keep it out of the history.
        self.without_history(|state| state.add_card(node, false))
    }

    pub fn scratchpad_id(&self) -> Option<NodeId> {
        self.doc.scratchpad().map(|node| node.id.clone())
    }

    /// Last canvas viewport (screen rect).
    pub fn viewport(&self) -> Rect {
        self.last_viewport
    }

    /// World position under the viewport center.
    pub fn viewport_center_world(&self) -> WorldPos {
        self.camera
            .screen_to_world(self.last_viewport.center(), self.last_viewport)
    }

    pub fn scratchpad_text(&self) -> &str {
        self.doc
            .scratchpad()
            .and_then(|node| node.text.as_deref())
            .unwrap_or_default()
    }

    pub fn scratchpad_text_mut(&mut self) -> Option<&mut String> {
        self.doc
            .scratchpad_mut()
            .and_then(|node| node.text.as_mut())
    }

    pub fn mark_dirty(&mut self) {
        self.dirty = true;
    }

    pub fn take_dirty(&mut self) -> bool {
        std::mem::take(&mut self.dirty)
    }

    pub fn select_all(&mut self) {
        self.selection = self.doc.nodes.iter().map(|node| node.id.clone()).collect();
    }

    pub fn clear_selection(&mut self) {
        self.selection.clear();
    }

    pub fn delete_selected(&mut self) -> bool {
        if self.selection.is_empty() {
            return false;
        }
        self.history_begin(EditKind::Discrete, "Удаление", None);
        let ids: Vec<NodeId> = self.selection.iter().cloned().collect();
        for id in &ids {
            if let Some(node) = self.doc.node(id) {
                if node.is_terminal() {
                    self.requests
                        .push(CanvasRequest::TerminalClose { id: id.clone() });
                } else if node.is_runner() {
                    self.requests
                        .push(CanvasRequest::RunnerStop { id: id.clone() });
                }
            }
            if self.terminal_focus.as_ref() == Some(id) {
                self.terminal_focus = None;
            }
            self.doc.remove_node(id);
            self.runtime.remove(id);
        }
        self.selection.clear();
        self.selected_edge = None;
        self.dirty = true;
        self.history_commit();
        true
    }

    /// Delete a single node through the same path as the Delete shortcut.
    pub fn delete_node(&mut self, id: &NodeId) -> bool {
        if self.doc.node(id).is_none() {
            return false;
        }
        self.selection.clear();
        self.selection.insert(id.clone());
        self.delete_selected()
    }

    /// Explicit card title (stored in the JSON Canvas `label` field).
    /// An empty value clears the override and restores the derived title.
    pub fn set_node_label(&mut self, id: &NodeId, label: &str) {
        if self.doc.node(id).is_none() {
            return;
        }
        self.history_begin(EditKind::Discrete, "Переименование", None);
        let Some(node) = self.doc.node_mut(id) else {
            return;
        };
        let label = label.trim();
        node.label = if label.is_empty() {
            None
        } else {
            Some(label.to_owned())
        };
        self.dirty = true;
        self.history_commit();
    }

    /// Copy a node next to the original. The copy keeps the same payload
    /// (file path / terminal command) but gets a fresh id and runtime, so a
    /// duplicated terminal or runner starts its own process.
    pub fn duplicate_node(&mut self, id: &NodeId) -> Option<NodeId> {
        let index = self.doc.nodes.iter().position(|node| node.id == *id)?;
        self.history_begin(EditKind::Discrete, "Дублирование", None);
        let mut node = self.doc.nodes[index].clone();
        node.id = NodeId::new_random();
        node.x += 36.0;
        node.y += 36.0;
        let new_id = node.id.clone();
        let runtime = CardRuntime::for_node(&node);
        self.doc.nodes.insert(index + 1, node);
        self.runtime.insert(new_id.clone(), runtime);
        self.selection.clear();
        self.selection.insert(new_id.clone());
        self.dirty = true;
        self.history_commit();
        Some(new_id)
    }

    /// Duplicate every selected card (+36,+36) and the links between the copies
    /// as one history record. The selection moves to the new cards.
    pub fn duplicate_selection(&mut self) -> bool {
        let ids: Vec<NodeId> = self.selection.iter().cloned().collect();
        if ids.is_empty() {
            return false;
        }
        self.start_transaction("Дублирование");
        let mut map: HashMap<NodeId, NodeId> = HashMap::new();
        let mut copies = Vec::with_capacity(ids.len());
        for id in &ids {
            let Some(node) = self.doc.node(id) else {
                continue;
            };
            let mut copy = node.clone();
            copy.id = NodeId::new_random();
            copy.x += 36.0;
            copy.y += 36.0;
            map.insert(id.clone(), copy.id.clone());
            copies.push(copy);
        }
        let mut created = Vec::with_capacity(copies.len());
        for copy in copies {
            let id = copy.id.clone();
            let runtime = CardRuntime::for_node(&copy);
            self.doc.nodes.push(copy);
            self.runtime.insert(id.clone(), runtime);
            created.push(id);
        }
        let duplicated_edges: Vec<CanvasEdge> = self
            .doc
            .edges
            .iter()
            .filter(|edge| map.contains_key(&edge.from_node) && map.contains_key(&edge.to_node))
            .filter_map(|edge| {
                let from = map.get(&edge.from_node)?;
                let to = map.get(&edge.to_node)?;
                let mut copy = edge.clone();
                copy.id = NodeId::new_random();
                copy.from_node = from.clone();
                copy.to_node = to.clone();
                Some(copy)
            })
            .collect();
        self.doc.edges.extend(duplicated_edges);
        self.selection = created.iter().cloned().collect();
        self.selected_edge = None;
        self.dirty = true;
        self.end_transaction();
        true
    }

    /// Snapshot the selected cards and the links that connect them.
    fn collect_clipboard(&self) -> CanvasClipboard {
        let nodes: Vec<CanvasNode> = self
            .doc
            .nodes
            .iter()
            .filter(|node| self.selection.contains(&node.id))
            .cloned()
            .collect();
        let ids: BTreeSet<&NodeId> = nodes.iter().map(|node| &node.id).collect();
        let edges = self
            .doc
            .edges
            .iter()
            .filter(|edge| ids.contains(&edge.from_node) && ids.contains(&edge.to_node))
            .cloned()
            .collect();
        CanvasClipboard { nodes, edges }
    }

    /// Copy the selection into the in-memory clipboard.
    pub fn copy_selection(&mut self) -> bool {
        let next = self.collect_clipboard();
        if next.is_empty() {
            return false;
        }
        self.clipboard = next;
        true
    }

    /// Copy the selection and delete it as one `Вырезание` history record.
    pub fn cut_selection(&mut self) -> bool {
        if self.selection.is_empty() && self.selected_edge.is_none() {
            return false;
        }
        let next = self.collect_clipboard();
        self.clipboard = next;
        let edge_only = self.selected_edge.clone();
        self.start_transaction("Вырезание");
        let removed_nodes = self.delete_selected();
        if !removed_nodes {
            if let Some(edge) = edge_only {
                self.remove_edge(&edge);
            }
        }
        self.end_transaction();
        true
    }

    /// Text for the OS clipboard: a readable summary plus JSON tagged `lms:cards`.
    pub fn clipboard_external_text(&self) -> String {
        self.clipboard.external_text()
    }

    pub fn clipboard_summary(&self) -> String {
        self.clipboard.summary()
    }

    pub fn clipboard_is_empty(&self) -> bool {
        self.clipboard.is_empty()
    }

    /// Paste the clipboard centred on `at` with fresh ids for cards and links.
    pub fn paste_clipboard(&mut self, at: WorldPos) -> Option<Vec<NodeId>> {
        if self.clipboard.is_empty() {
            return None;
        }
        let source = self.clipboard.clone();
        let center = clipboard_center(&source)?;
        let dx = at.x - center.x;
        let dy = at.y - center.y;

        self.start_transaction("Вставка");
        let mut map: HashMap<NodeId, NodeId> = HashMap::new();
        let mut pasted = Vec::with_capacity(source.nodes.len());
        for node in &source.nodes {
            let mut node = node.clone();
            let id = NodeId::new_random();
            map.insert(node.id.clone(), id.clone());
            node.id = id.clone();
            node.x += dx;
            node.y += dy;
            let runtime = CardRuntime::for_node(&node);
            self.doc.nodes.push(node);
            self.runtime.insert(id.clone(), runtime);
            pasted.push(id);
        }
        let mut edges = Vec::with_capacity(source.edges.len());
        for edge in &source.edges {
            let (Some(from), Some(to)) = (map.get(&edge.from_node), map.get(&edge.to_node)) else {
                continue;
            };
            let mut edge = edge.clone();
            edge.id = NodeId::new_random();
            edge.from_node = from.clone();
            edge.to_node = to.clone();
            edges.push(edge);
        }
        self.doc.edges.extend(edges);
        self.selection = pasted.iter().cloned().collect();
        self.selected_edge = None;
        self.dirty = true;
        self.end_transaction();
        Some(pasted)
    }

    /// Move the selection by a world-space delta, merged for 300 ms.
    pub fn nudge_selection(&mut self, dx: f64, dy: f64) -> bool {
        if self.selection.is_empty() {
            return false;
        }
        self.history_begin(EditKind::Nudge, "Сдвиг", None);
        for id in &self.selection {
            if let Some(node) = self.doc.node_mut(id) {
                node.x += dx;
                node.y += dy;
            }
        }
        self.dirty = true;
        true
    }

    /// Put the selection's bounding box centre into the viewport centre.
    pub fn center_selection(&mut self) -> bool {
        let mut bounds: Option<(f64, f64, f64, f64)> = None;
        for id in &self.selection {
            let Some(node) = self.doc.node(id) else {
                continue;
            };
            let (min_x, min_y, max_x, max_y) = bounds.get_or_insert((
                f64::INFINITY,
                f64::INFINITY,
                f64::NEG_INFINITY,
                f64::NEG_INFINITY,
            ));
            *min_x = min_x.min(node.x);
            *min_y = min_y.min(node.y);
            *max_x = max_x.max(node.x + node.width);
            *max_y = max_y.max(node.y + node.height);
        }
        let Some((min_x, min_y, max_x, max_y)) = bounds else {
            return false;
        };
        self.camera
            .set_center_immediate(WorldPos::new((min_x + max_x) * 0.5, (min_y + max_y) * 0.5));
        true
    }

    /// Stop the PTY process and drop the card (context menu action).
    pub fn close_terminal(&mut self, id: &NodeId) -> bool {
        if !self.doc.node(id).is_some_and(|node| node.is_terminal()) {
            return false;
        }
        self.history_begin(EditKind::Discrete, "Удаление", None);
        self.close_terminal_node(id);
        self.dirty = true;
        self.history_commit();
        true
    }

    fn close_terminal_node(&mut self, id: &NodeId) {
        self.requests
            .push(CanvasRequest::TerminalClose { id: id.clone() });
        if self.terminal_focus.as_ref() == Some(id) {
            self.terminal_focus = None;
        }
        self.doc.remove_node(id);
        self.runtime.remove(id);
        self.selection.remove(id);
    }

    /// Kill the running PTY and spawn a fresh one with the same command.
    pub fn restart_terminal(&mut self, id: &NodeId) -> bool {
        let Some(node) = self.doc.node(id) else {
            return false;
        };
        if !node.is_terminal() {
            return false;
        }
        let command = node.lms_command().unwrap_or("").to_owned();
        let Some(runtime) = self.runtime.get_mut(id) else {
            return false;
        };
        let cols = runtime.terminal.requested_cols;
        let rows = runtime.terminal.requested_rows;
        runtime.terminal.reset();
        runtime.terminal.requested_cols = cols;
        runtime.terminal.requested_rows = rows;
        runtime.terminal.target_cols = cols;
        runtime.terminal.target_rows = rows;
        runtime.terminal.grid_sent = Some((cols, rows));
        runtime.terminal.spawn_requested = true;
        self.requests.push(CanvasRequest::TerminalSpawn {
            id: id.clone(),
            command,
            cols,
            rows,
        });
        self.terminal_focus = Some(id.clone());
        self.selection.clear();
        self.selection.insert(id.clone());
        true
    }

    /// Visible terminal text, used by the Copy menu action.
    pub fn terminal_text(&self, id: &NodeId) -> Option<String> {
        self.runtime
            .get(id)
            .and_then(|runtime| runtime.terminal.snapshot.as_ref())
            .map(TerminalSnapshot::clipboard_text)
    }

    /// Body text of a note/scratchpad card, used by Send to Terminal/Agent.
    pub fn node_text(&self, id: &NodeId) -> Option<String> {
        let node = self.doc.node(id)?;
        let text = if node.is_markdown() {
            self.runtime
                .get(id)
                .map(|runtime| runtime.text.clone())
                .unwrap_or_default()
        } else {
            node.text.clone().unwrap_or_default()
        };
        (!text.trim().is_empty()).then_some(text)
    }

    /// Queue clipboard text for the terminal (Ctrl+V path, used by the menu).
    pub fn request_terminal_paste(&mut self, id: &NodeId, ctx: &egui::Context) -> bool {
        if !self.doc.node(id).is_some_and(|node| node.is_terminal()) {
            return false;
        }
        self.terminal_focus = Some(id.clone());
        self.pending_paste = Some((id.clone(), Instant::now()));
        ctx.send_viewport_cmd(ViewportCommand::RequestPaste);
        ctx.request_repaint();
        true
    }

    /// Create a link between an output port and an input port.
    ///
    /// Links are stored with the Obsidian `fromSide` / `toSide` fields plus an
    /// `lms` object that records the port contract. Workflow cards are also
    /// checked for port compatibility and for cycles; a rejected link returns
    /// the reason so the UI can show it.
    pub fn connect_ports(&mut self, from: &NodeId, to: &NodeId) -> Result<NodeId, String> {
        if let Some(reason) = self.link_rejection(from, to) {
            return Err(reason);
        }
        self.history_begin(EditKind::Discrete, "Связь", None);
        let id = NodeId::new_random();
        let mut edge = CanvasEdge::new(id.clone(), from.clone(), to.clone());
        edge.from_side = Some(NodeSide::Right);
        edge.to_side = Some(NodeSide::Left);
        edge.extra.insert(
            "lms".to_owned(),
            serde_json::json!({
                "kind": "link",
                "fromPort": "output",
                "toPort": "input",
            }),
        );
        self.doc.edges.push(edge);
        self.selected_edge = Some(id.clone());
        self.selection.clear();
        self.dirty = true;
        self.history_commit();
        Ok(id)
    }

    /// Why a link `from → to` cannot be created, if it cannot.
    ///
    /// Shared by `connect_ports` and by the drag preview, so the reason shown
    /// while dragging is exactly the reason the drop would fail.
    pub fn link_rejection(&self, from: &NodeId, to: &NodeId) -> Option<String> {
        if from == to {
            return Some("Нельзя связать карточку с собой".to_owned());
        }
        let Some(from_node) = self.doc.node(from) else {
            return Some("Карточка-источник не найдена".to_owned());
        };
        let Some(to_node) = self.doc.node(to) else {
            return Some("Карточка-приёмник не найдена".to_owned());
        };
        if from_node.node_type == NodeType::Group || to_node.node_type == NodeType::Group {
            return Some("Группы не участвуют в связях".to_owned());
        }
        if self
            .doc
            .edges
            .iter()
            .any(|edge| &edge.from_node == from && &edge.to_node == to)
        {
            return Some("Такая связь уже есть".to_owned());
        }
        // Port types are enforced only between workflow cards; links to a
        // terminal stay visual and are not validated.
        if let (Some(from_ports), Some(to_ports)) = (
            lms_types::ports_for(from_node),
            lms_types::ports_for(to_node),
        ) {
            if !lms_types::ports_compatible(&from_ports, &to_ports) {
                return Some(lms_types::incompatibility_reason(&from_ports, &to_ports));
            }
            if self.would_create_cycle(from, to) {
                return Some("Связь создала бы цикл (Loop Node появится в A2)".to_owned());
            }
        }
        None
    }

    /// Would `from → to` close a cycle among workflow cards?
    fn would_create_cycle(&self, from: &NodeId, to: &NodeId) -> bool {
        let is_workflow = |id: &NodeId| {
            self.doc
                .node(id)
                .is_some_and(|node| lms_types::ports_for(node).is_some())
        };
        let mut stack = vec![to.clone()];
        let mut seen = std::collections::BTreeSet::new();
        while let Some(current) = stack.pop() {
            if &current == from {
                return true;
            }
            if !seen.insert(current.clone()) {
                continue;
            }
            for edge in &self.doc.edges {
                if &edge.from_node != &current {
                    continue;
                }
                if !is_workflow(&edge.from_node) || !is_workflow(&edge.to_node) {
                    continue;
                }
                stack.push(edge.to_node.clone());
            }
        }
        false
    }

    /// Status of a card's last workflow run (UI only, never persisted).
    pub fn set_workflow_state(
        &mut self,
        id: &NodeId,
        state: card::CardWorkflowState,
        message: Option<String>,
        duration_ms: Option<u64>,
    ) {
        if let Some(runtime) = self.runtime.get_mut(id) {
            runtime.workflow.state = state;
            runtime.workflow.message = message;
            runtime.workflow.duration_ms = duration_ms;
        }
    }

    /// Drop "Running" markers after a run ends without a final report for a
    /// node (external cancel, failed sibling).
    pub fn clear_workflow_running(&mut self) {
        for runtime in self.runtime.values_mut() {
            if runtime.workflow.state == card::CardWorkflowState::Running {
                runtime.workflow.state = card::CardWorkflowState::Idle;
            }
        }
    }

    /// Take a pending user-facing notice (rejected link, run error, ...).
    pub fn take_notice(&mut self) -> Option<String> {
        self.notice.take()
    }

    pub fn remove_edge(&mut self, id: &NodeId) -> bool {
        if !self.doc.edges.iter().any(|edge| &edge.id == id) {
            return false;
        }
        self.history_begin(EditKind::Discrete, "Удаление связи", None);
        self.doc.edges.retain(|edge| &edge.id != id);
        if self.selected_edge.as_ref() == Some(id) {
            self.selected_edge = None;
        }
        self.dirty = true;
        self.history_commit();
        true
    }

    pub fn selected_edge_id(&self) -> Option<&NodeId> {
        self.selected_edge.as_ref()
    }

    pub fn select_edge(&mut self, id: &NodeId) {
        if self.doc.edges.iter().any(|edge| &edge.id == id) {
            self.selected_edge = Some(id.clone());
            self.selection.clear();
            self.terminal_focus = None;
        }
    }

    /// Delete the selected link, if any. Returns `false` when nothing is
    /// selected so callers can fall back to deleting nodes.
    pub fn delete_selected_edge(&mut self) -> bool {
        let Some(id) = self.selected_edge.clone() else {
            return false;
        };
        self.remove_edge(&id)
    }

    /// Link endpoints in screen space, used by tests and hit testing.
    pub fn edge_screen_points(&self, edge: &CanvasEdge, viewport: Rect) -> Option<[Pos2; 4]> {
        let from = self.doc.node(&edge.from_node)?;
        let to = self.doc.node(&edge.to_node)?;
        let from_rect = self
            .camera
            .world_to_screen_rect(from.world_rect(), viewport);
        let to_rect = self.camera.world_to_screen_rect(to.world_rect(), viewport);
        let start = links::side_pos(from_rect, edge.from_side.unwrap_or(NodeSide::Right));
        let end = links::side_pos(to_rect, edge.to_side.unwrap_or(NodeSide::Left));
        Some(links::curve_points(start, end))
    }

    pub fn select_node(&mut self, id: &NodeId, fly: bool) {
        if self.doc.node(id).is_none() {
            return;
        }
        self.selection.clear();
        self.selection.insert(id.clone());
        self.selected_edge = None;
        if fly {
            self.fly_to_node(id);
        }
    }

    pub fn fly_to_node(&mut self, id: &NodeId) {
        if let Some(node) = self.doc.node(id) {
            let bounds = node.world_rect();
            let zoom = self.camera.zoom().max(1.0);
            self.camera.fly_to(bounds.center(), zoom);
            self.highlight = Some(Highlight {
                id: id.clone(),
                since: Instant::now(),
            });
        }
    }

    pub fn highlight_node(&mut self, id: &NodeId) {
        self.highlight = Some(Highlight {
            id: id.clone(),
            since: Instant::now(),
        });
    }

    pub fn fit_camera(&mut self) {
        match self.doc.bounds() {
            Some(bounds) => self.camera.fit(bounds.expand(80.0), self.last_viewport),
            None => self.camera.fly_to(WorldPos::ZERO, 1.0),
        }
    }

    /// Apply freshly loaded markdown text to every node pointing at `rel_path`.
    pub fn apply_note_text(&mut self, rel_path: &str, text: &str) {
        for node in &self.doc.nodes {
            if node.file.as_deref() != Some(rel_path) {
                continue;
            }
            if let Some(runtime) = self.runtime.get_mut(&node.id) {
                if !runtime.dirty {
                    runtime.text = text.to_owned();
                    runtime.loaded = true;
                    runtime.error = None;
                }
            }
        }
    }

    pub fn set_note_error(&mut self, rel_path: &str, message: impl Into<String>) {
        let message = message.into();
        for node in &self.doc.nodes {
            if node.file.as_deref() == Some(rel_path) {
                if let Some(runtime) = self.runtime.get_mut(&node.id) {
                    runtime.loaded = false;
                    runtime.error = Some(message.clone());
                }
            }
        }
    }

    /// Markdown cards edited by the user, keyed by vault-relative path.
    pub fn dirty_notes(&self) -> Vec<(String, String)> {
        let mut map = BTreeMap::new();
        for node in self.doc.markdown_nodes() {
            if let (Some(file), Some(runtime)) = (node.file.as_ref(), self.runtime.get(&node.id)) {
                if runtime.dirty {
                    map.insert(file.clone(), runtime.text.clone());
                }
            }
        }
        map.into_iter().collect()
    }

    pub fn clear_notes_dirty(&mut self, rels: &[String]) {
        for node in &self.doc.nodes {
            if let Some(file) = node.file.as_ref() {
                if rels.iter().any(|rel| rel == file) {
                    if let Some(runtime) = self.runtime.get_mut(&node.id) {
                        runtime.dirty = false;
                    }
                }
            }
        }
    }

    pub fn node_at_screen(&self, pos: Pos2, viewport: Rect) -> Option<NodeId> {
        for node in self.doc.nodes.iter().rev() {
            let rect = self
                .camera
                .world_to_screen_rect(node.world_rect(), viewport);
            if node.node_type == NodeType::Group {
                let header = Rect::from_min_size(
                    rect.min,
                    vec2(
                        rect.width(),
                        (HEADER_WORLD * self.camera.zoom()).clamp(18.0, 84.0),
                    ),
                );
                if header.contains(pos) {
                    return Some(node.id.clone());
                }
            } else if rect.contains(pos) {
                return Some(node.id.clone());
            }
        }
        None
    }

    /// Draw links below the cards. Selection and the context menu are handled
    /// from `ui`, so nothing here depends on hover persistence.
    fn paint_links(&mut self, ui: &mut Ui, rect: Rect) {
        if self.doc.edges.is_empty() {
            return;
        }
        let painter = ui.painter_at(rect);
        let pointer = ui.ctx().input(|i| i.pointer.hover_pos());
        let mut hovering = false;
        for edge in &self.doc.edges {
            let Some(points) = self.edge_screen_points(edge, rect) else {
                continue;
            };
            let selected = self.selected_edge.as_ref() == Some(&edge.id);
            let threshold = if selected {
                links::EDGE_HIT_DISTANCE_SELECTED
            } else {
                links::EDGE_HIT_DISTANCE
            };
            let hovered = pointer
                .is_some_and(|position| links::distance_to_curve(points, position) <= threshold);
            hovering |= hovered;
            let color = if selected {
                self.palette.highlight
            } else if hovered {
                self.palette.accent
            } else {
                self.palette.text_faint
            };
            let width = if selected || hovered { 2.6 } else { 1.6 };
            links::paint_edge(&painter, points, color, width);
            links::paint_arrow(&painter, points, color);
        }
        if hovering {
            ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
        }
    }

    /// Link under the pointer, if any. The selected link is easier to grab.
    pub fn edge_at(&self, position: Pos2, rect: Rect) -> Option<NodeId> {
        let mut best: Option<(NodeId, f32)> = None;
        for edge in &self.doc.edges {
            let Some(points) = self.edge_screen_points(edge, rect) else {
                continue;
            };
            let distance = links::distance_to_curve(points, position);
            let threshold = if self.selected_edge.as_ref() == Some(&edge.id) {
                links::EDGE_HIT_DISTANCE_SELECTED
            } else {
                links::EDGE_HIT_DISTANCE
            };
            if distance <= threshold && best.as_ref().is_none_or(|(_, best)| distance < *best) {
                best = Some((edge.id.clone(), distance));
            }
        }
        best.map(|(id, _)| id)
    }

    /// Ports, link gestures and the drag preview.
    ///
    /// A gesture can start from either port, survives as an armed click, and
    /// the whole card is the drop area.
    fn handle_ports(&mut self, ui: &mut Ui, rect: Rect, lod: Lod) {
        let ctx = ui.ctx().clone();
        let painter = ui.painter_at(rect);
        let pointer = ctx.input(|i| i.pointer.hover_pos());
        let primary_pressed = ctx.input(|i| i.pointer.button_pressed(PointerButton::Primary));
        let primary_released = ctx.input(|i| i.pointer.button_released(PointerButton::Primary));
        let secondary_pressed = ctx.input(|i| i.pointer.button_pressed(PointerButton::Secondary));
        let ports_visible = lod != Lod::Zero;

        if ports_visible && primary_pressed && self.edge_drag.is_none() {
            if let Some(position) = pointer {
                if let Some((id, kind, center)) = self.port_at(position, rect) {
                    self.edge_drag = Some(EdgeDrag {
                        anchor: id,
                        kind,
                        cursor: center,
                        pressed_at: position,
                        moved: false,
                        armed: false,
                    });
                    self.selected_edge = None;
                    self.edge_menu = None;
                }
            }
        }

        if secondary_pressed {
            self.edge_drag = None;
        }

        let mut finish: Option<(NodeId, PortKind)> = None;
        if let Some(drag) = self.edge_drag.as_mut() {
            if let Some(position) = pointer {
                drag.cursor = position;
                if (position - drag.pressed_at).length() > 4.0 {
                    drag.moved = true;
                }
            }
            if primary_released {
                if drag.moved || drag.armed {
                    finish = Some((drag.anchor.clone(), drag.kind));
                } else {
                    // A short click arms the gesture: the line keeps following
                    // the cursor until the next click picks a card.
                    drag.armed = true;
                }
            }
            ctx.request_repaint();
        }
        if let Some((anchor, kind)) = finish {
            self.edge_drag = None;
            if let Some(position) = pointer {
                if let Some(target) = self.card_with_ports_at(position, rect) {
                    let (from, to) = match kind {
                        PortKind::Output => (anchor, target),
                        PortKind::Input => (target, anchor),
                    };
                    if let Err(reason) = self.connect_ports(&from, &to) {
                        self.notice = Some(reason);
                    }
                }
            }
        }

        if !ports_visible {
            return;
        }

        let drop = self.edge_drag.as_ref().and_then(|drag| {
            let position = pointer?;
            let target = self.card_with_ports_at(position, rect)?;
            let (from, to) = match drag.kind {
                PortKind::Output => (drag.anchor.clone(), target.clone()),
                PortKind::Input => (target.clone(), drag.anchor.clone()),
            };
            Some((target, self.link_rejection(&from, &to)))
        });

        // Every port card is outlined while a link is dragged, so the drop
        // areas are visible before the cursor reaches them.
        if self.edge_drag.is_some() {
            let radius =
                egui::CornerRadius::same((10.0 * self.camera.zoom()).clamp(3.0, 18.0) as u8);
            for node in &self.doc.nodes {
                if !links::node_has_ports(node) {
                    continue;
                }
                let screen = self.camera.world_to_screen_rect(node.world_rect(), rect);
                if !screen.intersects(rect) {
                    continue;
                }
                painter.rect_stroke(
                    screen.expand(2.0),
                    radius,
                    Stroke::new(1.0, self.palette.card_border_hover),
                    StrokeKind::Outside,
                );
            }
        }

        for node in &self.doc.nodes {
            if !links::node_has_ports(node) {
                continue;
            }
            let screen = self.camera.world_to_screen_rect(node.world_rect(), rect);
            if !screen.intersects(rect) {
                continue;
            }
            let is_anchor = self
                .edge_drag
                .as_ref()
                .is_some_and(|drag| drag.anchor == node.id);
            let target_reason = drop.as_ref().and_then(|(id, reason)| {
                if id == &node.id {
                    Some(reason.clone())
                } else {
                    None
                }
            });
            let is_target = drop.as_ref().is_some_and(|(id, _)| id == &node.id);
            if is_target {
                let color = if target_reason.is_some() {
                    self.palette.danger
                } else {
                    self.palette.highlight
                };
                painter.rect_stroke(
                    screen.expand(3.0),
                    egui::CornerRadius::same(
                        (10.0 * self.camera.zoom()).clamp(3.0, 18.0) as u8 + 3,
                    ),
                    Stroke::new(2.5, color),
                    StrokeKind::Outside,
                );
            }
            let drop_kind = self.edge_drag.as_ref().map(|drag| opposite(drag.kind));
            for kind in [PortKind::Input, PortKind::Output] {
                let center = links::port_pos(screen, kind);
                let hovered =
                    pointer.is_some_and(|position| links::port_hit_rect(center).contains(position));
                let drag_anchor_kind = self
                    .edge_drag
                    .as_ref()
                    .is_some_and(|drag| is_anchor && drag.kind == kind);
                let drop_port = is_target && drop_kind == Some(kind);
                let highlight = hovered || drag_anchor_kind || drop_port;
                links::paint_port(
                    &painter,
                    center,
                    kind,
                    if highlight {
                        self.palette.highlight
                    } else {
                        self.palette.accent
                    },
                    highlight,
                );
                // Claim the press above the card body so the port overhang
                // cannot place a text caret instead of a link gesture.
                let response = ui.interact(
                    links::port_hit_rect(center),
                    ui.scope_id()
                        .with(("lms-port", node.id.as_str(), kind.label())),
                    Sense::click_and_drag(),
                );
                if response.hovered() {
                    ctx.set_cursor_icon(CursorIcon::Crosshair);
                }
                if lod == Lod::Two && (hovered || drop_port) {
                    let (align, offset) = match kind {
                        PortKind::Input => (Align2::RIGHT_CENTER, vec2(-14.0, 0.0)),
                        PortKind::Output => (Align2::LEFT_CENTER, vec2(14.0, 0.0)),
                    };
                    painter.text(
                        center + offset,
                        align,
                        format!("{} · {}", kind.label(), links::node_port_label(node)),
                        FontId::proportional(11.0),
                        self.palette.text_weak,
                    );
                }
            }
        }

        if let Some(drag) = &self.edge_drag {
            let Some(anchor_node) = self.doc.node(&drag.anchor) else {
                return;
            };
            let anchor_screen = self
                .camera
                .world_to_screen_rect(anchor_node.world_rect(), rect);
            let anchor_pos = links::port_pos(anchor_screen, drag.kind);
            let mut end = drag.cursor;
            if let Some((target, _)) = &drop {
                if let Some(target_node) = self.doc.node(target) {
                    let target_screen = self
                        .camera
                        .world_to_screen_rect(target_node.world_rect(), rect);
                    end = links::port_pos(target_screen, opposite(drag.kind));
                }
            }
            let (start, end) = match drag.kind {
                PortKind::Output => (anchor_pos, end),
                PortKind::Input => (end, anchor_pos),
            };
            let color = match &drop {
                Some((_, Some(_))) => self.palette.danger,
                Some((_, None)) => self.palette.highlight,
                None => self.palette.accent,
            };
            let points = links::curve_points(start, end);
            links::paint_edge(&painter, points, color, 2.0);
            painter.circle_filled(end, 3.5, color);
            if let Some((_, Some(reason))) = &drop {
                if let Some(position) = pointer {
                    painter.text(
                        position + vec2(14.0, 18.0),
                        Align2::LEFT_TOP,
                        reason,
                        FontId::proportional(11.0),
                        self.palette.danger,
                    );
                }
            }
        }
    }

    /// Port of any card under the pointer (topmost card wins).
    fn port_at(&self, position: Pos2, rect: Rect) -> Option<(NodeId, PortKind, Pos2)> {
        self.doc.nodes.iter().rev().find_map(|node| {
            if !links::node_has_ports(node) {
                return None;
            }
            let screen = self.camera.world_to_screen_rect(node.world_rect(), rect);
            if !screen.intersects(rect) {
                return None;
            }
            for kind in [PortKind::Output, PortKind::Input] {
                let center = links::port_pos(screen, kind);
                if links::port_hit_rect(center).contains(position) {
                    return Some((node.id.clone(), kind, center));
                }
            }
            None
        })
    }

    /// Card with ports under the pointer (the whole card is the drop area).
    fn card_with_ports_at(&self, position: Pos2, rect: Rect) -> Option<NodeId> {
        self.doc.nodes.iter().rev().find_map(|node| {
            if !links::node_has_ports(node) {
                return None;
            }
            let screen = self.camera.world_to_screen_rect(node.world_rect(), rect);
            (screen.intersects(rect) && screen.contains(position)).then(|| node.id.clone())
        })
    }

    /// Start dragging the card (and the rest of the selection).
    ///
    /// The dragged set is selected and raised above the other cards in the
    /// document order, which is the paint order.
    fn begin_card_drag(&mut self, id: &NodeId) {
        self.history_begin(EditKind::Drag, "Перемещение", None);
        if !self.selection.contains(id) {
            self.selection.clear();
            self.selection.insert(id.clone());
        }
        let ids = self.selection.clone();
        let mut raised = Vec::new();
        let mut rest = Vec::new();
        for node in std::mem::take(&mut self.doc.nodes) {
            if ids.contains(&node.id) {
                raised.push(node);
            } else {
                rest.push(node);
            }
        }
        rest.extend(raised);
        self.doc.nodes = rest;
        self.card_drag = Some(CardDrag { ids });
    }

    /// Undo the drag with Escape: positions and paint order come back.
    fn cancel_card_drag(&mut self) -> bool {
        let had_drag = self.card_drag.take().is_some();
        if self.history.pending_matches(EditKind::Drag, None) {
            // The pending snapshot has the original positions and paint order.
            self.history_cancel();
            return true;
        }
        had_drag
    }

    /// Fixed-position link menu. It does not depend on the pointer staying
    /// near the curve, so moving to "Удалить связь" no longer closes it.
    fn show_edge_menu(&mut self, ctx: &egui::Context) {
        let Some(menu) = self.edge_menu.clone() else {
            return;
        };
        let Some(edge) = self
            .doc
            .edges
            .iter()
            .find(|edge| edge.id == menu.edge)
            .cloned()
        else {
            self.edge_menu = None;
            return;
        };
        let from = self
            .doc
            .node(&edge.from_node)
            .map(|node| node.title())
            .unwrap_or_default();
        let to = self
            .doc
            .node(&edge.to_node)
            .map(|node| node.title())
            .unwrap_or_default();
        let mut close = false;
        let mut delete = false;
        let area = egui::Area::new(egui::Id::unique("lms-edge-menu"))
            .order(egui::Order::Foreground)
            .fixed_pos(menu.anchor)
            .show(ctx, |ui| {
                egui::Frame::popup(ui.style()).show(ui, |ui| {
                    ui.set_min_width(190.0);
                    ui.label(RichText::new(format!("Связь: {from} → {to}")).small());
                    ui.separator();
                    if ui.button("Удалить связь").clicked() {
                        delete = true;
                    }
                });
            });
        let rect = area.response.rect;
        if ctx.input(|i| i.key_pressed(Key::Escape)) {
            close = true;
        }
        let clicked = ctx.input(|i| i.pointer.any_click());
        if clicked && ctx.cumulative_pass_nr() > menu.opened_pass {
            let outside = ctx
                .input(|i| i.pointer.interact_pos())
                .is_some_and(|position| !rect.contains(position));
            if outside {
                close = true;
            }
        }
        if delete {
            self.remove_edge(&menu.edge);
            close = true;
        }
        if close {
            self.edge_menu = None;
        }
    }

    /// Apply a right-click command collected from a card.
    fn apply_card_menu(&mut self, id: &NodeId, command: CardMenuCommand, ctx: &egui::Context) {
        match command {
            CardMenuCommand::Rename => {
                let Some(node) = self.doc.node(id) else {
                    return;
                };
                let buffer = node
                    .label
                    .clone()
                    .filter(|label| !label.trim().is_empty())
                    .unwrap_or_else(|| node.title());
                self.rename = Some(RenameDialog {
                    id: id.clone(),
                    buffer,
                    focus: true,
                });
            }
            CardMenuCommand::Duplicate => {
                self.duplicate_node(id);
            }
            CardMenuCommand::Delete => {
                self.delete_node(id);
            }
            CardMenuCommand::TerminalRestart => {
                self.restart_terminal(id);
            }
            CardMenuCommand::TerminalClose => {
                self.close_terminal(id);
            }
            CardMenuCommand::TerminalCopy => {
                if let Some(text) = self.terminal_text(id) {
                    if !text.is_empty() {
                        ctx.copy_text(text);
                    }
                }
            }
            CardMenuCommand::TerminalPaste => {
                self.request_terminal_paste(id, ctx);
            }
            CardMenuCommand::TerminalClear => {
                if self.doc.node(id).is_some_and(|node| node.is_terminal()) {
                    self.terminal_focus = Some(id.clone());
                    self.requests.push(CanvasRequest::TerminalInput {
                        id: id.clone(),
                        bytes: b"\x1b[H\x1b[2J\x1b[3J".to_vec(),
                    });
                }
            }
            CardMenuCommand::SendToTerminal => {
                if let Some(text) = self.node_text(id) {
                    self.requests.push(CanvasRequest::SendToTerminal {
                        source: id.clone(),
                        text,
                    });
                }
            }
            CardMenuCommand::SendToAgent => {
                if let Some(text) = self.node_text(id) {
                    self.requests.push(CanvasRequest::SendToAgent {
                        source: id.clone(),
                        text,
                    });
                }
            }
        }
        ctx.request_repaint();
    }

    /// Deliver a clipboard paste requested by the terminal menu.
    ///
    /// `ViewportCommand::RequestPaste` makes the integration emit
    /// `Event::Paste` on a later frame. The event is removed from the input
    /// queue so the focused-terminal path cannot deliver it twice.
    fn take_clipboard_paste(&mut self, ctx: &egui::Context) {
        let Some((id, requested)) = self.pending_paste.clone() else {
            return;
        };
        let pasted = ctx.input_mut(|input| {
            let index = input
                .events
                .iter()
                .position(|event| matches!(event, Event::Paste(_)))?;
            match input.events.remove(index) {
                Event::Paste(text) => Some(text),
                _ => None,
            }
        });
        if let Some(text) = pasted {
            self.pending_paste = None;
            let normalized = text.replace("\r\n", "\r").replace('\n', "\r");
            self.requests.push(CanvasRequest::TerminalInput {
                id,
                bytes: normalized.into_bytes(),
            });
        } else if requested.elapsed() > Duration::from_secs(2) {
            self.pending_paste = None;
        } else {
            ctx.request_repaint();
        }
    }

    /// Title editor opened from the card context menu.
    fn rename_dialog(&mut self, ctx: &egui::Context) {
        let Some(dialog) = self.rename.as_mut() else {
            return;
        };
        let mut commit = false;
        let mut cancel = false;
        egui::Window::new("Заголовок карточки")
            .id(egui::Id::unique("lms-rename-dialog"))
            .collapsible(false)
            .resizable(false)
            .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
            .show(ctx, |ui| {
                let response = ui.add(
                    egui::TextEdit::singleline(&mut dialog.buffer)
                        .desired_width(280.0)
                        .hint_text("Заголовок"),
                );
                if dialog.focus {
                    response.request_focus();
                    dialog.focus = false;
                }
                if response.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
                    commit = true;
                }
                if ui.input(|i| i.key_pressed(Key::Escape)) {
                    cancel = true;
                }
                ui.horizontal(|ui| {
                    if ui.button("Сохранить").clicked() {
                        commit = true;
                    }
                    if ui.button("Очистить").clicked() {
                        dialog.buffer.clear();
                        commit = true;
                    }
                    if ui.button("Отмена").clicked() {
                        cancel = true;
                    }
                });
            });
        if commit {
            if let Some(dialog) = self.rename.take() {
                self.set_node_label(&dialog.id, &dialog.buffer);
            }
        } else if cancel {
            self.rename = None;
        }
    }

    fn apply_card_selection(&mut self, id: &NodeId, shift: bool) {
        if self.terminal_focus.as_ref() != Some(id) {
            self.terminal_focus = None;
        }
        self.selected_edge = None;
        if shift {
            if !self.selection.remove(id) {
                self.selection.insert(id.clone());
            }
        } else if !self.selection.contains(id) {
            self.selection.clear();
            self.selection.insert(id.clone());
        }
    }

    fn apply_marquee(&mut self, rect: WorldRect, additive: bool) {
        if !additive {
            self.selection.clear();
        }
        for node in &self.doc.nodes {
            if node.world_rect().intersects(&rect) {
                self.selection.insert(node.id.clone());
            }
        }
    }

    /// Draw and run the canvas for one frame.
    pub fn ui(&mut self, ui: &mut Ui) -> CanvasStats {
        let available = ui.available_size();
        if available.x < 16.0 || available.y < 16.0 {
            return self.stats;
        }
        let (rect, bg_response) = ui.allocate_exact_size(available, Sense::click_and_drag());
        let ctx = ui.ctx().clone();
        self.take_clipboard_paste(&ctx);
        let dt = ctx.input(|i| i.stable_dt).clamp(0.0001, 0.25);
        let instant_fps = 1.0 / dt;
        self.fps_smoothed = if self.fps_smoothed <= 0.0 {
            instant_fps
        } else {
            self.fps_smoothed * 0.9 + instant_fps * 0.1
        };
        self.last_viewport = rect;

        let painter = ui.painter_at(rect);
        painter.rect_filled(rect, 0, self.palette.canvas_bg);
        grid::paint_canvas_edge(&painter, rect, &self.palette);

        let pointer = ctx.input(|i| i.pointer.hover_pos());
        let primary_down = ctx.input(|i| i.pointer.primary_down());
        let primary_pressed = ctx.input(|i| i.pointer.button_pressed(PointerButton::Primary));
        let double_clicked = ctx.input(|i| i.pointer.button_double_clicked(PointerButton::Primary));
        let middle_down = ctx.input(|i| i.pointer.middle_down());
        let secondary_pressed = ctx.input(|i| i.pointer.button_pressed(PointerButton::Secondary));
        let shift = ctx.input(|i| i.modifiers.shift);
        let ctrl = ctx.input(|i| i.modifiers.ctrl);
        let pointer_delta = ctx.input(|i| i.pointer.delta());
        let scroll = ctx.input(|i| i.smooth_scroll_delta);
        let zoom_delta = ctx.input(|i| i.zoom_delta());

        let over_canvas = pointer.is_some_and(|p| rect.contains(p));
        let minimap_rect = minimap::rect_for(rect, self.minimap_enabled);
        let over_minimap = pointer
            .zip(minimap_rect)
            .is_some_and(|(p, map)| map.contains(p));
        let over_card = pointer.is_some_and(|p| self.node_at_screen(p, rect).is_some());
        let over_edge = pointer.and_then(|p| self.edge_at(p, rect));
        let lod = Lod::from_zoom(self.camera.zoom());

        if self.terminal_focus.is_some()
            && ctx.input_mut(|i| i.consume_key(Modifiers::CTRL, Key::Escape))
        {
            self.terminal_focus = None;
            ctx.request_repaint();
        }
        if primary_pressed {
            if let Some(focus) = self.terminal_focus.clone() {
                let inside = pointer.is_some_and(|position| {
                    self.doc.node(&focus).is_some_and(|node| {
                        self.camera
                            .world_to_screen_rect(node.world_rect(), rect)
                            .contains(position)
                    })
                });
                if !inside {
                    self.terminal_focus = None;
                }
            }
        }

        // Zoom to cursor (wheel or pinch/ctrl-wheel).
        if over_canvas && !over_minimap && (!over_card || ctrl || lod != Lod::Two) {
            let anchor = pointer.unwrap_or_else(|| rect.center());
            if (zoom_delta - 1.0).abs() > 0.001 {
                self.camera.zoom_by(zoom_delta, anchor, rect);
            } else if scroll.y.abs() > 0.01 {
                let factor = (scroll.y * 0.0022).exp();
                self.camera.zoom_by(factor, anchor, rect);
            }
        }

        if self.camera.update(dt, rect) {
            ctx.request_repaint();
        }

        // Panning: middle mouse only. It wins over the marquee below and works
        // even when the cursor is above a card.
        if over_canvas && !over_minimap && middle_down {
            self.camera.pan_screen(pointer_delta);
            self.bg_drag = None;
            self.marquee_current = None;
            if self.card_drag.take().is_some() {
                // A middle-button pan ends the card drag; keep the move.
                self.dirty = true;
            }
            ctx.set_cursor_icon(CursorIcon::Grabbing);
        }

        // Link selection and the link menu are pointer gestures, not widgets,
        // so the menu keeps working after the cursor leaves the curve.
        if primary_pressed {
            if let Some(id) = &over_edge {
                self.select_edge(id);
            }
        }
        if secondary_pressed && over_canvas && !over_minimap {
            if let Some(id) = &over_edge {
                self.select_edge(id);
                if let Some(position) = pointer {
                    self.edge_menu = Some(EdgeMenu {
                        edge: id.clone(),
                        anchor: position,
                        opened_pass: ctx.cumulative_pass_nr(),
                    });
                }
            } else if !over_card {
                // Remember the world point of this right click: the menu may be
                // answered later, when the cursor has already moved.
                self.bg_menu_at = pointer.map(|p| self.camera.screen_to_world(p, rect));
            }
        }

        // Background drag start: always a marquee, never a pan.
        if primary_pressed
            && over_canvas
            && !over_minimap
            && !over_card
            && over_edge.is_none()
            && !middle_down
        {
            if let Some(p) = pointer {
                if !shift {
                    self.selection.clear();
                    self.terminal_focus = None;
                    self.selected_edge = None;
                }
                let world = self.camera.screen_to_world(p, rect);
                self.bg_drag = Some(BgDrag::Marquee {
                    start: world,
                    additive: shift,
                });
                self.marquee_current = Some(world);
            }
        }

        if let Some(drag) = self.bg_drag.take() {
            let mut keep = primary_down;
            match drag {
                BgDrag::Marquee { start, additive } => {
                    let mut moved = false;
                    if let Some(p) = pointer {
                        let world = self.camera.screen_to_world(p, rect);
                        moved = {
                            let a = self.camera.world_to_screen(start, rect);
                            (p - a).length() > 3.0
                        };
                        self.marquee_current = Some(world);
                    }
                    if !primary_down {
                        // A click without movement selects nothing.
                        if moved {
                            if let Some(end) = self.marquee_current {
                                self.apply_marquee(WorldRect::from_points(start, end), additive);
                            }
                        }
                        self.marquee_current = None;
                        keep = false;
                    }
                }
            }
            if keep {
                self.bg_drag = Some(drag);
            }
        } else {
            self.marquee_current = None;
        }

        // New card on double click over empty canvas.
        if double_clicked
            && over_canvas
            && !over_card
            && !over_minimap
            && over_edge.is_none()
            && !middle_down
        {
            if let Some(p) = pointer {
                let world = self.camera.screen_to_world(p, rect);
                self.add_text_card_at(world);
            }
        }

        // Background context menu (empty canvas only; cards and the minimap
        // register their own menus above this response). It is suppressed
        // while the link menu is open, otherwise both would appear at once.
        // The world point comes from the right-click, not the current cursor.
        if self.edge_menu.is_none() {
            bg_response.context_menu(|ui| {
                let world = self
                    .bg_menu_at
                    .unwrap_or_else(|| self.viewport_center_world());
                if ui.button("Новая карточка").clicked() {
                    self.add_text_card_at(world);
                    ui.close();
                }
                if ui.button("Терминал").clicked() {
                    self.add_terminal_card(world);
                    ui.close();
                }
                if ui.button("Runner").clicked() {
                    self.add_runner_card(world);
                    ui.close();
                }
                if ui
                    .button("Блокнот")
                    .on_hover_text("Быстрый блокнот отдельной карточкой")
                    .clicked()
                {
                    self.add_scratchpad_card_at(world);
                    ui.close();
                }
                ui.separator();
                if ui
                    .button("Вписать всё")
                    .on_hover_text("Показать все карточки (2)")
                    .clicked()
                {
                    self.fit_camera();
                    ui.close();
                }
                if ui
                    .button("Сброс зума (100%)")
                    .on_hover_text("Масштаб 1:1")
                    .clicked()
                {
                    self.camera.set_zoom_immediate(1.0);
                    ui.close();
                }
                ui.separator();
                if ui
                    .button("Демо-воркфлоу")
                    .on_hover_text("Trigger → Input → CLI Agent/Shell → Vault Write")
                    .clicked()
                {
                    self.requests
                        .push(CanvasRequest::InsertDemoWorkflow { at: world });
                    ui.close();
                }
                ui.separator();
                if ui.button("Выбрать всё").clicked() {
                    self.select_all();
                    ui.close();
                }
            });
        }

        // Keyboard shortcuts that belong to the canvas.
        if self.terminal_focus.is_none() && !ctx.egui_wants_keyboard_input() {
            if ctx.input_mut(|i| {
                i.consume_key(Modifiers::NONE, Key::Delete)
                    || i.consume_key(Modifiers::NONE, Key::Backspace)
            }) {
                if !self.delete_selected_edge() {
                    self.delete_selected();
                }
            }
            if ctx.input_mut(|i| i.consume_key(Modifiers::COMMAND, Key::A)) {
                self.select_all();
            }
        }
        if self.terminal_focus.is_none()
            && ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape))
        {
            // Escape first cancels the gesture in progress (and restores the
            // dragged cards), then clears the selection.
            let cancelled_drag = self.cancel_card_drag();
            let cancelled = cancelled_drag || self.edge_drag.is_some() || self.edge_menu.is_some();
            self.edge_drag = None;
            self.edge_menu = None;
            if !cancelled {
                self.selection.clear();
                self.selected_edge = None;
            }
            self.bg_drag = None;
            self.marquee_current = None;
        }

        // Grid + culled cards.
        let grid_start = Instant::now();
        if self.show_grid {
            grid::paint(&painter, rect, &self.camera, &self.palette);
        }
        let grid_ms = grid_start.elapsed().as_secs_f32() * 1000.0;

        let links_start = Instant::now();
        self.paint_links(ui, rect);
        let mut links_ms = links_start.elapsed().as_secs_f32() * 1000.0;

        let visible_world = self.camera.visible_world(rect);
        let mut order: Vec<usize> = self
            .doc
            .nodes
            .iter()
            .enumerate()
            .filter(|(_, node)| node.world_rect().intersects(&visible_world))
            .map(|(index, _)| index)
            .collect();
        // Groups are containers and must be painted first.
        order.sort_by_key(|&index| u8::from(self.doc.nodes[index].node_type != NodeType::Group));

        let zoom = self.camera.zoom().max(0.001);
        let mut changed_doc = false;
        let mut selection_action: Option<(NodeId, bool)> = None;
        let mut dragged: Option<(NodeId, Vec2)> = None;
        let mut resize_start: Option<NodeId> = None;
        let mut text_edit: Option<(NodeId, Option<CanvasNode>)> = None;
        let mut command_edit: Option<(NodeId, Option<String>)> = None;
        let mut preset_edit: Option<(NodeId, String)> = None;
        let mut resizes: Vec<(NodeId, f32, f32)> = Vec::new();
        let mut runner_command_update: Option<(NodeId, String)> = None;
        let mut restart_request: Option<NodeId> = None;
        let mut card_menu: Option<(NodeId, CardMenuCommand)> = None;
        let terminal_focused = self.terminal_focus.clone();
        let mut cards_ms = 0.0f32;
        let mut terminal_ms = 0.0f32;
        let mut markdown_ms = 0.0f32;

        for index in order.iter().copied() {
            let card_start = Instant::now();
            let is_terminal = self.doc.nodes[index].is_terminal();
            let is_markdown = self.doc.nodes[index].is_markdown();
            let id = self.doc.nodes[index].id.clone();
            let selected = self.selection.contains(&id);
            let highlighted = self
                .highlight
                .as_ref()
                .is_some_and(|highlight| highlight.id == id);
            if !self.runtime.contains_key(&id) {
                let runtime = CardRuntime::for_node(&self.doc.nodes[index]);
                self.runtime.insert(id.clone(), runtime);
            }
            let outcome = {
                let node = &mut self.doc.nodes[index];
                let Some(runtime) = self.runtime.get_mut(&id) else {
                    continue;
                };
                card::show_card(
                    ui,
                    rect,
                    &self.camera,
                    node,
                    runtime,
                    &mut self.cache,
                    &self.palette,
                    lod,
                    selected,
                    highlighted,
                    terminal_focused.as_ref() == Some(&id),
                    &self.agents,
                )
            };

            // Terminal/runner state produced by the card.
            {
                let is_terminal = self.doc.nodes[index].is_terminal();
                let command = self.doc.nodes[index].lms_command().unwrap_or("").to_owned();
                let Some(runtime) = self.runtime.get_mut(&id) else {
                    continue;
                };
                if let Some((cols, rows)) = outcome.terminal_grid {
                    if runtime.terminal.target_cols != cols || runtime.terminal.target_rows != rows
                    {
                        runtime.terminal.target_cols = cols;
                        runtime.terminal.target_rows = rows;
                        runtime.terminal.requested_cols = cols;
                        runtime.terminal.requested_rows = rows;
                        let target = (cols, rows);
                        if runtime.terminal.spawn_requested
                            && runtime.terminal.grid_sent != Some(target)
                        {
                            runtime.terminal.resize_due =
                                Some(Instant::now() + TERMINAL_RESIZE_DEBOUNCE);
                        } else if runtime.terminal.grid_sent == Some(target) {
                            runtime.terminal.resize_due = None;
                        }
                    }
                }
                if outcome.terminal_clicked {
                    ui.ctx().memory_mut(|memory| memory.stop_text_input());
                    self.terminal_focus = Some(id.clone());
                    selection_action = Some((id.clone(), shift));
                }
                if outcome.terminal_restart {
                    restart_request = Some(id.clone());
                }
                if let Some(preset) = outcome.terminal_preset {
                    let cols = runtime.terminal.requested_cols;
                    let rows = runtime.terminal.requested_rows;
                    let previous = self.doc.nodes[index].lms_command().unwrap_or("").to_owned();
                    self.doc.nodes[index].set_lms_command(preset.clone());
                    preset_edit = Some((id.clone(), previous));
                    runtime.terminal.reset();
                    runtime.terminal.requested_cols = cols;
                    runtime.terminal.requested_rows = rows;
                    runtime.terminal.target_cols = cols;
                    runtime.terminal.target_rows = rows;
                    runtime.terminal.grid_sent = Some((cols, rows));
                    runtime.terminal.spawn_requested = true;
                    self.requests.push(CanvasRequest::TerminalSpawn {
                        id: id.clone(),
                        command: preset,
                        cols,
                        rows,
                    });
                    changed_doc = true;
                }
                if outcome.send_to_agent {
                    let text = if self.doc.nodes[index].is_markdown() {
                        runtime.text.clone()
                    } else {
                        self.doc.nodes[index].text.clone().unwrap_or_default()
                    };
                    if !text.trim().is_empty() {
                        self.requests.push(CanvasRequest::SendToAgent {
                            source: id.clone(),
                            text,
                        });
                    }
                }
                if outcome.terminal_scroll != 0 {
                    self.requests.push(CanvasRequest::TerminalScroll {
                        id: id.clone(),
                        delta: outcome.terminal_scroll,
                    });
                }
                if is_terminal
                    && !runtime.terminal.spawn_requested
                    && runtime.terminal.error.is_none()
                    && runtime.terminal.exited.is_none()
                {
                    runtime.terminal.spawn_requested = true;
                    let cols = runtime.terminal.requested_cols;
                    let rows = runtime.terminal.requested_rows;
                    runtime.terminal.grid_sent = Some((cols, rows));
                    runtime.terminal.resize_due = None;
                    self.requests.push(CanvasRequest::TerminalSpawn {
                        id: id.clone(),
                        command,
                        cols,
                        rows,
                    });
                }
                if outcome.runner_run {
                    runtime.runner.running = true;
                    runtime.runner.output.clear();
                    runtime.runner.exit = None;
                    runtime.runner.error = None;
                    self.requests.push(CanvasRequest::RunnerRun {
                        id: id.clone(),
                        command: runtime.runner.command.clone(),
                    });
                }
                if outcome.runner_stop {
                    runtime.runner.running = false;
                    self.requests
                        .push(CanvasRequest::RunnerStop { id: id.clone() });
                }
                if outcome.runner_command_changed {
                    runner_command_update = Some((id.clone(), runtime.runner.command.clone()));
                    if outcome.command_before.is_some() && command_edit.is_none() {
                        command_edit = Some((id.clone(), outcome.command_before.clone()));
                    }
                }
                if outcome.workflow_run {
                    self.requests.push(CanvasRequest::WorkflowRun {
                        trigger: id.clone(),
                    });
                }
                if outcome.workflow_stop {
                    self.requests.push(CanvasRequest::WorkflowStop {
                        trigger: id.clone(),
                    });
                }
            }

            if outcome.drag_delta != Vec2::ZERO || outcome.drag_started {
                dragged = Some((id.clone(), outcome.drag_delta));
            }
            if outcome.resize_started {
                resize_start = Some(id.clone());
            }
            if outcome.resize_delta != Vec2::ZERO {
                resizes.push((
                    id.clone(),
                    outcome.resize_delta.x / zoom,
                    outcome.resize_delta.y / zoom,
                ));
                changed_doc = true;
            }
            if outcome.changed_node_text {
                changed_doc = true;
                if text_edit.is_none() {
                    text_edit = Some((id.clone(), outcome.node_before.clone()));
                }
            }
            if outcome.clicked {
                selection_action = Some((id.clone(), shift));
            }
            if let Some(menu) = outcome.menu {
                card_menu = Some((id.clone(), menu));
            }

            let card_ms = card_start.elapsed().as_secs_f32() * 1000.0;
            cards_ms += card_ms;
            if is_terminal {
                terminal_ms += card_ms;
            } else if is_markdown {
                markdown_ms += card_ms;
            }
        }

        self.flush_terminal_resizes(&ctx);

        if let Some(id) = resize_start {
            self.history_begin(EditKind::Resize, "Изменение размера", Some(id));
        }
        for (id, dw, dh) in resizes {
            if let Some(node) = self.doc.node_mut(&id) {
                node.width = (node.width + f64::from(dw)).max(MIN_NODE_WIDTH);
                node.height = (node.height + f64::from(dh)).max(MIN_NODE_HEIGHT);
            }
        }
        if let Some((id, shift)) = selection_action {
            self.apply_card_selection(&id, shift);
        }

        // Card dragging: the dragged card (and the rest of the selection) is
        // raised on the first frame and moves as one group. The whole gesture is
        // one history record; Escape restores positions and paint order.
        if let Some((id, delta)) = dragged {
            if self.card_drag.is_none() {
                self.begin_card_drag(&id);
            }
            if delta != Vec2::ZERO {
                let (dx, dy) = (delta.x / zoom, delta.y / zoom);
                let ids: Vec<NodeId> = self
                    .card_drag
                    .as_ref()
                    .map(|drag| drag.ids.iter().cloned().collect())
                    .unwrap_or_default();
                for node_id in ids {
                    if let Some(node) = self.doc.node_mut(&node_id) {
                        node.x += f64::from(dx);
                        node.y += f64::from(dy);
                    }
                }
            }
        }
        if self.card_drag.is_some() && !primary_down {
            self.card_drag = None;
            self.dirty = true;
            self.history_commit();
        }
        if self.history.pending_kind() == Some(EditKind::Resize) && !primary_down {
            self.history_commit();
        }

        if let Some(id) = restart_request {
            self.restart_terminal(&id);
        }
        if let Some((id, command)) = card_menu {
            self.apply_card_menu(&id, command, &ctx);
        }
        if let Some((id, command)) = runner_command_update {
            if let Some(node) = self.doc.node_mut(&id) {
                node.set_lms_command(command);
            }
            changed_doc = true;
            if let Some((_, before)) = command_edit.take() {
                self.begin_command_history(&id, before);
            }
        }
        if let Some((id, before)) = text_edit {
            self.begin_text_history(&id, before);
        }
        if let Some((id, before)) = preset_edit {
            self.history_commit();
            let mut snapshot = self.doc.clone();
            if let Some(slot) = snapshot.node_mut(&id) {
                slot.set_lms_command(before);
            }
            self.history.begin_with_snapshot(
                snapshot,
                &self.selection,
                EditKind::Discrete,
                "Пресет терминала",
                Some(id),
            );
            self.history_commit();
        }
        if changed_doc {
            self.dirty = true;
        }

        // Terminal keyboard input is captured while the card is focused, at any
        // LOD; zooming out must not drop the shell focus.
        if let Some(focus) = self.terminal_focus.clone() {
            if self.doc.node(&focus).is_none() {
                self.terminal_focus = None;
            } else {
                let bytes = collect_terminal_input(&ctx);
                if !bytes.is_empty() {
                    self.requests
                        .push(CanvasRequest::TerminalInput { id: focus, bytes });
                }
                ctx.request_repaint_after(std::time::Duration::from_millis(500));
            }
        }

        // Ports and link dragging paint above the cards.
        let ports_start = Instant::now();
        self.handle_ports(ui, rect, lod);
        links_ms += ports_start.elapsed().as_secs_f32() * 1000.0;

        // Marquee overlay.
        if let Some(BgDrag::Marquee { start, .. }) = self.bg_drag {
            if let Some(current) = self.marquee_current {
                let selection_rect = self
                    .camera
                    .world_to_screen_rect(WorldRect::from_points(start, current), rect);
                painter.rect_filled(selection_rect, 2, self.palette.marquee_fill);
                painter.rect_stroke(
                    selection_rect,
                    2,
                    Stroke::new(1.0, self.palette.marquee_stroke),
                    StrokeKind::Inside,
                );
            }
        }

        // Minimap.
        let minimap_start = Instant::now();
        if let Some(map_rect) = minimap_rect {
            let response = minimap::show(
                &painter,
                ui,
                map_rect,
                &self.doc,
                &self.camera,
                rect,
                &self.palette,
                &self.selection,
            );
            if response.clicked() || response.dragged() {
                if let Some(p) = ctx.input(|i| i.pointer.interact_pos()) {
                    let target = minimap::target_center(map_rect, &self.doc, &self.camera, rect, p);
                    if response.dragged() {
                        self.camera.set_center_immediate(target);
                    } else {
                        self.camera.fly_to(target, self.camera.zoom());
                    }
                }
            }
        }

        // Hints.
        let minimap_ms = minimap_start.elapsed().as_secs_f32() * 1000.0;
        painter.text(
            pos2(rect.left() + 14.0, rect.bottom() - 12.0),
            Align2::LEFT_BOTTOM,
            AUTOSAVE_HINT,
            FontId::proportional(11.0),
            self.palette.text_faint,
        );

        // Highlight expiry.
        if let Some(highlight) = &self.highlight {
            if highlight.since.elapsed().as_secs_f32() > 1.8 {
                self.highlight = None;
            } else {
                ctx.request_repaint();
            }
        }

        if self.camera.is_animating() {
            ctx.request_repaint();
        }

        // Text and command edits merge into one record until the field loses
        // focus or the user pauses for the merge window.
        if matches!(
            self.history.pending_kind(),
            Some(EditKind::Text | EditKind::Command)
        ) {
            let focused = ctx.memory(|memory| memory.focused().is_some());
            if !focused || self.history.pending_idle() >= TEXT_MERGE_WINDOW {
                self.history_commit();
            } else {
                ctx.request_repaint_after(TEXT_MERGE_WINDOW - self.history.pending_idle());
            }
        }
        // A burst of arrow-key nudges is one record.
        if self.history.pending_kind() == Some(EditKind::Nudge) {
            let idle = self.history.pending_idle();
            if idle >= NUDGE_MERGE_WINDOW {
                self.history_commit();
            } else {
                ctx.request_repaint_after(NUDGE_MERGE_WINDOW - idle);
            }
        }

        self.rename_dialog(&ctx);
        self.show_edge_menu(&ctx);

        self.stats = CanvasStats {
            total_nodes: self.doc.nodes.len(),
            visible_nodes: order.len(),
            selected_nodes: self.selection.len(),
            edges: self.doc.edges.len(),
            lod,
            zoom,
            fps: self.fps_smoothed,
            grid_ms,
            cards_ms,
            terminal_ms,
            markdown_ms,
            minimap_ms,
            links_ms,
        };
        self.stats
    }

    /// Screen rectangle of a node (used by the Spotlight radar).
    pub fn node_screen_rect(&self, id: &NodeId, viewport: Rect) -> Option<Rect> {
        self.doc.node(id).map(|node| {
            self.camera
                .world_to_screen_rect(node.world_rect(), viewport)
        })
    }

    pub fn markdown_kind_label(node: &CanvasNode) -> &'static str {
        if node.lms_kind == Some(LmsKind::Scratchpad) {
            "scratchpad"
        } else if node.is_markdown() {
            "markdown"
        } else {
            "canvas"
        }
    }

    /// Used by the app to tint the status bar.
    pub fn accent(&self) -> Color32 {
        self.palette.accent
    }
}

fn opposite(kind: PortKind) -> PortKind {
    match kind {
        PortKind::Input => PortKind::Output,
        PortKind::Output => PortKind::Input,
    }
}

fn collect_terminal_input(ctx: &egui::Context) -> Vec<u8> {
    let mut out = Vec::new();
    ctx.input_mut(|input| {
        let events = std::mem::take(&mut input.events);
        for event in &events {
            match event {
                Event::Text(text) => out.extend_from_slice(text.as_bytes()),
                Event::Paste(text) => {
                    let normalized = text.replace("\r\n", "\r").replace('\n', "\r");
                    out.extend_from_slice(normalized.as_bytes());
                }
                // egui-winit turns Ctrl+C / Ctrl+X into clipboard events; the
                // shell expects the raw control characters.
                Event::Copy => out.push(0x03),
                Event::Cut => out.push(0x18),
                Event::Key {
                    key,
                    pressed: true,
                    modifiers,
                    ..
                } => {
                    if modifiers.ctrl && !modifiers.alt {
                        if matches!(key, Key::Space) {
                            out.push(0);
                            continue;
                        }
                        if matches!(key, Key::OpenBracket) {
                            out.push(0x1b);
                            continue;
                        }
                        if matches!(key, Key::V) {
                            // Ctrl+V is delivered as Event::Paste by the
                            // integration; do not also send SYN.
                            continue;
                        }
                        if matches!(key, Key::C | Key::X) {
                            // Delivered as Event::Copy / Event::Cut.
                            continue;
                        }
                        let name = key.name();
                        if let Some(ch) = name.chars().next() {
                            if ch.is_ascii_alphabetic() {
                                out.push((ch.to_ascii_uppercase() as u8) & 0x1f);
                                continue;
                            }
                        }
                    }
                    let sequence: Option<&[u8]> = match key {
                        Key::Enter => Some(b"\r"),
                        Key::Backspace => Some(&[0x7f]),
                        Key::Tab if modifiers.shift => Some(b"\x1b[Z"),
                        Key::Tab => Some(b"\t"),
                        Key::Escape => Some(&[0x1b]),
                        Key::ArrowUp => Some(b"\x1b[A"),
                        Key::ArrowDown => Some(b"\x1b[B"),
                        Key::ArrowRight => Some(b"\x1b[C"),
                        Key::ArrowLeft => Some(b"\x1b[D"),
                        Key::Home => Some(b"\x1b[H"),
                        Key::End => Some(b"\x1b[F"),
                        Key::PageUp => Some(b"\x1b[5~"),
                        Key::PageDown => Some(b"\x1b[6~"),
                        Key::Insert => Some(b"\x1b[2~"),
                        Key::Delete => Some(b"\x1b[3~"),
                        _ => None,
                    };
                    if let Some(sequence) = sequence {
                        out.extend_from_slice(sequence);
                    }
                }
                _ => {}
            }
        }
    });
    out
}

fn clipboard_center(clipboard: &CanvasClipboard) -> Option<WorldPos> {
    let mut min_x = f64::INFINITY;
    let mut min_y = f64::INFINITY;
    let mut max_x = f64::NEG_INFINITY;
    let mut max_y = f64::NEG_INFINITY;
    for node in &clipboard.nodes {
        min_x = min_x.min(node.x);
        min_y = min_y.min(node.y);
        max_x = max_x.max(node.x + node.width);
        max_y = max_y.max(node.y + node.height);
    }
    if clipboard.nodes.is_empty() {
        return None;
    }
    Some(WorldPos::new((min_x + max_x) * 0.5, (min_y + max_y) * 0.5))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_state() -> CanvasState {
        let mut state = CanvasState::new();
        let mut doc = CanvasFile::new_empty();
        doc.nodes.push(CanvasNode::new_scratchpad(
            NodeId::new("scratch").expect("id"),
            -420.0,
            -240.0,
            340.0,
            300.0,
            "# Мысли\nкириллица ✓",
        ));
        doc.nodes.push(CanvasNode::new_markdown(
            NodeId::new("note").expect("id"),
            "План_MVP.md",
            0.0,
            -240.0,
            420.0,
            340.0,
        ));
        doc.nodes.push(CanvasNode::new_link(
            NodeId::new("link").expect("id"),
            "https://jsoncanvas.org",
            500.0,
            0.0,
            260.0,
            120.0,
        ));
        doc.nodes.push(CanvasNode::new_group(
            NodeId::new("group").expect("id"),
            "MVP",
            -480.0,
            -320.0,
            1300.0,
            760.0,
        ));
        state.set_doc(doc);
        state.apply_note_text("План_MVP.md", "# План MVP\n\n1. Canvas\n2. Spotlight");
        state
    }

    #[test]
    fn renders_every_lod_without_panicking() {
        let mut state = sample_state();
        for zoom in [0.2_f32, 0.6, 1.0, 2.2] {
            state.camera.set_zoom_immediate(zoom);
            let mut stats = CanvasStats::default();
            egui::__run_test_ui(|ui| {
                stats = state.ui(ui);
            });
            assert_eq!(stats.total_nodes, 4);
            assert!(stats.visible_nodes >= 1, "zoom {zoom}");
            assert!((stats.zoom - zoom).abs() < 1e-3);
        }
        assert!(!state.dirty, "plain rendering must not dirty the document");
    }

    #[test]
    fn terminal_and_runner_cards_render_and_request_pty() {
        use lms_pty::TerminalSnapshot;

        let mut state = CanvasState::new();
        let world = WorldPos::new(0.0, 0.0);
        let terminal = state.add_terminal_card(world);
        let runner = state.add_runner_card(world);
        state.camera.set_zoom_immediate(1.2);

        let mut stats = CanvasStats::default();
        egui::__run_test_ui(|ui| {
            stats = state.ui(ui);
        });
        assert_eq!(stats.total_nodes, 2);
        assert!(stats.visible_nodes >= 1);
        let requests = state.take_requests();
        assert!(
            requests
                .iter()
                .any(|request| matches!(request, CanvasRequest::TerminalSpawn { .. }))
        );
        assert!(state.doc.node(&runner).is_some());
        assert!(!state.terminal_focused());

        state.set_terminal_snapshot(&terminal, TerminalSnapshot::empty(100, 30));

        // Second frame after spawn: snapshot rendering must not request another
        // spawn, and focus can be cleared without panicking.
        egui::__run_test_ui(|ui| {
            let _ = state.ui(ui);
        });
        assert!(
            !state
                .take_requests()
                .iter()
                .any(|request| matches!(request, CanvasRequest::TerminalSpawn { .. }))
        );
    }

    #[test]
    fn runner_command_edits_persist_into_the_canvas_node() {
        let mut state = CanvasState::new();
        let runner = state.add_runner_card(WorldPos::new(0.0, 0.0));
        state.camera.set_zoom_immediate(1.2);
        let runtime = state.runtime.get_mut(&runner).expect("runner runtime");
        runtime.runner.command = "cargo check".to_owned();
        runtime.runner.output = "ok".to_owned();
        // Simulate the card outcome path used by the canvas.
        if let Some(node) = state.doc.node_mut(&runner) {
            node.set_lms_command("cargo check");
        }
        assert_eq!(
            state.doc.node(&runner).and_then(|node| node.lms_command()),
            Some("cargo check")
        );
    }

    #[test]
    fn terminal_input_maps_text_special_keys_and_ctrl() {
        let ctx = egui::Context::default();
        let mut raw = egui::RawInput::default();
        raw.events.push(egui::Event::Text("привет".to_owned()));
        raw.events.push(egui::Event::Key {
            key: Key::Enter,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::NONE,
        });
        raw.events.push(egui::Event::Key {
            key: Key::C,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::CTRL,
        });
        // egui-winit also emits the clipboard event for Ctrl+C; the shell must
        // get exactly one 0x03.
        raw.events.push(egui::Event::Copy);
        let mut bytes = Vec::new();
        let mut output = ctx.run_ui(raw, |_ui| {
            bytes = collect_terminal_input(&ctx);
        });
        output.textures_delta.clear();
        assert_eq!(
            bytes,
            b"\xd0\xbf\xd1\x80\xd0\xb8\xd0\xb2\xd0\xb5\xd1\x82\r\x03"
        );
    }

    #[test]
    fn terminal_input_maps_space_tab_escape_and_ctrl_c() {
        let ctx = egui::Context::default();
        let mut raw = egui::RawInput::default();
        raw.events.push(egui::Event::Text(" ".to_owned()));
        for (key, modifiers) in [
            (Key::Tab, Modifiers::NONE),
            (Key::Escape, Modifiers::NONE),
            (Key::C, Modifiers::CTRL),
            (Key::X, Modifiers::CTRL),
        ] {
            raw.events.push(egui::Event::Key {
                key,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers,
            });
        }
        raw.events.push(egui::Event::Copy);
        raw.events.push(egui::Event::Cut);
        let mut bytes = Vec::new();
        let mut output = ctx.run_ui(raw, |_ui| {
            bytes = collect_terminal_input(&ctx);
        });
        output.textures_delta.clear();
        assert_eq!(bytes, b" \t\x1b\x03\x18");
    }

    #[test]
    fn ctrl_escape_releases_terminal_focus() {
        let ctx = egui::Context::default();
        let mut state = CanvasState::new();
        let id = state.add_terminal_card(WorldPos::new(0.0, 0.0));
        state.focus_terminal(&id);
        assert!(state.terminal_focused());

        let mut raw = egui::RawInput::default();
        raw.events.push(egui::Event::Key {
            key: Key::Escape,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::CTRL,
        });
        let mut output = ctx.run_ui(raw, |ui| {
            let _ = state.ui(ui);
        });
        output.textures_delta.clear();
        assert!(!state.terminal_focused());
    }

    #[test]
    fn rename_sets_explicit_label_and_clears_it() {
        let mut state = sample_state();
        let id = NodeId::new("note").expect("id");
        state.set_node_label(&id, "  Мой заголовок  ");
        assert_eq!(state.doc.node(&id).expect("node").title(), "Мой заголовок");
        assert!(state.take_dirty());
        state.set_node_label(&id, "   ");
        assert_ne!(state.doc.node(&id).expect("node").title(), "Мой заголовок");
    }

    #[test]
    fn duplicate_node_gets_new_id_and_fresh_runtime() {
        let mut state = CanvasState::new();
        let id = state.add_terminal_card(WorldPos::new(0.0, 0.0));
        let original = state.doc.node(&id).cloned().expect("node");
        let copy = state.duplicate_node(&id).expect("duplicate");
        assert_ne!(copy, id);
        assert_eq!(state.doc.nodes.len(), 2);
        assert!(state.selection.contains(&copy));
        let copied = state.doc.node(&copy).expect("copy");
        assert_eq!(copied.x, original.x + 36.0);
        assert_eq!(copied.y, original.y + 36.0);
        assert_eq!(copied.lms_command(), original.lms_command());
        let runtime = state.runtime.get(&copy).expect("runtime");
        assert!(runtime.terminal.snapshot.is_none());
        assert!(!runtime.terminal.spawn_requested);
        assert!(state.take_dirty());
        assert!(
            state
                .duplicate_node(&NodeId::new("missing").expect("id"))
                .is_none()
        );
    }

    #[test]
    fn terminal_menu_actions_close_restart_and_copy() {
        let mut state = CanvasState::new();
        let id = state.add_terminal_card(WorldPos::new(0.0, 0.0));
        state.set_terminal_snapshot(&id, TerminalSnapshot::empty(8, 2));
        assert_eq!(state.terminal_text(&id).as_deref(), Some(""));
        assert!(state.restart_terminal(&id));
        assert_eq!(state.terminal_focus_id(), Some(id.clone()));
        assert!(matches!(
            state.take_requests().as_slice(),
            [CanvasRequest::TerminalSpawn { .. }]
        ));
        assert!(state.close_terminal(&id));
        assert!(matches!(
            state.take_requests().as_slice(),
            [CanvasRequest::TerminalClose { .. }]
        ));
        assert!(state.doc.node(&id).is_none());
        assert!(!state.close_terminal(&id));
    }

    #[test]
    fn card_menu_send_commands_use_note_text() {
        let mut state = CanvasState::new();
        let id = state.add_text_card_at(WorldPos::new(0.0, 0.0));
        state.doc.node_mut(&id).expect("node").text = Some("привет".to_owned());
        egui::__run_test_ui(|ui| {
            state.apply_card_menu(&id, CardMenuCommand::SendToTerminal, ui.ctx());
        });
        match state.take_requests().as_slice() {
            [CanvasRequest::SendToTerminal { source, text }] => {
                assert_eq!(source, &id);
                assert_eq!(text, "привет");
            }
            other => panic!("unexpected requests: {other:?}"),
        }

        state.doc.node_mut(&id).expect("node").text = Some("   ".to_owned());
        egui::__run_test_ui(|ui| {
            state.apply_card_menu(&id, CardMenuCommand::SendToTerminal, ui.ctx());
        });
        assert!(state.take_requests().is_empty());
    }

    #[test]
    fn scratchpad_card_menu_action_creates_standalone_card() {
        let mut state = CanvasState::new();
        let id = state.add_scratchpad_card_at(WorldPos::new(10.0, 20.0));
        let node = state.doc.node(&id).expect("scratchpad");
        assert!(node.is_scratchpad());
        assert_eq!(state.doc.scratchpad().map(|node| &node.id), Some(&id));
        assert!(state.ensure_scratchpad() == id);
    }

    #[test]
    fn connect_ports_creates_typed_edge() {
        let mut state = CanvasState::new();
        let a = state.add_text_card_at(WorldPos::new(-400.0, 0.0));
        let b = state.add_text_card_at(WorldPos::new(400.0, 0.0));
        let edge_id = state.connect_ports(&a, &b).expect("edge");
        assert_eq!(state.doc.edges.len(), 1);
        let edge = &state.doc.edges[0];
        assert_eq!(edge.id, edge_id);
        assert_eq!(edge.from_node, a);
        assert_eq!(edge.to_node, b);
        assert_eq!(edge.from_side, Some(NodeSide::Right));
        assert_eq!(edge.to_side, Some(NodeSide::Left));
        let lms = edge.extra.get("lms").cloned().expect("lms extension");
        assert_eq!(lms["kind"], "link");
        assert_eq!(lms["fromPort"], "output");
        assert_eq!(lms["toPort"], "input");
        assert_eq!(state.selected_edge_id(), Some(&edge_id));
        assert!(state.take_dirty());

        // Self links, duplicates and group targets are rejected.
        assert!(state.connect_ports(&a, &a).is_err());
        assert!(state.connect_ports(&a, &b).is_err());
        assert_eq!(state.doc.edges.len(), 1);
    }

    #[test]
    fn incompatible_ports_and_cycles_are_rejected_by_the_canvas() {
        let mut state = CanvasState::new();
        let trigger = state.add_card(
            CanvasNode::new_trigger(NodeId::new_random(), 0.0, 0.0, 200.0, 120.0),
            false,
        );
        let write = state.add_card(
            CanvasNode::new_vault_write(NodeId::new_random(), 800.0, 0.0, 300.0, 200.0),
            false,
        );
        let reason = state
            .connect_ports(&trigger, &write)
            .expect_err("trigger cannot feed text");
        assert!(
            reason.contains("Trigger") && reason.contains("Vault Write"),
            "{reason}"
        );

        let a = state.add_text_card_at(WorldPos::new(-400.0, 0.0));
        let b = state.add_text_card_at(WorldPos::new(400.0, 0.0));
        state.connect_ports(&a, &b).expect("a -> b");
        let reason = state.connect_ports(&b, &a).expect_err("cycle");
        assert!(reason.contains("цикл"), "{reason}");
        assert_eq!(state.doc.edges.len(), 1);
    }

    #[test]
    fn theme_switch_keeps_terminal_text_visible() {
        fn collect(shape: &egui::Shape, out: &mut Vec<String>) {
            match shape {
                egui::Shape::Text(text) => out.push(text.galley.text().to_owned()),
                egui::Shape::Vec(shapes) => {
                    for shape in shapes {
                        collect(shape, out);
                    }
                }
                _ => {}
            }
        }

        let ctx = egui::Context::default();
        let screen = Rect::from_min_size(Pos2::ZERO, vec2(1200.0, 800.0));
        let mut state = CanvasState::new();
        let id = state.add_terminal_card(WorldPos::new(0.0, 0.0));
        let mut snapshot = TerminalSnapshot::empty(40, 12);
        for (col, ch) in "theme-keeps-text".chars().enumerate() {
            if let Some(cell) = snapshot.cells.get_mut(col) {
                cell.ch = ch;
            }
        }
        state.set_terminal_snapshot(&id, snapshot);

        let frame = |state: &mut CanvasState| -> Vec<String> {
            let mut output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(screen),
                    ..Default::default()
                },
                |ui| {
                    let _ = state.ui(ui);
                },
            );
            output.textures_delta.clear();
            let mut texts = Vec::new();
            for clipped in &output.shapes {
                collect(&clipped.shape, &mut texts);
            }
            texts
        };

        let before = frame(&mut state);
        assert!(
            before.iter().any(|text| text.contains("theme-keeps-text")),
            "{before:?}"
        );

        state.palette = Palette::linen();
        ctx.set_theme(egui::ThemePreference::Light);
        ctx.all_styles_mut(|style| style.visuals = egui::Visuals::light());
        let after = frame(&mut state);
        assert!(
            after.iter().any(|text| text.contains("theme-keeps-text")),
            "terminal text disappeared after the theme switch: {after:?}"
        );
    }

    #[test]
    fn workflow_state_is_stored_per_card() {
        let mut state = CanvasState::new();
        let id = state.add_text_card_at(WorldPos::new(0.0, 0.0));
        state.set_workflow_state(&id, card::CardWorkflowState::Success, None, Some(120));
        let runtime = state.runtime.get(&id).expect("runtime");
        assert_eq!(runtime.workflow.state, card::CardWorkflowState::Success);
        assert_eq!(runtime.workflow.duration_ms, Some(120));
    }

    #[test]
    fn links_survive_round_trip_and_follow_node_deletion() {
        let mut state = CanvasState::new();
        let a = state.add_text_card_at(WorldPos::new(-400.0, 0.0));
        let b = state.add_text_card_at(WorldPos::new(400.0, 0.0));
        state.connect_ports(&a, &b).expect("edge");

        let json = serde_json::to_string(&state.doc).expect("serialize");
        let mut loaded: CanvasFile = serde_json::from_str(&json).expect("parse");
        loaded.sanitize();
        assert_eq!(loaded.edges.len(), 1);
        assert_eq!(loaded.edges[0], state.doc.edges[0]);
        state.set_doc(loaded);
        assert_eq!(state.doc.edges.len(), 1);

        assert!(state.delete_node(&b));
        assert!(state.doc.edges.is_empty(), "edges follow their nodes");
    }

    #[test]
    fn edge_selection_and_delete() {
        let mut state = CanvasState::new();
        let a = state.add_text_card_at(WorldPos::new(-400.0, 0.0));
        let b = state.add_text_card_at(WorldPos::new(400.0, 0.0));
        let edge_id = state.connect_ports(&a, &b).expect("edge");

        state.select_node(&a, false);
        assert!(state.selected_edge_id().is_none());
        state.select_edge(&edge_id);
        assert_eq!(state.selected_edge_id(), Some(&edge_id));
        assert!(state.selection.is_empty());

        assert!(state.delete_selected_edge());
        assert!(state.doc.edges.is_empty());
        assert!(!state.delete_selected_edge());
        assert_eq!(state.doc.nodes.len(), 2, "only the link is deleted");
    }

    #[test]
    fn drop_target_is_the_whole_card_and_self_links_are_rejected() {
        let mut state = CanvasState::new();
        let viewport = Rect::from_min_size(Pos2::ZERO, vec2(1280.0, 800.0));
        let a = state.add_text_card_at(WorldPos::new(-400.0, 0.0));
        let b = state.add_text_card_at(WorldPos::new(400.0, 0.0));
        let b_rect = state
            .camera
            .world_to_screen_rect(state.doc.node(&b).expect("b").world_rect(), viewport);
        let input = crate::links::port_pos(b_rect, PortKind::Input);

        // The port itself and any point of the card are drop targets.
        assert_eq!(state.card_with_ports_at(input, viewport), Some(b.clone()));
        assert_eq!(
            state.card_with_ports_at(b_rect.center(), viewport),
            Some(b.clone())
        );
        assert_eq!(state.card_with_ports_at(pos2(2.0, 2.0), viewport), None);

        // The source card is a target geometrically, but the link is rejected.
        let a_rect = state
            .camera
            .world_to_screen_rect(state.doc.node(&a).expect("a").world_rect(), viewport);
        assert_eq!(
            state.card_with_ports_at(a_rect.center(), viewport),
            Some(a.clone())
        );
        assert!(state.link_rejection(&a, &a).is_some());
        assert!(state.link_rejection(&a, &b).is_none());
    }

    #[test]
    fn pressing_the_output_port_does_not_focus_text_or_move_the_card() {
        let ctx = egui::Context::default();
        let screen = Rect::from_min_size(Pos2::ZERO, vec2(1200.0, 800.0));
        let mut state = CanvasState::new();
        let a = state.add_text_card_at(WorldPos::new(-400.0, 0.0));
        let a_rect = state
            .camera
            .world_to_screen_rect(state.doc.node(&a).expect("a").world_rect(), screen);
        let output = crate::links::port_pos(a_rect, PortKind::Output);

        run_frames(
            &ctx,
            &mut state,
            screen,
            vec![
                vec![egui::Event::PointerMoved(output)],
                press(output),
                release(output),
            ],
        );
        assert!(state.doc.edges.is_empty(), "a click is not a drag");
        assert!(
            ctx.memory(|memory| memory.focused()).is_none(),
            "the port must not start text editing"
        );

        let before = state.doc.node(&a).expect("a").x;
        run_frames(
            &ctx,
            &mut state,
            screen,
            vec![
                vec![egui::Event::PointerMoved(output)],
                press(output),
                vec![egui::Event::PointerMoved(output + vec2(0.0, 70.0))],
                vec![egui::Event::PointerMoved(output + vec2(0.0, 140.0))],
                release(output + vec2(0.0, 140.0)),
            ],
        );
        assert_eq!(
            state.doc.node(&a).expect("a").x,
            before,
            "dragging from the port must not move the card"
        );
        assert!(state.doc.edges.is_empty(), "dropped on empty canvas");
    }

    #[test]
    fn edge_screen_points_start_and_end_on_ports() {
        let mut state = CanvasState::new();
        let a = state.add_text_card_at(WorldPos::new(-400.0, 0.0));
        let b = state.add_text_card_at(WorldPos::new(400.0, 0.0));
        state.connect_ports(&a, &b).expect("edge");
        let viewport = Rect::from_min_size(Pos2::ZERO, vec2(1280.0, 800.0));
        let edge = state.doc.edges[0].clone();
        let points = state.edge_screen_points(&edge, viewport).expect("points");
        let from_rect = state
            .camera
            .world_to_screen_rect(state.doc.node(&a).expect("a").world_rect(), viewport);
        let to_rect = state
            .camera
            .world_to_screen_rect(state.doc.node(&b).expect("b").world_rect(), viewport);
        assert_eq!(
            points[0],
            crate::links::port_pos(from_rect, PortKind::Output)
        );
        assert_eq!(points[3], crate::links::port_pos(to_rect, PortKind::Input));
    }

    /// Drives `CanvasState::ui` with synthetic pointer events, so the whole
    /// press-drag-release path is exercised, not just `connect_ports`.
    fn run_frames(
        ctx: &egui::Context,
        state: &mut CanvasState,
        screen: Rect,
        frames: impl IntoIterator<Item = Vec<egui::Event>>,
    ) {
        for events in frames {
            let mut raw = egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            };
            raw.events = events;
            let mut output = ctx.run_ui(raw, |ui| {
                let _ = state.ui(ui);
            });
            output.textures_delta.clear();
        }
    }

    fn button(pos: Pos2, button: PointerButton, pressed: bool) -> Vec<egui::Event> {
        let mut events = Vec::new();
        if pressed {
            events.push(egui::Event::PointerMoved(pos));
        }
        events.push(egui::Event::PointerButton {
            pos,
            button,
            pressed,
            modifiers: Modifiers::NONE,
        });
        events
    }

    fn press(pos: Pos2) -> Vec<egui::Event> {
        button(pos, PointerButton::Primary, true)
    }

    fn release(pos: Pos2) -> Vec<egui::Event> {
        button(pos, PointerButton::Primary, false)
    }

    fn middle_press(pos: Pos2) -> Vec<egui::Event> {
        button(pos, PointerButton::Middle, true)
    }

    fn middle_release(pos: Pos2) -> Vec<egui::Event> {
        button(pos, PointerButton::Middle, false)
    }

    fn secondary_press(pos: Pos2) -> Vec<egui::Event> {
        button(pos, PointerButton::Secondary, true)
    }

    fn secondary_release(pos: Pos2) -> Vec<egui::Event> {
        button(pos, PointerButton::Secondary, false)
    }

    #[test]
    fn dragging_output_to_input_port_creates_a_link_end_to_end() {
        let ctx = egui::Context::default();
        let screen = Rect::from_min_size(Pos2::ZERO, vec2(1200.0, 800.0));
        let mut state = CanvasState::new();
        let a = state.add_text_card_at(WorldPos::new(-400.0, 0.0));
        let b = state.add_text_card_at(WorldPos::new(400.0, 0.0));
        let a_rect = state
            .camera
            .world_to_screen_rect(state.doc.node(&a).expect("a").world_rect(), screen);
        let b_rect = state
            .camera
            .world_to_screen_rect(state.doc.node(&b).expect("b").world_rect(), screen);
        let output = crate::links::port_pos(a_rect, PortKind::Output);
        let input = crate::links::port_pos(b_rect, PortKind::Input);

        run_frames(
            &ctx,
            &mut state,
            screen,
            vec![
                vec![egui::Event::PointerMoved(output)],
                press(output),
                vec![egui::Event::PointerMoved(b_rect.center())],
                release(b_rect.center()),
            ],
        );

        assert_eq!(
            state.doc.edges.len(),
            1,
            "releasing anywhere on the card must create the link"
        );
        let _ = input;
        assert_eq!(state.doc.edges[0].from_node, a);
        assert_eq!(state.doc.edges[0].to_node, b);
        assert!(state.selected_edge_id().is_some());

        // A release over empty canvas must not create anything.
        run_frames(
            &ctx,
            &mut state,
            screen,
            vec![
                vec![egui::Event::PointerMoved(output)],
                press(output),
                vec![egui::Event::PointerMoved(pos2(600.0, 700.0))],
                release(pos2(600.0, 700.0)),
            ],
        );
        assert_eq!(state.doc.edges.len(), 1);
    }

    #[test]
    fn clicking_a_link_selects_it_end_to_end() {
        let ctx = egui::Context::default();
        let screen = Rect::from_min_size(Pos2::ZERO, vec2(1200.0, 800.0));
        let mut state = CanvasState::new();
        let a = state.add_text_card_at(WorldPos::new(-400.0, 0.0));
        let b = state.add_text_card_at(WorldPos::new(400.0, 0.0));
        let edge_id = state.connect_ports(&a, &b).expect("edge");
        state.select_node(&a, false);
        assert!(state.selected_edge_id().is_none());

        let edge = state.doc.edges[0].clone();
        let points = state.edge_screen_points(&edge, screen).expect("points");
        let middle = crate::links::cubic_at(points, 0.5);

        run_frames(
            &ctx,
            &mut state,
            screen,
            vec![
                vec![egui::Event::PointerMoved(middle)],
                press(middle),
                release(middle),
            ],
        );

        assert_eq!(state.selected_edge_id(), Some(&edge_id));

        // Delete removes the selected link through the canvas shortcut path.
        let mut raw = egui::RawInput {
            screen_rect: Some(screen),
            ..Default::default()
        };
        raw.events.push(egui::Event::Key {
            key: Key::Delete,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::NONE,
        });
        let mut output = ctx.run_ui(raw, |ui| {
            let _ = state.ui(ui);
        });
        output.textures_delta.clear();
        assert!(state.doc.edges.is_empty(), "Delete must remove the link");
        assert_eq!(state.doc.nodes.len(), 2, "cards stay");
    }

    #[test]
    fn left_drag_on_empty_canvas_marquees_without_panning() {
        let ctx = egui::Context::default();
        let screen = Rect::from_min_size(Pos2::ZERO, vec2(1200.0, 800.0));
        let mut state = CanvasState::new();
        let a = state.add_text_card_at(WorldPos::new(-400.0, 0.0));
        let b = state.add_text_card_at(WorldPos::new(400.0, 0.0));
        let center = state.camera.center;

        run_frames(
            &ctx,
            &mut state,
            screen,
            vec![
                press(pos2(10.0, 260.0)),
                vec![egui::Event::PointerMoved(pos2(600.0, 400.0))],
                vec![egui::Event::PointerMoved(pos2(1190.0, 560.0))],
                release(pos2(1190.0, 560.0)),
            ],
        );

        assert_eq!(state.camera.center, center, "LMB must not pan the canvas");
        assert!(state.selection.contains(&a));
        assert!(state.selection.contains(&b));

        // A click without movement selects nothing.
        run_frames(
            &ctx,
            &mut state,
            screen,
            vec![press(pos2(10.0, 260.0)), release(pos2(10.0, 260.0))],
        );
        assert!(state.selection.is_empty(), "{:?}", state.selection);
    }

    #[test]
    fn middle_button_pans_even_over_a_card() {
        let ctx = egui::Context::default();
        let screen = Rect::from_min_size(Pos2::ZERO, vec2(1200.0, 800.0));
        let mut state = CanvasState::new();
        let a = state.add_text_card_at(WorldPos::new(-400.0, 0.0));
        let before_center = state.camera.center;
        let before_x = state.doc.node(&a).expect("a").x;

        run_frames(
            &ctx,
            &mut state,
            screen,
            vec![
                middle_press(pos2(200.0, 305.0)),
                vec![egui::Event::PointerMoved(pos2(260.0, 345.0))],
                vec![egui::Event::PointerMoved(pos2(320.0, 385.0))],
                middle_release(pos2(320.0, 385.0)),
            ],
        );

        assert_ne!(
            state.camera.center, before_center,
            "middle drag must pan the camera"
        );
        assert_eq!(
            state.doc.node(&a).expect("a").x,
            before_x,
            "the card under the middle button must not move"
        );
    }

    #[test]
    fn space_plus_left_button_does_not_pan() {
        let ctx = egui::Context::default();
        let screen = Rect::from_min_size(Pos2::ZERO, vec2(1200.0, 800.0));
        let mut state = CanvasState::new();
        state.add_text_card_at(WorldPos::new(-400.0, 0.0));
        let before = state.camera.center;

        let space_down = egui::Event::Key {
            key: Key::Space,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::NONE,
        };
        let mut press_events = vec![space_down.clone()];
        press_events.extend(press(pos2(10.0, 260.0)));
        run_frames(
            &ctx,
            &mut state,
            screen,
            vec![
                vec![space_down],
                press_events,
                vec![egui::Event::PointerMoved(pos2(300.0, 400.0))],
                release(pos2(300.0, 400.0)),
            ],
        );

        assert_eq!(state.camera.center, before, "Space+LMB must not pan");
    }

    #[test]
    fn dragging_an_unselected_card_moves_it_and_raises_it() {
        let ctx = egui::Context::default();
        let screen = Rect::from_min_size(Pos2::ZERO, vec2(1200.0, 800.0));
        let mut state = CanvasState::new();
        let a = state.add_text_card_at(WorldPos::new(-400.0, 0.0));
        let b = state.add_text_card_at(WorldPos::new(400.0, 0.0));
        state.clear_selection();
        state.take_dirty();
        let before = state.doc.node(&a).expect("a").clone();
        let b_before = state.doc.node(&b).expect("b").x;
        // Warm-up frame: egui hit-tests against the previous pass's widgets.
        run_frames(&ctx, &mut state, screen, vec![vec![]]);

        run_frames(
            &ctx,
            &mut state,
            screen,
            vec![
                press(pos2(200.0, 305.0)),
                vec![egui::Event::PointerMoved(pos2(230.0, 325.0))],
                vec![egui::Event::PointerMoved(pos2(260.0, 345.0))],
                release(pos2(260.0, 345.0)),
            ],
        );

        let moved = state.doc.node(&a).expect("a");
        assert!(
            (moved.x - before.x - 60.0).abs() < 0.5,
            "dx={} expected 60",
            moved.x - before.x
        );
        assert!((moved.y - before.y - 40.0).abs() < 0.5);
        assert!(state.doc.nodes.last().is_some_and(|node| node.id == a));
        assert_eq!(state.doc.node(&b).expect("b").x, b_before);
        assert!(state.take_dirty(), "the move is committed on release");

        // Two selected cards move together.
        state.selection.clear();
        state.selection.insert(a.clone());
        state.selection.insert(b.clone());
        let a_x = state.doc.node(&a).expect("a").x;
        let b_x = state.doc.node(&b).expect("b").x;
        run_frames(
            &ctx,
            &mut state,
            screen,
            vec![
                press(pos2(250.0, 345.0)),
                vec![egui::Event::PointerMoved(pos2(310.0, 345.0))],
                release(pos2(310.0, 345.0)),
            ],
        );
        assert!((state.doc.node(&a).expect("a").x - a_x - 60.0).abs() < 1.0);
        assert!((state.doc.node(&b).expect("b").x - b_x - 60.0).abs() < 1.0);
    }

    #[test]
    fn escape_restores_positions_and_paint_order() {
        let ctx = egui::Context::default();
        let screen = Rect::from_min_size(Pos2::ZERO, vec2(1200.0, 800.0));
        let mut state = CanvasState::new();
        let a = state.add_text_card_at(WorldPos::new(-400.0, 0.0));
        let b = state.add_text_card_at(WorldPos::new(400.0, 0.0));
        state.clear_selection();
        state.take_dirty();
        let before = state.doc.node(&a).expect("a").clone();
        let order_before: Vec<NodeId> =
            state.doc.nodes.iter().map(|node| node.id.clone()).collect();
        run_frames(&ctx, &mut state, screen, vec![vec![]]);

        run_frames(
            &ctx,
            &mut state,
            screen,
            vec![
                press(pos2(200.0, 305.0)),
                vec![egui::Event::PointerMoved(pos2(260.0, 345.0))],
            ],
        );
        assert!(state.card_drag.is_some());

        let mut raw = egui::RawInput {
            screen_rect: Some(screen),
            ..Default::default()
        };
        raw.events.push(egui::Event::Key {
            key: Key::Escape,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::NONE,
        });
        let mut output = ctx.run_ui(raw, |ui| {
            let _ = state.ui(ui);
        });
        output.textures_delta.clear();

        let restored = state.doc.node(&a).expect("a");
        assert_eq!((restored.x, restored.y), (before.x, before.y));
        let order_after: Vec<NodeId> = state.doc.nodes.iter().map(|node| node.id.clone()).collect();
        assert_eq!(order_after, order_before, "paint order must be restored");
        assert!(state.card_drag.is_none());
        assert!(!state.take_dirty(), "a cancelled drag leaves no changes");
        assert!(state.doc.node(&b).is_some());
    }

    #[test]
    fn dragging_from_the_input_port_creates_the_same_link() {
        let ctx = egui::Context::default();
        let screen = Rect::from_min_size(Pos2::ZERO, vec2(1200.0, 800.0));
        let mut state = CanvasState::new();
        let a = state.add_text_card_at(WorldPos::new(-400.0, 0.0));
        let b = state.add_text_card_at(WorldPos::new(400.0, 0.0));

        run_frames(
            &ctx,
            &mut state,
            screen,
            vec![
                press(pos2(840.0, 400.0)),
                vec![egui::Event::PointerMoved(pos2(500.0, 400.0))],
                vec![egui::Event::PointerMoved(pos2(200.0, 400.0))],
                release(pos2(200.0, 400.0)),
            ],
        );

        assert_eq!(state.doc.edges.len(), 1);
        assert_eq!(state.doc.edges[0].from_node, a);
        assert_eq!(state.doc.edges[0].to_node, b);
    }

    #[test]
    fn an_incompatible_drop_reports_the_reason() {
        let ctx = egui::Context::default();
        let screen = Rect::from_min_size(Pos2::ZERO, vec2(1200.0, 800.0));
        let mut state = CanvasState::new();
        let trigger = state.add_card(
            CanvasNode::new_trigger(
                NodeId::new("trigger").expect("id"),
                -200.0,
                0.0,
                200.0,
                120.0,
            ),
            false,
        );
        let writer = state.add_card(
            CanvasNode::new_vault_write(
                NodeId::new("write").expect("id"),
                200.0,
                0.0,
                300.0,
                200.0,
            ),
            false,
        );

        run_frames(
            &ctx,
            &mut state,
            screen,
            vec![
                press(pos2(600.0, 460.0)),
                vec![egui::Event::PointerMoved(pos2(700.0, 480.0))],
                vec![egui::Event::PointerMoved(pos2(950.0, 500.0))],
                release(pos2(950.0, 500.0)),
            ],
        );

        assert!(state.doc.edges.is_empty());
        let notice = state.take_notice().expect("rejection notice");
        assert!(notice.contains("Vault Write"), "{notice}");
        assert!(state.doc.node(&trigger).is_some());
        assert!(state.doc.node(&writer).is_some());
    }

    #[test]
    fn click_on_a_port_then_on_a_card_creates_a_link() {
        let ctx = egui::Context::default();
        let screen = Rect::from_min_size(Pos2::ZERO, vec2(1200.0, 800.0));
        let mut state = CanvasState::new();
        let a = state.add_text_card_at(WorldPos::new(-400.0, 0.0));
        let b = state.add_text_card_at(WorldPos::new(400.0, 0.0));

        run_frames(
            &ctx,
            &mut state,
            screen,
            vec![press(pos2(360.0, 400.0)), release(pos2(360.0, 400.0))],
        );
        assert!(state.edge_drag.is_some(), "the click arms the gesture");

        run_frames(
            &ctx,
            &mut state,
            screen,
            vec![
                vec![egui::Event::PointerMoved(pos2(1000.0, 400.0))],
                press(pos2(1000.0, 400.0)),
                release(pos2(1000.0, 400.0)),
            ],
        );
        assert_eq!(state.doc.edges.len(), 1);
        assert_eq!(state.doc.edges[0].from_node, a);
        assert_eq!(state.doc.edges[0].to_node, b);
        assert!(state.edge_drag.is_none());

        // A click on empty canvas cancels the armed gesture.
        let mut second = CanvasState::new();
        let first = second.add_text_card_at(WorldPos::new(-400.0, 0.0));
        let _ = first;
        run_frames(
            &ctx,
            &mut second,
            screen,
            vec![
                press(pos2(360.0, 400.0)),
                release(pos2(360.0, 400.0)),
                vec![egui::Event::PointerMoved(pos2(600.0, 700.0))],
                press(pos2(600.0, 700.0)),
                release(pos2(600.0, 700.0)),
            ],
        );
        assert!(second.doc.edges.is_empty());
        assert!(second.edge_drag.is_none());
    }

    #[test]
    fn edge_menu_survives_pointer_movement() {
        let ctx = egui::Context::default();
        let screen = Rect::from_min_size(Pos2::ZERO, vec2(1200.0, 800.0));
        let mut state = CanvasState::new();
        let a = state.add_text_card_at(WorldPos::new(-400.0, 0.0));
        let b = state.add_text_card_at(WorldPos::new(400.0, 0.0));
        let edge_id = state.connect_ports(&a, &b).expect("edge");
        let edge = state.doc.edges[0].clone();
        let points = state.edge_screen_points(&edge, screen).expect("points");
        let middle = crate::links::cubic_at(points, 0.5);

        run_frames(
            &ctx,
            &mut state,
            screen,
            vec![
                vec![egui::Event::PointerMoved(middle)],
                secondary_press(middle),
                secondary_release(middle),
            ],
        );
        assert_eq!(state.selected_edge_id(), Some(&edge_id));
        assert!(state.edge_menu.is_some(), "right click opens the link menu");

        // Moving down to the "Удалить связь" item must not close it.
        run_frames(
            &ctx,
            &mut state,
            screen,
            vec![vec![egui::Event::PointerMoved(middle + vec2(0.0, 60.0))]],
        );
        assert!(
            state.edge_menu.is_some(),
            "the menu must not depend on hover"
        );

        let mut raw = egui::RawInput {
            screen_rect: Some(screen),
            ..Default::default()
        };
        raw.events.push(egui::Event::Key {
            key: Key::Escape,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::NONE,
        });
        let mut output = ctx.run_ui(raw, |ui| {
            let _ = state.ui(ui);
        });
        output.textures_delta.clear();
        assert!(state.edge_menu.is_none(), "Escape closes the menu");
        assert!(
            state.selected_edge_id().is_some(),
            "the link stays selected"
        );
    }

    #[test]
    fn background_menu_remembers_the_right_click_point() {
        let ctx = egui::Context::default();
        let screen = Rect::from_min_size(Pos2::ZERO, vec2(1200.0, 800.0));
        let mut state = CanvasState::new();
        state.add_text_card_at(WorldPos::new(-400.0, 0.0));
        let click = pos2(200.0, 700.0);
        let expected = state.camera.screen_to_world(click, screen);

        run_frames(
            &ctx,
            &mut state,
            screen,
            vec![
                vec![egui::Event::PointerMoved(click)],
                secondary_press(click),
                secondary_release(click),
            ],
        );
        assert_eq!(state.bg_menu_at, Some(expected));

        // Moving the cursor towards a menu item must not move the anchor.
        run_frames(
            &ctx,
            &mut state,
            screen,
            vec![vec![egui::Event::PointerMoved(pos2(120.0, 160.0))]],
        );
        assert_eq!(state.bg_menu_at, Some(expected));
    }

    #[test]
    fn background_menu_creates_a_card_at_the_click_point() {
        let ctx = egui::Context::default();
        let screen = Rect::from_min_size(Pos2::ZERO, vec2(1200.0, 800.0));
        let mut state = CanvasState::new();
        state.add_text_card_at(WorldPos::new(-400.0, 0.0));
        let before = state.doc.nodes.len();
        let click = pos2(300.0, 640.0);
        let expected = state.camera.screen_to_world(click, screen);

        // Right click, let the menu lay out, then click its first item.
        run_frames(
            &ctx,
            &mut state,
            screen,
            vec![
                vec![egui::Event::PointerMoved(click)],
                secondary_press(click),
                secondary_release(click),
                vec![],
            ],
        );
        // The menu is taller than the space below, so egui places it above
        // the click; the first item sits near the top of the popup.
        let item = click + vec2(50.0, -210.0);
        run_frames(
            &ctx,
            &mut state,
            screen,
            vec![
                vec![egui::Event::PointerMoved(item)],
                press(item),
                release(item),
            ],
        );

        assert_eq!(
            state.doc.nodes.len(),
            before + 1,
            "the menu must add a card"
        );
        let created = state.doc.nodes.last().expect("new card");
        // The card is placed centred on the world point of the right click.
        let dx = (created.x + created.width / 2.0) - expected.x;
        let dy = (created.y + created.height / 2.0) - expected.y;
        assert!(dx.abs() < 1.0 && dy.abs() < 1.0, "dx={dx} dy={dy}");
    }

    #[test]
    fn edge_menu_delete_button_removes_the_link() {
        let ctx = egui::Context::default();
        let screen = Rect::from_min_size(Pos2::ZERO, vec2(1200.0, 800.0));
        let mut state = CanvasState::new();
        let a = state.add_text_card_at(WorldPos::new(-400.0, 0.0));
        let b = state.add_text_card_at(WorldPos::new(400.0, 0.0));
        state.connect_ports(&a, &b).expect("edge");
        let edge = state.doc.edges[0].clone();
        let points = state.edge_screen_points(&edge, screen).expect("points");
        let middle = crate::links::cubic_at(points, 0.5);

        run_frames(
            &ctx,
            &mut state,
            screen,
            vec![
                vec![egui::Event::PointerMoved(middle)],
                secondary_press(middle),
                secondary_release(middle),
                vec![],
            ],
        );
        let menu = state.edge_menu.clone().expect("menu open");
        // The delete button sits right under the label inside the popup.
        let button = menu.anchor + vec2(40.0, 44.0);
        run_frames(
            &ctx,
            &mut state,
            screen,
            vec![
                vec![egui::Event::PointerMoved(button)],
                press(button),
                release(button),
            ],
        );

        assert!(
            state.doc.edges.is_empty(),
            "the button must delete the link"
        );
        assert!(state.edge_menu.is_none());
    }

    #[test]
    fn scratchpad_accessors_and_new_cards() {
        let mut state = CanvasState::new();
        let id = state.ensure_scratchpad();
        assert_eq!(state.scratchpad_id(), Some(id.clone()));
        state
            .scratchpad_text_mut()
            .expect("scratchpad text")
            .push_str("привет");
        assert_eq!(state.scratchpad_text(), "привет");

        let new_id = state.add_text_card_at(WorldPos::new(100.0, 50.0));
        assert!(state.doc.node(&new_id).is_some());
        assert!(state.selection.contains(&new_id));
        assert!(state.take_dirty());
        assert!(!state.take_dirty());
    }

    #[test]
    fn culling_reports_only_visible_nodes() {
        let mut state = sample_state();
        state.doc.nodes.push(CanvasNode::new_text(
            NodeId::new("far-away").expect("id"),
            1_000_000.0,
            1_000_000.0,
            320.0,
            200.0,
            "далеко",
        ));
        state.camera.set_zoom_immediate(1.0);
        state.camera.set_center_immediate(WorldPos::ZERO);
        let mut stats = CanvasStats::default();
        egui::__run_test_ui(|ui| {
            stats = state.ui(ui);
        });
        assert!(stats.visible_nodes < stats.total_nodes, "{stats:?}");
    }

    #[test]
    fn dirty_note_tracking() {
        let mut state = sample_state();
        let id = NodeId::new("note").expect("id");
        let runtime = state.runtime.get_mut(&id).expect("runtime");
        runtime.text.push_str(" edited");
        runtime.dirty = true;
        let dirty = state.dirty_notes();
        assert_eq!(dirty.len(), 1);
        assert_eq!(dirty[0].0, "План_MVP.md");
        state.clear_notes_dirty(&["План_MVP.md".to_owned()]);
        assert!(state.dirty_notes().is_empty());
    }

    #[test]
    fn history_round_trips_discrete_edits() {
        let mut state = CanvasState::new();
        let mut doc = CanvasFile::new_empty();
        let a = NodeId::new("a").expect("id");
        let b = NodeId::new("b").expect("id");
        doc.nodes
            .push(CanvasNode::new_text(a.clone(), 0.0, 0.0, 300.0, 200.0, "a"));
        doc.nodes.push(CanvasNode::new_text(
            b.clone(),
            400.0,
            0.0,
            300.0,
            200.0,
            "b",
        ));
        state.set_doc(doc);
        let original = state.doc.clone();

        let c = state.add_text_card_at(WorldPos::new(800.0, 0.0));
        state.set_node_label(&a, "renamed");
        state.duplicate_node(&b).expect("duplicate");
        let edge = state.connect_ports(&a, &b).expect("edge");
        state.remove_edge(&edge);
        state.delete_node(&c);
        let edited = state.doc.clone();
        assert_ne!(original, edited);

        while state.undo().is_some() {}
        assert_eq!(
            state.doc, original,
            "undo must restore the original document"
        );

        while state.redo().is_some() {}
        assert_eq!(state.doc, edited, "redo must restore the edited document");
    }

    #[test]
    fn fifty_edits_undo_and_redo_to_both_ends() {
        let mut state = CanvasState::new();
        let id = state.add_text_card_at(WorldPos::new(0.0, 0.0));
        state.history.clear();
        let original = state.doc.clone();
        for index in 0..50 {
            state.set_node_label(&id, &format!("шаг {index}"));
        }
        let edited = state.doc.clone();

        while state.undo().is_some() {}
        assert_eq!(state.doc, original);
        while state.redo().is_some() {}
        assert_eq!(state.doc, edited);
    }

    #[test]
    fn drag_is_one_record_and_escape_restores_it() {
        let ctx = egui::Context::default();
        let screen = Rect::from_min_size(Pos2::ZERO, vec2(1200.0, 800.0));
        let mut state = CanvasState::new();
        let a = state.add_text_card_at(WorldPos::new(-400.0, 0.0));
        let b = state.add_text_card_at(WorldPos::new(400.0, 0.0));
        state.clear_selection();
        state.history.clear();
        let original = state.doc.clone();
        // Warm-up frame: egui hit-tests against the previous pass's widgets.
        run_frames(&ctx, &mut state, screen, vec![vec![]]);

        run_frames(
            &ctx,
            &mut state,
            screen,
            vec![
                press(pos2(200.0, 305.0)),
                vec![egui::Event::PointerMoved(pos2(230.0, 325.0))],
                vec![egui::Event::PointerMoved(pos2(260.0, 345.0))],
                release(pos2(260.0, 345.0)),
            ],
        );
        assert_eq!(state.history.undo_len(), 1, "the whole drag is one record");
        let moved = state.doc.clone();
        assert_ne!(moved, original);
        assert!(state.undo().is_some());
        assert_eq!(state.doc, original);
        assert!(state.redo().is_some());
        assert_eq!(state.doc, moved);

        // Escape during the drag restores positions and paint order without
        // leaving a record.
        state.history.clear();
        let before_escape = state.doc.clone();
        run_frames(
            &ctx,
            &mut state,
            screen,
            vec![
                press(pos2(260.0, 345.0)),
                vec![egui::Event::PointerMoved(pos2(300.0, 365.0))],
                vec![egui::Event::Key {
                    key: Key::Escape,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: Modifiers::NONE,
                }],
                release(pos2(300.0, 365.0)),
            ],
        );
        assert_eq!(state.doc, before_escape, "Escape cancels the drag");
        assert!(!state.can_undo(), "a cancelled drag leaves no record");
        assert!(state.doc.nodes.last().is_some_and(|node| node.id == a));
        assert!(state.doc.node(&b).is_some());
    }

    #[test]
    fn undo_then_a_new_edit_drops_the_redo_stack() {
        let mut state = CanvasState::new();
        let a = state.add_text_card_at(WorldPos::new(0.0, 0.0));
        state.undo().expect("undo");
        assert!(state.can_redo());
        state.add_text_card_at(WorldPos::new(400.0, 0.0));
        assert!(!state.can_redo());
        assert!(state.doc.node(&a).is_none());
    }

    #[test]
    fn history_keeps_two_hundred_records() {
        use crate::history::MAX_ENTRIES;

        let mut state = CanvasState::new();
        state.add_text_card_at(WorldPos::new(0.0, 0.0));
        let after_first = state.doc.clone();
        for index in 1..=MAX_ENTRIES {
            state.add_text_card_at(WorldPos::new(index as f64 * 400.0, 0.0));
        }
        assert_eq!(state.history.undo_len(), MAX_ENTRIES);
        while state.undo().is_some() {}
        assert_eq!(state.doc, after_first, "the oldest record is dropped");
    }

    #[test]
    fn set_doc_clears_the_history() {
        let mut state = CanvasState::new();
        state.add_text_card_at(WorldPos::new(0.0, 0.0));
        assert!(state.can_undo());
        state.set_doc(CanvasFile::new_empty());
        assert!(!state.can_undo());
        assert!(!state.can_redo());
    }

    #[test]
    fn undoing_terminal_addition_stops_the_process() {
        let mut state = CanvasState::new();
        let terminal = state.add_terminal_card(WorldPos::new(0.0, 0.0));
        state.take_requests();
        let report = state.undo().expect("undo");
        assert!(report.removed.contains(&terminal));
        assert!(state.doc.node(&terminal).is_none());
        assert!(!state.runtime.contains_key(&terminal));
        assert!(
            state
                .take_requests()
                .iter()
                .any(|request| matches!(request, CanvasRequest::TerminalClose { .. }))
        );
        assert!(state.redo().is_some());
        assert!(state.doc.node(&terminal).is_some());
    }

    #[test]
    fn undoing_terminal_deletion_restores_the_card_and_spawns_it() {
        let mut state = CanvasState::new();
        let terminal = state.add_terminal_card(WorldPos::new(0.0, 0.0));
        state.camera.set_zoom_immediate(1.2);
        state.take_requests();
        assert!(state.delete_node(&terminal));
        let removal = state.take_requests();
        assert!(
            removal
                .iter()
                .any(|request| matches!(request, CanvasRequest::TerminalClose { .. }))
        );

        let report = state.undo().expect("undo");
        assert!(report.restored.contains(&terminal));
        assert!(state.doc.node(&terminal).is_some());
        assert!(state.runtime.contains_key(&terminal));

        let mut requests = Vec::new();
        egui::__run_test_ui(|ui| {
            let _ = state.ui(ui);
            requests = state.take_requests();
        });
        assert!(
            requests
                .iter()
                .any(|request| matches!(request, CanvasRequest::TerminalSpawn { .. })),
            "the restored terminal must spawn on the next frame"
        );
    }

    #[test]
    fn undoing_markdown_deletion_reports_the_note() {
        let mut state = CanvasState::new();
        let note = state.add_markdown_card("Заметка.md", WorldPos::new(0.0, 0.0));
        assert!(state.delete_node(&note));
        let report = state.undo().expect("undo");
        assert!(report.restored.contains(&note));
        assert_eq!(report.notes, vec!["Заметка.md".to_owned()]);
    }

    #[test]
    fn implicit_and_workflow_cards_stay_out_of_the_history() {
        let mut state = CanvasState::new();
        state.ensure_scratchpad();
        assert!(
            !state.can_undo(),
            "the implicit scratchpad is not a gesture"
        );

        let before = state.doc.nodes.len();
        state.without_history(|state| {
            state.add_text_card_at(WorldPos::new(400.0, 0.0));
        });
        assert_eq!(state.doc.nodes.len(), before + 1);
        assert!(!state.can_undo(), "workflow output is muted");
    }

    #[test]
    fn edge_order_is_restored_exactly() {
        let mut state = CanvasState::new();
        let a = state.add_text_card_at(WorldPos::new(-600.0, 0.0));
        let b = state.add_text_card_at(WorldPos::new(-200.0, 0.0));
        let c = state.add_text_card_at(WorldPos::new(200.0, 0.0));
        let d = state.add_text_card_at(WorldPos::new(600.0, 0.0));
        state.history.clear();
        let original = state.doc.clone();

        let first = state.connect_ports(&a, &b).expect("edge");
        let second = state.connect_ports(&b, &c).expect("edge");
        state.connect_ports(&a, &d).expect("edge");
        state.remove_edge(&second);
        state.connect_ports(&d, &b).expect("edge");
        let edited = state.doc.clone();

        while state.undo().is_some() {}
        assert_eq!(state.doc, original);
        while state.redo().is_some() {}
        assert_eq!(state.doc, edited);
        assert_eq!(state.doc.edges[0].id, first);
    }

    #[test]
    fn link_and_move_are_separate_records() {
        let ctx = egui::Context::default();
        let screen = Rect::from_min_size(Pos2::ZERO, vec2(1200.0, 800.0));
        let mut state = CanvasState::new();
        let a = state.add_text_card_at(WorldPos::new(-400.0, 0.0));
        let b = state.add_text_card_at(WorldPos::new(400.0, 0.0));
        state.history.clear();
        run_frames(&ctx, &mut state, screen, vec![vec![]]);

        state.connect_ports(&a, &b).expect("edge");
        let nodes_before = state
            .doc
            .nodes
            .iter()
            .map(|node| node.id.clone())
            .collect::<Vec<_>>();
        run_frames(
            &ctx,
            &mut state,
            screen,
            vec![
                press(pos2(200.0, 305.0)),
                vec![egui::Event::PointerMoved(pos2(260.0, 345.0))],
                release(pos2(260.0, 345.0)),
            ],
        );
        assert_eq!(state.history.undo_len(), 2);

        state.undo().expect("undo move");
        assert_eq!(state.doc.edges.len(), 1, "the link survives the move undo");
        assert_eq!(
            state
                .doc
                .nodes
                .iter()
                .map(|node| node.id.clone())
                .collect::<Vec<_>>(),
            nodes_before
        );
        state.undo().expect("undo link");
        assert!(state.doc.edges.is_empty());
    }

    #[test]
    fn typing_merges_into_one_record_and_a_pause_splits_it() {
        fn frame(
            ctx: &egui::Context,
            state: &mut CanvasState,
            screen: Rect,
            keeper: &mut String,
            events: Vec<egui::Event>,
        ) {
            let mut raw = egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            };
            raw.events = events;
            let mut output = ctx.run_ui(raw, |ui| {
                let _ = state.ui(ui);
                // A focused field keeps the merge window alive for the test.
                ui.add(egui::TextEdit::singleline(keeper)).request_focus();
            });
            output.textures_delta.clear();
        }

        let ctx = egui::Context::default();
        let screen = Rect::from_min_size(Pos2::ZERO, vec2(1200.0, 800.0));
        let mut state = CanvasState::new();
        let id = state.add_text_card_at(WorldPos::new(-400.0, 0.0));
        state.history.clear();
        let original = state.doc.clone();
        let mut keeper = String::new();
        frame(&ctx, &mut state, screen, &mut keeper, Vec::new());
        assert!(ctx.memory(|memory| memory.focused().is_some()));

        state.history_begin(EditKind::Text, "Текст", Some(id.clone()));
        for ch in "abcdefghijklmnopqrst".chars() {
            if let Some(node) = state.doc.node_mut(&id) {
                node.text.get_or_insert_with(String::new).push(ch);
            }
            state.history_touch();
            frame(&ctx, &mut state, screen, &mut keeper, Vec::new());
        }
        assert_eq!(state.history.undo_len(), 0, "typing stays pending");

        // More than one second without typing commits the chunk.
        state.history.age_pending(Duration::from_millis(1_100));
        frame(&ctx, &mut state, screen, &mut keeper, Vec::new());
        assert_eq!(state.history.undo_len(), 1);
        assert_eq!(
            state.doc.node(&id).and_then(|node| node.text.clone()),
            Some("abcdefghijklmnopqrst".to_owned())
        );

        state.history_begin(EditKind::Text, "Текст", Some(id.clone()));
        if let Some(node) = state.doc.node_mut(&id) {
            node.text.get_or_insert_with(String::new).push('!');
        }
        state.history_touch();
        frame(&ctx, &mut state, screen, &mut keeper, Vec::new());
        assert_eq!(state.history.undo_len(), 1, "a new chunk is still pending");

        state.undo().expect("undo the second chunk");
        assert_eq!(
            state.doc.node(&id).and_then(|node| node.text.clone()),
            Some("abcdefghijklmnopqrst".to_owned())
        );
        state.undo().expect("undo the first chunk");
        assert_eq!(state.doc, original);
        assert!(state.can_redo());
    }
    #[test]
    fn duplicate_selection_copies_cards_and_inner_edges_in_one_record() {
        let mut state = CanvasState::new();
        let a = state.add_text_card_at(WorldPos::new(-400.0, 0.0));
        let b = state.add_text_card_at(WorldPos::new(0.0, 0.0));
        state.connect_ports(&a, &b).expect("edge");
        state.selection = [a.clone(), b.clone()].into_iter().collect();
        state.history.clear();
        let original = state.doc.clone();

        assert!(state.duplicate_selection());
        assert_eq!(state.doc.nodes.len(), 4);
        assert_eq!(state.doc.edges.len(), 2);
        assert_eq!(state.selection.len(), 2);
        for id in &state.selection {
            assert!(!original.nodes.iter().any(|node| &node.id == id));
            let copy = state.doc.node(id).expect("copy");
            let source = original
                .nodes
                .iter()
                .find(|node| node.x + 36.0 == copy.x && node.y + 36.0 == copy.y)
                .expect("source at -36");
            assert_ne!(source.id, copy.id);
        }
        let copied_edge = state.doc.edges[1].clone();
        assert!(state.selection.contains(&copied_edge.from_node));
        assert!(state.selection.contains(&copied_edge.to_node));

        assert_eq!(state.history.undo_len(), 1, "duplication is one record");
        state.undo().expect("undo duplication");
        assert_eq!(state.doc, original);
        state.redo().expect("redo duplication");
        assert_eq!(state.doc.nodes.len(), 4);
    }

    #[test]
    fn copy_and_paste_recreates_ids_links_and_runtime() {
        let mut state = CanvasState::new();
        let a = state.add_text_card_at(WorldPos::new(-400.0, 0.0));
        let b = state.add_text_card_at(WorldPos::new(0.0, 0.0));
        state.connect_ports(&a, &b).expect("edge");
        state.selection = [a.clone(), b.clone()].into_iter().collect();
        let original = state.doc.clone();

        assert!(state.copy_selection());
        assert!(!state.clipboard_is_empty());
        let external = state.clipboard_external_text();
        assert!(external.contains("lms:cards"), "marker for outside paste");
        assert!(external.contains("LOW-MULTI-SPACE"));
        assert_eq!(state.history.undo_len(), 3, "copy is not a history step");

        state.history.clear();
        let at = WorldPos::new(1000.0, 500.0);
        let pasted = state.paste_clipboard(at).expect("paste");
        assert_eq!(pasted.len(), 2);
        assert_eq!(state.doc.nodes.len(), 4);
        assert_eq!(state.doc.edges.len(), 2);
        for id in &pasted {
            assert!(!original.nodes.iter().any(|node| &node.id == id));
            assert!(state.runtime.contains_key(id), "pasted card has runtime");
            assert!(state.selection.contains(id));
        }
        let pasted_nodes: Vec<&CanvasNode> =
            pasted.iter().filter_map(|id| state.doc.node(id)).collect();
        let cx = pasted_nodes.iter().map(|node| node.x).sum::<f64>() / pasted_nodes.len() as f64;
        let cy = pasted_nodes.iter().map(|node| node.y).sum::<f64>() / pasted_nodes.len() as f64;
        assert!(
            (cx - at.x + 160.0).abs() < 1.0,
            "group centred on the cursor"
        );
        assert!((cy - at.y + 110.0).abs() < 1.0);
        let pasted_edge = &state.doc.edges[1];
        assert!(state.selection.contains(&pasted_edge.from_node));
        assert!(state.selection.contains(&pasted_edge.to_node));

        state.undo().expect("undo paste");
        assert_eq!(state.doc.nodes.len(), 2);
        assert_eq!(state.doc.edges.len(), 1);
        assert!(!state.runtime.contains_key(&pasted[0]));
    }

    #[test]
    fn cut_then_paste_uses_new_ids_and_undo_restores() {
        let mut state = CanvasState::new();
        let a = state.add_text_card_at(WorldPos::new(-400.0, 0.0));
        let b = state.add_text_card_at(WorldPos::new(0.0, 0.0));
        state.connect_ports(&a, &b).expect("edge");
        state.selection = [a.clone(), b.clone()].into_iter().collect();
        let original = state.doc.clone();
        state.history.clear();

        assert!(state.cut_selection());
        assert!(state.doc.nodes.is_empty());
        assert!(state.doc.edges.is_empty());
        assert!(!state.clipboard_is_empty());
        assert_eq!(state.history.undo_len(), 1, "cut is one record");
        assert_eq!(state.history.undo_label(), Some("Вырезание"));
        state.undo().expect("undo cut");
        assert_eq!(state.doc, original);

        let pasted = state
            .paste_clipboard(WorldPos::new(300.0, 300.0))
            .expect("paste");
        assert_eq!(pasted.len(), 2);
        assert!(
            pasted
                .iter()
                .all(|id| { !original.nodes.iter().any(|node| &node.id == id) })
        );
        assert_eq!(state.doc.nodes.len(), 4, "cut left the originals in place");
        assert_eq!(state.doc.edges.len(), 2);
    }

    #[test]
    fn nudges_use_ten_and_one_and_merge_into_one_record() {
        let mut state = CanvasState::new();
        let id = state.add_text_card_at(WorldPos::new(-400.0, 0.0));
        state.selection = [id.clone()].into_iter().collect();
        state.history.clear();
        let start = state.doc.node(&id).expect("node").x;

        for _ in 0..3 {
            assert!(state.nudge_selection(10.0, 0.0));
        }
        assert!(state.history.pending_kind() == Some(EditKind::Nudge));
        state.history_commit();
        assert_eq!(state.history.undo_len(), 1, "three nudges are one record");
        assert_eq!(state.doc.node(&id).expect("node").x, start + 30.0);
        state.undo().expect("undo nudges");
        assert_eq!(state.doc.node(&id).expect("node").x, start);

        assert!(state.nudge_selection(1.0, 1.0));
        state.history_commit();
        assert_eq!(state.doc.node(&id).expect("node").x, start + 1.0);
        assert_eq!(state.doc.node(&id).expect("node").y, -109.0);
    }

    #[test]
    fn center_selection_puts_the_group_on_screen() {
        let mut state = CanvasState::new();
        let a = state.add_text_card_at(WorldPos::new(-4000.0, -4000.0));
        let b = state.add_text_card_at(WorldPos::new(4000.0, 4000.0));
        state.selection = [a, b].into_iter().collect();
        assert!(state.center_selection());
        let center = state.camera.center;
        assert!((center.x).abs() < 1.0, "center={:?}", center);
        assert!((center.y).abs() < 1.0);

        state.selection.clear();
        assert!(!state.center_selection());
    }
    #[test]
    fn terminal_zoom_never_requests_a_resize() {
        let ctx = egui::Context::default();
        let screen = Rect::from_min_size(Pos2::ZERO, vec2(1200.0, 800.0));
        let mut state = CanvasState::new();
        let id = state.add_terminal_card(WorldPos::new(0.0, 0.0));
        state.camera.set_zoom_immediate(1.2);
        run_frames(&ctx, &mut state, screen, vec![vec![]]);
        let target = {
            let runtime = state.runtime.get(&id).expect("runtime");
            (runtime.terminal.target_cols, runtime.terminal.target_rows)
        };
        state.take_requests();

        for zoom in [0.5_f32, 0.2, 1.0, 1.2] {
            state.camera.set_zoom_immediate(zoom);
            run_frames(&ctx, &mut state, screen, vec![vec![]]);
            assert!(
                !state
                    .take_requests()
                    .iter()
                    .any(|request| matches!(request, CanvasRequest::TerminalResize { .. })),
                "zoom {zoom} must not reflow the shell"
            );
            let runtime = state.runtime.get(&id).expect("runtime");
            assert_eq!(
                (runtime.terminal.target_cols, runtime.terminal.target_rows),
                target
            );
        }
    }

    #[test]
    fn terminal_resize_is_one_request_after_the_debounce() {
        let ctx = egui::Context::default();
        let screen = Rect::from_min_size(Pos2::ZERO, vec2(1200.0, 800.0));
        let mut state = CanvasState::new();
        let id = state.add_terminal_card(WorldPos::new(0.0, 0.0));
        state.camera.set_zoom_immediate(1.2);
        run_frames(&ctx, &mut state, screen, vec![vec![]]);
        state.take_requests();

        if let Some(node) = state.doc.node_mut(&id) {
            node.width += 220.0;
        }
        run_frames(&ctx, &mut state, screen, vec![vec![]]);
        assert!(
            state.take_requests().is_empty(),
            "the resize must wait for the debounce"
        );
        {
            let runtime = state.runtime.get(&id).expect("runtime");
            let due = runtime.terminal.resize_due.expect("resize scheduled");
            assert!(
                due.saturating_duration_since(Instant::now()) >= Duration::from_millis(250),
                "debounce must be about 300 ms"
            );
        }

        // Another size change restarts the window and still sends nothing.
        if let Some(node) = state.doc.node_mut(&id) {
            node.height += 80.0;
        }
        run_frames(&ctx, &mut state, screen, vec![vec![]]);
        assert!(state.take_requests().is_empty());

        if let Some(runtime) = state.runtime.get_mut(&id) {
            runtime.terminal.resize_due = Some(Instant::now());
        }
        run_frames(&ctx, &mut state, screen, vec![vec![]]);
        let requests = state.take_requests();
        let resizes: Vec<_> = requests
            .iter()
            .filter_map(|request| match request {
                CanvasRequest::TerminalResize { cols, rows, .. } => Some((*cols, *rows)),
                _ => None,
            })
            .collect();
        assert_eq!(resizes.len(), 1, "exactly one resize per gesture");
        let target = {
            let runtime = state.runtime.get(&id).expect("runtime");
            (runtime.terminal.target_cols, runtime.terminal.target_rows)
        };
        assert_eq!(resizes[0], target);

        run_frames(&ctx, &mut state, screen, vec![vec![]]);
        assert!(
            !state
                .take_requests()
                .iter()
                .any(|request| matches!(request, CanvasRequest::TerminalResize { .. })),
            "no duplicate resize after the debounce fired"
        );
    }

    #[test]
    fn terminal_focus_survives_lod_zero_and_one() {
        let ctx = egui::Context::default();
        let screen = Rect::from_min_size(Pos2::ZERO, vec2(1200.0, 800.0));
        let mut state = CanvasState::new();
        let id = state.add_terminal_card(WorldPos::new(0.0, 0.0));
        state.camera.set_zoom_immediate(1.2);
        run_frames(&ctx, &mut state, screen, vec![vec![]]);
        state.focus_terminal(&id);
        assert_eq!(state.terminal_focus_id(), Some(id.clone()));

        for zoom in [0.5_f32, 0.2] {
            state.camera.set_zoom_immediate(zoom);
            run_frames(&ctx, &mut state, screen, vec![vec![]]);
            assert_eq!(
                state.terminal_focus_id(),
                Some(id.clone()),
                "zoom {zoom} must not drop the shell focus"
            );
            assert!(state.selection.contains(&id));
        }
    }
}
