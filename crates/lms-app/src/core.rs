//! Non-blocking bridge between the egui render thread and the Tokio core.
//!
//! UI -> core uses an unbounded `crossbeam-channel` (non-blocking `send`).
//! A dedicated dispatcher thread receives requests and spawns Tokio tasks;
//! core -> UI events travel back over a second crossbeam channel and every
//! completion calls `ctx.request_repaint()`. No file I/O ever runs inside
//! `App::ui`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, Sender, TrySendError, bounded, unbounded};
use egui::Context;
use lms_pty::{
    AgentPreset, RunnerControl, RunnerError, RunnerEvent, RunnerEventSink, RunnerSpec,
    TerminalEvent, TerminalEventSink, TerminalPalette, TerminalSession, TerminalSnapshot,
    TerminalSpec, run_headless,
};
use lms_types::config::AppConfig;
use lms_types::{CanvasFile, NodeId, NodeValue};
use lms_vault::{Vault, VaultIndex, WriteSuppressionRegistry};
use lms_workflow::engine::{NodeReport, RunObserver, RunOutcome, RunRequest, run_workflow};
use lms_workflow::{NodeStatus, WorkflowBus};
use serde::Deserialize;
use tokio::runtime::{Handle, Runtime};
use tokio::task::JoinError;
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone)]
struct CachedIndex {
    root: PathBuf,
    index: Arc<VaultIndex>,
}

/// Vault-relative path payload.
#[derive(Debug, Clone)]
pub struct NotePayload {
    pub rel_path: String,
    pub content: String,
}

#[derive(Debug)]
pub enum CoreRequest {
    LoadWorkspace {
        root: PathBuf,
    },
    ReadNotes {
        root: PathBuf,
        rels: Vec<String>,
    },
    SaveCanvas {
        root: PathBuf,
        doc: CanvasFile,
        revision: u64,
    },
    WriteNote {
        root: PathBuf,
        rel: String,
        text: String,
    },
    WriteScratchpad {
        root: PathBuf,
        text: String,
    },
    /// Atomically write `config.toml` (theme, vault root, future onboarding).
    SaveConfig {
        path: PathBuf,
        config: AppConfig,
    },
    /// Compute the in-memory search results for a query (Phase 2).
    Search {
        root: PathBuf,
        query: String,
        limit: usize,
        ticket: u64,
    },
    /// Reload the vault index from disk / rescan (Phase 2 watcher path).
    RefreshIndex {
        root: PathBuf,
        ticket: u64,
    },
    SpawnTerminal {
        id: NodeId,
        spec: TerminalSpec,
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
    /// Apply an ANSI palette to every live terminal and remember it for the
    /// terminals spawned later (theme switch).
    SetTerminalTheme {
        palette: TerminalPalette,
    },
    RunHeadless {
        id: NodeId,
        spec: RunnerSpec,
    },
    CancelHeadless {
        id: NodeId,
    },
    /// Execute the workflow subgraph reachable from the trigger.
    RunWorkflow {
        trigger: NodeId,
        request: RunRequest,
    },
    /// Cancel the run started by this trigger.
    StopWorkflow {
        trigger: NodeId,
    },
    Shutdown,
}

#[derive(Debug, Clone)]
pub enum CoreEvent {
    WorkspaceLoaded {
        root: PathBuf,
        canvas: Option<CanvasFile>,
        notes: Vec<NotePayload>,
        scratchpad: Option<String>,
        warnings: Vec<String>,
        agents: Vec<lms_pty::AgentPreset>,
        default_agent: Option<String>,
    },
    NotesLoaded {
        notes: Vec<NotePayload>,
    },
    CanvasSaved {
        revision: u64,
        bytes: usize,
    },
    NoteSaved {
        rel: String,
        bytes: usize,
    },
    ScratchpadSaved {
        bytes: usize,
    },
    ConfigSaved {
        path: PathBuf,
    },
    SearchResults {
        ticket: u64,
        hits: Vec<lms_vault::SearchHit>,
        query: String,
    },
    IndexRefreshed {
        ticket: u64,
        entries: Vec<lms_vault::IndexEntry>,
        warnings: Vec<String>,
    },
    TerminalSpawned {
        id: NodeId,
        pid: Option<u32>,
    },
    /// A coalesced terminal frame is waiting in the [`SnapshotInbox`].
    TerminalSnapshotsReady,
    TerminalExited {
        id: NodeId,
        code: Option<u32>,
    },
    TerminalError {
        id: NodeId,
        message: String,
    },
    RunnerStarted {
        id: NodeId,
        pid: Option<u32>,
    },
    RunnerStdout {
        id: NodeId,
        line: String,
    },
    RunnerStderr {
        id: NodeId,
        line: String,
    },
    RunnerFinished {
        id: NodeId,
        success: bool,
        code: Option<i32>,
    },
    RunnerError {
        id: NodeId,
        message: String,
    },
    RunnerCancelled {
        id: NodeId,
    },
    /// Status transition of one workflow node.
    WorkflowNode {
        node: NodeId,
        status: NodeStatus,
        message: Option<String>,
        duration_ms: Option<u64>,
    },
    /// The run started by `trigger` finished.
    WorkflowFinished {
        trigger: NodeId,
        outcome: RunOutcome,
    },
    /// A Vault Write node produced a note that should appear on the canvas.
    WorkflowCard {
        rel_path: String,
        x: f64,
        y: f64,
    },
    /// Non-fatal run notice (unreachable node, validation hint).
    WorkflowNotice {
        message: String,
    },
    Failed {
        context: String,
        message: String,
    },
}

pub struct CoreBridge {
    requests: Option<Sender<CoreRequest>>,
    events: Receiver<CoreEvent>,
    registry: Arc<WriteSuppressionRegistry>,
    dispatcher: Option<JoinHandle<()>>,
    runtime: Option<Runtime>,
    startup_error: Option<String>,
    terminals: Arc<Mutex<HashMap<NodeId, Arc<TerminalSession>>>>,
    runners: Arc<Mutex<HashMap<NodeId, RunnerControl>>>,
    snapshots: Arc<SnapshotInbox>,
    workflows: Arc<WorkflowRuns>,
}

/// Active workflow runs, keyed by their trigger.
///
/// The generation number makes "remove my own entry" safe when the same
/// trigger is started again before the previous run finished.
#[derive(Debug, Default)]
struct WorkflowRuns {
    generation: AtomicU64,
    active: Mutex<HashMap<NodeId, (u64, CancellationToken)>>,
}

impl WorkflowRuns {
    fn start(&self, trigger: &NodeId) -> (u64, CancellationToken) {
        let generation = self.generation.fetch_add(1, Ordering::Relaxed) + 1;
        let token = CancellationToken::new();
        if let Ok(mut active) = self.active.lock() {
            if let Some((_, previous)) = active.insert(trigger.clone(), (generation, token.clone()))
            {
                previous.cancel();
            }
        }
        (generation, token)
    }

    fn stop(&self, trigger: &NodeId) -> bool {
        let handle = self
            .active
            .lock()
            .ok()
            .and_then(|mut active| active.remove(trigger));
        match handle {
            Some((_, token)) => {
                token.cancel();
                true
            }
            None => false,
        }
    }

    fn cancel_all(&self) {
        if let Ok(mut active) = self.active.lock() {
            for (_, (_, token)) in active.drain() {
                token.cancel();
            }
        }
    }

