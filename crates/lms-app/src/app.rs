//! LOW-MULTI-SPACE application shell: industrial dark theme, Windows fonts,
//! non-blocking Tokio bridge, spatial canvas, scratchpad, vault tree and the
//! Spotlight omnibar.

use std::collections::{BTreeMap, VecDeque};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use egui::text::LayoutJob;
use egui::{
    Align, Align2, Color32, CornerRadius, FontId, Frame, Id, Key, Layout, Margin, Modifiers, Rect,
    RichText, ScrollArea, Sense, Stroke, StrokeKind, TextEdit, TextFormat, Ui, Vec2, WidgetText,
};
use egui_commonmark::{CommonMarkCache, CommonMarkViewer};
use lms_canvas::{
    CanvasRequest, CanvasState, CardWorkflowState, HistoryReport, Lod, Palette, ThemeId, minimap,
};
use lms_pty::{RgbColor, TerminalPalette, TerminalSpec};
use lms_types::config::AppConfig;
use lms_types::{CanvasFile, CanvasNode, NodeId, WorldPos, WorldRect};
use lms_vault::{IndexEntry, SearchHit, Vault, VaultWatcher, WatcherSignal};

use crate::config::ConfigSource;
use crate::core::{
    CoreBridge, CoreEvent, CoreRequest, NotePayload, SAVE_DEBOUNCE, SCRATCH_DEBOUNCE,
};
use crate::fonts::FontReport;
use crate::onboarding::Wizard;
use crate::onboarding_ui::{self, WizardAction};

pub struct LmsApp {
    state: CanvasState,
    core: CoreBridge,
    fonts: FontReport,
    theme: ThemeId,
    config: AppConfig,
    config_source: Option<ConfigSource>,
    vault_root: Option<PathBuf>,
    requested_root: PathBuf,
    default_agent: Option<String>,
    workspace_loaded: bool,
    pending_fit: bool,
    scratchpad_open: bool,
    last_scratch_text: String,
    doc_dirty_since: Option<Instant>,
    scratch_dirty_since: Option<Instant>,
    scratch_saving: bool,
    scratch_saved_at: Option<Instant>,
    revision: u64,
    saving: bool,
    last_saved_at: Option<Instant>,
    error: Option<String>,
    status: String,
    /// Transient undo/redo confirmation shown for two seconds.
    history_notice: Option<(String, Instant)>,
    cheatsheet_open: bool,
    wizard: Option<Wizard>,
    startup_notes: Vec<String>,

    watcher: Option<VaultWatcher>,
    watcher_boot: Option<crossbeam_channel::Receiver<Result<VaultWatcher, String>>>,
    index_entries: Vec<IndexEntry>,
    index_ticket: u64,
    vault_tree_open: bool,
    vault_filter: String,
    vault_selected: Option<String>,

    spotlight: SpotlightState,
    spotlight_cache: CommonMarkCache,
    pending_terminal_input: Vec<(NodeId, Vec<u8>)>,
    perf: PerfStats,
    perf_pan: bool,
    /// `LMS_WORKFLOW_AUTORUN=<trigger id>` starts one run after the workspace
    /// loads; used for budget measurements and headless smoke tests.
    autorun_trigger: Option<String>,
}

struct PerfStats {
    show: bool,
    log_enabled: bool,
    frame_ms: VecDeque<f32>,
    update_ms: VecDeque<f32>,
    redraws: VecDeque<Instant>,
    last_frame_start: Option<Instant>,
    last_frame_ms: f32,
    last_update_ms: f32,
    last_log: Option<Instant>,
    bench_phase: f32,
}

impl Default for PerfStats {
    fn default() -> Self {
        Self {
            show: false,
            log_enabled: std::env::var_os("LMS_PERF_LOG").is_some(),
            frame_ms: VecDeque::with_capacity(120),
            update_ms: VecDeque::with_capacity(120),
            redraws: VecDeque::with_capacity(256),
            last_frame_start: None,
            last_frame_ms: 0.0,
            last_update_ms: 0.0,
            last_log: None,
            bench_phase: 0.0,
        }
    }
}

impl PerfStats {
    fn begin_frame(&mut self, now: Instant) {
        if let Some(last) = self.last_frame_start {
            let ms = now.duration_since(last).as_secs_f32() * 1000.0;
            self.last_frame_ms = ms;
            push_ring(&mut self.frame_ms, ms);
        }
        self.last_frame_start = Some(now);
        self.redraws.push_back(now);
        while self
            .redraws
            .front()
            .is_some_and(|time| now.duration_since(*time).as_secs_f32() > 1.0)
        {
            self.redraws.pop_front();
        }
    }

    fn finish_update(&mut self, ms: f32) {
        self.last_update_ms = ms;
        push_ring(&mut self.update_ms, ms);
    }

    fn fps(&self) -> f32 {
        if self.last_frame_ms > 0.0 {
            1000.0 / self.last_frame_ms
        } else {
            0.0
        }
    }

    fn redraws_per_sec(&self) -> usize {
        self.redraws.len()
    }

    fn percentile(values: &VecDeque<f32>, percentile: f32) -> f32 {
        if values.is_empty() {
            return 0.0;
        }
        let mut sorted: Vec<f32> = values.iter().copied().collect();
        sorted.sort_by(f32::total_cmp);
        let index = ((sorted.len() - 1) as f32 * percentile).round() as usize;
        sorted[index.min(sorted.len() - 1)]
    }

    fn maybe_log(&mut self, stats: lms_canvas::CanvasStats) {
        if !self.log_enabled {
            return;
        }
        let now = Instant::now();
        if self
            .last_log
            .is_some_and(|last| now.duration_since(last).as_secs_f32() < 1.0)
        {
            return;
        }
        self.last_log = Some(now);
        log::info!(
            "perf frame={:.2}ms p50={:.2}ms p95={:.2}ms update={:.2}ms u50={:.2}ms u95={:.2}ms redraws={}/s grid={:.2}ms cards={:.2}ms terminal={:.2}ms markdown={:.2}ms minimap={:.2}ms links={:.2}ms edges={} nodes={}/{}",
            self.last_frame_ms,
            Self::percentile(&self.frame_ms, 0.50),
            Self::percentile(&self.frame_ms, 0.95),
            self.last_update_ms,
            Self::percentile(&self.update_ms, 0.50),
            Self::percentile(&self.update_ms, 0.95),
            self.redraws_per_sec(),
            stats.grid_ms,
            stats.cards_ms,
            stats.terminal_ms,
            stats.markdown_ms,
            stats.minimap_ms,
            stats.links_ms,
            stats.edges,
            stats.visible_nodes,
            stats.total_nodes,
        );
    }
}

