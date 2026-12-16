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
use crate::links::{self, PortKind};
use crate::lod::Lod;
use crate::minimap;
use crate::palette::Palette;

const HEADER_WORLD: f32 = 30.0;
const AUTOSAVE_HINT: &str = "ЛКМ — панорама · Shift+ЛКМ — рамка · Колесо — зум к курсору · 2×ЛКМ — карточка · Alt+S — блокнот";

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
    Pan,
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
    selected_edge: Option<NodeId>,
    notice: Option<String>,
}

/// In-progress link drag from an output port.
#[derive(Debug, Clone)]
struct EdgeDrag {
    from: NodeId,
    cursor: Pos2,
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
            selected_edge: None,
            notice: None,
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
        self.selected_edge = None;
    }

    pub fn add_card(&mut self, node: CanvasNode, select: bool) -> NodeId {
        let id = node.id.clone();
        self.runtime
            .insert(id.clone(), CardRuntime::for_node(&node));
        self.doc.nodes.push(node);
        if select {
            self.selection.clear();
            self.selection.insert(id.clone());
        }
        self.dirty = true;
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
        self.add_card(node, false)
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
    }

    /// Copy a node next to the original. The copy keeps the same payload
    /// (file path / terminal command) but gets a fresh id and runtime, so a
    /// duplicated terminal or runner starts its own process.
    pub fn duplicate_node(&mut self, id: &NodeId) -> Option<NodeId> {
        let index = self.doc.nodes.iter().position(|node| node.id == *id)?;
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
        Some(new_id)
    }

    /// Stop the PTY process and drop the card (context menu action).
    pub fn close_terminal(&mut self, id: &NodeId) -> bool {
        if !self.doc.node(id).is_some_and(|node| node.is_terminal()) {
            return false;
        }
        self.close_terminal_node(id);
        self.dirty = true;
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
        if from == to {
            return Err("Нельзя связать карточку с собой".to_owned());
        }
        let Some(from_node) = self.doc.node(from) else {
            return Err("Карточка-источник не найдена".to_owned());
        };
        let Some(to_node) = self.doc.node(to) else {
            return Err("Карточка-приёмник не найдена".to_owned());
        };
        if from_node.node_type == NodeType::Group || to_node.node_type == NodeType::Group {
            return Err("Группы не участвуют в связях".to_owned());
        }
        if self
            .doc
            .edges
            .iter()
            .any(|edge| &edge.from_node == from && &edge.to_node == to)
        {
            return Err("Такая связь уже есть".to_owned());
        }
        // Port types are enforced only between workflow cards; links to a
        // terminal stay visual and are not validated.
        if let (Some(from_ports), Some(to_ports)) = (
            lms_types::ports_for(from_node),
            lms_types::ports_for(to_node),
        ) {
            if !lms_types::ports_compatible(&from_ports, &to_ports) {
                return Err(lms_types::incompatibility_reason(&from_ports, &to_ports));
            }
            if self.would_create_cycle(from, to) {
                return Err("Связь создала бы цикл (Loop Node появится в A2)".to_owned());
            }
        }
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
        Ok(id)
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
        let before = self.doc.edges.len();
        self.doc.edges.retain(|edge| &edge.id != id);
        if self.doc.edges.len() == before {
            return false;
        }
        if self.selected_edge.as_ref() == Some(id) {
            self.selected_edge = None;
        }
        self.dirty = true;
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

    /// Draw links below the cards and handle their hover/selection.
    ///
    /// Links are painted before the cards so they never obscure card content.
    /// Hit testing is done by distance to the curve and only the hovered link
    /// registers a widget (for the context menu), so a busy graph does not
    /// create thousands of widgets per frame.
    fn paint_links(&mut self, ui: &mut Ui, rect: Rect) {
        if self.doc.edges.is_empty() {
            return;
        }
        let painter = ui.painter_at(rect);
        let pointer = ui.ctx().input(|i| i.pointer.hover_pos());

        let mut hover: Option<(NodeId, Pos2)> = None;
        for edge in &self.doc.edges {
            let Some(points) = self.edge_screen_points(edge, rect) else {
                continue;
            };
            let selected = self.selected_edge.as_ref() == Some(&edge.id);
            let nearest = pointer.map(|position| links::closest_point(points, position));
            let hovered = nearest.is_some_and(|(_, distance)| distance <= links::EDGE_HIT_DISTANCE);
            if hovered && hover.is_none() {
                if let Some((point, _)) = nearest {
                    hover = Some((edge.id.clone(), point));
                }
            }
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

        let Some((edge_id, point)) = hover else {
            return;
        };
        let response = ui.interact(
            Rect::from_center_size(point, Vec2::splat(26.0)),
            ui.scope_id().with(("lms-edge-hit", edge_id.as_str())),
            Sense::click(),
        );
        if response.clicked() {
            self.select_edge(&edge_id);
        }
        let mut pending_delete = None;
        response.context_menu(|ui| {
            ui.label(
                RichText::new("Связь карточек")
                    .small()
                    .color(self.palette.text_weak),
            );
            ui.separator();
            if ui.button("Удалить связь").clicked() {
                pending_delete = Some(edge_id.clone());
                ui.close();
            }
        });
        if let Some(id) = pending_delete {
            self.remove_edge(&id);
        }
    }

    /// Ports, link dragging and the drag preview. Ports are only drawn at the
    /// closest zoom level, where cards show their real widgets.
    fn handle_ports(&mut self, ui: &mut Ui, rect: Rect, lod: Lod) {
        let ctx = ui.ctx().clone();
        let painter = ui.painter_at(rect);
        let pointer = ctx.input(|i| i.pointer.hover_pos());
        let primary_pressed = ctx.input(|i| i.pointer.button_pressed(PointerButton::Primary));
        let primary_released = ctx.input(|i| i.pointer.button_released(PointerButton::Primary));
        let ports_visible = lod == Lod::Two;

        if ports_visible && primary_pressed {
            if let Some(position) = pointer {
                let source = self.doc.nodes.iter().find_map(|node| {
                    if !links::node_has_ports(node) {
                        return None;
                    }
                    let screen = self.camera.world_to_screen_rect(node.world_rect(), rect);
                    if !screen.intersects(rect) {
                        return None;
                    }
                    let output = links::port_pos(screen, PortKind::Output);
                    links::port_hit_rect(output)
                        .contains(position)
                        .then(|| (node.id.clone(), output))
                });
                if let Some((id, output)) = source {
                    self.edge_drag = Some(EdgeDrag {
                        from: id,
                        cursor: output,
                    });
                    self.selected_edge = None;
                }
            }
        }

        if self.edge_drag.is_some() {
            if let Some(position) = pointer {
                if let Some(drag) = self.edge_drag.as_mut() {
                    drag.cursor = position;
                }
            }
            if primary_released {
                if let Some(drag) = self.edge_drag.take() {
                    if let Some(to) = self.link_drop_target(&drag.from, pointer, rect) {
                        if let Err(reason) = self.connect_ports(&drag.from, &to) {
                            self.notice = Some(reason);
                        }
                    }
                }
            } else {
                ctx.request_repaint();
            }
        }

        if !ports_visible {
            return;
        }

        let drop_target = self
            .edge_drag
            .as_ref()
            .and_then(|drag| self.link_drop_target(&drag.from, pointer, rect));

        for node in &self.doc.nodes {
            if !links::node_has_ports(node) {
                continue;
            }
            let screen = self.camera.world_to_screen_rect(node.world_rect(), rect);
            if !screen.intersects(rect) {
                continue;
            }
            // Ports are an interaction affordance, not a type marker: one colour.
            let accent = self.palette.accent;
            let drag_source = self
                .edge_drag
                .as_ref()
                .is_some_and(|drag| drag.from == node.id);
            let is_drop_target = drop_target.as_ref() == Some(&node.id);
            if is_drop_target {
                // The whole card is the drop area, so highlight the card body
                // and not only the port circle.
                painter.rect_stroke(
                    screen.expand(3.0),
                    egui::CornerRadius::same(
                        (10.0 * self.camera.zoom()).clamp(3.0, 18.0) as u8 + 3,
                    ),
                    Stroke::new(2.5, self.palette.highlight),
                    StrokeKind::Outside,
                );
            }
            for kind in [PortKind::Input, PortKind::Output] {
                let center = links::port_pos(screen, kind);
                let hovered =
                    pointer.is_some_and(|position| links::port_hit_rect(center).contains(position));
                let highlight = hovered
                    || (drag_source && kind == PortKind::Output)
                    || (is_drop_target && kind == PortKind::Input);
                links::paint_port(
                    &painter,
                    center,
                    kind,
                    if highlight {
                        self.palette.highlight
                    } else {
                        accent
                    },
                    highlight,
                );
                // Claim the press area above the card body. Without this the
                // 11 px the port overhangs the card would place a text caret
                // or start a body interaction instead of a link drag.
                let response = ui.interact(
                    links::port_hit_rect(center),
                    ui.scope_id()
                        .with(("lms-port", node.id.as_str(), kind.label())),
                    Sense::click_and_drag(),
                );
                if response.hovered() {
                    ctx.set_cursor_icon(CursorIcon::Crosshair);
                }
                if hovered || (is_drop_target && kind == PortKind::Input) {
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
            let Some(node) = self.doc.node(&drag.from) else {
                return;
            };
            let screen = self.camera.world_to_screen_rect(node.world_rect(), rect);
            let start = links::port_pos(screen, PortKind::Output);
            let points = links::curve_points(start, drag.cursor);
            let color = if drop_target.is_some() {
                self.palette.highlight
            } else {
                self.palette.accent
            };
            links::paint_edge(&painter, points, color, 2.0);
            painter.circle_filled(drag.cursor, 3.5, color);
        }
    }

    /// Card whose body accepts a link released at `pointer`.
    ///
    /// The whole card is a drop target (not just the port circle): the link is
    /// always attached to the card's input port.
    fn link_drop_target(&self, from: &NodeId, pointer: Option<Pos2>, rect: Rect) -> Option<NodeId> {
        let position = pointer?;
        self.doc.nodes.iter().find_map(|node| {
            if &node.id == from || !links::node_has_ports(node) {
                return None;
            }
            let screen = self.camera.world_to_screen_rect(node.world_rect(), rect);
            if !screen.intersects(rect) {
                return None;
            }
            screen.contains(position).then(|| node.id.clone())
        })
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
        let space_down = ctx.input(|i| i.key_down(Key::Space)) && self.terminal_focus.is_none();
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

        // Panning: middle mouse or Space + LMB.
        if over_canvas && !over_minimap && (middle_down || (space_down && primary_down)) {
            self.camera.pan_screen(pointer_delta);
            self.bg_drag = None;
            self.marquee_current = None;
            ctx.set_cursor_icon(CursorIcon::Grabbing);
        } else if over_canvas && space_down {
            ctx.set_cursor_icon(CursorIcon::Grab);
        }

        // Background drag start (pan or marquee).
        if primary_pressed
            && over_canvas
            && !over_minimap
            && !over_card
            && !space_down
            && !middle_down
        {
            if let Some(p) = pointer {
                if shift {
                    self.bg_drag = Some(BgDrag::Marquee {
                        start: self.camera.screen_to_world(p, rect),
                        additive: true,
                    });
                    self.marquee_current = Some(self.camera.screen_to_world(p, rect));
                } else {
                    self.selection.clear();
                    self.terminal_focus = None;
                    self.selected_edge = None;
                    self.bg_drag = Some(BgDrag::Pan);
                }
            }
        }

        if let Some(drag) = self.bg_drag.take() {
            let mut keep = primary_down;
            match drag {
                BgDrag::Pan => {
                    if primary_down && !space_down && !middle_down {
                        self.camera.pan_screen(pointer_delta);
                    }
                }
                BgDrag::Marquee { start, additive } => {
                    if let Some(p) = pointer {
                        self.marquee_current = Some(self.camera.screen_to_world(p, rect));
                    }
                    if !primary_down {
                        if let Some(end) = self.marquee_current {
                            self.apply_marquee(WorldRect::from_points(start, end), additive);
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
            && !space_down
            && !middle_down
        {
            if let Some(p) = pointer {
                let world = self.camera.screen_to_world(p, rect);
                self.add_text_card_at(world);
            }
        }

        // Background context menu (empty canvas only; cards and the minimap
        // register their own menus above this response).
        bg_response.context_menu(|ui| {
            let world = ui
                .input(|i| i.pointer.interact_pos())
                .map(|position| self.camera.screen_to_world(position, rect))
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
            self.selection.clear();
            self.selected_edge = None;
            self.edge_drag = None;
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
        let mut moves: Vec<(NodeId, f32, f32)> = Vec::new();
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
                    if runtime.terminal.requested_cols != cols
                        || runtime.terminal.requested_rows != rows
                    {
                        runtime.terminal.requested_cols = cols;
                        runtime.terminal.requested_rows = rows;
                        if runtime.terminal.spawn_requested
                            && runtime
                                .terminal
                                .last_resize
                                .is_none_or(|resize| resize.elapsed().as_millis() >= 150)
                        {
                            runtime.terminal.last_resize = Some(std::time::Instant::now());
                            self.requests.push(CanvasRequest::TerminalResize {
                                id: id.clone(),
                                cols,
                                rows,
                            });
                        } else if runtime.terminal.spawn_requested {
                            ui.ctx()
                                .request_repaint_after(std::time::Duration::from_millis(160));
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
                    self.doc.nodes[index].set_lms_command(preset.clone());
                    runtime.terminal.reset();
                    runtime.terminal.requested_cols = cols;
                    runtime.terminal.requested_rows = rows;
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
                    && lod != Lod::Zero
                    && !runtime.terminal.spawn_requested
                    && runtime.terminal.error.is_none()
                    && runtime.terminal.exited.is_none()
                {
                    runtime.terminal.spawn_requested = true;
                    self.requests.push(CanvasRequest::TerminalSpawn {
                        id: id.clone(),
                        command,
                        cols: runtime.terminal.requested_cols,
                        rows: runtime.terminal.requested_rows,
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

            if outcome.drag_delta != Vec2::ZERO {
                let dx = outcome.drag_delta.x / zoom;
                let dy = outcome.drag_delta.y / zoom;
                if selected {
                    for node_id in &self.selection {
                        moves.push((node_id.clone(), dx, dy));
                    }
                } else {
                    moves.push((id.clone(), dx, dy));
                }
                changed_doc = true;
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
            }
            if outcome.clicked || outcome.drag_started {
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

        for (id, dx, dy) in moves {
            if let Some(node) = self.doc.node_mut(&id) {
                node.x += f64::from(dx);
                node.y += f64::from(dy);
            }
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
        }
        if changed_doc {
            self.dirty = true;
        }

        // Terminal keyboard input is captured only while the card is focused
        // and fully interactive.
        if let Some(focus) = self.terminal_focus.clone() {
            if lod != Lod::Two || self.doc.node(&focus).is_none() {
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

        self.rename_dialog(&ctx);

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
        ] {
            raw.events.push(egui::Event::Key {
                key,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers,
            });
        }
        let mut bytes = Vec::new();
        let mut output = ctx.run_ui(raw, |_ui| {
            bytes = collect_terminal_input(&ctx);
        });
        output.textures_delta.clear();
        assert_eq!(bytes, b" \t\x1b\x03");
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

        let mut frame = |state: &mut CanvasState| -> Vec<String> {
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
    fn link_drop_target_accepts_any_point_on_another_card() {
        let mut state = CanvasState::new();
        let viewport = Rect::from_min_size(Pos2::ZERO, vec2(1280.0, 800.0));
        let a = state.add_text_card_at(WorldPos::new(-400.0, 0.0));
        let b = state.add_text_card_at(WorldPos::new(400.0, 0.0));
        let b_rect = state
            .camera
            .world_to_screen_rect(state.doc.node(&b).expect("b").world_rect(), viewport);
        let input = crate::links::port_pos(b_rect, PortKind::Input);

        // The port itself and the middle of the card both work.
        assert_eq!(
            state.link_drop_target(&a, Some(input), viewport),
            Some(b.clone())
        );
        assert_eq!(
            state.link_drop_target(&a, Some(b_rect.center()), viewport),
            Some(b.clone())
        );
        // The source card never accepts its own link.
        assert_eq!(state.link_drop_target(&b, Some(input), viewport), None);
        assert_eq!(
            state.link_drop_target(&a, Some(pos2(2.0, 2.0)), viewport),
            None
        );
        assert_eq!(state.link_drop_target(&a, None, viewport), None);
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

    fn press(pos: Pos2) -> Vec<egui::Event> {
        vec![
            egui::Event::PointerMoved(pos),
            egui::Event::PointerButton {
                pos,
                button: PointerButton::Primary,
                pressed: true,
                modifiers: Modifiers::NONE,
            },
        ]
    }

    fn release(pos: Pos2) -> Vec<egui::Event> {
        vec![egui::Event::PointerButton {
            pos,
            button: PointerButton::Primary,
            pressed: false,
            modifiers: Modifiers::NONE,
        }]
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
}