    fn finish(&self, trigger: &NodeId, generation: u64) {
        if let Ok(mut active) = self.active.lock() {
            if active
                .get(trigger)
                .is_some_and(|(stored, _)| *stored == generation)
            {
                active.remove(trigger);
            }
        }
    }
}

/// Forwards engine events into the UI channel.
struct CoreRunObserver {
    events: Sender<CoreEvent>,
    repaint: Context,
}

impl RunObserver for CoreRunObserver {
    fn node_report(&self, report: &NodeReport) {
        send_event(
            &self.events,
            &self.repaint,
            CoreEvent::WorkflowNode {
                node: report.node.clone(),
                status: report.status,
                message: report.message.clone(),
                duration_ms: report.duration_ms,
            },
        );
    }

    fn node_line(&self, node: &NodeId, line: &str, stderr: bool) {
        let event = if stderr {
            CoreEvent::RunnerStderr {
                id: node.clone(),
                line: line.to_owned(),
            }
        } else {
            CoreEvent::RunnerStdout {
                id: node.clone(),
                line: line.to_owned(),
            }
        };
        send_event(&self.events, &self.repaint, event);
    }

    fn node_started(&self, node: &NodeId, pid: Option<u32>) {
        send_event(
            &self.events,
            &self.repaint,
            CoreEvent::RunnerStarted {
                id: node.clone(),
                pid,
            },
        );
    }

    fn card_written(&self, rel_path: &str, x: f64, y: f64) {
        send_event(
            &self.events,
            &self.repaint,
            CoreEvent::WorkflowCard {
                rel_path: rel_path.to_owned(),
                x,
                y,
            },
        );
    }

    fn run_warning(&self, message: &str) {
        send_event(
            &self.events,
            &self.repaint,
            CoreEvent::WorkflowNotice {
                message: message.to_owned(),
            },
        );
    }
}

/// Latest terminal frame per card, shared by the PTY reader threads and the UI.
///
/// One 80x24 frame is roughly 40 KB and a flooded PTY emits frames every
/// ~33 ms. Pushing frames through the bounded event channel would let a stalled
/// UI (minimised window) fill it with stale frames, silently lose the final one
/// and keep up to ~160 MB of them in memory. Instead the latest frame per card
/// lives here and the channel only carries a tiny wake-up event.
#[derive(Debug, Default)]
pub struct SnapshotInbox {
    frames: Mutex<HashMap<NodeId, TerminalSnapshot>>,
    wake_pending: AtomicBool,
    replaced: AtomicU64,
}

impl SnapshotInbox {
    pub fn new() -> Self {
        Self::default()
    }

    /// Store the newest frame. Returns `true` when the caller should push a
    /// [`CoreEvent::TerminalSnapshotsReady`] wake-up event.
    pub fn push(&self, id: NodeId, snapshot: TerminalSnapshot) -> bool {
        let previous = match self.frames.lock() {
            Ok(mut frames) => frames.insert(id, snapshot),
            Err(poisoned) => poisoned.into_inner().insert(id, snapshot),
        };
        if previous.is_some() {
            self.replaced.fetch_add(1, Ordering::Relaxed);
        }
        !self.wake_pending.swap(true, Ordering::AcqRel)
    }

    /// Allow the next push to send a wake-up event again after a failed send.
    pub fn clear_wake(&self) {
        self.wake_pending.store(false, Ordering::Release);
    }

    /// Take every pending frame; called at the start of the UI frame.
    pub fn take(&self) -> Vec<(NodeId, TerminalSnapshot)> {
        self.wake_pending.store(false, Ordering::Release);
        let skipped = self.replaced.swap(0, Ordering::Relaxed);
        if skipped > 0 {
            log::debug!("terminal snapshots coalesced: {skipped} stale frame(s) skipped");
        }
        let frames = match self.frames.lock() {
            Ok(mut frames) => frames.drain().collect(),
            Err(poisoned) => poisoned.into_inner().drain().collect(),
        };
        frames
    }

    /// Take the pending frame of a single card (used before reporting exit).
    pub fn take_one(&self, id: &NodeId) -> Option<TerminalSnapshot> {
        match self.frames.lock() {
            Ok(mut frames) => frames.remove(id),
            Err(poisoned) => poisoned.into_inner().remove(id),
        }
    }
}

impl CoreBridge {
    /// Spawn the core runtime. On failure the bridge stays alive in offline
    /// mode so the UI can report the problem instead of panicking.
    pub fn new(repaint: Context) -> Self {
        let registry = Arc::new(WriteSuppressionRegistry::new());
        let index_cache: Arc<Mutex<Option<CachedIndex>>> = Arc::new(Mutex::new(None));
        let terminals: Arc<Mutex<HashMap<NodeId, Arc<TerminalSession>>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let terminal_palette: Arc<Mutex<TerminalPalette>> =
            Arc::new(Mutex::new(TerminalPalette::default()));
        let runners: Arc<Mutex<HashMap<NodeId, RunnerControl>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let bus = WorkflowBus::new(64);
        let snapshots: Arc<SnapshotInbox> = Arc::new(SnapshotInbox::new());
        let workflows: Arc<WorkflowRuns> = Arc::new(WorkflowRuns::default());
        let runtime = match tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .thread_name("lms-core")
            .build()
        {
            Ok(runtime) => runtime,
            Err(error) => {
                log::error!("failed to start tokio runtime: {error}");
                let (request_tx, _request_rx) = unbounded::<CoreRequest>();
                drop(request_tx);
                let (event_tx, event_rx) = bounded::<CoreEvent>(4096);
                drop(event_tx);
                return Self {
                    requests: None,
                    events: event_rx,
                    registry,
                    dispatcher: None,
                    runtime: None,
                    startup_error: Some(format!("Tokio runtime: {error}")),
                    terminals,
                    runners,
                    snapshots,
                    workflows,
                };
            }
        };

        let (request_tx, request_rx) = unbounded::<CoreRequest>();
        let (event_tx, event_rx) = bounded::<CoreEvent>(4096);
        let handle = runtime.handle().clone();
        let thread_registry = Arc::clone(&registry);
        let thread_cache = Arc::clone(&index_cache);
        let thread_terminals = Arc::clone(&terminals);
        let thread_terminal_palette = Arc::clone(&terminal_palette);
        let thread_runners = Arc::clone(&runners);
        let thread_bus = bus.clone();
        let thread_snapshots = Arc::clone(&snapshots);
        let thread_workflows = Arc::clone(&workflows);
        let dispatcher = std::thread::Builder::new()
            .name("lms-core-dispatch".to_owned())
            .spawn(move || {
                while let Ok(request) = request_rx.recv() {
                    if matches!(request, CoreRequest::Shutdown) {
                        break;
                    }
                    spawn_request(
                        &handle,
                        request,
                        event_tx.clone(),
                        repaint.clone(),
                        Arc::clone(&thread_registry),
                        Arc::clone(&thread_cache),
                        Arc::clone(&thread_terminals),
                        Arc::clone(&thread_terminal_palette),
                        Arc::clone(&thread_runners),
                        thread_bus.clone(),
                        Arc::clone(&thread_snapshots),
                        Arc::clone(&thread_workflows),
                    );
                }
            });
        let (dispatcher, startup_error) = match dispatcher {
            Ok(handle) => (Some(handle), None),
            Err(error) => {
                log::error!("failed to start core dispatcher: {error}");
                (None, Some(format!("Core dispatcher: {error}")))
            }
        };

        Self {
            requests: Some(request_tx),
            events: event_rx,
            registry,
            dispatcher,
            runtime: Some(runtime),
            startup_error,
            terminals,
            runners,
            snapshots,
            workflows,
        }
    }