fn push_ring(ring: &mut VecDeque<f32>, value: f32) {
    if ring.len() == 120 {
        ring.pop_front();
    }
    ring.push_back(value);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SpotlightTab {
    All,
    Notes,
    Canvas,
    Tags,
    Commands,
}

impl SpotlightTab {
    const ORDER: [Self; 5] = [
        Self::All,
        Self::Notes,
        Self::Canvas,
        Self::Tags,
        Self::Commands,
    ];

    fn label(self) -> &'static str {
        match self {
            Self::All => "Всё",
            Self::Notes => "Заметки",
            Self::Canvas => "Холст",
            Self::Tags => "Теги",
            Self::Commands => "Команды",
        }
    }

    fn next(self) -> Self {
        let index = Self::ORDER.iter().position(|tab| *tab == self).unwrap_or(0);
        Self::ORDER[(index + 1) % Self::ORDER.len()]
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SpotlightCommand {
    NewCard,
    NewTerminal,
    NewRunner,
    FitCanvas,
    Scratchpad,
    VaultTree,
    RefreshIndex,
    SaveAll,
    Undo,
    Redo,
    DuplicateSelection,
    CopySelection,
    PasteClipboard,
    Zoom100,
    Cheatsheet,
}

impl SpotlightCommand {
    const ALL: [(Self, &'static str, &'static str); 15] = [
        (
            Self::NewCard,
            "Новая карточка",
            "Создать текстовую карточку в центре холста",
        ),
        (
            Self::NewTerminal,
            "Новый терминал",
            "Интерактивная PTY/ConPTY-карточка",
        ),
        (
            Self::NewRunner,
            "Новый runner",
            "Headless-команда с выводом и Zero-MCP bus",
        ),
        (
            Self::FitCanvas,
            "Вписать холст",
            "Показать все карточки в кадре",
        ),
        (
            Self::Scratchpad,
            "Быстрый блокнот",
            "Открыть панель Scratchpad (Alt+S)",
        ),
        (
            Self::VaultTree,
            "Дерево Vault",
            "Показать список заметок Obsidian (Alt+V)",
        ),
        (
            Self::RefreshIndex,
            "Обновить индекс",
            "Пересканировать vault и перестроить BM25",
        ),
        (
            Self::SaveAll,
            "Сохранить всё",
            "workspace.canvas, заметки и блокнот (Ctrl+S)",
        ),
        (
            Self::Undo,
            "Отменить",
            "Шаг назад по истории холста (Ctrl+Z)",
        ),
        (
            Self::Redo,
            "Повторить",
            "Шаг вперёд по истории холста (Ctrl+Shift+Z / Ctrl+Y)",
        ),
        (
            Self::DuplicateSelection,
            "Дублировать выделенное",
            "Копии карточек со сдвигом +36 и связи между ними (Ctrl+D)",
        ),
        (
            Self::CopySelection,
            "Копировать",
            "Выделенные карточки и связи в буфер (Ctrl+C)",
        ),
        (
            Self::PasteClipboard,
            "Вставить",
            "Вставка буфера по курсору (Ctrl+V / Ctrl+Shift+V)",
        ),
        (
            Self::Zoom100,
            "Масштаб 100%",
            "Сбросить зум холста (Ctrl+0)",
        ),
        (
            Self::Cheatsheet,
            "Справка по клавишам",
            "Все горячие клавиши холста (F1)",
        ),
    ];
}

#[derive(Clone)]
enum SpotlightItem {
    Note {
        rel_path: String,
        title: String,
        snippet: String,
        preview: String,
        tags: Vec<String>,
        backlinks: Vec<String>,
    },
    Canvas {
        node_id: NodeId,
        title: String,
        snippet: String,
        kind: &'static str,
    },
    Tag {
        tag: String,
        count: usize,
    },
    Command {
        command: SpotlightCommand,
        label: String,
        description: String,
    },
}

impl SpotlightItem {
    fn title(&self) -> String {
        match self {
            Self::Note { title, .. } | Self::Canvas { title, .. } => title.clone(),
            Self::Tag { tag, .. } => format!("#{tag}"),
            Self::Command { label, .. } => label.clone(),
        }
    }

    fn snippet(&self) -> String {
        match self {
            Self::Note { snippet, .. } | Self::Canvas { snippet, .. } => snippet.clone(),
            Self::Tag { count, .. } => format!("встречается в {count} заметках"),
            Self::Command { description, .. } => description.clone(),
        }
    }
}

struct SpotlightState {
    open: bool,
    query: String,
    tab: SpotlightTab,
    selected: usize,
    activate: bool,
    focus: bool,
    ticket: u64,
    hits: Vec<SearchHit>,
    hits_query: String,
    last_sent_query: String,
    changed_at: Option<Instant>,
    tag_filter: Option<String>,
    pending_note: Option<String>,
}

impl Default for SpotlightState {
    fn default() -> Self {
        Self {
            open: false,
            query: String::new(),
            tab: SpotlightTab::All,
            selected: 0,
            activate: false,
            focus: false,
            ticket: 0,
            hits: Vec::new(),
            hits_query: String::new(),
            last_sent_query: String::new(),
            changed_at: None,
            tag_filter: None,
            pending_note: None,
        }
    }
}

impl LmsApp {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        let ctx = cc.egui_ctx.clone();
        let font_report = crate::fonts::install(&ctx);

        let loaded = crate::config::load_from_env();
        if let Some(warning) = &loaded.warning {
            log::warn!("{warning}");
        }
        let legacy_theme =
            theme_settings_path().and_then(|path| std::fs::read_to_string(path).ok());
        let theme = crate::config::pick_theme(
            std::env::var("LMS_THEME").ok().as_deref(),
            loaded.config.ui.theme.as_deref(),
            legacy_theme.as_deref(),
        );
        let env_vault = std::env::var_os("LMS_VAULT");
        let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        let fallback_vault = Path::new(crate::config::DEFAULT_VAULT);
        let config_root = loaded.config.vault.root.as_deref();
        let vault = crate::config::pick_vault_root(
            env_vault.as_deref(),
            config_root,
            config_root.is_some_and(|path| path.is_dir()),
            fallback_vault,
            fallback_vault.is_dir(),
            &cwd,
        );
        let mut startup_notes = Vec::new();
        if let Some(warning) = loaded.warning {
            startup_notes.push(warning);
        }
        if let Some(missing) = &vault.missing {
            startup_notes.push(format!("vault не найден: {}", missing.display()));
        }
        let config = loaded.config;
        let config_source = loaded.source;
        let palette = theme.palette();
        crate::theme::install(&ctx, &palette);

        let core = CoreBridge::new(ctx.clone());
        core.send(CoreRequest::SetTerminalTheme {
            palette: terminal_palette_for(&palette),
        });
        let error = core.startup_error().map(str::to_owned);
        let requested_root = vault.path;
        let default_name = ["COMPUTERNAME", "HOSTNAME"].iter().find_map(|key| {
            std::env::var(key)
                .ok()
                .map(|value| value.trim().to_owned())
                .filter(|value| !value.is_empty())
        });
        let wizard = if error.is_none() && !config.onboarding_completed {
            Some(Wizard::new(config.clone(), theme, default_name))
        } else {
            None
        };
        let has_wizard = wizard.is_some();

        let mut state = CanvasState::new();
        state.palette = palette;

        let mut app = Self {
            state,
            core,
            fonts: font_report,
            theme,
            config,
            config_source,
            vault_root: None,
            requested_root,
            default_agent: None,
            workspace_loaded: false,
            pending_fit: false,
            scratchpad_open: false,
            last_scratch_text: String::new(),
            doc_dirty_since: None,
            scratch_dirty_since: None,
            scratch_saving: false,
            scratch_saved_at: None,
            revision: 0,
            saving: false,
            last_saved_at: None,
            error,
            status: "Инициализация…".to_owned(),
            history_notice: None,
            cheatsheet_open: false,
            wizard,
            startup_notes,
            watcher: None,
            watcher_boot: None,
            index_entries: Vec::new(),
            index_ticket: 0,
            vault_tree_open: false,
            vault_filter: String::new(),
            vault_selected: None,
            spotlight: SpotlightState::default(),
            spotlight_cache: CommonMarkCache::default(),
            pending_terminal_input: Vec::new(),
            perf: PerfStats::default(),
            perf_pan: std::env::var_os("LMS_PERF_PAN").is_some(),
            autorun_trigger: std::env::var("LMS_WORKFLOW_AUTORUN").ok(),
        };
        if !has_wizard {
            app.request_workspace();
        }
        app
    }

    fn request_workspace(&mut self) {
        if self.error.is_some() {
            return;
        }
        log::info!("vault root: {}", self.requested_root.display());
        self.core.send(CoreRequest::LoadWorkspace {
            root: self.requested_root.clone(),
        });
    }

    fn apply_terminal_snapshot(&mut self, id: NodeId, snapshot: lms_pty::TerminalSnapshot) {
        self.state.set_terminal_snapshot(&id, snapshot);
        if let Some(index) = self
            .pending_terminal_input
            .iter()
            .position(|(pending, _)| pending == &id)
        {
            let (_, bytes) = self.pending_terminal_input.remove(index);
            self.core.send(CoreRequest::TerminalInput { id, bytes });
        }
    }

    fn poll_core(&mut self) {
        for (id, snapshot) in self.core.take_terminal_snapshots() {
            self.apply_terminal_snapshot(id, snapshot);
        }
        for event in self.core.drain() {
            match event {
                CoreEvent::WorkspaceLoaded {
                    root,
                    canvas,
                    notes,
                    scratchpad,
                    warnings,
                    agents,
                    default_agent,
                } => self.apply_workspace(
                    root,
                    canvas,
                    notes,
                    scratchpad,
                    warnings,
                    agents,
                    default_agent,
                ),
                CoreEvent::NotesLoaded { notes } => {
                    for note in notes {
                        self.state.apply_note_text(&note.rel_path, &note.content);
                    }
                }
                CoreEvent::CanvasSaved { revision, bytes } => {
                    if revision == self.revision {
                        self.saving = false;
                        self.last_saved_at = Some(Instant::now());
                        self.status = format!("workspace.canvas · {:.1} КБ", bytes as f32 / 1024.0);
                    }
                }
                CoreEvent::ConfigSaved { path } => {
                    log::debug!("config saved: {}", path.display());
                }
                CoreEvent::NoteSaved { rel, bytes } => {
                    self.status = format!("{rel} · сохранено ({bytes} Б)");
                    self.state.clear_notes_dirty(&[rel]);
                }
                CoreEvent::ScratchpadSaved { bytes } => {
                    self.scratch_saving = false;
                    self.scratch_saved_at = Some(Instant::now());
                    self.status = format!("Scratchpad · автосохранение ({bytes} Б)");
                }
                CoreEvent::TerminalSpawned { id, pid } => {
                    self.state.set_terminal_spawned(&id, pid);
                    self.error = None;
                    self.status = match pid {
                        Some(pid) => format!("PTY запущен · pid {pid}"),
                        None => "PTY запущен".to_owned(),
                    };
                }
                CoreEvent::TerminalSnapshotsReady => {
                    // Frames live in the coalescing inbox and are applied at
                    // the start of every frame; the wake-up only repaints.
                }
                CoreEvent::TerminalExited { id, code } => {
                    // Apply the final frame before reporting the exit, so the
                    // last screen contents can never be lost.
                    if let Some(snapshot) = self.core.take_terminal_snapshot(&id) {
                        self.apply_terminal_snapshot(id.clone(), snapshot);
                    }
                    self.state.set_terminal_exited(&id, code);
                    self.status = match code {
                        Some(code) => format!("PTY завершён · код {code}"),
                        None => "PTY завершён".to_owned(),
                    };
                }
                CoreEvent::TerminalError { id, message } => {
                    log::warn!("terminal: {message}");
                    self.pending_terminal_input
                        .retain(|(pending, _)| pending != &id);
                    self.state.set_terminal_error(&id, message.clone());
                    self.error = Some(format!("terminal: {message}"));
                }
                CoreEvent::RunnerStarted { id, pid } => {
                    self.state.set_runner_started(&id);
                    self.error = None;
                    self.status = match pid {
                        Some(pid) => format!("runner · pid {pid}"),
                        None => "runner запущен".to_owned(),
                    };
                }
                CoreEvent::RunnerStdout { id, line } => {
                    self.state.append_runner_output(&id, &line, false);
                }
                CoreEvent::RunnerStderr { id, line } => {
                    self.state.append_runner_output(&id, &line, true);
                }
                CoreEvent::RunnerFinished { id, success, code } => {
                    self.state.finish_runner(&id, success, code);
                    self.status = format!("runner: {}", if success { "ok" } else { "ошибка" });
                }
                CoreEvent::RunnerError { id, message } => {
                    self.state.set_runner_error(&id, message.clone());
                    self.error = Some(format!("runner: {message}"));
                }
                CoreEvent::RunnerCancelled { id } => {
                    self.state.set_runner_cancelled(&id);
                    self.status = "runner остановлен".to_owned();
                }
                CoreEvent::WorkflowNode {
                    node,
                    status,
                    message,
                    duration_ms,
                } => {
                    let state = match status {
                        lms_workflow::NodeStatus::Idle => CardWorkflowState::Idle,
                        lms_workflow::NodeStatus::Running => CardWorkflowState::Running,
                        lms_workflow::NodeStatus::Success => CardWorkflowState::Success,
                        lms_workflow::NodeStatus::Error => CardWorkflowState::Error,
                    };
                    self.state
                        .set_workflow_state(&node, state, message.clone(), duration_ms);
                    if state == CardWorkflowState::Error {
                        if let Some(message) = message {
                            self.error = Some(format!("workflow: {message}"));
                            self.status = format!("Workflow: {message}");
                        }
                    } else if state == CardWorkflowState::Running {
                        self.status = format!("Workflow: {node}");
                    }
                }
                CoreEvent::WorkflowFinished { trigger, outcome } => {
                    self.state.clear_workflow_running();
                    self.status = match outcome {
                        lms_workflow::RunOutcome::Success { nodes, duration_ms } => {
                            format!("Workflow: успех · {nodes} нод · {duration_ms} мс")
                        }
                        lms_workflow::RunOutcome::Failed { message } => {
                            self.error = Some(format!("workflow: {message}"));
                            format!("Workflow: ошибка · {message}")
                        }
                        lms_workflow::RunOutcome::Cancelled => {
                            format!("Workflow: отменён · {trigger}")
                        }
                    };
                }
                CoreEvent::WorkflowCard { rel_path, x, y } => {
                    let exists = self.state.doc.nodes.iter().any(|node| {
                        node.is_markdown() && node.file.as_deref() == Some(rel_path.as_str())
                    });
                    if !exists {
                        // Workflow output is not a user gesture: keep it out of the history.
                        self.state.without_history(|state| {
                            state.add_markdown_card(rel_path.clone(), WorldPos::new(x, y));
                        });
                        self.doc_dirty_since = Some(Instant::now());
                    }
                    self.status = format!("Workflow: карточка {rel_path}");
                }
                CoreEvent::WorkflowNotice { message } => {
                    log::warn!("workflow: {message}");
                    self.status = format!("Workflow: {message}");
                }
                CoreEvent::SearchResults {
                    ticket,
                    hits,
                    query,
                } => {
                    if ticket == self.spotlight.ticket {
                        self.spotlight.hits = hits;
                        self.spotlight.hits_query = query;
                        let len = self.spotlight.hits.len();
                        if self.spotlight.selected >= len {
                            self.spotlight.selected = len.saturating_sub(1);
                        }
                    }
                }
                CoreEvent::IndexRefreshed {
                    ticket,
                    entries,
                    warnings,
                } => {
                    if ticket == self.index_ticket {
                        self.index_entries = entries;
                        self.status = format!("индекс vault: {} заметок", self.index_entries.len());
                        if !warnings.is_empty() {
                            self.error = Some(warnings.join(" · "));
                        }
                    }
                }
                CoreEvent::Failed { context, message } => {
                    log::warn!("{context}: {message}");
                    self.error = Some(format!("{context}: {message}"));
                    self.saving = false;
                    self.scratch_saving = false;
                }
            }
        }
    }

    fn poll_watcher(&mut self) {
        if let Some(boot) = &self.watcher_boot {
            match boot.try_recv() {
                Ok(Ok(watcher)) => {
                    log::info!("vault watcher started");
                    self.watcher = Some(watcher);
                    self.watcher_boot = None;
                }
                Ok(Err(error)) => {
                    log::warn!("vault watcher unavailable: {error}");
                    self.error = Some(format!("watcher: {error}"));
                    self.watcher_boot = None;
                }
                Err(crossbeam_channel::TryRecvError::Empty) => {
                    return;
                }
                Err(crossbeam_channel::TryRecvError::Disconnected) => {
                    self.watcher_boot = None;
                    return;
                }
            }
        }
        let signals = self
            .watcher
            .as_ref()
            .map(VaultWatcher::try_recv)
            .unwrap_or_default();
        if signals.is_empty() {
            return;
        }
        let Some(root) = self.vault_root.clone() else {
            return;
        };
        for signal in signals {
            match signal {
                WatcherSignal::External { rel_paths } => {
                    self.request_index_refresh();
                    let rels: Vec<String> = rel_paths
                        .into_iter()
                        .filter(|path| path.to_lowercase().ends_with(".md"))
                        .collect();
                    if !rels.is_empty() {
                        self.core.send(CoreRequest::ReadNotes {
                            root: root.clone(),
                            rels,
                        });
                    }
                    self.status = "Vault: внешние изменения → переиндексация".to_owned();
                }
                WatcherSignal::Internal { count } => {
                    log::debug!("ignored {count} internal vault events");
                }
                WatcherSignal::Error(message) => {
                    self.error = Some(format!("watcher: {message}"));
                }
            }
        }
    }

    fn apply_workspace(
        &mut self,
        root: PathBuf,
        canvas: Option<CanvasFile>,
        notes: Vec<NotePayload>,
        scratchpad: Option<String>,
        warnings: Vec<String>,
        agents: Vec<lms_pty::AgentPreset>,
        default_agent: Option<String>,
    ) {
        if !warnings.is_empty() {
            self.error = Some(warnings.join(" · "));
        }
        self.state.agents = agents;
        self.default_agent = default_agent;
        self.vault_root = Some(root.clone());
        self.workspace_loaded = true;

        match canvas {
            Some(doc) => {
                let rels: Vec<String> = doc
                    .nodes
                    .iter()
                    .filter_map(|node| node.file.clone())
                    .collect();
                self.state.set_doc(doc);
                self.state.ensure_scratchpad();
                if let Some(scratchpad) = scratchpad {
                    if self.state.scratchpad_text().trim().is_empty() {
                        if let Some(text) = self.state.scratchpad_text_mut() {
                            *text = scratchpad;
                        }
                        self.state.mark_dirty();
                    }
                }
                for note in &notes {
                    self.state.apply_note_text(&note.rel_path, &note.content);
                }
                let loaded: std::collections::BTreeSet<&str> =
                    notes.iter().map(|note| note.rel_path.as_str()).collect();
                let missing: Vec<String> = rels
                    .into_iter()
                    .filter(|rel| !loaded.contains(rel.as_str()))
                    .collect();
                if !missing.is_empty() {
                    self.core.send(CoreRequest::ReadNotes {
                        root: root.clone(),
                        rels: missing,
                    });
                }
                self.status = "workspace.canvas загружен".to_owned();
            }
            None => {
                let (doc, contents) = scaffold_canvas(&notes, scratchpad.as_deref());
                self.state.set_doc(doc);
                for (rel, content) in contents {
                    self.state.apply_note_text(&rel, &content);
                }
                self.state.mark_dirty();
                self.status = format!("новый холст · {} заметок", notes.len());
            }
        }

        self.last_scratch_text = self.state.scratchpad_text().to_owned();
        self.pending_fit = true;
        self.doc_dirty_since = Some(Instant::now());
        self.start_watcher(root);
        self.request_index_refresh();
    }

    fn start_watcher(&mut self, root: PathBuf) {
        let registry = self.core.registry();
        let (sender, receiver) = crossbeam_channel::unbounded();
        let spawned = std::thread::Builder::new()
            .name("lms-watcher-boot".to_owned())
            .spawn(move || {
                let result =
                    VaultWatcher::start(&root, registry).map_err(|error| error.to_string());
                let _ = sender.send(result);
            });
        match spawned {
            Ok(_) => self.watcher_boot = Some(receiver),
            Err(error) => {
                log::warn!("vault watcher thread unavailable: {error}");
                self.error = Some(format!("watcher: {error}"));
            }
        }
    }

    fn request_index_refresh(&mut self) {
        let Some(root) = self.vault_root.clone() else {
            return;
        };
        self.index_ticket = self.index_ticket.wrapping_add(1);
        self.core.send(CoreRequest::RefreshIndex {
            root,
            ticket: self.index_ticket,
        });
    }

    fn handle_shortcuts(&mut self, ctx: &egui::Context) {
        if !self.workspace_loaded {
            return;
        }
        // Ctrl+S saves here, before the canvas or the PTY can turn it into XOFF.
        if ctx.input_mut(|i| i.consume_key(Modifiers::COMMAND, Key::S)) {
            self.save_all();
        }
        if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::F3)) {
            self.perf.show = !self.perf.show;
        }
        let ctrl_space = ctx.input_mut(|i| i.consume_key(Modifiers::COMMAND, Key::Space));
        let ctrl_k = ctx.input_mut(|i| i.consume_key(Modifiers::COMMAND, Key::K));
        if ctrl_space || ctrl_k {
            if self.spotlight.open {
                self.close_spotlight();
            } else {
                self.open_spotlight();
            }
        }

        if self.spotlight.open {
            if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape)) {
                self.close_spotlight();
            }
            if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Tab)) {
                self.spotlight.tab = self.spotlight.tab.next();
                self.spotlight.selected = 0;
            }
            if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::ArrowDown)) {
                self.spotlight.selected = self.spotlight.selected.saturating_add(1);
            }
            if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::ArrowUp)) {
                self.spotlight.selected = self.spotlight.selected.saturating_sub(1);
            }
            if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Enter)) {
                self.spotlight.activate = true;
            }
            return;
        }

        // F1 belongs to the shell when a terminal or text field owns the keys.
        if !ctx.egui_wants_keyboard_input()
            && !self.state.terminal_focused()
            && ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::F1))
        {
            self.cheatsheet_open = !self.cheatsheet_open;
        }
        if self.cheatsheet_open {
            if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape)) {
                self.cheatsheet_open = false;
            }
            return;
        }

        // Undo/redo. A focused text field (or the PTY) owns these keys, so the
        // shell only takes them when egui does not want keyboard input.
        if !ctx.egui_wants_keyboard_input() && !self.state.terminal_focused() {
            let redo = ctx
                .input_mut(|i| i.consume_key(Modifiers::COMMAND | Modifiers::SHIFT, Key::Z))
                || ctx.input_mut(|i| i.consume_key(Modifiers::COMMAND, Key::Y));
            let undo = ctx.input_mut(|i| i.consume_key(Modifiers::COMMAND, Key::Z));
            if redo {
                self.redo();
            } else if undo {
                self.undo();
            }
        }

        if !ctx.egui_wants_keyboard_input() && !self.state.terminal_focused() {
            self.handle_editing_shortcuts(ctx);
        }

        if ctx.input_mut(|i| i.consume_key(Modifiers::ALT, Key::S)) {
            self.scratchpad_open = !self.scratchpad_open;
            self.state.ensure_scratchpad();
        }
        if ctx.input_mut(|i| i.consume_key(Modifiers::ALT, Key::V)) {
            self.vault_tree_open = !self.vault_tree_open;
            if self.vault_tree_open && self.index_entries.is_empty() {
                self.request_index_refresh();
            }
        }
        let slash = !ctx.egui_wants_keyboard_input()
            && !self.state.terminal_focused()
            && ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Slash));
        if slash {
            self.open_spotlight();
        }
    }

    fn open_spotlight(&mut self) {
        self.spotlight.open = true;
        self.spotlight.focus = true;
        self.spotlight.query.clear();
        self.spotlight.tab = SpotlightTab::All;
        self.spotlight.selected = 0;
        self.spotlight.hits.clear();
        self.spotlight.hits_query.clear();
        self.spotlight.last_sent_query.clear();
        self.spotlight.changed_at = None;
        self.spotlight.tag_filter = None;
        self.request_spotlight_search(true);
    }

    fn close_spotlight(&mut self) {
        self.spotlight.open = false;
        self.spotlight.activate = false;
    }

    fn request_spotlight_search(&mut self, force: bool) {
        if !self.spotlight.open {
            return;
        }
        let query = self.spotlight.query.clone();
        let trimmed = query.trim();
        let prefix = trimmed.chars().next();
        if matches!(prefix, Some('@') | Some('>')) {
            self.spotlight.last_sent_query = query;
            return;
        }
        if !force && query == self.spotlight.last_sent_query {
            return;
        }
        let Some(root) = self.vault_root.clone() else {
            return;
        };
        self.spotlight.ticket = self.spotlight.ticket.wrapping_add(1);
        self.spotlight.last_sent_query = query.clone();
        self.spotlight.changed_at = None;
        self.core.send(CoreRequest::Search {
            root,
            query,
            limit: 48,
            ticket: self.spotlight.ticket,
        });
    }

    fn tick_spotlight_search(&mut self, ctx: &egui::Context) {
        if !self.spotlight.open || self.spotlight.query == self.spotlight.last_sent_query {
            return;
        }
        if self
            .spotlight
            .changed_at
            .is_some_and(|changed| changed.elapsed().as_millis() >= 90)
        {
            self.request_spotlight_search(false);
        } else {
            ctx.request_repaint_after(std::time::Duration::from_millis(110));
        }
    }

    fn spotlight_items(&self) -> Vec<SpotlightItem> {
        let raw = self.spotlight.query.trim();
        let (mode, needle) = split_spotlight_query(raw);
        let needle_lower = needle.to_lowercase();
        let tab = self.spotlight.tab;

        let want_tags = mode == Some('#') || (mode.is_none() && tab == SpotlightTab::Tags);
        let want_commands = mode == Some('>') || (mode.is_none() && tab == SpotlightTab::Commands);
        let want_canvas = mode == Some('@')
            || (mode.is_none() && matches!(tab, SpotlightTab::All | SpotlightTab::Canvas));
        let want_notes = mode.is_none() && matches!(tab, SpotlightTab::All | SpotlightTab::Notes);

        let mut items = Vec::new();
        if want_commands {
            items.extend(self.command_items(&needle_lower));
            return items;
        }
        if want_tags {
            items.extend(self.tag_items(&needle_lower));
            return items;
        }
        if want_notes {
            items.extend(self.note_items(&needle_lower));
        }
        if want_canvas {
            items.extend(self.canvas_items(&needle_lower));
        }
        items.truncate(32);
        items
    }

    fn note_items(&self, needle: &str) -> Vec<SpotlightItem> {
        let sent = self.spotlight.last_sent_query.trim();
        let tagged = self.spotlight.tag_filter.is_some();
        let ready = !tagged && self.spotlight.hits_query.trim() == sent;
        let mut items: Vec<SpotlightItem> = Vec::new();

        if ready {
            for hit in &self.spotlight.hits {
                items.push(SpotlightItem::Note {
                    rel_path: hit.rel_path.clone(),
                    title: hit.title.clone(),
                    snippet: hit.snippet.clone(),
                    preview: hit.preview.clone(),
                    tags: hit.tags.clone(),
                    backlinks: hit.backlinks.clone(),
                });
                if items.len() >= 24 {
                    break;
                }
            }
        }

        if items.is_empty() {
            for entry in &self.index_entries {
                if let Some(filter) = &self.spotlight.tag_filter {
                    if !entry
                        .tags
                        .iter()
                        .any(|tag| tag.eq_ignore_ascii_case(filter))
                    {
                        continue;
                    }
                }
                if !needle.is_empty()
                    && !entry.title.to_lowercase().contains(needle)
                    && !entry.rel_path.to_lowercase().contains(needle)
                {
                    continue;
                }
                items.push(SpotlightItem::Note {
                    rel_path: entry.rel_path.clone(),
                    title: entry.title.clone(),
                    snippet: if entry.tags.is_empty() {
                        entry.rel_path.clone()
                    } else {
                        entry
                            .tags
                            .iter()
                            .map(|tag| format!("#{tag}"))
                            .collect::<Vec<_>>()
                            .join(" · ")
                    },
                    preview: String::new(),
                    tags: entry.tags.clone(),
                    backlinks: entry.backlinks.clone(),
                });
                if items.len() >= 24 {
                    break;
                }
            }
        }
        items
    }

    fn canvas_items(&self, needle: &str) -> Vec<SpotlightItem> {
        let mut items = Vec::new();
        for node in self.state.doc.nodes.iter().rev() {
            let title = node.title();
            let body = node
                .text
                .as_deref()
                .or_else(|| self.state.runtime.get(&node.id).map(|rt| rt.text.as_str()))
                .unwrap_or_default();
            if !needle.is_empty()
                && !title.to_lowercase().contains(needle)
                && !body.to_lowercase().contains(needle)
            {
                continue;
            }
            let snippet: String = body
                .lines()
                .map(str::trim)
                .find(|line| !line.is_empty())
                .unwrap_or("")
                .chars()
                .take(160)
                .collect();
            items.push(SpotlightItem::Canvas {
                node_id: node.id.clone(),
                title,
                snippet,
                kind: if node.is_scratchpad() {
                    "scratchpad"
                } else if node.is_markdown() {
                    "markdown"
                } else {
                    "card"
                },
            });
            if items.len() >= 16 {
                break;
            }
        }
        items
    }

    fn tag_items(&self, needle: &str) -> Vec<SpotlightItem> {
        let mut counts: BTreeMap<String, usize> = BTreeMap::new();
        for entry in &self.index_entries {
            for tag in &entry.tags {
                if needle.is_empty() || tag.to_lowercase().starts_with(needle) {
                    *counts.entry(tag.clone()).or_insert(0) += 1;
                }
            }
        }
        let mut tags: Vec<(String, usize)> = counts.into_iter().collect();
        tags.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        tags.truncate(40);
        tags.into_iter()
            .map(|(tag, count)| SpotlightItem::Tag { tag, count })
            .collect()
    }

    fn command_items(&self, needle: &str) -> Vec<SpotlightItem> {
        SpotlightCommand::ALL
            .iter()
            .filter(|(_, label, description)| {
                needle.is_empty()
                    || label.to_lowercase().contains(needle)
                    || description.to_lowercase().contains(needle)
            })
            .map(|(command, label, description)| SpotlightItem::Command {
                command: *command,
                label: (*label).to_owned(),
                description: (*description).to_owned(),
            })
            .collect()
    }

    fn activate_spotlight(&mut self, item: SpotlightItem, ctx: &egui::Context) {
        match item {
            SpotlightItem::Note { rel_path, .. } => {
                self.open_note(&rel_path);
                self.close_spotlight();
            }
            SpotlightItem::Canvas { node_id, .. } => {
                self.state.select_node(&node_id, true);
                self.close_spotlight();
            }
            SpotlightItem::Tag { tag, .. } => {
                self.spotlight.tag_filter = Some(tag.clone());
                self.spotlight.query.clear();
                self.spotlight.tab = SpotlightTab::Notes;
                self.spotlight.selected = 0;
                self.spotlight.hits.clear();
                self.spotlight.hits_query.clear();
                self.spotlight.last_sent_query.clear();
                self.spotlight.changed_at = None;
                self.status = format!("фильтр по тегу #{tag}");
            }
            SpotlightItem::Command { command, .. } => {
                self.run_command(command, ctx);
                self.close_spotlight();
            }
        }
    }

    fn run_command(&mut self, command: SpotlightCommand, ctx: &egui::Context) {
        match command {
            SpotlightCommand::NewCard => {
                self.state.add_text_card_centered();
            }
            SpotlightCommand::NewTerminal => {
                self.state.add_terminal_centered();
            }
            SpotlightCommand::NewRunner => {
                self.state.add_runner_centered();
            }
            SpotlightCommand::FitCanvas => self.state.fit_camera(),
            SpotlightCommand::Scratchpad => {
                self.scratchpad_open = true;
                self.state.ensure_scratchpad();
            }
            SpotlightCommand::VaultTree => {
                self.vault_tree_open = true;
                if self.index_entries.is_empty() {
                    self.request_index_refresh();
                }
            }
            SpotlightCommand::RefreshIndex => self.request_index_refresh(),
            SpotlightCommand::SaveAll => self.save_all(),
            SpotlightCommand::Undo => self.undo(),
            SpotlightCommand::Redo => self.redo(),
            SpotlightCommand::DuplicateSelection => self.duplicate_selection(),
            SpotlightCommand::CopySelection => self.copy_selection(ctx),
            SpotlightCommand::PasteClipboard => self.paste_clipboard(ctx),
            SpotlightCommand::Zoom100 => {
                self.state.camera.set_zoom_immediate(1.0);
                self.status = "Масштаб: 100%".to_owned();
            }
            SpotlightCommand::Cheatsheet => self.cheatsheet_open = true,
        }
    }

    fn open_note(&mut self, rel_path: &str) {
        if let Some(node) = self
            .state
            .doc
            .nodes
            .iter()
            .find(|node| node.file.as_deref() == Some(rel_path))
        {
            let id = node.id.clone();
            self.state.select_node(&id, true);
            self.vault_selected = Some(rel_path.to_owned());
            return;
        }
        let Some(root) = self.vault_root.clone() else {
            return;
        };
        let center = self.state.viewport_center_world();
        let id = self.state.add_markdown_card(rel_path.to_owned(), center);
        self.state.select_node(&id, true);
        self.vault_selected = Some(rel_path.to_owned());
        self.core.send(CoreRequest::ReadNotes {
            root,
            rels: vec![rel_path.to_owned()],
        });
        self.status = format!("открыта заметка {rel_path}");
    }

    fn promote_scratchpad(&mut self) {
        let text = self.state.scratchpad_text().to_owned();
        if text.trim().is_empty() {
            return;
        }
        let Some(root) = self.vault_root.clone() else {
            return;
        };
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_secs())
            .unwrap_or(0);
        let rel_path = format!("Scratchpad/{}-{stamp}.md", slugify(&text));
        self.core.send(CoreRequest::WriteNote {
            root,
            rel: rel_path.clone(),
            text: text.clone(),
        });
        let center = self.state.viewport_center_world();
        let id = self.state.add_markdown_card(rel_path.clone(), center);
        self.state.apply_note_text(&rel_path, &text);
        self.state.select_node(&id, true);
        self.request_index_refresh();
        self.status = format!("Promote → {rel_path}");
    }

    fn send_save_canvas(&mut self) {
        let Some(root) = self.vault_root.clone() else {
            return;
        };
        self.revision = self.revision.saturating_add(1);
        self.core.send(CoreRequest::SaveCanvas {
            root,
            doc: self.state.doc.clone(),
            revision: self.revision,
        });
        self.state.dirty = false;
        self.doc_dirty_since = None;
        self.saving = true;
    }

    fn send_dirty_notes(&mut self) {
        let Some(root) = self.vault_root.clone() else {
            return;
        };
        let notes = self.state.dirty_notes();
        if notes.is_empty() {
            return;
        }
        for (rel, text) in notes {
            self.core.send(CoreRequest::WriteNote {
                root: root.clone(),
                rel,
                text,
            });
        }
    }

    fn send_scratchpad(&mut self) {
        let Some(root) = self.vault_root.clone() else {
            return;
        };
        let text = self.state.scratchpad_text().to_owned();
        self.core.send(CoreRequest::WriteScratchpad {
            root,
            text: text.clone(),
        });
        self.last_scratch_text = text;
        self.scratch_dirty_since = None;
        self.scratch_saving = true;
    }

    fn save_all(&mut self) {
        self.send_save_canvas();
        self.send_dirty_notes();
        self.send_scratchpad();
    }

    fn undo(&mut self) {
        let Some(report) = self.state.undo() else {
            return;
        };
        self.finish_history("Отменено", report);
    }

    fn redo(&mut self) {
        let Some(report) = self.state.redo() else {
            return;
        };
        self.finish_history("Повторено", report);
    }

    /// Show the history confirmation and reload notes of restored cards.
    fn finish_history(&mut self, prefix: &str, report: HistoryReport) {
        let message = format!("{prefix}: {}", report.label);
        self.status = message.clone();
        self.history_notice = Some((message, Instant::now()));
        if !report.notes.is_empty() {
            if let Some(root) = self.vault_root.clone() {
                self.core.send(CoreRequest::ReadNotes {
                    root,
                    rels: report.notes,
                });
            }
        }
        self.doc_dirty_since = Some(Instant::now());
    }

    /// Clipboard, duplicate, zoom and arrow-key shortcuts for the canvas.
    fn handle_editing_shortcuts(&mut self, ctx: &egui::Context) {
        let (copy, cut, paste) = ctx.input(|input| {
            let mut copy = false;
            let mut cut = false;
            let mut paste = false;
            for event in &input.events {
                match event {
                    egui::Event::Copy => copy = true,
                    egui::Event::Cut => cut = true,
                    egui::Event::Paste(_) => paste = true,
                    _ => {}
                }
            }
            (copy, cut, paste)
        });
        if copy {
            self.copy_selection(ctx);
        }
        if cut {
            self.cut_selection(ctx);
        }
        // Ctrl+Shift+V is handled as a key because plain Ctrl+V may be eaten by
        // the OS clipboard shortcut and arrive as Event::Paste instead.
        let shift_paste =
            ctx.input_mut(|i| i.consume_key(Modifiers::COMMAND | Modifiers::SHIFT, Key::V));
        if paste || shift_paste {
            self.paste_clipboard(ctx);
        }

        if ctx.input_mut(|i| i.consume_key(Modifiers::COMMAND, Key::D)) {
            self.duplicate_selection();
        }
        if ctx.input_mut(|i| i.consume_key(Modifiers::COMMAND, Key::Num0)) {
            self.state.camera.set_zoom_immediate(1.0);
            self.status = "Масштаб: 100%".to_owned();
        }

        let (fit, center) = shift_digit_shortcuts(ctx);
        if fit {
            self.state.fit_camera();
        }
        if center {
            self.center_selection();
        }

        // Arrow keys move the selection: 10 world px, or 1 with Shift.
        let shift = ctx.input(|i| i.modifiers.shift);
        let (modifiers, step) = if shift {
            (Modifiers::SHIFT, 1.0)
        } else {
            (Modifiers::NONE, 10.0)
        };
        let mut dx = 0.0;
        let mut dy = 0.0;
        if ctx.input_mut(|i| i.consume_key(modifiers, Key::ArrowLeft)) {
            dx -= step;
        }
        if ctx.input_mut(|i| i.consume_key(modifiers, Key::ArrowRight)) {
            dx += step;
        }
        if ctx.input_mut(|i| i.consume_key(modifiers, Key::ArrowUp)) {
            dy -= step;
        }
        if ctx.input_mut(|i| i.consume_key(modifiers, Key::ArrowDown)) {
            dy += step;
        }
        if dx != 0.0 || dy != 0.0 {
            self.nudge_selection(dx, dy);
        }
    }

    fn copy_selection(&mut self, ctx: &egui::Context) {
        if !self.state.copy_selection() {
            return;
        }
        ctx.copy_text(self.state.clipboard_external_text());
        self.status = format!("Скопировано · {}", self.state.clipboard_summary());
    }

    fn cut_selection(&mut self, ctx: &egui::Context) {
        if !self.state.cut_selection() {
            return;
        }
        if !self.state.clipboard_is_empty() {
            ctx.copy_text(self.state.clipboard_external_text());
        }
        self.status = format!("Вырезано · {}", self.state.clipboard_summary());
        self.doc_dirty_since = Some(Instant::now());
    }

    fn paste_clipboard(&mut self, ctx: &egui::Context) {
        let pointer = ctx.input(|i| i.pointer.hover_pos());
        let viewport = self.state.viewport();
        let at = match pointer {
            Some(pos) if viewport.contains(pos) => self.state.camera.screen_to_world(pos, viewport),
            _ => self.state.viewport_center_world(),
        };
        if let Some(ids) = self.state.paste_clipboard(at) {
            self.status = format!("Вставлено: {} карточек", ids.len());
            self.doc_dirty_since = Some(Instant::now());
        }
    }

    fn duplicate_selection(&mut self) {
        if self.state.duplicate_selection() {
            self.status = "Дублировано".to_owned();
            self.doc_dirty_since = Some(Instant::now());
        }
    }

    fn nudge_selection(&mut self, dx: f64, dy: f64) {
        if self.state.nudge_selection(dx, dy) {
            self.doc_dirty_since = Some(Instant::now());
        }
    }

    fn center_selection(&mut self) {
        if self.state.center_selection() {
            self.status = "Центр по выделению".to_owned();
        }
    }

    fn maybe_autorun_workflow(&mut self) {
        if !self.workspace_loaded {
            return;
        }
        let Some(trigger) = self.autorun_trigger.take() else {
            return;
        };
        let Ok(id) = NodeId::new(&trigger) else {
            self.status = format!("autorun: некорректный id {trigger}");
            return;
        };
        if self.state.doc.node(&id).is_none() {
            self.status = format!("autorun: нода {trigger} не найдена");
            return;
        }
        self.start_workflow(id);
    }

    /// Start the subgraph reachable from `trigger` on the core runtime.
    fn start_workflow(&mut self, trigger: NodeId) {
        let Some(root) = self.vault_root.clone() else {
            self.status = "Workflow: vault не открыт".to_owned();
            return;
        };
        let request = lms_workflow::RunRequest {
            vault_root: root,
            doc: self.state.doc.clone(),
            trigger: trigger.clone(),
        };
        self.core.run_workflow(trigger, request);
        self.status = "Workflow: запуск".to_owned();
    }

    fn dispatch_canvas_requests(&mut self) {
        let requests = self.state.take_requests();
        if requests.is_empty() {
            return;
        }
        let root = self.vault_root.clone();
        for request in requests {
            match request {
                CanvasRequest::TerminalSpawn {
                    id,
                    command,
                    cols,
                    rows,
                } => {
                    let spec = terminal_spec(&command, cols, rows, root.clone());
                    self.core.send(CoreRequest::SpawnTerminal { id, spec });
                }
                CanvasRequest::TerminalInput { id, bytes } => {
                    self.core.send(CoreRequest::TerminalInput { id, bytes });
                }
                CanvasRequest::TerminalResize { id, cols, rows } => {
                    self.core
                        .send(CoreRequest::TerminalResize { id, cols, rows });
                }
                CanvasRequest::TerminalScroll { id, delta } => {
                    self.core.send(CoreRequest::TerminalScroll { id, delta });
                }
                CanvasRequest::TerminalClose { id } => {
                    self.core.send(CoreRequest::TerminalClose { id });
                }
                CanvasRequest::RunnerRun { id, command } => {
                    let Some(root) = root.clone() else {
                        self.state
                            .set_runner_error(&id, "vault не открыт: нет рабочей директории");
                        continue;
                    };
                    self.state.set_runner_started(&id);
                    let context_file = root.join(".lms").join("scratchpad.md");
                    let context = lms_pty::RunnerContext::new(root.clone(), root.clone())
                        .with_context_file(context_file);
                    let spec = lms_pty::RunnerSpec::shell(command)
                        .cwd(root)
                        .timeout(std::time::Duration::from_secs(300))
                        .with_lms_context(&context);
                    self.core.send(CoreRequest::RunHeadless { id, spec });
                }
                CanvasRequest::RunnerStop { id } => {
                    self.core.send(CoreRequest::CancelHeadless { id });
                }
                CanvasRequest::SendToAgent { source, text } => {
                    self.send_to_agent(&source, &text);
                }
                CanvasRequest::SendToTerminal { source, text } => {
                    self.send_to_terminal(&source, &text);
                }
                CanvasRequest::WorkflowRun { trigger } => {
                    self.start_workflow(trigger);
                }
                CanvasRequest::WorkflowStop { trigger } => {
                    self.core.stop_workflow(&trigger);
                    self.status = format!("Workflow: отмена · {trigger}");
                }
                CanvasRequest::InsertDemoWorkflow { at } => {
                    let demo = lms_workflow::demo::demo_workflow(at);
                    // The whole insertion (cards + links) is one undo record.
                    self.state.start_transaction("Демо-воркфлоу");
                    for node in &demo.nodes {
                        self.state.add_card(node.clone(), false);
                    }
                    for (from, to) in &demo.edges {
                        if let Err(reason) = self.state.connect_ports(from, to) {
                            self.status = format!("Демо-воркфлоу: {reason}");
                        }
                    }
                    self.state.end_transaction();
                    self.status = "Демо-воркфлоу добавлен".to_owned();
                }
            }
        }
    }

    fn send_to_terminal(&mut self, source: &NodeId, text: &str) {
        if self.write_terminal_text(text) {
            self.status = format!("Send to Terminal · {source}");
            return;
        }
        let center = self.state.viewport_center_world();
        let terminal = self.state.add_terminal_card(center);
        self.state.focus_terminal(&terminal);
        self.state.select_node(&terminal, true);
        self.pending_terminal_input
            .push((terminal, terminal_payload(text)));
        self.status = format!("Terminal spawned · {source}");
    }

    /// Write text into the currently focused terminal, if any.
    fn write_terminal_text(&mut self, text: &str) -> bool {
        let Some(terminal) = self.state.terminal_focus_id() else {
            return false;
        };
        self.core.send(CoreRequest::TerminalInput {
            id: terminal,
            bytes: terminal_payload(text),
        });
        true
    }

    fn send_to_agent(&mut self, source: &NodeId, text: &str) {
        if self.write_terminal_text(text) {
            self.status = format!("Send to Terminal · {source}");
            return;
        }
        let bytes = terminal_payload(text);

        let preset = self
            .default_agent
            .as_deref()
            .and_then(|name| {
                self.state
                    .agents
                    .iter()
                    .find(|preset| preset.name.eq_ignore_ascii_case(name))
                    .cloned()
            })
            .or_else(|| {
                self.state
                    .agents
                    .iter()
                    .find(|preset| {
                        let program = preset.command.split_whitespace().next().unwrap_or("");
                        !program.is_empty()
                            && preset.name != "Default Shell"
                            && preset.name != "Custom Command"
                            && lms_pty::find_on_path(program).is_some()
                    })
                    .cloned()
            })
            .unwrap_or_else(|| lms_pty::AgentPreset::new("Default Shell", ""));

        let center = self.state.viewport_center_world();
        let terminal = self
            .state
            .add_terminal_card_with_command(center, &preset.command);
        self.state.focus_terminal(&terminal);
        self.state.select_node(&terminal, true);
        self.pending_terminal_input.push((terminal, bytes));
        self.status = format!("Send to Agent · {} · {source}", preset.name);
    }

    fn autosave(&mut self, ctx: &egui::Context) {
        if self.state.dirty {
            let since = *self.doc_dirty_since.get_or_insert_with(Instant::now);
            if since.elapsed() >= SAVE_DEBOUNCE && !self.saving {
                self.send_save_canvas();
            }
        } else {
            self.doc_dirty_since = None;
        }

        let current = self.state.scratchpad_text().to_owned();
        if current != self.last_scratch_text {
            self.last_scratch_text = current;
            self.scratch_dirty_since = Some(Instant::now());
        }
        if let Some(since) = self.scratch_dirty_since {
            if since.elapsed() >= SCRATCH_DEBOUNCE && !self.scratch_saving {
                self.send_scratchpad();
            }
        }

        if self.state.dirty || self.saving || self.scratch_saving {
            ctx.request_repaint_after(std::time::Duration::from_millis(250));
        }
        if self.watcher.is_some() || self.watcher_boot.is_some() {
            // Poll external vault changes even while the app is idle.
            ctx.request_repaint_after(std::time::Duration::from_millis(500));
        }
    }

    /// Install a palette without touching `config.toml`.
    fn apply_theme(&mut self, ctx: &egui::Context, theme: ThemeId) {
        let palette = theme.palette();
        if self.theme == theme && self.state.palette == palette {
            return;
        }
        self.theme = theme;
        crate::theme::install(ctx, &palette);
        self.state.palette = palette;
        self.core.send(CoreRequest::SetTerminalTheme {
            palette: terminal_palette_for(&palette),
        });
        ctx.request_repaint();
    }

    /// Store a config draft and persist it through the core (no I/O here).
    fn commit_config(&mut self, config: AppConfig) {
        self.config = config;
        if let Some(path) = self
            .config_source
            .as_ref()
            .map(|source| source.path.clone())
        {
            self.core.send(CoreRequest::SaveConfig {
                path,
                config: self.config.clone(),
            });
        }
    }

    fn set_theme(&mut self, ctx: &egui::Context, theme: ThemeId) {
        if self.theme == theme {
            return;
        }
        self.apply_theme(ctx, theme);
        self.config.ui.theme = Some(theme.id().to_owned());
        self.commit_config(self.config.clone());
    }

    fn top_bar(&mut self, ui: &mut egui::Ui) {
        let palette = self.state.palette;
        ui.horizontal(|ui| {
            // Logo mark: two nodes joined by an elbow link.
            let (mark, _) = ui.allocate_exact_size(Vec2::splat(20.0), Sense::hover());
            let painter = ui.painter();
            painter.rect_filled(mark, CornerRadius::same(5), palette.canvas_bg);
            painter.rect_stroke(
                mark,
                CornerRadius::same(5),
                Stroke::new(1.0, palette.card_border),
                StrokeKind::Inside,
            );
            let from = mark.left_bottom() + Vec2::new(6.0, -5.0);
            let to = mark.right_top() + Vec2::new(-6.0, 5.0);
            let elbow = egui::pos2(from.x + 4.0, to.y);
            let link = Stroke::new(1.4, palette.accent);
            painter.line_segment([from, egui::pos2(elbow.x, from.y)], link);
            painter.line_segment([egui::pos2(elbow.x, from.y), elbow], link);
            painter.line_segment([elbow, to], link);
            painter.circle_filled(from, 2.2, palette.accent_scratch);
            painter.circle_filled(to, 2.2, palette.accent);

            let title = ui
                .label(RichText::new("LOW-MULTI-SPACE").strong())
                .on_hover_text(format!(
                    "UI: {} · Mono: {}",
                    self.fonts.proportional.as_deref().unwrap_or("default"),
                    self.fonts.monospace.as_deref().unwrap_or("default")
                ));
            if !self.fonts.warnings.is_empty() {
                title.on_hover_text(self.fonts.warnings.join("\n"));
            }
            ui.label(
                RichText::new("spatial core")
                    .small()
                    .color(palette.text_weak),
            );
            ui.label(RichText::new("/").small().color(palette.text_faint));
            let vault = self
                .vault_root
                .as_ref()
                .map(|path| path.display().to_string())
                .unwrap_or_else(|| self.requested_root.display().to_string());
            ui.label(RichText::new(vault).small().color(palette.text_weak));

            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if bar_button(ui, "+ Карточка", &palette, true)
                    .on_hover_text("Новая текстовая карточка по центру")
                    .clicked()
                {
                    self.state.add_text_card_centered();
                }
                if bar_button(ui, "+ Runner", &palette, false)
                    .on_hover_text("Headless-команда с выводом")
                    .clicked()
                {
                    self.state.add_runner_centered();
                }
                if bar_button(ui, "+ Терминал", &palette, false)
                    .on_hover_text("Интерактивная PTY-карточка (ConPTY)")
                    .clicked()
                {
                    self.state.add_terminal_centered();
                }
                if bar_button(ui, "Вписать", &palette, false)
                    .on_hover_text("Показать все карточки")
                    .clicked()
                {
                    self.state.fit_camera();
                }
                if bar_button(ui, "Vault", &palette, false)
                    .on_hover_text("Alt+V — дерево заметок")
                    .clicked()
                {
                    self.vault_tree_open = !self.vault_tree_open;
                    if self.vault_tree_open && self.index_entries.is_empty() {
                        self.request_index_refresh();
                    }
                }
                if bar_button(ui, "Блокнот", &palette, false)
                    .on_hover_text("Alt+S — быстрый блокнот")
                    .clicked()
                {
                    self.scratchpad_open = !self.scratchpad_open;
                    self.state.ensure_scratchpad();
                }
                if let Some(label) = self.state.undo_label() {
                    if bar_button(ui, "Отменить", &palette, false)
                        .on_hover_text(format!("Отменить: {label} · Ctrl+Z"))
                        .clicked()
                    {
                        self.undo();
                    }
                }
                if let Some(label) = self.state.redo_label() {
                    if bar_button(ui, "Повторить", &palette, false)
                        .on_hover_text(format!("Повторить: {label} · Ctrl+Shift+Z / Ctrl+Y"))
                        .clicked()
                    {
                        self.redo();
                    }
                }

                let mut theme = self.theme;
                egui::ComboBox::from_id_salt("lms-theme")
                    .selected_text(RichText::new(format!("Тема: {}", theme.name())).small())
                    .width(150.0)
                    .show_ui(ui, |ui| {
                        for candidate in ThemeId::ALL {
                            ui.selectable_value(&mut theme, candidate, candidate.name());
                        }
                    });
                if theme != self.theme {
                    let ctx = ui.ctx().clone();
                    self.set_theme(&ctx, theme);
                }

                egui::Frame::NONE
                    .fill(Color32::TRANSPARENT)
                    .stroke(Stroke::new(1.0, palette.card_border))
                    .corner_radius(CornerRadius::same(5))
                    .inner_margin(Margin::symmetric(8, 3))
                    .show(ui, |ui| {
                        ui.label(
                            RichText::new(format!("{:.0}%", self.state.camera.zoom() * 100.0))
                                .monospace()
                                .small()
                                .color(palette.text_weak),
                        );
                    });
            });
        });
    }

    /// Synthetic camera pan/zoom used for perf measurements (`LMS_PERF_PAN=1`).
    /// Keeps the viewport orbiting near the workspace so cards stay on screen.
    fn perf_bench_step(&mut self, ctx: &egui::Context) {
        let dt = (self.perf.last_frame_ms * 0.001).clamp(0.001, 0.05);
        self.perf.bench_phase = (self.perf.bench_phase + dt) % 6_283.185;
        let angle = self.perf.bench_phase * 0.6;
        let center = lms_types::WorldPos::new(
            f64::from(260.0 * angle.cos()),
            f64::from(180.0 * angle.sin()),
        );
        self.state.camera.set_center_immediate(center);
        let zoom = 0.9 + 0.35 * (self.perf.bench_phase * 0.45).sin();
        self.state.camera.set_zoom_immediate(zoom.clamp(0.4, 2.0));
        ctx.request_repaint();
    }

    fn perf_panel(&mut self, ctx: &egui::Context) {
        if !self.perf.show {
            return;
        }
        let stats = self.state.stats;
        let p50 = PerfStats::percentile(&self.perf.frame_ms, 0.50);
        let p95 = PerfStats::percentile(&self.perf.frame_ms, 0.95);
        egui::Window::new("Performance · F3")
            .id(egui::Id::unique("lms-perf-panel"))
            .default_pos(egui::pos2(24.0, 76.0))
            .resizable(false)
            .show(ctx, |ui| {
                ui.label(
                    RichText::new(format!(
                        "frame {:.2} ms  ·  p50 {:.2} ms  ·  p95 {:.2} ms",
                        self.perf.last_frame_ms, p50, p95
                    ))
                    .monospace(),
                );
                ui.label(
                    RichText::new(format!(
                        "update {:.2} ms  ·  redraws {}/s  ·  {:.0} FPS",
                        self.perf.last_update_ms,
                        self.perf.redraws_per_sec(),
                        self.perf.fps()
                    ))
                    .monospace(),
                );
                ui.separator();
                ui.label(
                    RichText::new(format!(
                        "grid {:.2} ms  ·  cards {:.2} ms",
                        stats.grid_ms, stats.cards_ms
                    ))
                    .monospace(),
                );
                ui.label(
                    RichText::new(format!(
                        "terminal {:.2} ms  ·  markdown {:.2} ms  ·  minimap {:.2} ms",
                        stats.terminal_ms, stats.markdown_ms, stats.minimap_ms
                    ))
                    .monospace(),
                );
                ui.label(RichText::new(format!("links {:.2} ms", stats.links_ms)).monospace());
                ui.label(
                    RichText::new(format!(
                        "{} visible / {} nodes  ·  {} links  ·  {}",
                        stats.visible_nodes,
                        stats.total_nodes,
                        stats.edges,
                        stats.lod.as_str()
                    ))
                    .small()
                    .color(self.state.palette.text_weak),
                );
            });
    }

    fn status_bar(&mut self, ui: &mut egui::Ui) {
        let palette = self.state.palette;
        const NOTICE_TTL: Duration = Duration::from_secs(2);
        if let Some((_, at)) = &self.history_notice {
            let elapsed = at.elapsed();
            if elapsed < NOTICE_TTL {
                ui.ctx().request_repaint_after(NOTICE_TTL - elapsed);
            }
        }
        ui.horizontal(|ui| {
            if !self.startup_notes.is_empty() {
                ui.vertical(|ui| {
                    for note in &self.startup_notes {
                        ui.label(
                            RichText::new(onboarding_ui::compact_note(note, 120))
                                .small()
                                .color(palette.text),
                        )
                        .on_hover_text(note);
                    }
                });
                ui.add_space(8.0);
            }
            let notice = self
                .history_notice
                .as_ref()
                .filter(|(_, at)| at.elapsed() < NOTICE_TTL)
                .map(|(text, _)| text.clone());
            let terminal_label = if self.state.terminal_focused() {
                let suffix = if self.state.stats.lod == Lod::Two {
                    ""
                } else {
                    " · ввод идёт в оболочку"
                };
                Some(format!("Терминал в фокусе · Ctrl+Esc — отпустить{suffix}"))
            } else {
                None
            };
            let (label, color) = if let Some(error) = &self.error {
                (format!("Ошибка: {error}"), palette.danger)
            } else if let Some(label) = terminal_label {
                (label, palette.accent_terminal)
            } else if let Some(notice) = notice {
                (notice, palette.text_weak)
            } else if self.saving {
                ("Сохранение…".to_owned(), palette.text_weak)
            } else if self.state.dirty {
                ("Изменено · автосохранение".to_owned(), palette.highlight)
            } else if let Some(saved) = self.last_saved_at {
                (
                    format!("Сохранено {:.0} с назад", saved.elapsed().as_secs_f32()),
                    palette.success,
                )
            } else {
                (self.status.clone(), palette.text_weak)
            };
            ui.label(RichText::new(label).small().color(color))
                .on_hover_text(self.status.clone());

            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let stats = self.state.stats;
                // Idle apps repaint a couple of times per second; showing the
                // instantaneous frame interval there would read as "2 FPS".
                let redraws = self.perf.redraws_per_sec();
                let fps = if redraws >= 10 {
                    format!("{:.0} FPS", self.perf.fps().max(0.0))
                } else {
                    "—".to_owned()
                };
                ui.label(
                    RichText::new(fps)
                        .small()
                        .monospace()
                        .color(palette.text_weak),
                );
                ui.label(
                    RichText::new(stats.lod.as_str())
                        .small()
                        .monospace()
                        .color(palette.text_weak),
                );
                ui.label(
                    RichText::new(format!(
                        "{} узлов · {} видимых",
                        stats.total_nodes, stats.visible_nodes
                    ))
                    .small()
                    .color(palette.text_weak),
                );
                if stats.selected_nodes > 0 {
                    ui.label(
                        RichText::new(format!("выделено {}", stats.selected_nodes))
                            .small()
                            .color(palette.accent),
                    );
                }
            });
        });
    }

    fn scratchpad_panel(&mut self, ui: &mut egui::Ui, close_requested: &mut bool) {
        let palette = self.state.palette;
        ui.horizontal(|ui| {
            ui.label(RichText::new("Scratchpad").strong().color(palette.text));
            ui.label(
                RichText::new("Alt+S")
                    .small()
                    .monospace()
                    .color(palette.text_weak),
            );
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ui.small_button("×").on_hover_text("Закрыть").clicked() {
                    *close_requested = true;
                }
            });
        });
        ui.label(
            RichText::new("Быстрые мысли · автосохранение в .lms/scratchpad.md")
                .small()
                .color(palette.text_weak),
        );
        ui.add_space(6.0);
        ui.separator();

        let mut changed = false;
        let available = ui.available_size();
        if let Some(text) = self.state.scratchpad_text_mut() {
            ScrollArea::vertical()
                .id_salt("lms-scratchpad-editor")
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    let response = ui.add_sized(
                        [available.x.max(48.0), (available.y - 84.0).max(64.0)],
                        TextEdit::multiline(text)
                            .frame(Frame::NONE)
                            .desired_width(f32::INFINITY)
                            .hint_text("Мысль, промпт, задача…"),
                    );
                    changed = response.changed();
                });
        }
        if changed {
            self.state.mark_dirty();
        }

        ui.separator();
        let text = self.state.scratchpad_text().to_owned();
        let lines = text.lines().count();
        let mut promote = false;
        ui.horizontal(|ui| {
            let promote_response = ui
                .add_enabled(
                    !text.trim().is_empty(),
                    egui::Button::new("→ В заметку")
                        .small()
                        .fill(palette.accent.gamma_multiply(0.22)),
                )
                .on_hover_text("Promote to Note: создать .md в vault");
            if promote_response.clicked() {
                promote = true;
            }
            ui.label(
                RichText::new(format!(
                    "{} символов · {} строк",
                    text.chars().count(),
                    lines
                ))
                .small()
                .color(palette.text_weak),
            );
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let (label, color) = if self.scratch_saving {
                    ("Сохранение…".to_owned(), palette.text_weak)
                } else if let Some(saved) = self.scratch_saved_at {
                    (
                        format!("Сохранено {:.0} с назад", saved.elapsed().as_secs_f32()),
                        palette.accent,
                    )
                } else {
                    ("Автосохранение включено".to_owned(), palette.text_weak)
                };
                ui.label(RichText::new(label).small().color(color));
            });
        });
        if promote {
            self.promote_scratchpad();
        }
    }

    fn vault_tree_panel(&mut self, ui: &mut egui::Ui, close_requested: &mut bool) {
        let palette = self.state.palette;
        ui.horizontal(|ui| {
            ui.label(RichText::new("Vault").strong().color(palette.text));
            ui.label(
                RichText::new(format!("{} заметок", self.index_entries.len()))
                    .small()
                    .color(palette.text_weak),
            );
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ui.small_button("×").clicked() {
                    *close_requested = true;
                }
                if ui
                    .small_button("Обновить")
                    .on_hover_text("Переиндексировать")
                    .clicked()
                {
                    self.request_index_refresh();
                }
            });
        });
        ui.add(
            TextEdit::singleline(&mut self.vault_filter)
                .hint_text("Фильтр заметок…")
                .desired_width(f32::INFINITY),
        );
        ui.separator();

        if self.index_entries.is_empty() {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label(
                    RichText::new("Индексация vault…")
                        .small()
                        .color(palette.text_weak),
                );
            });
            return;
        }

        let needle = self.vault_filter.to_lowercase();
        let mut groups: BTreeMap<String, Vec<IndexEntry>> = BTreeMap::new();
        for entry in &self.index_entries {
            if !needle.is_empty()
                && !entry.title.to_lowercase().contains(&needle)
                && !entry.rel_path.to_lowercase().contains(&needle)
                && !entry
                    .tags
                    .iter()
                    .any(|tag| tag.to_lowercase().contains(&needle))
            {
                continue;
            }
            let dir = entry
                .rel_path
                .rsplit_once('/')
                .map(|(dir, _)| dir.to_owned())
                .unwrap_or_else(|| "(root)".to_owned());
            groups.entry(dir).or_default().push(entry.clone());
        }

        let mut selected = self.vault_selected.clone();
        ScrollArea::vertical()
            .id_salt("lms-vault-tree")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                for (dir, entries) in groups {
                    egui::CollapsingHeader::new(
                        RichText::new(dir).small().color(palette.text_weak),
                    )
                    .default_open(true)
                    .show(ui, |ui| {
                        for entry in entries {
                            let is_selected = selected.as_deref() == Some(entry.rel_path.as_str());
                            let response = ui.selectable_label(
                                is_selected,
                                RichText::new(&entry.title).color(palette.text),
                            );
                            let response = response.on_hover_text(format!(
                                "{}\n#{}",
                                entry.rel_path,
                                entry.tags.join(" #")
                            ));
                            if response.clicked() {
                                selected = Some(entry.rel_path.clone());
                                self.open_note(&entry.rel_path);
                            }
                            if !entry.tags.is_empty() {
                                ui.label(
                                    RichText::new(
                                        entry
                                            .tags
                                            .iter()
                                            .map(|tag| format!("#{tag}"))
                                            .collect::<Vec<_>>()
                                            .join(" "),
                                    )
                                    .small()
                                    .color(palette.text_weak),
                                );
                            }
                        }
                    });
                }
            });
        self.vault_selected = selected;
    }

    fn show_cheatsheet(&mut self, ctx: &egui::Context) {
        if !self.cheatsheet_open {
            return;
        }
        let palette = self.state.palette;
        let screen = ctx.content_rect();
        ctx.layer_painter(egui::LayerId::new(
            egui::Order::Middle,
            Id::unique("lms-cheatsheet-dim"),
        ))
        .rect_filled(screen, 0.0, Color32::from_black_alpha(150));

        let mut close = false;
        egui::Area::new(Id::unique("lms-cheatsheet"))
            .order(egui::Order::Foreground)
            .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
            .show(ctx, |ui| {
                Frame::NONE
                    .fill(palette.card_bg)
                    .stroke(Stroke::new(1.0, palette.card_border))
                    .corner_radius(CornerRadius::same(4))
                    .inner_margin(Margin::symmetric(18, 14))
                    .show(ui, |ui| {
                        ui.set_min_width(560.0);
                        ui.label(
                            RichText::new("Горячие клавиши")
                                .strong()
                                .color(palette.text),
                        );
                        ui.separator();
                        ui.columns(2, |columns| {
                            shortcut_row(&mut columns[0], &palette, "Ctrl+Z", "Отменить");
                            shortcut_row(&mut columns[0], &palette, "Ctrl+Shift+Z", "Повторить");
                            shortcut_row(
                                &mut columns[0],
                                &palette,
                                "Ctrl+D",
                                "Дублировать выбранное",
                            );
                            shortcut_row(
                                &mut columns[0],
                                &palette,
                                "Ctrl+C / Ctrl+X",
                                "Копировать / вырезать",
                            );
                            shortcut_row(&mut columns[0], &palette, "Ctrl+V", "Вставить в курсор");
                            shortcut_row(&mut columns[0], &palette, "Delete", "Удалить выбранное");

                            shortcut_row(&mut columns[1], &palette, "← ↑ ↓ →", "Сдвиг на 10");
                            shortcut_row(
                                &mut columns[1],
                                &palette,
                                "Shift + стрелки",
                                "Сдвиг на 1",
                            );
                            shortcut_row(&mut columns[1], &palette, "Ctrl+0", "Масштаб 100%");
                            shortcut_row(&mut columns[1], &palette, "Shift+1", "Вписать холст");
                            shortcut_row(
                                &mut columns[1],
                                &palette,
                                "Shift+2",
                                "Центр по выделению",
                            );
                            shortcut_row(&mut columns[1], &palette, "F1", "Эта справка");
                        });
                        ui.add_space(8.0);
                        if ui.button("Понятно").clicked() {
                            close = true;
                        }
                    });
            });
        if close {
            self.cheatsheet_open = false;
        }
    }

    fn show_spotlight(&mut self, ctx: &egui::Context) {
        if !self.spotlight.open {
            return;
        }
        let palette = self.state.palette;
        let mut close = false;

        let modal = egui::Modal::new(Id::unique("lms-spotlight"))
            .backdrop_color(Color32::from_black_alpha(150))
            .frame(
                Frame::NONE
                    .fill(palette.card_bg)
                    .stroke(Stroke::new(1.0, palette.card_border_hover))
                    .corner_radius(CornerRadius::same(12)),
            )
            .show(ctx, |ui| {
                Frame::NONE
                    .inner_margin(Margin::symmetric(16, 14))
                    .show(ui, |ui| {
                        ui.set_width(900.0);
                        ui.set_max_height(560.0);

                        ui.horizontal(|ui| {
                            let (mark_rect, _) =
                                ui.allocate_exact_size(Vec2::splat(20.0), Sense::hover());
                            let center = mark_rect.center() + Vec2::new(-1.0, -1.0);
                            let stroke = Stroke::new(1.6, palette.accent);
                            let painter = ui.painter();
                            painter.circle_stroke(center, 5.0, stroke);
                            painter.line_segment(
                                [center + Vec2::new(3.6, 3.6), center + Vec2::new(8.0, 8.0)],
                                stroke,
                            );
                            let response = ui.add(
                                TextEdit::singleline(&mut self.spotlight.query)
                                    .hint_text(
                                        "Поиск: заметки · @ карточки холста · # теги · > команды",
                                    )
                                    .desired_width(ui.available_width() - 70.0),
                            );
                            if std::mem::take(&mut self.spotlight.focus) {
                                response.request_focus();
                            }
                            if response.changed() {
                                self.spotlight.changed_at = Some(Instant::now());
                                self.spotlight.selected = 0;
                            }
                            ui.label(
                                RichText::new("Esc")
                                    .small()
                                    .monospace()
                                    .color(palette.text_weak),
                            );
                        });

                        ui.add_space(4.0);
                        ui.horizontal(|ui| {
                            for tab in SpotlightTab::ORDER {
                                if ui
                                    .selectable_label(
                                        self.spotlight.tab == tab,
                                        RichText::new(tab.label()).small(),
                                    )
                                    .clicked()
                                {
                                    self.spotlight.tab = tab;
                                    self.spotlight.selected = 0;
                                }
                            }
                            if let Some(tag) = self.spotlight.tag_filter.clone() {
                                if ui
                                    .small_button(format!("#{tag}  ×"))
                                    .on_hover_text("Сбросить фильтр по тегу")
                                    .clicked()
                                {
                                    self.spotlight.tag_filter = None;
                                    self.spotlight.selected = 0;
                                    self.spotlight.last_sent_query.clear();
                                    self.request_spotlight_search(true);
                                }
                            }
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                ui.label(
                                    RichText::new("Tab — фильтр · ↑↓ — выбор · Enter — открыть")
                                        .small()
                                        .color(palette.text_weak),
                                );
                            });
                        });
                        ui.separator();

                        let items = self.spotlight_items();
                        if self.spotlight.selected >= items.len() {
                            self.spotlight.selected = items.len().saturating_sub(1);
                        }
                        let selected = self.spotlight.selected;

                        ui.columns(2, |columns| {
                            let (left_columns, right_columns) = columns.split_at_mut(1);
                            let left = &mut left_columns[0];
                            let right = &mut right_columns[0];
                            left.set_width(430.0);
                            right.set_width(430.0);

                            ScrollArea::vertical()
                                .id_salt("lms-spotlight-results")
                                .max_height(420.0)
                                .auto_shrink([false, false])
                                .show(left, |ui| {
                                    if items.is_empty() {
                                        ui.label(
                                            RichText::new("Ничего не найдено")
                                                .color(palette.text_weak),
                                        );
                                        return;
                                    }
                                    let needles = spotlight_needles(&self.spotlight.query);
                                    for (index, item) in items.iter().enumerate() {
                                        let mut job = LayoutJob::default();
                                        job.wrap.max_width = 360.0;
                                        let title_format = TextFormat {
                                            font_id: FontId::proportional(13.5),
                                            color: palette.text,
                                            ..Default::default()
                                        };
                                        let snippet_format = TextFormat {
                                            font_id: FontId::proportional(11.5),
                                            color: palette.text_weak,
                                            ..Default::default()
                                        };
                                        let highlight_format = TextFormat {
                                            font_id: FontId::proportional(13.0),
                                            color: palette.text,
                                            background: crate::theme::mix(
                                                palette.card_bg,
                                                palette.accent,
                                                0.35,
                                            ),
                                            ..Default::default()
                                        };
                                        append_highlighted(
                                            &mut job,
                                            &item.title(),
                                            &needles,
                                            &title_format,
                                            &highlight_format,
                                        );
                                        let snippet = item.snippet();
                                        if !snippet.is_empty() {
                                            job.append("\n", 0.0, snippet_format.clone());
                                            append_highlighted(
                                                &mut job,
                                                &snippet,
                                                &needles,
                                                &snippet_format,
                                                &highlight_format,
                                            );
                                        }
                                        let response = ui.selectable_label(
                                            index == selected,
                                            WidgetText::from(job),
                                        );
                                        if response.clicked() {
                                            self.spotlight.selected = index;
                                            self.spotlight.activate = true;
                                        }
                                    }
                                });

                            right.separator();
                            if let Some(item) = items.get(selected) {
                                self.draw_spotlight_preview(right, item);
                            } else {
                                right.label(
                                    RichText::new("Нет выбранного элемента")
                                        .small()
                                        .color(palette.text_weak),
                                );
                            }
                        });

                        if self.spotlight.activate {
                            self.spotlight.activate = false;
                            if let Some(item) = items.get(self.spotlight.selected).cloned() {
                                self.activate_spotlight(item, ctx);
                            }
                        }
                    });
            });

        if modal.backdrop_response.clicked() {
            close = true;
        }
        if close {
            self.close_spotlight();
        }
        if let Some(rel) = self.spotlight.pending_note.take() {
            self.open_note(&rel);
            self.close_spotlight();
        }
    }

    fn draw_spotlight_preview(&mut self, ui: &mut egui::Ui, item: &SpotlightItem) {
        let palette = self.state.palette;
        match item {
            SpotlightItem::Note {
                rel_path,
                title,
                preview,
                tags,
                backlinks,
                ..
            } => {
                ui.label(RichText::new(title).strong().color(palette.text));
                ui.label(
                    RichText::new(rel_path)
                        .small()
                        .monospace()
                        .color(palette.text_weak),
                );
                if !tags.is_empty() {
                    ui.label(
                        RichText::new(
                            tags.iter()
                                .map(|tag| format!("#{tag}"))
                                .collect::<Vec<_>>()
                                .join(" "),
                        )
                        .small()
                        .color(palette.accent_scratch),
                    );
                }
                ui.separator();
                ScrollArea::vertical()
                    .id_salt("lms-spotlight-preview")
                    .max_height(260.0)
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        if preview.is_empty() {
                            ui.label(
                                RichText::new("Markdown-превью загружается…")
                                    .small()
                                    .color(palette.text_weak),
                            );
                        } else {
                            CommonMarkViewer::new().show(ui, &mut self.spotlight_cache, preview);
                        }
                    });
                if !backlinks.is_empty() {
                    ui.separator();
                    ui.label(
                        RichText::new(format!("Обратные ссылки · {}", backlinks.len()))
                            .small()
                            .color(palette.text_weak),
                    );
                    ScrollArea::vertical()
                        .id_salt("lms-spotlight-backlinks")
                        .max_height(120.0)
                        .show(ui, |ui| {
                            for backlink in backlinks {
                                if ui.link(RichText::new(backlink).small()).clicked() {
                                    self.spotlight.pending_note = Some(backlink.clone());
                                }
                            }
                        });
                }
            }
            SpotlightItem::Canvas {
                node_id,
                title,
                snippet,
                kind,
            } => {
                ui.horizontal(|ui| {
                    ui.label(RichText::new(title).strong().color(palette.text));
                    ui.label(
                        RichText::new(*kind)
                            .small()
                            .monospace()
                            .color(palette.accent),
                    );
                });
                let camera = self.state.camera.clone();
                draw_radar(
                    ui,
                    &self.state.doc,
                    &camera,
                    &self.state.viewport(),
                    node_id,
                    &palette,
                );
                if let Some(node) = self.state.doc.node(node_id) {
                    ui.label(
                        RichText::new(format!(
                            "x {:.0} · y {:.0} · {:.0}×{:.0}",
                            node.x, node.y, node.width, node.height
                        ))
                        .small()
                        .monospace()
                        .color(palette.text_weak),
                    );
                }
                if !snippet.is_empty() {
                    ui.separator();
                    ui.label(RichText::new(snippet).small().color(palette.text_weak));
                }
                ui.add_space(6.0);
                if ui
                    .button("Перелететь к карточке")
                    .on_hover_text("Плавный полёт камеры + подсветка")
                    .clicked()
                {
                    self.state.select_node(node_id, true);
                    self.close_spotlight();
                }
            }
            SpotlightItem::Tag { tag, count } => {
                ui.label(
                    RichText::new(format!("#{tag}"))
                        .strong()
                        .color(palette.accent_scratch),
                );
                ui.label(
                    RichText::new(format!("{count} заметок с этим тегом"))
                        .small()
                        .color(palette.text_weak),
                );
                ui.separator();
                ui.label(
                    RichText::new("Enter — показать заметки с тегом")
                        .small()
                        .color(palette.text_weak),
                );
            }
            SpotlightItem::Command {
                label, description, ..
            } => {
                ui.label(RichText::new(label).strong().color(palette.text));
                ui.add_space(4.0);
                ui.label(RichText::new(description).color(palette.text_weak));
                ui.separator();
                ui.label(
                    RichText::new("Enter — выполнить команду")
                        .small()
                        .color(palette.text_weak),
                );
            }
        }
    }
}

