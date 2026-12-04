//! Non-blocking bridge between the egui render thread and the Tokio core.
//!
//! UI -> core uses an unbounded `crossbeam-channel` (non-blocking `send`).
//! A dedicated dispatcher thread receives requests and spawns Tokio tasks;
//! core -> UI events travel back over a second crossbeam channel and every
//! completion calls `ctx.request_repaint()`. No file I/O ever runs inside
//! `App::ui`.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use crossbeam_channel::{Receiver, Sender, unbounded};
use egui::Context;
use lms_types::CanvasFile;
use lms_vault::{Vault, VaultIndex, WriteSuppressionRegistry};
use tokio::runtime::{Handle, Runtime};
use tokio::task::JoinError;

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
}

impl CoreBridge {
    /// Spawn the core runtime. On failure the bridge stays alive in offline
    /// mode so the UI can report the problem instead of panicking.
    pub fn new(repaint: Context) -> Self {
        let registry = Arc::new(WriteSuppressionRegistry::new());
        let index_cache: Arc<Mutex<Option<CachedIndex>>> = Arc::new(Mutex::new(None));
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
                let (event_tx, event_rx) = unbounded::<CoreEvent>();
                drop(event_tx);
                return Self {
                    requests: None,
                    events: event_rx,
                    registry,
                    dispatcher: None,
                    runtime: None,
                    startup_error: Some(format!("Tokio runtime: {error}")),
                };
            }
        };

        let (request_tx, request_rx) = unbounded::<CoreRequest>();
        let (event_tx, event_rx) = unbounded::<CoreEvent>();
        let handle = runtime.handle().clone();
        let thread_registry = Arc::clone(&registry);
        let thread_cache = Arc::clone(&index_cache);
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
) {
    handle.spawn(async move {
        let context = request_label(&request);
        let result = tokio::task::spawn_blocking(move || {
            execute(request, &registry, &index_cache)
        })
        .await;
        let event = match result {
            Ok(event) => event,
            Err(error) => CoreEvent::Failed {
                context,
                message: join_error_message(error),
            },
        };
        if events.send(event).is_ok() {
            repaint.request_repaint();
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
        CoreRequest::Search { .. } => "search".to_owned(),
        CoreRequest::RefreshIndex { .. } => "refresh index".to_owned(),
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
        CoreRequest::WriteNote { root, rel, text } => match write_note(&root, &rel, &text, registry)
        {
            Ok(bytes) => CoreEvent::NoteSaved { rel, bytes },
            Err(message) => CoreEvent::Failed {
                context: format!("write note {rel}"),
                message,
            },
        },
        CoreRequest::WriteScratchpad { root, text } => match write_scratchpad(&root, &text, registry)
        {
            Ok(bytes) => CoreEvent::ScratchpadSaved { bytes },
            Err(message) => CoreEvent::Failed {
                context: "write scratchpad".to_owned(),
                message,
            },
        },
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
    // Keep the registry alive for the watcher that will be attached in Phase 2.
    let _ = registry;
    Ok(CoreEvent::WorkspaceLoaded {
        root: root.clone(),
        canvas,
        notes,
        scratchpad,
        warnings,
    })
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
    let index = Arc::new(
        VaultIndex::load_or_build(root).map_err(|error| format!("index: {error}"))?,
    );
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
    let (index, warnings) =
        VaultIndex::build(root).map_err(|error| format!("index: {error}"))?;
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

        let ctx = egui::Context::default();
        let bridge = CoreBridge::new(ctx);
        bridge.send(CoreRequest::LoadWorkspace {
            root: dir.path().to_path_buf(),
        });
        let mut loaded = None;
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline && loaded.is_none() {
            for event in bridge.drain() {
                if let CoreEvent::WorkspaceLoaded { notes, canvas, .. } = event {
                    loaded = Some((notes, canvas));
                    break;
                }
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        let (notes, canvas) = loaded.expect("workspace loaded");
        assert_eq!(notes.len(), 2);
        assert!(canvas.is_none());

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
        assert!(dir.path().join(".low-multi-space").join("index.json").exists());
    }
}