    pub fn startup_error(&self) -> Option<&str> {
        self.startup_error.as_deref()
    }

    pub fn registry(&self) -> Arc<WriteSuppressionRegistry> {
        Arc::clone(&self.registry)
    }

    /// Queue a request. Never blocks the render thread.
    pub fn send(&self, request: CoreRequest) {
        if let Some(requests) = &self.requests {
            if let Err(error) = requests.send(request) {
                log::warn!("core request channel closed: {error}");
            }
        } else {
            log::warn!("core bridge is offline; dropping request");
        }
    }

    /// Drain all completed events for this frame.
    pub fn drain(&self) -> Vec<CoreEvent> {
        self.events.try_iter().collect()
    }

    /// Take every terminal frame that was coalesced since the last call.
    pub fn take_terminal_snapshots(&self) -> Vec<(NodeId, TerminalSnapshot)> {
        self.snapshots.take()
    }

    /// Queue a workflow run from a trigger card.
    pub fn run_workflow(&self, trigger: NodeId, request: RunRequest) {
        self.send(CoreRequest::RunWorkflow { trigger, request });
    }

    /// Cancel the run started by this trigger.
    pub fn stop_workflow(&self, trigger: &NodeId) {
        self.send(CoreRequest::StopWorkflow {
            trigger: trigger.clone(),
        });
    }