impl eframe::App for LmsApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        if let Some(mut wizard) = self.wizard.take() {
            self.poll_core();
            let action =
                onboarding_ui::show(&ctx, &mut wizard, &self.state.palette, &self.startup_notes);
            match action {
                Some(WizardAction::Finish) => match wizard.finish() {
                    Ok(config) => {
                        self.commit_config(config);
                        self.request_workspace();
                    }
                    Err(_) => self.wizard = Some(wizard),
                },
                Some(WizardAction::Skip) => {
                    let config = wizard.skip();
                    let theme = wizard.theme();
                    self.apply_theme(&ctx, theme);
                    self.commit_config(config);
                    self.request_workspace();
                }
                Some(WizardAction::Next) => {
                    let _ = wizard.next();
                    self.wizard = Some(wizard);
                }
                Some(WizardAction::Back) => {
                    wizard.back();
                    self.wizard = Some(wizard);
                }
                None => {
                    let theme = wizard.theme();
                    self.wizard = Some(wizard);
                    self.apply_theme(&ctx, theme);
                }
            }
            return;
        }

        self.perf.begin_frame(Instant::now());
        let update_start = Instant::now();
        self.poll_core();
        self.poll_watcher();
        if let Some(notice) = self.state.take_notice() {
            self.status = notice;
        }
        self.handle_shortcuts(&ctx);

        egui::Panel::top("lms-top")
            .resizable(false)
            .frame(
                Frame::NONE
                    .fill(self.state.palette.chrome_bg)
                    .inner_margin(Margin::symmetric(12, 8))
                    .stroke(Stroke::new(1.0, self.state.palette.card_border)),
            )
            .show(ui, |ui| self.top_bar(ui));

        egui::Panel::bottom("lms-status")
            .resizable(false)
            .frame(
                Frame::NONE
                    .fill(self.state.palette.chrome_bg)
                    .inner_margin(Margin::symmetric(12, 4))
                    .stroke(Stroke::new(1.0, self.state.palette.card_border)),
            )
            .show(ui, |ui| self.status_bar(ui));

        let mut scratchpad_open = self.scratchpad_open;
        let mut close_scratchpad = false;
        egui::Panel::right("lms-scratchpad")
            .resizable(true)
            .default_size(380.0)
            .frame(
                Frame::NONE
                    .fill(self.state.palette.chrome_bg)
                    .inner_margin(Margin::symmetric(14, 12))
                    .stroke(Stroke::new(1.0, self.state.palette.card_border)),
            )
            .show_collapsible(ui, &mut scratchpad_open, |ui| {
                self.scratchpad_panel(ui, &mut close_scratchpad)
            });
        self.scratchpad_open = scratchpad_open && !close_scratchpad;

        let mut tree_open = self.vault_tree_open;
        let mut close_tree = false;
        egui::Panel::left("lms-vault-tree")
            .resizable(true)
            .default_size(300.0)
            .frame(
                Frame::NONE
                    .fill(self.state.palette.chrome_bg)
                    .inner_margin(Margin::symmetric(12, 10))
                    .stroke(Stroke::new(1.0, self.state.palette.card_border)),
            )
            .show_collapsible(ui, &mut tree_open, |ui| {
                self.vault_tree_panel(ui, &mut close_tree)
            });
        self.vault_tree_open = tree_open && !close_tree;

        if self.perf_pan && self.workspace_loaded {
            self.perf_bench_step(&ctx);
        }

        egui::CentralPanel::no_frame().show(ui, |ui| {
            self.state.ui(ui);
            if !self.workspace_loaded {
                let rect = ui.max_rect();
                ui.painter().text(
                    rect.center(),
                    Align2::CENTER_CENTER,
                    "Загрузка vault…",
                    FontId::proportional(16.0),
                    self.state.palette.text_weak,
                );
            }
        });

        if self.pending_fit && self.workspace_loaded {
            self.state.fit_camera();
            self.pending_fit = false;
            ctx.request_repaint();
        }
        self.maybe_autorun_workflow();

        self.dispatch_canvas_requests();
        self.tick_spotlight_search(&ctx);
        self.show_spotlight(&ctx);
        self.show_cheatsheet(&ctx);
        self.perf_panel(&ctx);
        self.autosave(&ctx);
        self.perf
            .finish_update(update_start.elapsed().as_secs_f32() * 1000.0);
        let stats = self.state.stats;
        self.perf.maybe_log(stats);
    }

    fn on_exit(&mut self) {
        // Never write an empty canvas over a vault the wizard has not loaded.
        if !self.workspace_loaded || self.wizard.is_some() {
            return;
        }
        let Some(root) = self.vault_root.clone() else {
            return;
        };
        let Ok(vault) = Vault::open(&root) else {
            return;
        };
        let registry = self.core.registry();
        let _ = vault.write_canvas(&self.state.doc, registry.as_ref());
        let scratchpad = self.state.scratchpad_text().to_owned();
        let _ = vault.write_text_atomic(".lms/scratchpad.md", &scratchpad, registry.as_ref());
        for (rel, text) in self.state.dirty_notes() {
            let _ = vault.write_text_atomic(&rel, &text, registry.as_ref());
        }
    }

    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        self.state.palette.canvas_bg.to_normalized_gamma_f32()
    }
}

