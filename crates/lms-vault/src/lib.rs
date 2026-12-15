//! Obsidian-compatible vault access layer.
//!
//! All functions here are blocking and are meant to be called from
//! `tokio::task::spawn_blocking` on the core runtime, never from the render
//! thread. Atomic writes register the content hash in
//! [`WriteSuppressionRegistry`] *before* the rename, so the future file
//! watcher can tag the event as `Origin::Internal` and avoid feedback loops.

mod index;
mod markdown;
mod suppression;
mod watcher;

use std::fs;
use std::io::Write as _;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use lms_types::CanvasFile;
use thiserror::Error;

pub use index::{IndexEntry, SearchHit, VaultIndex, tokenize};
pub use markdown::NoteMeta;
pub use suppression::{ContentHash, WriteSuppressionRegistry, content_hash, hash_to_bytes};
pub use watcher::{VaultWatcher, WatcherSignal};

/// Maximum size of a single markdown note read into memory (4 MiB).
pub const MAX_NOTE_BYTES: u64 = 4 * 1024 * 1024;
/// Maximum number of markdown files returned by [`Vault::list_markdown`].
pub const MAX_NOTES: usize = 5000;
const CANVAS_FILE_NAME: &str = "workspace.canvas";
const SCRATCHPAD_REL: &str = ".lms/scratchpad.md";
const SKIP_DIRS: &[&str] = &[
    ".git",
    ".obsidian",
    ".lms",
    ".trash",
    "node_modules",
    "target",
];

#[derive(Debug, Error)]
pub enum VaultError {
    #[error("vault i/o error at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("invalid vault-relative path: {0}")]
    InvalidPath(String),
    #[error("note not found: {0}")]
    NotFound(String),
    #[error("note is too large: {path} ({bytes} bytes, limit {limit})")]
    TooLarge {
        path: PathBuf,
        bytes: u64,
        limit: u64,
    },
    #[error("failed to parse canvas {path}: {source}")]
    CanvasParse {
        path: PathBuf,
        #[source]
        source: serde_json::Error,
    },
    #[error("file watcher error: {0}")]
    Watcher(String),
}

pub type Result<T> = std::result::Result<T, VaultError>;

/// A markdown file discovered in the vault.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NoteEntry {
    /// Vault-relative path using `/` separators.
    pub rel_path: String,
    /// Display title (file stem).
    pub title: String,
}

/// Result of an atomic write.
#[derive(Debug, Clone)]
pub struct WriteReceipt {
    pub path: PathBuf,
    pub bytes: usize,
    pub hash: ContentHash,
}

/// A rooted markdown vault.
#[derive(Debug, Clone)]
pub struct Vault {
    root: PathBuf,
}

impl Vault {
    /// Open (and create if missing) a vault directory.
    pub fn open(root: impl AsRef<Path>) -> Result<Self> {
        let root = root.as_ref();
        fs::create_dir_all(root).map_err(|source| VaultError::Io {
            path: root.to_path_buf(),
            source,
        })?;
        let canonical = root.canonicalize().map_err(|source| VaultError::Io {
            path: root.to_path_buf(),
            source,
        })?;
        Ok(Self { root: canonical })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn canvas_path(&self) -> PathBuf {
        self.root.join(CANVAS_FILE_NAME)
    }

    pub fn scratchpad_path(&self) -> PathBuf {
        self.root.join(SCRATCHPAD_REL)
    }

    /// Recursively list markdown notes, skipping tool/hidden directories.
    pub fn list_markdown(&self) -> Result<Vec<NoteEntry>> {
        let mut notes = Vec::new();
        collect_markdown(&self.root, &self.root, 0, &mut notes)?;
        notes.sort_by(|a, b| a.rel_path.to_lowercase().cmp(&b.rel_path.to_lowercase()));
        notes.truncate(MAX_NOTES);
        Ok(notes)
    }

    /// Read a note as UTF-8 text.
    pub fn read_text(&self, rel: &str) -> Result<String> {
        let path = self.resolve(rel)?;
        let metadata = fs::metadata(&path).map_err(|source| VaultError::Io {
            path: path.clone(),
            source,
        })?;
        if metadata.len() > MAX_NOTE_BYTES {
            return Err(VaultError::TooLarge {
                path,
                bytes: metadata.len(),
                limit: MAX_NOTE_BYTES,
            });
        }
        fs::read_to_string(&path).map_err(|source| VaultError::Io { path, source })
    }

    /// Atomically write bytes to a vault-relative path.
    pub fn write_atomic(
        &self,
        rel: &str,
        bytes: &[u8],
        registry: &WriteSuppressionRegistry,
    ) -> Result<WriteReceipt> {
        let dest = self.resolve(rel)?;
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent).map_err(|source| VaultError::Io {
                path: parent.to_path_buf(),
                source,
            })?;
        }