    /// Take the pending frame of one terminal (used right before reporting
    /// exit, so the final frame can never be lost).
    pub fn take_terminal_snapshot(&self, id: &NodeId) -> Option<TerminalSnapshot> {
        self.snapshots.take_one(id)
    }
}

impl Drop for CoreBridge {
    fn drop(&mut self) {
        if let Some(requests) = &self.requests {
            let _ = requests.send(CoreRequest::Shutdown);
        }
        self.requests = None;
        if let Some(dispatcher) = self.dispatcher.take() {
            let _ = dispatcher.join();
        }
        if let Ok(mut runners) = self.runners.lock() {
            for (_, control) in runners.drain() {
                control.cancel();
            }
        }
        if let Ok(mut terminals) = self.terminals.lock() {
            terminals.clear();
        }
        self.workflows.cancel_all();
        // Dropping the runtime aborts pending tasks and waits for blocking work.
        self.runtime = None;
    }
}

fn spawn_request(
    handle: &Handle,
    request: CoreRequest,
    events: Sender<CoreEvent>,
    repaint: Context,
    registry: Arc<WriteSuppressionRegistry>,
    index_cache: Arc<Mutex<Option<CachedIndex>>>,
    terminals: Arc<Mutex<HashMap<NodeId, Arc<TerminalSession>>>>,
    terminal_palette: Arc<Mutex<TerminalPalette>>,
    runners: Arc<Mutex<HashMap<NodeId, RunnerControl>>>,
    bus: WorkflowBus,
    snapshots: Arc<SnapshotInbox>,
    workflows: Arc<WorkflowRuns>,
) {
    // Terminal input, resize and scroll only enqueue commands, so they run
    // synchronously on the dispatcher thread. That keeps the FIFO order of
    // 26 separate writes intact; spawning a task per byte would reorder them.
    match &request {
        CoreRequest::TerminalInput { id, bytes } => {
            if let Some(session) = terminal_session(&terminals, id) {
                if let Err(error) = session.write(bytes) {
                    send_event(
                        &events,
                        &repaint,
                        CoreEvent::TerminalError {
                            id: id.clone(),
                            message: error.to_string(),
                        },
                    );
                }
            }
            return;
        }
        CoreRequest::TerminalResize { id, cols, rows } => {
            if let Some(session) = terminal_session(&terminals, id) {
                if let Err(error) = session.resize(*cols, *rows) {
                    send_event(
                        &events,
                        &repaint,
                        CoreEvent::TerminalError {
                            id: id.clone(),
                            message: error.to_string(),
                        },
                    );
                }
            }
            return;
        }
        CoreRequest::TerminalScroll { id, delta } => {
            if let Some(session) = terminal_session(&terminals, id) {
                session.scroll(*delta);
                repaint.request_repaint();
            }
            return;
        }
        _ => {}
    }

    handle.spawn(async move {
        match request {
            CoreRequest::SpawnTerminal { id, spec } => {
                spawn_terminal_session(
                    id,
                    spec,
                    terminals,
                    terminal_palette,
                    events,
                    repaint,
                    snapshots,
                )
                .await;
            }
            CoreRequest::SetTerminalTheme { palette } => {
                if let Ok(mut current) = terminal_palette.lock() {
                    *current = palette;
                }
                // The session thread emits a fresh snapshot for the new palette.
                if let Ok(map) = terminals.lock() {
                    for (_, session) in map.iter() {
                        session.set_palette(palette);
                    }
                }
                repaint.request_repaint();
            }
            CoreRequest::TerminalClose { id } => {
                let session = terminals.lock().ok().and_then(|mut map| map.remove(&id));
                if let Some(session) = session {
                    let _ = tokio::task::spawn_blocking(move || drop(session)).await;
                }
            }
            CoreRequest::RunHeadless { id, spec } => {
                start_runner(id, spec, runners, bus, events, repaint);
            }
            CoreRequest::CancelHeadless { id } => {
                let control = runners.lock().ok().and_then(|mut map| map.remove(&id));
                if let Some(control) = control {
                    let _ = tokio::task::spawn_blocking(move || control.cancel()).await;
                }
            }
            CoreRequest::RunWorkflow { trigger, request } => {
                start_workflow(trigger, request, workflows, events, repaint);
            }
            CoreRequest::StopWorkflow { trigger } => {
                workflows.stop(&trigger);
                repaint.request_repaint();
            }
            other => {
                let context = request_label(&other);
                let result =
                    tokio::task::spawn_blocking(move || execute(other, &registry, &index_cache))
                        .await;
                let event = match result {
                    Ok(event) => event,
                    Err(error) => CoreEvent::Failed {
                        context,
                        message: join_error_message(error),
                    },
                };
                send_event(&events, &repaint, event);
            }
        }
    });
}

/// Start one workflow run and report its outcome back to the UI.
fn start_workflow(
    trigger: NodeId,
    request: RunRequest,
    workflows: Arc<WorkflowRuns>,
    events: Sender<CoreEvent>,
    repaint: Context,
) {
    let (generation, token) = workflows.start(&trigger);
    let observer: Arc<dyn RunObserver> = Arc::new(CoreRunObserver {
        events: events.clone(),
        repaint: repaint.clone(),
    });
    let finish_events = events.clone();
    let finish_repaint = repaint.clone();
    let finish_runs = Arc::clone(&workflows);
    let finish_trigger = trigger.clone();
    tokio::spawn(async move {
        let outcome = run_workflow(request, observer, token).await;
        finish_runs.finish(&finish_trigger, generation);
        send_event(
            &finish_events,
            &finish_repaint,
            CoreEvent::WorkflowFinished {
                trigger: finish_trigger,
                outcome,
            },
        );
    });
}

fn send_event(events: &Sender<CoreEvent>, repaint: &Context, event: CoreEvent) {
    let streaming = matches!(
        &event,
        CoreEvent::RunnerStdout { .. } | CoreEvent::RunnerStderr { .. }
    );
    match events.try_send(event) {
        Ok(()) => repaint.request_repaint(),
        Err(TrySendError::Full(event)) => {
            if streaming {
                log_streaming_drop();
            } else {
                // Critical events (save/exit/error) must not be dropped. The
                // bounded queue is drained by the UI every frame.
                if events.send(event).is_ok() {
                    repaint.request_repaint();
                }
            }
        }
        Err(TrySendError::Disconnected(_)) => {}
    }
}

/// Push a wake-up for coalesced terminal frames. Returns `false` when the
/// channel is full, so the producer can retry on the next frame.
fn wake_snapshot(events: &Sender<CoreEvent>, repaint: &Context) -> bool {
    match events.try_send(CoreEvent::TerminalSnapshotsReady) {
        Ok(()) => {
            repaint.request_repaint();
            true
        }
        Err(TrySendError::Full(_)) => {
            log_streaming_drop();
            false
        }
        Err(TrySendError::Disconnected(_)) => false,
    }
}

/// Rate-limited log for dropped live-stream events (stdout lines, wake-ups).
fn log_streaming_drop() {
    static DROPPED: AtomicU64 = AtomicU64::new(0);
    static LAST_LOG_MS: AtomicU64 = AtomicU64::new(0);
    static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();

    DROPPED.fetch_add(1, Ordering::Relaxed);
    let now_ms = START
        .get_or_init(Instant::now)
        .elapsed()
        .as_millis()
        .min(u128::from(u64::MAX)) as u64;
    let last = LAST_LOG_MS.load(Ordering::Relaxed);
    if now_ms.saturating_sub(last) >= 1_000
        && LAST_LOG_MS
            .compare_exchange(last, now_ms, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
    {
        log::warn!(
            "core event queue full: {} live-stream event(s) dropped so far",
            DROPPED.load(Ordering::Relaxed)
        );
    }
}

fn terminal_session(
    terminals: &Arc<Mutex<HashMap<NodeId, Arc<TerminalSession>>>>,
    id: &NodeId,
) -> Option<Arc<TerminalSession>> {
    terminals.lock().ok().and_then(|map| map.get(id).cloned())
}

async fn spawn_terminal_session(
    id: NodeId,
    spec: TerminalSpec,
    terminals: Arc<Mutex<HashMap<NodeId, Arc<TerminalSession>>>>,
    terminal_palette: Arc<Mutex<TerminalPalette>>,
    events: Sender<CoreEvent>,
    repaint: Context,
    snapshots: Arc<SnapshotInbox>,
) {
    let existing = terminals.lock().ok().and_then(|mut map| map.remove(&id));
    if let Some(existing) = existing {
        let _ = tokio::task::spawn_blocking(move || drop(existing)).await;
    }

    let sink_events = events.clone();
    let sink_repaint = repaint.clone();
    let sink_id = id.clone();
    let sink_snapshots = Arc::clone(&snapshots);
    let sink: TerminalEventSink = Arc::new(move |event| {
        // Invoked on the PTY reader/wait threads. Snapshots are coalesced in
        // the inbox; everything else travels as a regular event.
        let core_event = match event {
            TerminalEvent::Snapshot(snapshot) => {
                if sink_snapshots.push(sink_id.clone(), snapshot)
                    && !wake_snapshot(&sink_events, &sink_repaint)
                {
                    // Let the next snapshot try to wake the UI again.
                    sink_snapshots.clear_wake();
                }
                return;
            }
            TerminalEvent::Exited { code } => CoreEvent::TerminalExited {
                id: sink_id.clone(),
                code,
            },
            TerminalEvent::Error(message) => CoreEvent::TerminalError {
                id: sink_id.clone(),
                message,
            },
        };
        send_event(&sink_events, &sink_repaint, core_event);
    });

    let result = tokio::task::spawn_blocking(move || TerminalSession::spawn(spec, sink)).await;
    match result {
        Ok(Ok(session)) => {
            let pid = session.pid();
            if let Ok(current) = terminal_palette.lock() {
                session.set_palette(*current);
            }
            if let Ok(mut map) = terminals.lock() {
                map.insert(id.clone(), Arc::new(session));
            }
            send_event(&events, &repaint, CoreEvent::TerminalSpawned { id, pid });
        }
        Ok(Err(error)) => send_event(
            &events,
            &repaint,
            CoreEvent::TerminalError {
                id,
                message: error.to_string(),
            },
        ),
        Err(error) => send_event(
            &events,
            &repaint,
            CoreEvent::TerminalError {
                id,
                message: join_error_message(error),
            },
        ),
    }
}

fn start_runner(
    id: NodeId,
    spec: RunnerSpec,
    runners: Arc<Mutex<HashMap<NodeId, RunnerControl>>>,
    bus: WorkflowBus,
    events: Sender<CoreEvent>,
    repaint: Context,
) {
    let control = RunnerControl::new();
    if let Ok(mut map) = runners.lock() {
        if let Some(previous) = map.insert(id.clone(), control.clone()) {
            previous.cancel();
        }
    }

    let sink_events = events.clone();
    let sink_repaint = repaint.clone();
    let sink_id = id.clone();
    let sink_runners = Arc::clone(&runners);
    let sink_identity = control.clone();
    let sink: RunnerEventSink = Arc::new(move |event| {
        let current = sink_runners
            .lock()
            .ok()
            .and_then(|map| map.get(&sink_id).cloned());
        let Some(current) = current else {
            return;
        };
        if !current.same_instance(&sink_identity) {
            return;
        }
        let core_event = match event {
            RunnerEvent::Started { pid } => CoreEvent::RunnerStarted {
                id: sink_id.clone(),
                pid,
            },
            RunnerEvent::StdoutLine(line) => CoreEvent::RunnerStdout {
                id: sink_id.clone(),
                line,
            },
            RunnerEvent::StderrLine(line) => CoreEvent::RunnerStderr {
                id: sink_id.clone(),
                line,
            },
        };
        send_event(&sink_events, &sink_repaint, core_event);
    });

    let runners_for_task = Arc::clone(&runners);
    let task_id = id.clone();
    let identity = control.clone();
    let task_control = control.clone();
    tokio::spawn(async move {
        let result = run_headless(spec, task_control, sink).await;
        let event = match result {
            Ok(output) => {
                let payload = if output.stdout.trim().is_empty() {
                    output.stderr.clone()
                } else {
                    output.stdout.clone()
                };
                bus.publish(task_id.clone(), Arc::new(NodeValue::text(payload)));
                CoreEvent::RunnerFinished {
                    id: task_id.clone(),
                    success: output.success,
                    code: output.code,
                }
            }
            Err(RunnerError::Cancelled) => CoreEvent::RunnerCancelled {
                id: task_id.clone(),
            },
            Err(error) => CoreEvent::RunnerError {
                id: task_id.clone(),
                message: error.to_string(),
            },
        };
        let should_send = if let Ok(mut map) = runners_for_task.lock() {
            match map.get(&task_id) {
                Some(current) if current.same_instance(&identity) => {
                    map.remove(&task_id);
                    true
                }
                None => true,
                _ => false,
            }
        } else {
            false
        };
        if should_send {
            send_event(&events, &repaint, event);
        }
    });
}

fn join_error_message(error: JoinError) -> String {
    if error.is_panic() {
        "core worker panicked".to_owned()
    } else {
        error.to_string()
    }
}

fn request_label(request: &CoreRequest) -> String {
    match request {
        CoreRequest::LoadWorkspace { .. } => "load workspace".to_owned(),
        CoreRequest::ReadNotes { .. } => "read notes".to_owned(),
        CoreRequest::SaveCanvas { .. } => "save canvas".to_owned(),
        CoreRequest::WriteNote { rel, .. } => format!("write note {rel}"),
        CoreRequest::WriteScratchpad { .. } => "write scratchpad".to_owned(),
        CoreRequest::SaveConfig { .. } => "save config".to_owned(),
        CoreRequest::Search { .. } => "search".to_owned(),
        CoreRequest::RefreshIndex { .. } => "refresh index".to_owned(),
        CoreRequest::SpawnTerminal { .. } => "spawn terminal".to_owned(),
        CoreRequest::TerminalInput { .. } => "terminal input".to_owned(),
        CoreRequest::TerminalResize { .. } => "terminal resize".to_owned(),
        CoreRequest::TerminalScroll { .. } => "terminal scroll".to_owned(),
        CoreRequest::TerminalClose { .. } => "terminal close".to_owned(),
        CoreRequest::SetTerminalTheme { .. } => "set terminal theme".to_owned(),
        CoreRequest::RunHeadless { .. } => "run headless".to_owned(),
        CoreRequest::CancelHeadless { .. } => "cancel headless".to_owned(),
        CoreRequest::RunWorkflow { .. } => "run workflow".to_owned(),
        CoreRequest::StopWorkflow { .. } => "stop workflow".to_owned(),
        CoreRequest::Shutdown => "shutdown".to_owned(),
    }
}

const STARTUP_NOTES: usize = 48;
const SEARCH_LIMIT: usize = 200;

fn execute(
    request: CoreRequest,
    registry: &WriteSuppressionRegistry,
    index_cache: &Mutex<Option<CachedIndex>>,
) -> CoreEvent {
    match request {
        CoreRequest::LoadWorkspace { root } => match load_workspace(&root, registry) {
            Ok(event) => event,
            Err(message) => CoreEvent::Failed {
                context: "load workspace".to_owned(),
                message,
            },
        },
        CoreRequest::ReadNotes { root, rels } => match read_notes(&root, &rels) {
            Ok(notes) => CoreEvent::NotesLoaded { notes },
            Err(message) => CoreEvent::Failed {
                context: "read notes".to_owned(),
                message,
            },
        },
        CoreRequest::SaveCanvas {
            root,
            doc,
            revision,
        } => match save_canvas(&root, &doc, registry) {
            Ok(bytes) => CoreEvent::CanvasSaved { revision, bytes },
            Err(message) => CoreEvent::Failed {
                context: "save canvas".to_owned(),
                message,
            },
        },
        CoreRequest::WriteNote { root, rel, text } => {
            match write_note(&root, &rel, &text, registry) {
                Ok(bytes) => CoreEvent::NoteSaved { rel, bytes },
                Err(message) => CoreEvent::Failed {
                    context: format!("write note {rel}"),
                    message,
                },
            }
        }
        CoreRequest::WriteScratchpad { root, text } => {
            match write_scratchpad(&root, &text, registry) {
                Ok(bytes) => CoreEvent::ScratchpadSaved { bytes },
                Err(message) => CoreEvent::Failed {
                    context: "write scratchpad".to_owned(),
                    message,
                },
            }
        }
        CoreRequest::SaveConfig { path, config } => {
            match crate::config::save_atomic(&path, &config) {
                Ok(()) => CoreEvent::ConfigSaved { path },
                Err(message) => CoreEvent::Failed {
                    context: "save config".to_owned(),
                    message,
                },
            }
        }
        CoreRequest::Search {
            root,
            query,
            limit,
            ticket,
        } => match search_index(&root, &query, limit, index_cache) {
            Ok((hits, query)) => CoreEvent::SearchResults {
                ticket,
                hits,
                query,
            },
            Err(message) => CoreEvent::Failed {
                context: "search".to_owned(),
                message,
            },
        },
        CoreRequest::RefreshIndex { root, ticket } => {
            match refresh_index(&root, index_cache, ticket) {
                Ok((entries, warnings)) => CoreEvent::IndexRefreshed {
                    ticket,
                    entries,
                    warnings,
                },
                Err(message) => CoreEvent::Failed {
                    context: "refresh index".to_owned(),
                    message,
                },
            }
        }
        CoreRequest::Shutdown => CoreEvent::Failed {
            context: "shutdown".to_owned(),
            message: "core shut down".to_owned(),
        },
        CoreRequest::SpawnTerminal { .. }
        | CoreRequest::TerminalInput { .. }
        | CoreRequest::TerminalResize { .. }
        | CoreRequest::TerminalScroll { .. }
        | CoreRequest::TerminalClose { .. }
        | CoreRequest::SetTerminalTheme { .. }
        | CoreRequest::RunHeadless { .. }
        | CoreRequest::CancelHeadless { .. }
        | CoreRequest::RunWorkflow { .. }
        | CoreRequest::StopWorkflow { .. } => CoreEvent::Failed {
            context: "async".to_owned(),
            message: "this request is handled by the async dispatcher".to_owned(),
        },
    }
}

fn load_workspace(
    root: &PathBuf,
    registry: &WriteSuppressionRegistry,
) -> Result<CoreEvent, String> {
    let vault = Vault::open(root).map_err(|error| error.to_string())?;
    let mut warnings = Vec::new();
    let canvas = match vault.read_canvas() {
        Ok(canvas) => canvas,
        Err(error) => {
            warnings.push(format!("canvas: {error}"));
            // Never let a malformed canvas be silently overwritten.
            let path = vault.canvas_path();
            if path.exists() {
                let backup = path.with_extension("canvas.bak");
                if let Err(copy_error) = std::fs::copy(&path, &backup) {
                    warnings.push(format!("backup: {copy_error}"));
                }
            }
            None
        }
    };
    let entries = vault
        .list_markdown()
        .map_err(|error| format!("scan: {error}"))?;
    let mut notes = Vec::new();
    for entry in entries.iter().take(STARTUP_NOTES) {
        match vault.read_text(&entry.rel_path) {
            Ok(content) => notes.push(NotePayload {
                rel_path: entry.rel_path.clone(),
                content,
            }),
            Err(error) => warnings.push(format!("{}: {error}", entry.rel_path)),
        }
    }
    let scratchpad = match vault.read_text(".lms/scratchpad.md") {
        Ok(text) => Some(text),
        Err(_) => None,
    };
    let (agents, default_agent) = load_agents(root, &mut warnings);
    // Keep the registry alive for the watcher that will be attached in Phase 2.
    let _ = registry;
    Ok(CoreEvent::WorkspaceLoaded {
        root: root.clone(),
        canvas,
        notes,
        scratchpad,
        warnings,
        agents,
        default_agent,
    })
}

#[derive(Debug, Deserialize, Default)]
struct AgentsFile {
    default_shell: Option<String>,
    default_agent: Option<String>,
    custom: Option<String>,
    #[serde(default)]
    agents: Vec<AgentEntry>,
}

#[derive(Debug, Deserialize)]
struct AgentEntry {
    name: String,
    command: String,
}

fn load_agents(root: &Path, warnings: &mut Vec<String>) -> (Vec<AgentPreset>, Option<String>) {
    let path = root.join(".low-multi-space").join("agents.toml");
    match std::fs::read_to_string(&path) {
        Ok(content) => agent_presets_from_toml(Some(&content), warnings),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            agent_presets_from_toml(None, warnings)
        }
        Err(error) => {
            warnings.push(format!("agents.toml: {error}"));
            agent_presets_from_toml(None, warnings)
        }
    }
}

fn agent_presets_from_toml(
    content: Option<&str>,
    warnings: &mut Vec<String>,
) -> (Vec<AgentPreset>, Option<String>) {
    let mut presets = AgentPreset::defaults();
    let mut default_agent = None;
    let Some(content) = content else {
        return (presets, default_agent);
    };
    if content.trim().is_empty() {
        return (presets, default_agent);
    }
    match toml::from_str::<AgentsFile>(content) {
        Ok(config) => {
            if let Some(shell) = config.default_shell {
                set_preset(&mut presets, "Default Shell", shell);
            }
            if let Some(custom) = config.custom {
                set_preset(&mut presets, "Custom Command", custom);
            }
            for entry in config.agents {
                if entry.name.trim().is_empty() {
                    continue;
                }
                set_preset(&mut presets, &entry.name, entry.command);
            }
            default_agent = config.default_agent;
        }
        Err(error) => warnings.push(format!("agents.toml: {error}")),
    }
    (presets, default_agent)
}

fn set_preset(presets: &mut Vec<AgentPreset>, name: &str, command: String) {
    if let Some(preset) = presets
        .iter_mut()
        .find(|preset| preset.name.eq_ignore_ascii_case(name))
    {
        preset.command = command;
    } else {
        presets.push(AgentPreset::new(name, command));
    }
}

fn read_notes(root: &PathBuf, rels: &[String]) -> Result<Vec<NotePayload>, String> {
    let vault = Vault::open(root).map_err(|error| error.to_string())?;
    let mut notes = Vec::new();
    for rel in rels {
        match vault.read_text(rel) {
            Ok(content) => notes.push(NotePayload {
                rel_path: rel.clone(),
                content,
            }),
            Err(error) => notes.push(NotePayload {
                rel_path: rel.clone(),
                content: format!("> Не удалось прочитать заметку: {error}"),
            }),
        }
    }
    Ok(notes)
}

fn save_canvas(
    root: &PathBuf,
    doc: &CanvasFile,
    registry: &WriteSuppressionRegistry,
) -> Result<usize, String> {
    let vault = Vault::open(root).map_err(|error| error.to_string())?;
    let receipt = vault
        .write_canvas(doc, registry)
        .map_err(|error| error.to_string())?;
    Ok(receipt.bytes)
}

fn write_note(
    root: &PathBuf,
    rel: &str,
    text: &str,
    registry: &WriteSuppressionRegistry,
) -> Result<usize, String> {
    let vault = Vault::open(root).map_err(|error| error.to_string())?;
    let receipt = vault
        .write_text_atomic(rel, text, registry)
        .map_err(|error| error.to_string())?;
    Ok(receipt.bytes)
}

fn write_scratchpad(
    root: &PathBuf,
    text: &str,
    registry: &WriteSuppressionRegistry,
) -> Result<usize, String> {
    let vault = Vault::open(root).map_err(|error| error.to_string())?;
    let receipt = vault
        .write_text_atomic(".lms/scratchpad.md", text, registry)
        .map_err(|error| error.to_string())?;
    Ok(receipt.bytes)
}

fn cached_index(
    root: &Path,
    index_cache: &Mutex<Option<CachedIndex>>,
) -> Result<Arc<VaultIndex>, String> {
    {
        let guard = index_cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(cached) = guard.as_ref() {
            if cached.root.as_path() == root {
                return Ok(Arc::clone(&cached.index));
            }
        }
    }
    let index =
        Arc::new(VaultIndex::load_or_build(root).map_err(|error| format!("index: {error}"))?);
    store_index(index_cache, root, Arc::clone(&index));
    Ok(index)
}

fn store_index(index_cache: &Mutex<Option<CachedIndex>>, root: &Path, index: Arc<VaultIndex>) {
    let mut guard = index_cache
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    *guard = Some(CachedIndex {
        root: root.to_path_buf(),
        index,
    });
}

fn search_index(
    root: &Path,
    query: &str,
    limit: usize,
    index_cache: &Mutex<Option<CachedIndex>>,
) -> Result<(Vec<lms_vault::SearchHit>, String), String> {
    let index = cached_index(root, index_cache)?;
    let hits = index.search(query, limit.min(SEARCH_LIMIT.max(1)));
    Ok((hits, query.to_owned()))
}

fn refresh_index(
    root: &Path,
    index_cache: &Mutex<Option<CachedIndex>>,
    _ticket: u64,
) -> Result<(Vec<lms_vault::IndexEntry>, Vec<String>), String> {
    let (index, warnings) = VaultIndex::build(root).map_err(|error| format!("index: {error}"))?;
    let index = Arc::new(index);
    let _ = index.save(root);
    store_index(index_cache, root, Arc::clone(&index));
    Ok((index.entries().to_vec(), warnings))
}

/// Clamp used by the UI when it needs a short save delay.
pub const SAVE_DEBOUNCE: Duration = Duration::from_millis(800);
pub const SCRATCH_DEBOUNCE: Duration = Duration::from_millis(1200);

#[cfg(test)]
mod tests {
    use super::*;
    use lms_types::{CanvasNode, NodeId};
    use std::time::{Duration, Instant};