fn split_spotlight_query(raw: &str) -> (Option<char>, &str) {
    let trimmed = raw.trim();
    match trimmed.chars().next() {
        Some(mode @ ('@' | '#' | '>')) => (Some(mode), trimmed[mode.len_utf8()..].trim()),
        _ => (None, trimmed),
    }
}

fn spotlight_needles(query: &str) -> Vec<String> {
    let (_, needle) = split_spotlight_query(query);
    needle
        .split_whitespace()
        .filter(|term| term.chars().count() >= 2)
        .map(str::to_owned)
        .collect()
}

fn append_highlighted(
    job: &mut LayoutJob,
    text: &str,
    needles: &[String],
    normal: &TextFormat,
    highlight: &TextFormat,
) {
    let ranges = highlight_ranges(text, needles);
    if ranges.is_empty() {
        job.append(text, 0.0, normal.clone());
        return;
    }
    let mut cursor = 0usize;
    for (start, end) in ranges {
        if start > cursor {
            job.append(&text[cursor..start], 0.0, normal.clone());
        }
        job.append(&text[start..end], 0.0, highlight.clone());
        cursor = end;
    }
    if cursor < text.len() {
        job.append(&text[cursor..], 0.0, normal.clone());
    }
}

fn highlight_ranges(text: &str, needles: &[String]) -> Vec<(usize, usize)> {
    let lower = text.to_lowercase();
    let mut ranges: Vec<(usize, usize)> = Vec::new();
    for needle in needles {
        let needle = needle.trim().to_lowercase();
        if needle.is_empty() {
            continue;
        }
        let mut search_from = 0usize;
        while search_from < lower.len() {
            let Some(offset) = lower[search_from..].find(&needle) else {
                break;
            };
            let start = search_from + offset;
            let end = (start + needle.len()).min(lower.len());
            let pre_chars = lower[..start].chars().count();
            let match_chars = lower[start..end].chars().count();
            let original_start = char_to_byte(text, pre_chars);
            let original_end = char_to_byte(text, pre_chars + match_chars);
            if original_start < original_end {
                ranges.push((original_start, original_end));
            }
            search_from = end.max(start + 1);
        }
    }
    ranges.sort();
    let mut merged: Vec<(usize, usize)> = Vec::new();
    for (start, end) in ranges {
        if let Some(last) = merged.last_mut() {
            if start <= last.1 {
                last.1 = last.1.max(end);
                continue;
            }
        }
        merged.push((start, end));
    }
    merged
}