        let tmp = temp_path(&dest);
        let write_result = (|| -> std::io::Result<()> {
            let mut file = fs::File::create(&tmp)?;
            file.write_all(bytes)?;
            file.flush()?;
            file.sync_all()?;
            Ok(())
        })();
        if let Err(source) = write_result {
            let _ = fs::remove_file(&tmp);
            return Err(VaultError::Io { path: tmp, source });
        }

        // Register *before* the rename so the watcher never observes an
        // unregistered internal write.
        let hash = registry.register(bytes);

        if let Err(source) = fs::rename(&tmp, &dest) {
            // Windows can fail to replace when another process holds the file.
            let fallback = fs::remove_file(&dest).and_then(|()| fs::rename(&tmp, &dest));
            if let Err(source2) = fallback {
                let _ = fs::remove_file(&tmp);
                return Err(VaultError::Io {
                    path: dest,
                    source: if source2.kind() == std::io::ErrorKind::NotFound {
                        source
                    } else {
                        source2
                    },
                });
            }
        }

        Ok(WriteReceipt {
            path: dest,
            bytes: bytes.len(),
            hash,
        })
    }

    /// Write a text note.
    pub fn write_text_atomic(
        &self,
        rel: &str,
        text: &str,
        registry: &WriteSuppressionRegistry,
    ) -> Result<WriteReceipt> {
        self.write_atomic(rel, text.as_bytes(), registry)
    }

    /// Load the workspace canvas, if present.
    pub fn read_canvas(&self) -> Result<Option<CanvasFile>> {
        let path = self.canvas_path();
        if !path.exists() {
            return Ok(None);
        }
        let bytes = fs::read(&path).map_err(|source| VaultError::Io {
            path: path.clone(),
            source,
        })?;
        let mut doc: CanvasFile =
            serde_json::from_slice(&bytes).map_err(|source| VaultError::CanvasParse {
                path: path.clone(),
                source,
            })?;
        // Unknown/denormalized values must not poison the editor.
        for node in &mut doc.nodes {
            node.sanitize();
        }
        Ok(Some(doc))
    }

    /// Persist the workspace canvas as pretty JSON (Obsidian-compatible).
    pub fn write_canvas(
        &self,
        doc: &CanvasFile,
        registry: &WriteSuppressionRegistry,
    ) -> Result<WriteReceipt> {
        let path = self.canvas_path();
        let json = serde_json::to_vec_pretty(doc).map_err(|source| VaultError::CanvasParse {
            path: path.clone(),
            source,
        })?;
        self.write_atomic(CANVAS_FILE_NAME, &json, registry)
    }

    /// Resolve a vault-relative path, rejecting traversal and absolutes.
    pub fn resolve(&self, rel: &str) -> Result<PathBuf> {
        Ok(self.root.join(safe_relative_path(rel)?))
    }
}

/// Validate and normalize a vault-relative path.
pub fn safe_relative_path(rel: &str) -> Result<PathBuf> {
    let normalized = rel.replace('\\', "/");
    let raw = Path::new(&normalized);
    if normalized.trim().is_empty() {
        return Err(VaultError::InvalidPath(rel.to_owned()));
    }
    if raw.is_absolute() {
        return Err(VaultError::InvalidPath(rel.to_owned()));
    }
    let mut out = PathBuf::new();
    for component in raw.components() {
        match component {
            Component::Normal(part) => out.push(part),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(VaultError::InvalidPath(rel.to_owned()));
            }
        }
    }
    if out.as_os_str().is_empty() {
        return Err(VaultError::InvalidPath(rel.to_owned()));
    }
    Ok(out)
}