    fn wait_for(
        bridge: &CoreBridge,
        timeout: Duration,
        mut predicate: impl FnMut(&CoreEvent) -> bool,
    ) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            for event in bridge.drain() {
                if predicate(&event) {
                    return true;
                }
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        false
    }

    #[test]
    fn snapshot_inbox_keeps_only_the_newest_frame_per_card() {
        let inbox = SnapshotInbox::new();
        let a = NodeId::new("a").expect("id");
        let b = NodeId::new("b").expect("id");
        assert!(inbox.push(a.clone(), TerminalSnapshot::empty(4, 2)));
        assert!(!inbox.push(a.clone(), TerminalSnapshot::empty(5, 3)));
        assert!(
            !inbox.push(b.clone(), TerminalSnapshot::empty(6, 4)),
            "wake is already pending"
        );

        let frames = inbox.take();
        assert_eq!(frames.len(), 2, "one frame per card");
        let frame_a = frames
            .iter()
            .find(|(id, _)| id == &a)
            .map(|(_, snapshot)| snapshot)
            .expect("frame a");
        assert_eq!((frame_a.cols, frame_a.rows), (5, 3), "newest frame wins");
        assert!(inbox.take().is_empty(), "queue is drained");
    }

    #[test]
    fn snapshot_wake_is_emitted_once_until_drained() {
        let inbox = SnapshotInbox::new();
        let id = NodeId::new("wake").expect("id");
        assert!(inbox.push(id.clone(), TerminalSnapshot::empty(2, 2)));
        assert!(!inbox.push(id.clone(), TerminalSnapshot::empty(2, 2)));
        let _ = inbox.take();
        assert!(inbox.push(id, TerminalSnapshot::empty(2, 2)), "wake again");
        // A failed wake send must be recoverable.
        inbox.clear_wake();
        assert!(inbox.push(
            NodeId::new("wake2").expect("id"),
            TerminalSnapshot::empty(2, 2)
        ));
    }