fn char_to_byte(text: &str, char_index: usize) -> usize {
    text.char_indices()
        .nth(char_index)
        .map(|(byte, _)| byte)
        .unwrap_or(text.len())
}

fn draw_radar(
    ui: &mut Ui,
    doc: &CanvasFile,
    camera: &lms_canvas::Camera,
    viewport: &Rect,
    target: &NodeId,
    palette: &Palette,
) {
    let width = ui.available_width().max(80.0);
    let (rect, _) = ui.allocate_exact_size(Vec2::new(width, 220.0), Sense::hover());
    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, CornerRadius::same(8), palette.card_bg);
    painter.rect_stroke(
        rect,
        CornerRadius::same(8),
        Stroke::new(1.0, palette.card_border),
        StrokeKind::Inside,
    );
    let inner = rect.shrink(12.0);
    if inner.width() < 20.0 || inner.height() < 20.0 {
        return;
    }
    let bounds = {
        let mut bounds = doc
            .bounds()
            .unwrap_or_else(|| WorldRect::from_xywh(-500.0, -500.0, 1000.0, 1000.0));
        if let Some(node) = doc.node(target) {
            bounds = bounds.union(&node.world_rect());
        }
        bounds
    };
    let world = minimap::padded_world(bounds.expand(120.0), inner);

    for node in &doc.nodes {
        let map_rect = node.world_rect();
        let min = minimap::world_to_map(world, inner, map_rect.min);
        let max = minimap::world_to_map(world, inner, map_rect.max);
        let color = if &node.id == target {
            palette.highlight
        } else if node.node_type == lms_types::NodeType::Group {
            palette.minimap_group
        } else {
            palette.minimap_node
        };
        painter.rect_filled(
            Rect::from_min_max(min, max).intersect(inner),
            CornerRadius::same(1),
            color,
        );
    }

    let view = camera.visible_world(*viewport);
    let view_min = minimap::world_to_map(world, inner, view.min);
    let view_max = minimap::world_to_map(world, inner, view.max);
    painter.rect_stroke(
        Rect::from_min_max(view_min, view_max).intersect(inner),
        CornerRadius::same(2),
        Stroke::new(1.5, palette.minimap_viewport),
        StrokeKind::Inside,
    );

    if let Some(node) = doc.node(target) {
        let center = minimap::world_to_map(world, inner, node.world_rect().center());
        painter.line_segment(
            [
                egui::pos2(center.x - 6.0, center.y),
                egui::pos2(center.x + 6.0, center.y),
            ],
            Stroke::new(1.0, palette.highlight),
        );
        painter.line_segment(
            [
                egui::pos2(center.x, center.y - 6.0),
                egui::pos2(center.x, center.y + 6.0),
            ],
            Stroke::new(1.0, palette.highlight),
        );
    }
    painter.text(
        egui::pos2(rect.left() + 10.0, rect.top() + 8.0),
        Align2::LEFT_TOP,
        "RADAR",
        FontId::monospace(9.0),
        palette.text_faint,
    );
}