fn rel_path_string(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/")
}

fn collect_markdown(root: &Path, dir: &Path, depth: usize, out: &mut Vec<NoteEntry>) -> Result<()> {
    if depth > 12 || out.len() >= MAX_NOTES {
        return Ok(());
    }
    let entries = fs::read_dir(dir).map_err(|source| VaultError::Io {
        path: dir.to_path_buf(),
        source,
    })?;
    for entry in entries {
        let entry = entry.map_err(|source| VaultError::Io {
            path: dir.to_path_buf(),
            source,
        })?;
        let path = entry.path();
        let file_type = entry.file_type().map_err(|source| VaultError::Io {
            path: path.clone(),
            source,
        })?;
        if file_type.is_symlink() {
            continue;
        }
        if file_type.is_dir() {
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with('.') || SKIP_DIRS.contains(&name.as_str()) {
                continue;
            }
            collect_markdown(root, &path, depth + 1, out)?;
            continue;
        }
        let is_md = path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("md"));
        if !is_md || out.len() >= MAX_NOTES {
            continue;
        }
        let rel_path = rel_path_string(root, &path);
        let title = path
            .file_stem()
            .map(|stem| stem.to_string_lossy().into_owned())
            .unwrap_or_else(|| rel_path.clone());
        out.push(NoteEntry { rel_path, title });
    }
    Ok(())
}

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