    #[test]
    fn terminal_exit_keeps_the_final_frame() {
        let ctx = egui::Context::default();
        let bridge = CoreBridge::new(ctx);
        let id = NodeId::new("term-final").expect("id");
        let command = std::env::var("ComSpec").unwrap_or_else(|_| "cmd.exe".to_owned());
        bridge.send(CoreRequest::SpawnTerminal {
            id: id.clone(),
            spec: TerminalSpec::command(
                command,
                vec!["/C".to_owned(), "echo lms-final-frame".to_owned()],
                60,
                12,
            ),
        });

        let deadline = Instant::now() + Duration::from_secs(15);
        let mut exited = false;
        let mut last_frame = String::new();
        while Instant::now() < deadline && !exited {
            for (frame_id, snapshot) in bridge.take_terminal_snapshots() {
                if frame_id == id {
                    last_frame = snapshot.plain_text();
                }
            }
            for event in bridge.drain() {
                if let CoreEvent::TerminalExited {
                    id: event_id, code, ..
                } = event
                {
                    if event_id == id {
                        exited = true;
                        assert_eq!(code, Some(0), "echo must succeed");
                    }
                }
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        assert!(exited, "terminal did not report exit");

        // A frame pushed after the last drain must still be available when the
        // exit is processed, otherwise the screen would keep stale output.
        if let Some(snapshot) = bridge.take_terminal_snapshot(&id) {
            last_frame = snapshot.plain_text();
        }
        assert!(
            last_frame.contains("lms-final-frame"),
            "final frame lost: {last_frame:?}"
        );
    }

    #[test]
    fn theme_switch_keeps_terminal_content() {
        let ctx = egui::Context::default();
        let bridge = CoreBridge::new(ctx);
        let id = NodeId::new("term-theme").expect("id");
        bridge.send(CoreRequest::SpawnTerminal {
            id: id.clone(),
            spec: TerminalSpec::shell(120, 20),
        });

        let deadline = Instant::now() + Duration::from_secs(15);
        let mut prompt = false;
        while Instant::now() < deadline && !prompt {
            for (frame_id, snapshot) in bridge.take_terminal_snapshots() {
                if frame_id == id && snapshot.cursor.is_some() {
                    prompt = true;
                }
            }
            let _ = bridge.drain();
            std::thread::sleep(Duration::from_millis(25));
        }
        assert!(prompt, "shell never produced a prompt");

        bridge.send(CoreRequest::TerminalInput {
            id: id.clone(),
            bytes: b"echo keeper\r\n".to_vec(),
        });
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut seen = false;
        while Instant::now() < deadline && !seen {
            for (frame_id, snapshot) in bridge.take_terminal_snapshots() {
                if frame_id == id && snapshot.plain_text().contains("keeper") {
                    seen = true;
                }
            }
            let _ = bridge.drain();
            std::thread::sleep(Duration::from_millis(25));
        }
        assert!(seen, "terminal never printed the marker");

        let foreground = lms_pty::RgbColor::new(20, 20, 20);
        bridge.send(CoreRequest::SetTerminalTheme {
            palette: lms_pty::TerminalPalette::light(
                foreground,
                lms_pty::RgbColor::new(245, 233, 226),
                lms_pty::RgbColor::new(180, 40, 60),
            ),
        });

        let deadline = Instant::now() + Duration::from_secs(10);
        let mut refreshed = None;
        while Instant::now() < deadline && refreshed.is_none() {
            for (frame_id, snapshot) in bridge.take_terminal_snapshots() {
                if frame_id == id
                    && snapshot.plain_text().contains("keeper")
                    && snapshot
                        .cells
                        .iter()
                        .any(|cell| cell.ch != ' ' && cell.fg == foreground)
                {
                    refreshed = Some(snapshot);
                }
            }
            let _ = bridge.drain();
            std::thread::sleep(Duration::from_millis(25));
        }
        let snapshot = refreshed.expect("theme switch must push a refreshed frame");
        assert!(
            snapshot
                .cells
                .iter()
                .any(|cell| cell.ch != ' ' && cell.fg == foreground),
            "cells were not re-resolved with the new palette"
        );
    }

    #[test]
    fn agents_toml_overrides_and_extends_presets() {
        let config = r#"
default_shell = "pwsh"
default_agent = "Aider"
custom = "my-agent --danger"

[[agents]]
name = "Claude Code"
command = "claude --dangerously-skip-permissions"

[[agents]]
name = "Local"
command = "local-agent"
"#;
        let mut warnings = Vec::new();
        let (presets, default_agent) = agent_presets_from_toml(Some(config), &mut warnings);
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(default_agent.as_deref(), Some("Aider"));
        assert_eq!(
            presets
                .iter()
                .find(|preset| preset.name == "Default Shell")
                .map(|preset| preset.command.as_str()),
            Some("pwsh")
        );
        assert_eq!(
            presets
                .iter()
                .find(|preset| preset.name == "Claude Code")
                .map(|preset| preset.command.as_str()),
            Some("claude --dangerously-skip-permissions")
        );
        assert_eq!(
            presets
                .iter()
                .find(|preset| preset.name == "Custom Command")
                .map(|preset| preset.command.as_str()),
            Some("my-agent --danger")
        );
        assert!(presets.iter().any(|preset| preset.name == "Local"));
    }

    #[test]
    fn invalid_agents_toml_falls_back_to_defaults_with_warning() {
        let mut warnings = Vec::new();
        let (presets, default_agent) =
            agent_presets_from_toml(Some("[[agents]\nname = "), &mut warnings);
        assert_eq!(presets.len(), 5);
        assert!(default_agent.is_none());
        assert_eq!(warnings.len(), 1);
    }

    #[test]
    fn bridge_runs_terminal_and_headless_runner() {
        let ctx = egui::Context::default();
        let bridge = CoreBridge::new(ctx);
        let terminal_id = NodeId::new("term").expect("id");
        let command = std::env::var("ComSpec").unwrap_or_else(|_| "cmd.exe".to_owned());
        bridge.send(CoreRequest::SpawnTerminal {
            id: terminal_id.clone(),
            spec: TerminalSpec::command(command, Vec::new(), 60, 12),
        });

        let deadline = Instant::now() + Duration::from_secs(12);
        let mut spawned = false;
        let mut spawned_at: Option<Instant> = None;
        let mut last_input: Option<Instant> = None;
        let mut saw_output = false;
        let mut terminal_error: Option<String> = None;
        while Instant::now() < deadline && !saw_output && terminal_error.is_none() {
            for (id, snapshot) in bridge.take_terminal_snapshots() {
                if id == terminal_id && snapshot.plain_text().contains("lms-terminal") {
                    saw_output = true;
                }
            }
            for event in bridge.drain() {
                match event {
                    CoreEvent::TerminalSpawned { id, .. } if id == terminal_id => {
                        spawned = true;
                        spawned_at = Some(Instant::now());
                    }
                    CoreEvent::TerminalError { message, .. } => {
                        terminal_error = Some(message);
                    }
                    _ => {}
                }
            }
            // Retry the input: the PTY may not be ready the instant it spawns,
            // especially when the whole test suite runs in parallel.
            if spawned && !saw_output {
                let ready = spawned_at.is_some_and(|at| at.elapsed() >= Duration::from_millis(300));
                let due = last_input.is_none_or(|at| at.elapsed() >= Duration::from_millis(600));
                if ready && due {
                    bridge.send(CoreRequest::TerminalInput {
                        id: terminal_id.clone(),
                        bytes: b"echo lms-terminal\r\n".to_vec(),
                    });
                    last_input = Some(Instant::now());
                    terminal_error = None;
                }
            }
            std::thread::sleep(Duration::from_millis(40));
        }
        assert!(
            terminal_error.is_none(),
            "terminal error: {:?}",
            terminal_error
        );
        assert!(spawned, "terminal was not spawned");
        assert!(saw_output, "terminal did not echo marker");
        bridge.send(CoreRequest::TerminalClose { id: terminal_id });

        let runner_id = NodeId::new("runner").expect("id");
        let spec = RunnerSpec::shell("echo lms-runner").cwd(std::env::temp_dir());
        bridge.send(CoreRequest::RunHeadless {
            id: runner_id.clone(),
            spec,
        });
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut finished = None;
        let mut output = String::new();
        while Instant::now() < deadline && finished.is_none() {
            for event in bridge.drain() {
                match event {
                    CoreEvent::RunnerStdout { id, line } if id == runner_id => {
                        output.push_str(&line);
                        output.push('\n');
                    }
                    CoreEvent::RunnerFinished { id, success, code } if id == runner_id => {
                        finished = Some((success, code));
                    }
                    CoreEvent::RunnerError { id, message } if id == runner_id => {
                        panic!("runner error: {message}");
                    }
                    _ => {}
                }
            }
            std::thread::sleep(Duration::from_millis(40));
        }
        let (success, _code) = finished.expect("runner finished");
        assert!(success, "runner failed");
        assert!(output.contains("lms-runner"), "runner output: {output}");
    }

    #[test]
    fn bridge_loads_workspace_and_persists_canvas() {
        let dir = tempfile::tempdir().expect("tempdir");
        let vault = Vault::open(dir.path()).expect("vault");
        let registry = WriteSuppressionRegistry::new();
        vault
            .write_text_atomic("План_MVP.md", "# План MVP\n\n#проект", &registry)
            .expect("write note");
        vault
            .write_text_atomic("sub/Дизайн.md", "# Дизайн\n\nТёмная тема", &registry)
            .expect("write note");
        vault
            .write_text_atomic(
                ".low-multi-space/agents.toml",
                "default_agent = \"Aider\"\ncustom = \"my-agent\"\n",
                &registry,
            )
            .expect("write agents");

        let ctx = egui::Context::default();
        let bridge = CoreBridge::new(ctx);
        bridge.send(CoreRequest::LoadWorkspace {
            root: dir.path().to_path_buf(),
        });
        let mut loaded = None;
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline && loaded.is_none() {
            for event in bridge.drain() {
                if let CoreEvent::WorkspaceLoaded {
                    notes,
                    canvas,
                    agents,
                    default_agent,
                    ..
                } = event
                {
                    loaded = Some((notes, canvas, agents, default_agent));
                    break;
                }
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        let (notes, canvas, agents, default_agent) = loaded.expect("workspace loaded");
        assert_eq!(notes.len(), 2);
        assert!(canvas.is_none());
        assert_eq!(default_agent.as_deref(), Some("Aider"));
        assert_eq!(
            agents
                .iter()
                .find(|preset| preset.name == "Custom Command")
                .map(|preset| preset.command.as_str()),
            Some("my-agent")
        );

        let mut doc = CanvasFile::default();
        doc.nodes.push(CanvasNode::new_text(
            NodeId::new("n1").expect("id"),
            0.0,
            0.0,
            320.0,
            240.0,
            "кириллица",
        ));
        bridge.send(CoreRequest::SaveCanvas {
            root: dir.path().to_path_buf(),
            doc,
            revision: 7,
        });
        assert!(wait_for(&bridge, Duration::from_secs(5), |event| {
            matches!(event, CoreEvent::CanvasSaved { revision: 7, .. })
        }));
        assert!(dir.path().join("workspace.canvas").exists());

        bridge.send(CoreRequest::RefreshIndex {
            root: dir.path().to_path_buf(),
            ticket: 3,
        });
        assert!(wait_for(&bridge, Duration::from_secs(5), |event| {
            matches!(event, CoreEvent::IndexRefreshed { ticket: 3, entries, .. } if entries.len() == 2)
        }));
        assert!(
            dir.path()
                .join(".low-multi-space")
                .join("index.json")
                .exists()
        );
    }

    #[test]
    fn terminal_bridge_orders_input_resizes_and_scrolls() {
        let ctx = egui::Context::default();
        let bridge = CoreBridge::new(ctx);
        let id = NodeId::new("term-bridge").expect("id");
        let command = std::env::var("ComSpec").unwrap_or_else(|_| "cmd.exe".to_owned());
        bridge.send(CoreRequest::SpawnTerminal {
            id: id.clone(),
            spec: TerminalSpec::command(command, vec!["/Q".to_owned()], 80, 24),
        });

        let wait_for =
            |bridge: &CoreBridge, predicate: &mut dyn FnMut(&TerminalSnapshot) -> bool| {
                let deadline = Instant::now() + Duration::from_secs(10);
                while Instant::now() < deadline {
                    for (frame_id, snapshot) in bridge.take_terminal_snapshots() {
                        if frame_id == id && predicate(&snapshot) {
                            return true;
                        }
                    }
                    let _ = bridge.drain();
                    std::thread::sleep(Duration::from_millis(20));
                }
                false
            };
        assert!(
            wait_for(&bridge, &mut |snapshot| snapshot.cursor.is_some()),
            "shell never produced a prompt"
        );

        let alphabet = "abcdefghijklmnopqrstuvwxyz";
        for ch in alphabet.chars() {
            bridge.send(CoreRequest::TerminalInput {
                id: id.clone(),
                bytes: ch.to_string().into_bytes(),
            });
        }
        assert!(
            wait_for(&bridge, &mut |snapshot| {
                snapshot.plain_text().contains(alphabet)
            }),
            "26 separate writes must echo in order"
        );

        bridge.send(CoreRequest::TerminalResize {
            id: id.clone(),
            cols: 100,
            rows: 30,
        });
        assert!(
            wait_for(&bridge, &mut |snapshot| {
                snapshot.cols == 100 && snapshot.rows == 30
            }),
            "resize must be reflected in a snapshot"
        );

        let lines: String = (0..60).map(|line| format!("echo L{line}\r\n")).collect();
        bridge.send(CoreRequest::TerminalInput {
            id: id.clone(),
            bytes: lines.into_bytes(),
        });
        assert!(
            wait_for(&bridge, &mut |snapshot| {
                snapshot.plain_text().contains("L59")
            }),
            "the shell never printed the scrollback marker"
        );

        bridge.send(CoreRequest::TerminalScroll {
            id: id.clone(),
            delta: 5,
        });
        assert!(
            wait_for(&bridge, &mut |snapshot| snapshot.display_offset > 0),
            "scroll must produce a snapshot without new output"
        );
    }
}