fn terminal_spec(command: &str, cols: u16, rows: u16, cwd: Option<PathBuf>) -> TerminalSpec {
    let trimmed = command.trim();
    let mut spec = if trimmed.is_empty() {
        TerminalSpec::shell(cols, rows)
    } else {
        let mut parts = trimmed.split_whitespace();
        let program = parts.next().unwrap_or_default();
        let program = lms_pty::find_on_path(program)
            .map(|path| path.to_string_lossy().into_owned())
            .unwrap_or_else(|| program.to_owned());
        TerminalSpec::command(program, parts.map(str::to_owned).collect(), cols, rows)
    };
    if let Some(cwd) = cwd {
        spec = spec.with_cwd(cwd);
    }
    spec
}

/// Bytes sent to a PTY for a note/agent payload: normalized newlines and a
/// trailing carriage return so the shell executes the text.
fn terminal_payload(text: &str) -> Vec<u8> {
    let mut payload: String = text.chars().take(65_536).collect();
    payload = payload.replace("\r\n", "\r").replace('\n', "\r");
    if !payload.ends_with('\r') {
        payload.push('\r');
    }
    payload.into_bytes()
}

/// Flat top-bar button: ghost by default, filled with the accent when `primary`.
///
/// Drawn by hand because `Button::fill`/`Button::stroke` override egui's
/// hover and pressed visuals.
fn shortcut_row(ui: &mut Ui, palette: &Palette, keys: &str, action: &str) {
    ui.horizontal(|ui| {
        ui.label(
            RichText::new(keys)
                .monospace()
                .small()
                .color(palette.text_weak),
        );
        ui.label(RichText::new(action).small().color(palette.text_weak));
    });
}

