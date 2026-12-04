//! Recursive vault watcher with debouncing and internal-write suppression.
//!
//! `notify-debouncer-full` emits batches after a quiet period. For every
//! relevant file we hash the new content and ask
//! [`WriteSuppressionRegistry`] whether this process wrote it; internal writes
//! never trigger a reindex (loop guard).

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use crossbeam_channel::{Receiver, unbounded};
use notify_debouncer_full::{
    DebounceEventResult, Debouncer, RecommendedCache, new_debouncer,
    notify::{RecommendedWatcher, RecursiveMode},
};

use crate::{Result, VaultError, WriteSuppressionRegistry};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WatcherSignal {
    /// One or more files changed outside this process.
    External { rel_paths: Vec<String> },
    /// Only writes from this process were observed.
    Internal { count: usize },
    Error(String),
}

/// Keeps the debouncer thread alive while the app runs.
pub struct VaultWatcher {
    _debouncer: Debouncer<RecommendedWatcher, RecommendedCache>,
    events: Receiver<WatcherSignal>,
    root: PathBuf,
}

impl VaultWatcher {
    pub fn start(
        root: impl AsRef<Path>,
        registry: Arc<WriteSuppressionRegistry>,
    ) -> Result<Self> {
        let root = root
            .as_ref()
            .canonicalize()
            .map_err(|source| VaultError::Io {
                path: root.as_ref().to_path_buf(),
                source,
            })?;
        let (tx, events) = unbounded::<WatcherSignal>();
        let handler_root = root.clone();
        let mut debouncer = new_debouncer(
            Duration::from_millis(350),
            None,
            move |result: DebounceEventResult| match result {
                Ok(batches) => {
                    let mut external: Vec<String> = Vec::new();
                    let mut internal = 0usize;
                    for batch in batches {
                        for path in &batch.paths {
                            match classify_path(&handler_root, path, &registry) {
                                PathClass::Ignore => {}
                                PathClass::Internal => internal += 1,
                                PathClass::External(rel) => {
                                    if !external.contains(&rel) {
                                        external.push(rel);
                                    }
                                }
                            }
                        }
                    }
                    let signal = if !external.is_empty() {
                        Some(WatcherSignal::External {
                            rel_paths: external,
                        })
                    } else if internal > 0 {
                        Some(WatcherSignal::Internal { count: internal })
                    } else {
                        None
                    };
                    if let Some(signal) = signal {
                        let _ = tx.send(signal);
                    }
                }
                Err(errors) => {
                    let message = errors
                        .iter()
                        .map(ToString::to_string)
                        .collect::<Vec<_>>()
                        .join("; ");
                    let _ = tx.send(WatcherSignal::Error(message));
                }
            },
        )
        .map_err(|error| VaultError::Watcher(error.to_string()))?;

        debouncer
            .watch(&root, RecursiveMode::Recursive)
            .map_err(|error| VaultError::Watcher(error.to_string()))?;

        Ok(Self {
            _debouncer: debouncer,
            events,
            root,
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Non-blocking drain of pending watcher signals.
    pub fn try_recv(&self) -> Vec<WatcherSignal> {
        self.events.try_iter().collect()
    }
}

enum PathClass {
    Ignore,
    Internal,
    External(String),
}

fn classify_path(
    root: &Path,
    path: &Path,
    registry: &WriteSuppressionRegistry,
) -> PathClass {
    let rel = path
        .strip_prefix(root)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/");
    if rel.starts_with(".low-multi-space/")
        || rel.starts_with(".lms/")
        || rel.starts_with(".git/")
        || rel.starts_with(".obsidian/")
    {
        return PathClass::Ignore;
    }
    let relevant = path
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("md") || ext.eq_ignore_ascii_case("canvas"));
    if !relevant {
        return PathClass::Ignore;
    }
    match std::fs::read(path) {
        Ok(bytes) if registry.contains_content(&bytes) => PathClass::Internal,
        _ => PathClass::External(rel),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_internal_and_external_content() {
        let dir = tempfile::tempdir().expect("tempdir");
        let registry = WriteSuppressionRegistry::new();
        let internal_path = dir.path().join("internal.md");
        std::fs::write(&internal_path, "# internal").expect("write");
        registry.register(b"# internal");
        assert!(matches!(
            classify_path(dir.path(), &internal_path, &registry),
            PathClass::Internal
        ));

        let external_path = dir.path().join("external.md");
        std::fs::write(&external_path, "# external").expect("write");
        assert!(matches!(
            classify_path(dir.path(), &external_path, &registry),
            PathClass::External(rel) if rel == "external.md"
        ));
    }

    #[test]
    fn ignores_tool_directories_and_other_extensions() {
        let dir = tempfile::tempdir().expect("tempdir");
        let registry = WriteSuppressionRegistry::new();
        let hidden = dir.path().join(".lms").join("scratchpad.md");
        std::fs::create_dir_all(hidden.parent().expect("parent")).expect("mkdir");
        std::fs::write(&hidden, "x").expect("write");
        assert!(matches!(
            classify_path(dir.path(), &hidden, &registry),
            PathClass::Ignore
        ));
        let txt = dir.path().join("note.txt");
        std::fs::write(&txt, "x").expect("write");
        assert!(matches!(
            classify_path(dir.path(), &txt, &registry),
            PathClass::Ignore
        ));
    }

    #[test]
    fn watcher_reports_external_writes_and_ignores_internal_ones() {
        use std::time::Instant;

        let dir = tempfile::tempdir().expect("tempdir");
        let registry = Arc::new(WriteSuppressionRegistry::new());
        let watcher =
            VaultWatcher::start(dir.path(), Arc::clone(&registry)).expect("watcher");
        std::thread::sleep(Duration::from_millis(200));

        std::fs::write(dir.path().join("external.md"), "# external").expect("write");
        let deadline = Instant::now() + Duration::from_secs(6);
        let mut saw_external = false;
        while Instant::now() < deadline {
            for signal in watcher.try_recv() {
                if matches!(signal, WatcherSignal::External { .. }) {
                    saw_external = true;
                }
            }
            if saw_external {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(saw_external, "external write was not reported");

        registry.register(b"# internal");
        std::fs::write(dir.path().join("internal.md"), "# internal").expect("write");
        let until = Instant::now() + Duration::from_millis(1000);
        let mut internal_reported_external = false;
        while Instant::now() < until {
            for signal in watcher.try_recv() {
                if matches!(signal, WatcherSignal::External { .. }) {
                    internal_reported_external = true;
                }
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(
            !internal_reported_external,
            "internal write leaked through the loop guard"
        );
    }
}