fn temp_path(dest: &Path) -> PathBuf {
    let counter = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);
    let name = dest
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".to_owned());
    dest.with_file_name(format!(
        ".{name}.lms-tmp-{}-{nanos}-{counter}",
        std::process::id()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use lms_types::{CanvasEdge, CanvasNode, NodeId, NodeSide};

    fn temp_vault() -> (tempfile::TempDir, Vault) {
        let dir = tempfile::tempdir().expect("tempdir");
        let vault = Vault::open(dir.path()).expect("open vault");
        (dir, vault)
    }

    #[test]
    fn lists_markdown_and_skips_hidden_and_non_markdown() {
        let (_dir, vault) = temp_vault();
        let registry = WriteSuppressionRegistry::new();
        vault
            .write_text_atomic("План_MVP.md", "# План", &registry)
            .expect("write");
        vault
            .write_text_atomic("sub/Архитектура_ядра.md", "# Ядро", &registry)
            .expect("write");
        vault
            .write_text_atomic(".obsidian/workspace.md", "hidden", &registry)
            .expect("write");
        vault
            .write_text_atomic(".lms/scratchpad.md", "scratch", &registry)
            .expect("write");
        vault
            .write_text_atomic("notes.txt", "not markdown", &registry)
            .expect("write");

        let notes = vault.list_markdown().expect("list");
        let rels: Vec<_> = notes.iter().map(|n| n.rel_path.as_str()).collect();
        assert_eq!(rels, vec!["sub/Архитектура_ядра.md", "План_MVP.md"]);
        assert_eq!(notes[1].title, "План_MVP");
    }

    #[test]
    fn atomic_write_registers_content_hash() {
        let (_dir, vault) = temp_vault();
        let registry = WriteSuppressionRegistry::new();
        let receipt = vault
            .write_text_atomic("note.md", "# привет", &registry)
            .expect("write");
        assert_eq!(receipt.bytes, "# привет".len());
        assert!(receipt.path.exists());
        assert!(registry.consume(receipt.hash));
        assert!(!registry.consume(receipt.hash), "must consume only once");
        let leftovers: Vec<_> = fs::read_dir(vault.root())
            .expect("read dir")
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".lms-tmp-"))
            .collect();
        assert!(leftovers.is_empty(), "temporary files must be gone");
    }

    #[test]
    fn overwrite_is_atomic_and_keeps_content() {
        let (_dir, vault) = temp_vault();
        let registry = WriteSuppressionRegistry::new();
        vault
            .write_text_atomic("note.md", "first", &registry)
            .expect("write");
        vault
            .write_text_atomic("note.md", "second", &registry)
            .expect("overwrite");
        assert_eq!(vault.read_text("note.md").expect("read"), "second");
    }

    #[test]
    fn canvas_round_trip_through_disk() {
        let (_dir, vault) = temp_vault();
        let registry = WriteSuppressionRegistry::new();
        let mut doc = CanvasFile::default();
        doc.nodes.push(CanvasNode::new_scratchpad(
            NodeId::new("scratch").expect("id"),
            -10.0,
            -20.0,
            320.0,
            240.0,
            "# Мысли",
        ));
        doc.nodes.push(CanvasNode::new_markdown(
            NodeId::new("note").expect("id"),
            "План_MVP.md",
            0.0,
            0.0,
            400.0,
            300.0,
        ));
        vault.write_canvas(&doc, &registry).expect("save canvas");
        let loaded = vault.read_canvas().expect("load").expect("present");
        assert_eq!(loaded, doc);
        assert!(vault.canvas_path().exists());
        assert_eq!(vault.canvas_path().file_name().unwrap(), "workspace.canvas");
    }

    #[test]
    fn canvas_edges_with_lms_ports_round_trip_through_disk() {
        let (_dir, vault) = temp_vault();
        let registry = WriteSuppressionRegistry::new();
        let from = NodeId::new("scratch").expect("id");
        let to = NodeId::new("note").expect("id");
        let mut doc = CanvasFile::default();
        doc.nodes.push(CanvasNode::new_scratchpad(
            from.clone(),
            -420.0,
            0.0,
            320.0,
            240.0,
            "# Откуда",
        ));
        doc.nodes.push(CanvasNode::new_markdown(
            to.clone(),
            "План_MVP.md",
            0.0,
            0.0,
            400.0,
            300.0,
        ));
        let mut edge = CanvasEdge::new(NodeId::new("edge1").expect("id"), from, to);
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
        doc.edges.push(edge);

        vault.write_canvas(&doc, &registry).expect("save canvas");
        let raw = fs::read_to_string(vault.canvas_path()).expect("read raw");
        assert!(raw.contains("\"fromPort\": \"output\""), "{raw}");
        assert!(raw.contains("\"fromSide\": \"right\""), "{raw}");

        let loaded = vault.read_canvas().expect("load").expect("present");
        assert_eq!(loaded.edges.len(), 1);
        assert_eq!(loaded, doc);
        assert_eq!(
            loaded.edges[0]
                .extra
                .get("lms")
                .map(|value| &value["toPort"]),
            Some(&serde_json::json!("input"))
        );
    }

    #[test]
    fn read_canvas_returns_none_when_absent() {
        let (_dir, vault) = temp_vault();
        assert!(vault.read_canvas().expect("read").is_none());
    }

    #[test]
    fn traversal_and_absolute_paths_are_rejected() {
        let (_dir, vault) = temp_vault();
        assert!(vault.resolve("../escape.md").is_err());
        assert!(vault.resolve("a/../../escape.md").is_err());
        assert!(vault.resolve("C:/Windows/System32/x.md").is_err());
        assert!(vault.resolve("").is_err());
        assert!(vault.resolve(r"sub\note.md").is_ok());
    }

    #[test]
    fn oversized_notes_are_rejected() {
        let (_dir, vault) = temp_vault();
        let big = "x".repeat((MAX_NOTE_BYTES + 1) as usize);
        fs::write(vault.root().join("big.md"), big).expect("write big");
        assert!(matches!(
            vault.read_text("big.md"),
            Err(VaultError::TooLarge { .. })
        ));
    }

    #[test]
    fn scratchpad_path_is_hidden_lms_folder() {
        let (_dir, vault) = temp_vault();
        assert!(vault.scratchpad_path().ends_with(".lms/scratchpad.md"));
    }
}