pub(crate) fn bar_button(
    ui: &mut Ui,
    label: &str,
    palette: &Palette,
    primary: bool,
) -> egui::Response {
    let galley = ui.painter().layout_no_wrap(
        label.to_owned(),
        FontId::proportional(13.0),
        palette.text_weak,
    );
    let size = galley.size() + Vec2::new(20.0, 10.0);
    let (rect, response) = ui.allocate_exact_size(size, Sense::click());
    if response.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    let fill = if primary {
        if response.hovered() {
            crate::theme::mix(palette.accent, palette.text, 0.14)
        } else {
            palette.accent
        }
    } else if response.hovered() {
        crate::theme::mix(palette.chrome_bg, palette.text, 0.10)
    } else {
        Color32::TRANSPARENT
    };
    let color = if primary {
        palette.on_accent
    } else if response.hovered() {
        palette.text
    } else {
        palette.text_weak
    };
    let painter = ui.painter();
    painter.rect_filled(rect, CornerRadius::same(6), fill);
    painter.galley(rect.center() - galley.size() * 0.5, galley, color);
    response
}

/// ANSI palette for the terminal cards of a theme.
fn terminal_palette_for(palette: &Palette) -> TerminalPalette {
    let rgb = |c: Color32| RgbColor::new(c.r(), c.g(), c.b());
    let (foreground, background, cursor) = (
        rgb(palette.text),
        rgb(palette.canvas_bg),
        rgb(palette.accent_terminal),
    );
    if palette.dark {
        TerminalPalette::dark(foreground, background, cursor)
    } else {
        TerminalPalette::light(foreground, background, cursor)
    }
}

/// Legacy theme file (`config.toml` replaced it in 6.1; kept for migration).
fn theme_settings_path() -> Option<PathBuf> {
    let base = std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from))
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))?;
    Some(base.join("low-multi-space").join("theme.txt"))
}

/// `Shift+1` / `Shift+2` arrive with a layout-dependent logical key, so the
/// physical digit is the reliable signal (egui-winit maps Digit* to Num*).
fn shift_digit_shortcuts(ctx: &egui::Context) -> (bool, bool) {
    ctx.input(|input| {
        let mut fit = false;
        let mut center = false;
        for event in &input.events {
            if let egui::Event::Key {
                key,
                physical_key,
                pressed: true,
                modifiers,
                ..
            } = event
            {
                if !modifiers.shift || modifiers.ctrl || modifiers.alt {
                    continue;
                }
                match physical_key.unwrap_or(*key) {
                    Key::Num1 => fit = true,
                    Key::Num2 => center = true,
                    _ => {}
                }
            }
        }
        (fit, center)
    })
}

fn scaffold_canvas(
    notes: &[NotePayload],
    scratchpad: Option<&str>,
) -> (CanvasFile, Vec<(String, String)>) {
    let mut doc = CanvasFile::new_empty();
    doc.nodes.push(CanvasNode::new_scratchpad(
        NodeId::new_random(),
        -820.0,
        -240.0,
        340.0,
        320.0,
        scratchpad.unwrap_or_default(),
    ));

    let content: Vec<(String, String)> = notes
        .iter()
        .map(|note| (note.rel_path.clone(), note.content.clone()))
        .collect();

    if notes.is_empty() {
        doc.nodes.push(CanvasNode::new_text(
            NodeId::new_random(),
            0.0,
            -240.0,
            520.0,
            300.0,
            "# LOW-MULTI-SPACE\n\nВольт пуст. Двойной клик по холсту создаёт карточку, \
             Alt+S открывает блокнот, Ctrl+Space — Spotlight.\n\n\
             Подключи Obsidian-хранилище через переменную LMS_VAULT.",
        ));
    } else {
        const COLUMNS: usize = 3;
        for (index, note) in notes.iter().enumerate() {
            let column = index % COLUMNS;
            let row = index / COLUMNS;
            doc.nodes.push(CanvasNode::new_markdown(
                NodeId::new_random(),
                note.rel_path.clone(),
                column as f64 * 460.0,
                row as f64 * 420.0 - 240.0,
                420.0,
                360.0,
            ));
        }
    }

    (doc, content)
}

fn slugify(text: &str) -> String {
    let line = text
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("Заметка");
    let mut cleaned = String::new();
    for ch in line.chars().take(48) {
        let mapped = if ch.is_alphanumeric() || ch == '_' {
            ch
        } else {
            '-'
        };
        if mapped == '-' {
            if !cleaned.ends_with('-') {
                cleaned.push('-');
            }
        } else {
            cleaned.push(mapped);
        }
    }
    let slug = cleaned.trim_matches('-').to_owned();
    if slug.is_empty() {
        "Заметка".to_owned()
    } else {
        slug
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lms_pty::TerminalSnapshot;
    use lms_types::NodeType;

    fn test_app(ctx: &egui::Context) -> LmsApp {
        let mut state = CanvasState::new();
        let mut doc = CanvasFile::new_empty();
        doc.nodes.push(CanvasNode::new_scratchpad(
            NodeId::new("scratch-test").expect("id"),
            -420.0,
            -240.0,
            340.0,
            300.0,
            "# Мысли",
        ));
        doc.nodes.push(CanvasNode::new_markdown(
            NodeId::new("note-test").expect("id"),
            "План_MVP.md",
            0.0,
            -240.0,
            420.0,
            340.0,
        ));
        doc.nodes.push(CanvasNode::new_terminal(
            NodeId::new("terminal-test").expect("id"),
            "",
            480.0,
            -240.0,
            620.0,
            400.0,
        ));
        doc.nodes.push(CanvasNode::new_runner(
            NodeId::new("runner-test").expect("id"),
            "cargo test",
            480.0,
            200.0,
            620.0,
            360.0,
        ));
        state.set_doc(doc);
        state.apply_note_text("План_MVP.md", "# План MVP\n\n- Canvas\n- Spotlight");
        state.set_terminal_snapshot(
            &NodeId::new("terminal-test").expect("id"),
            TerminalSnapshot::empty(80, 24),
        );

        let hits = vec![SearchHit {
            rel_path: "План_MVP.md".to_owned(),
            title: "План MVP".to_owned(),
            score: 1.0,
            snippet: "Spatial Canvas и Spotlight".to_owned(),
            matched_terms: vec!["план".to_owned()],
            tags: vec!["план".to_owned()],
            backlinks: vec!["Архитектура_ядра.md".to_owned()],
            preview: "# План MVP\n\n**Canvas** и *Spotlight*".to_owned(),
        }];
        let entries = vec![IndexEntry {
            rel_path: "План_MVP.md".to_owned(),
            title: "План MVP".to_owned(),
            tags: vec!["план".to_owned()],
            links: Vec::new(),
            backlinks: Vec::new(),
            word_count: 12,
        }];

        let mut spotlight = SpotlightState::default();
        spotlight.open = true;
        spotlight.query = "план".to_owned();
        spotlight.hits = hits;
        spotlight.hits_query = "план".to_owned();
        spotlight.last_sent_query = "план".to_owned();

        LmsApp {
            state,
            core: CoreBridge::new(ctx.clone()),
            fonts: FontReport::default(),
            theme: ThemeId::default(),
            config: AppConfig::default(),
            config_source: None,
            vault_root: Some(PathBuf::from(".")),
            requested_root: PathBuf::from("."),
            default_agent: None,
            workspace_loaded: true,
            pending_fit: false,
            scratchpad_open: false,
            last_scratch_text: String::new(),
            doc_dirty_since: None,
            scratch_dirty_since: None,
            scratch_saving: false,
            scratch_saved_at: None,
            revision: 0,
            saving: false,
            last_saved_at: None,
            error: None,
            status: String::new(),
            history_notice: None,
            cheatsheet_open: false,
            wizard: None,
            startup_notes: Vec::new(),
            watcher: None,
            watcher_boot: None,
            index_entries: entries,
            index_ticket: 0,
            vault_tree_open: false,
            vault_filter: String::new(),
            vault_selected: None,
            spotlight,
            spotlight_cache: CommonMarkCache::default(),
            pending_terminal_input: Vec::new(),
            perf: PerfStats::default(),
            perf_pan: false,
            autorun_trigger: None,
        }
    }

    #[test]
    fn spotlight_renders_every_tab_without_panicking() {
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        assert_eq!(app.state.doc.nodes.len(), 4);
        assert_eq!(app.state.doc.nodes[0].node_type, NodeType::Text);

        for tab in SpotlightTab::ORDER {
            app.spotlight.tab = tab;
            app.spotlight.selected = 0;
            let frame_ctx = ctx.clone();
            let mut output = ctx.run_ui(egui::RawInput::default(), |_ui| {
                app.show_spotlight(&frame_ctx);
            });
            output.textures_delta.clear();
        }
        app.spotlight.tag_filter = Some("план".to_owned());
        let frame_ctx = ctx.clone();
        let mut output = ctx.run_ui(egui::RawInput::default(), |_ui| {
            app.show_spotlight(&frame_ctx);
        });
        output.textures_delta.clear();
    }

    #[test]
    fn panels_render_without_panicking() {
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        app.vault_tree_open = true;
        app.scratchpad_open = true;
        egui::__run_test_ui(|ui| {
            app.top_bar(ui);
            app.status_bar(ui);
            let mut close = false;
            app.scratchpad_panel(ui, &mut close);
            assert!(!close);
            app.vault_tree_panel(ui, &mut close);
            assert!(!close);
        });
    }

    #[test]
    fn panel_layout_renders_canvas() {
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        app.scratchpad_open = true;
        app.vault_tree_open = true;
        egui::__run_test_ui(|ui| {
            egui::Panel::top("t")
                .resizable(false)
                .show(ui, |ui| app.top_bar(ui));
            egui::Panel::bottom("b")
                .resizable(false)
                .show(ui, |ui| app.status_bar(ui));

            let mut scratch_open = true;
            let mut close = false;
            egui::Panel::right("r")
                .resizable(true)
                .default_size(380.0)
                .show_collapsible(ui, &mut scratch_open, |ui| {
                    app.scratchpad_panel(ui, &mut close)
                });
            let mut tree_open = true;
            egui::Panel::left("l")
                .resizable(true)
                .default_size(300.0)
                .show_collapsible(ui, &mut tree_open, |ui| {
                    app.vault_tree_panel(ui, &mut close)
                });
            egui::CentralPanel::no_frame().show(ui, |ui| {
                app.state.ui(ui);
            });
        });
    }

    #[test]
    fn send_to_agent_creates_terminal_and_queues_prompt() {
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        let source = NodeId::new("note-test").expect("id");
        let before = app.state.doc.nodes.len();
        app.send_to_agent(&source, "# Привет агенту");
        assert_eq!(app.state.doc.nodes.len(), before + 1);
        assert!(
            app.state
                .doc
                .nodes
                .last()
                .is_some_and(|node| node.is_terminal())
        );
        assert_eq!(app.pending_terminal_input.len(), 1);
        assert!(app.state.terminal_focused());

        let existing = NodeId::new("terminal-test").expect("id");
        app.state.focus_terminal(&existing);
        app.send_to_agent(&source, "hello");
        assert_eq!(app.pending_terminal_input.len(), 1);
        assert!(app.status.contains("Send to Terminal"));
    }

    #[test]
    fn workflow_run_updates_cards_and_places_the_result() {
        let dir = tempfile::tempdir().expect("tempdir");
        Vault::open(dir.path()).expect("vault");
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        app.vault_root = Some(dir.path().to_path_buf());

        let demo = lms_workflow::demo::demo_workflow(WorldPos::new(0.0, 0.0));
        let trigger = demo.trigger().expect("trigger").id.clone();
        let cli = demo.cli().expect("cli").id.clone();
        let writer = demo.writer().expect("write").id.clone();
        let mut doc = CanvasFile::new_empty();
        for mut node in demo.nodes.clone() {
            if node.is_runner() {
                node.set_lms_command(if cfg!(windows) { "more" } else { "cat" });
            }
            doc.nodes.push(node);
        }
        let mut state = CanvasState::new();
        state.set_doc(doc);
        for (from, to) in &demo.edges {
            state.connect_ports(from, to).expect("demo edge");
        }
        app.state = state;

        app.start_workflow(trigger);
        let deadline = Instant::now() + std::time::Duration::from_secs(60);
        while Instant::now() < deadline {
            app.poll_core();
            if app.status.contains("успех")
                || app.status.contains("ошибка")
                || app.status.contains("отмен")
            {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        assert!(app.status.contains("успех"), "status: {}", app.status);
        for id in [&cli, &writer] {
            let runtime = app.state.runtime.get(id).expect("runtime");
            assert_eq!(
                runtime.workflow.state,
                CardWorkflowState::Success,
                "{id}: {:?}",
                runtime.workflow.message
            );
        }
        // The Vault Write node asked for the result card; the app placed it.
        assert!(
            app.state.doc.nodes.iter().any(|node| node.is_markdown()),
            "no result card was placed"
        );
        // And the note itself is on disk.
        let inbox = dir.path().join("inbox");
        let notes: Vec<_> = std::fs::read_dir(inbox)
            .expect("inbox")
            .filter_map(|entry| entry.ok())
            .collect();
        assert_eq!(notes.len(), 1, "{notes:?}");
    }

    #[test]
    fn spotlight_prefixes_are_split() {
        assert_eq!(split_spotlight_query("@card"), (Some('@'), "card"));
        assert_eq!(split_spotlight_query("#тег"), (Some('#'), "тег"));
        assert_eq!(split_spotlight_query(">save"), (Some('>'), "save"));
        assert_eq!(
            split_spotlight_query("просто текст"),
            (None, "просто текст")
        );
    }

    #[test]
    fn highlight_ranges_cover_cyrillic_matches() {
        let needles = vec!["рендер".to_owned(), "wgpu".to_owned()];
        let text = "Рендер холста на wgpu";
        let ranges = highlight_ranges(text, &needles);
        assert_eq!(ranges.len(), 2);
        assert_eq!(&text[ranges[0].0..ranges[0].1], "Рендер");
        assert_eq!(&text[ranges[1].0..ranges[1].1], "wgpu");
    }

    #[test]
    fn tabs_cycle_and_slugify_notes() {
        assert_eq!(SpotlightTab::Commands.next(), SpotlightTab::All);
        assert_eq!(slugify("  # План: MVP / старт  "), "План-MVP-старт");
        assert_eq!(slugify(""), "Заметка");
    }
    fn key_event(key: Key, physical_key: Option<Key>, modifiers: Modifiers) -> egui::Event {
        egui::Event::Key {
            key,
            physical_key,
            pressed: true,
            repeat: false,
            modifiers,
        }
    }

    fn shortcut_frame(ctx: &egui::Context, app: &mut LmsApp, events: Vec<egui::Event>) {
        let mut raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1200.0, 800.0),
            )),
            ..Default::default()
        };
        // egui-winit emits ModifiersChanged separately; mirror that for the
        // effective modifiers of the simulated key events.
        let modifiers = events
            .iter()
            .rev()
            .find_map(|event| match event {
                egui::Event::Key { modifiers, .. } => Some(*modifiers),
                _ => None,
            })
            .unwrap_or_default();
        let mut all = Vec::with_capacity(events.len() + 1);
        if modifiers != Modifiers::default() {
            all.push(egui::Event::ModifiersChanged(modifiers));
        }
        all.extend(events);
        raw.events = all;
        let mut output = ctx.run_ui(raw, |_ui| app.handle_shortcuts(ctx));
        output.textures_delta.clear();
    }

    #[test]
    fn f1_opens_the_cheatsheet_and_escape_closes_it() {
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        app.spotlight.open = false;
        assert!(!app.cheatsheet_open);

        shortcut_frame(
            &ctx,
            &mut app,
            vec![key_event(Key::F1, None, Modifiers::NONE)],
        );
        assert!(app.cheatsheet_open);

        // Rendering the overlay must not panic.
        let mut output = ctx.run_ui(egui::RawInput::default(), |_ui| {
            app.show_cheatsheet(&ctx);
        });
        output.textures_delta.clear();

        shortcut_frame(
            &ctx,
            &mut app,
            vec![key_event(Key::Escape, None, Modifiers::NONE)],
        );
        assert!(!app.cheatsheet_open);
    }

    fn shift_digits(
        ctx: &egui::Context,
        key: Key,
        physical: Key,
        modifiers: Modifiers,
    ) -> (bool, bool) {
        let mut raw = egui::RawInput::default();
        raw.events = vec![key_event(key, Some(physical), modifiers)];
        let mut result = (false, false);
        let mut output = ctx.run_ui(raw, |_ui| {
            result = shift_digit_shortcuts(ctx);
        });
        output.textures_delta.clear();
        result
    }

    #[test]
    fn shift_digits_use_the_physical_key() {
        let ctx = egui::Context::default();
        assert_eq!(
            shift_digits(&ctx, Key::Exclamationmark, Key::Num1, Modifiers::SHIFT),
            (true, false)
        );
        assert_eq!(
            shift_digits(&ctx, Key::Num2, Key::Num2, Modifiers::SHIFT),
            (false, true)
        );
        assert_eq!(
            shift_digits(&ctx, Key::Num1, Key::Num1, Modifiers::NONE),
            (false, false),
            "Shift is required"
        );
    }

    #[test]
    fn canvas_shortcuts_zoom_duplicate_nudge_copy_and_paste() {
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        app.spotlight.open = false;
        let id = NodeId::new("scratch-test").expect("id");
        app.state.selection.clear();
        app.state.selection.insert(id.clone());
        app.state.camera.set_zoom_immediate(2.2);

        shortcut_frame(
            &ctx,
            &mut app,
            vec![key_event(Key::Num0, Some(Key::Num0), Modifiers::COMMAND)],
        );
        assert!((app.state.camera.zoom() - 1.0).abs() < f32::EPSILON);

        let before = app.state.doc.nodes.len();
        shortcut_frame(
            &ctx,
            &mut app,
            vec![key_event(Key::D, Some(Key::D), Modifiers::COMMAND)],
        );
        assert_eq!(app.state.doc.nodes.len(), before + 1);
        let duplicate = app
            .state
            .selection
            .iter()
            .next()
            .cloned()
            .expect("duplicate selected");
        let x = app.state.doc.node(&duplicate).expect("node").x;
        let y = app.state.doc.node(&duplicate).expect("node").y;
        assert!((x - (-384.0)).abs() < 0.01, "copy offset: {x}");
        assert!((y - (-204.0)).abs() < 0.01, "copy offset: {y}");

        shortcut_frame(
            &ctx,
            &mut app,
            vec![key_event(Key::ArrowRight, None, Modifiers::NONE)],
        );
        assert_eq!(app.state.doc.node(&duplicate).expect("node").x, x + 10.0);
        shortcut_frame(
            &ctx,
            &mut app,
            vec![key_event(Key::ArrowDown, None, Modifiers::SHIFT)],
        );
        assert_eq!(app.state.doc.node(&duplicate).expect("node").y, y + 1.0);

        shortcut_frame(&ctx, &mut app, vec![egui::Event::Copy]);
        assert!(!app.state.clipboard_is_empty());
        let nodes = app.state.doc.nodes.len();
        shortcut_frame(&ctx, &mut app, vec![egui::Event::Paste("x".to_owned())]);
        assert_eq!(app.state.doc.nodes.len(), nodes + 1);
        shortcut_frame(
            &ctx,
            &mut app,
            vec![key_event(
                Key::V,
                Some(Key::V),
                Modifiers::COMMAND | Modifiers::SHIFT,
            )],
        );
        assert_eq!(
            app.state.doc.nodes.len(),
            nodes + 2,
            "Ctrl+Shift+V pastes too"
        );
    }

    fn focused_frame(
        ctx: &egui::Context,
        app: &mut LmsApp,
        buffer: &mut String,
        events: Vec<egui::Event>,
    ) {
        let mut raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1200.0, 800.0),
            )),
            ..Default::default()
        };
        raw.events = events;
        let mut output = ctx.run_ui(raw, |ui| {
            ui.add(TextEdit::singleline(buffer)).request_focus();
            app.handle_shortcuts(ctx);
        });
        output.textures_delta.clear();
    }

    #[test]
    fn on_exit_does_not_touch_a_vault_before_the_wizard_finishes() {
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        let dir = tempfile::tempdir().expect("tempdir");
        app.vault_root = Some(dir.path().to_path_buf());
        app.workspace_loaded = false;
        app.wizard = Some(Wizard::new(
            app.config.clone(),
            app.theme,
            Some("PC".to_owned()),
        ));
        eframe::App::on_exit(&mut app);
        assert!(!dir.path().join("workspace.canvas").exists());
        assert!(!dir.path().join(".lms").exists());
    }

    #[test]
    fn ctrl_s_saves_with_a_focused_terminal() {
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        app.spotlight.open = false;
        let dir = tempfile::tempdir().expect("tempdir");
        app.vault_root = Some(dir.path().to_path_buf());
        let terminal = NodeId::new("terminal-test").expect("id");
        app.state.focus_terminal(&terminal);
        app.state.selection.clear();
        app.state.selection.insert(terminal);
        app.saving = false;
        app.state.take_requests();

        let mut raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1200.0, 800.0),
            )),
            events: vec![key_event(Key::S, Some(Key::S), Modifiers::COMMAND)],
            ..Default::default()
        };
        raw.events
            .insert(0, egui::Event::ModifiersChanged(Modifiers::COMMAND));
        let mut output = ctx.run_ui(raw, |ui| {
            app.handle_shortcuts(&ctx);
            let _ = app.state.ui(ui);
        });
        output.textures_delta.clear();

        assert!(app.saving, "Ctrl+S must reach save_all");
        assert!(
            !app.state
                .take_requests()
                .iter()
                .any(|request| matches!(request, CanvasRequest::TerminalInput { .. })),
            "Ctrl+S must not reach the shell as XOFF"
        );
    }

    #[test]
    fn clipboard_shortcuts_yield_to_a_focused_text_field() {
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        app.spotlight.open = false;
        app.state.selection.clear();
        app.state
            .selection
            .insert(NodeId::new("scratch-test").expect("id"));
        assert!(app.state.copy_selection());
        let clipboard_before = app.state.clipboard_summary();
        let nodes_before = app.state.doc.nodes.len();

        let mut buffer = String::new();
        focused_frame(&ctx, &mut app, &mut buffer, Vec::new());
        focused_frame(
            &ctx,
            &mut app,
            &mut buffer,
            vec![egui::Event::Paste("вставка".to_owned())],
        );
        assert_eq!(
            app.state.doc.nodes.len(),
            nodes_before,
            "paste stays in the field"
        );
        assert_eq!(buffer, "вставка");
        assert_eq!(app.state.clipboard_summary(), clipboard_before);

        focused_frame(&ctx, &mut app, &mut buffer, vec![egui::Event::Copy]);
        assert_eq!(
            app.state.clipboard_summary(),
            clipboard_before,
            "copy in a text field does not touch the canvas clipboard"
        );

        let selected = app
            .state
            .selection
            .iter()
            .next()
            .cloned()
            .expect("selected card");
        let x = app.state.doc.node(&selected).expect("node").x;
        focused_frame(
            &ctx,
            &mut app,
            &mut buffer,
            vec![key_event(Key::D, Some(Key::D), Modifiers::COMMAND)],
        );
        focused_frame(
            &ctx,
            &mut app,
            &mut buffer,
            vec![key_event(Key::ArrowRight, None, Modifiers::NONE)],
        );
        assert_eq!(
            app.state.doc.nodes.len(),
            nodes_before,
            "Ctrl+D stays in the field"
        );
        assert_eq!(app.state.doc.node(&selected).expect("node").x, x);
    }

    #[test]
    fn terminal_focus_keeps_canvas_shortcuts_out() {
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        app.spotlight.open = false;
        let dir = tempfile::tempdir().expect("tempdir");
        app.vault_root = Some(dir.path().to_path_buf());
        let terminal = NodeId::new("terminal-test").expect("id");
        app.state.focus_terminal(&terminal);
        app.state.selection.clear();
        app.state.selection.insert(terminal.clone());
        let x = app.state.doc.node(&terminal).expect("terminal").x;
        let nodes = app.state.doc.nodes.len();

        shortcut_frame(&ctx, &mut app, vec![egui::Event::Copy]);
        shortcut_frame(&ctx, &mut app, vec![egui::Event::Paste("x".to_owned())]);
        shortcut_frame(
            &ctx,
            &mut app,
            vec![key_event(Key::D, Some(Key::D), Modifiers::COMMAND)],
        );
        shortcut_frame(
            &ctx,
            &mut app,
            vec![key_event(Key::ArrowRight, None, Modifiers::NONE)],
        );

        assert!(app.state.clipboard_is_empty());
        assert_eq!(app.state.doc.nodes.len(), nodes);
        assert_eq!(app.state.doc.node(&terminal).expect("terminal").x, x);
    }
}
