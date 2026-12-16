//! Payload values exchanged between workflow nodes (Zero-MCP).
//!
//! Values are cheap to clone: the heavy variants are reference counted.
//! The workflow engine passes `NodeValue`s along graph edges in memory, and
//! [`NodeValue::to_prompt_context`] converts any payload into the text a CLI
//! agent or a note writer can consume.

use std::path::PathBuf;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// A markdown note with already parsed metadata.
///
/// Built from `lms-vault` when a node reads the vault; the crate itself does
/// no I/O.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NoteDocument {
    pub relative_path: PathBuf,
    pub title: String,
    pub frontmatter: Value,
    pub tags: Vec<String>,
    pub outgoing_links: Vec<String>,
    pub content: String,
    pub modified_unix_ms: i64,
}

impl NoteDocument {
    /// Rendered form used inside a prompt: title, path and body.
    pub fn prompt_context(&self) -> String {
        format!(
            "## {}\n<!-- {} -->\n\n{}",
            self.title,
            self.relative_path.to_string_lossy(),
            self.content.trim()
        )
    }
}

/// Unit of data passed along workflow edges.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum NodeValue {
    /// Empty signal, emitted by triggers.
    Signal,
    /// Raw text, prompt or markdown.
    Text(Arc<str>),
    /// One vault note with parsed metadata.
    NoteRef(Arc<NoteDocument>),
    /// A selection of notes (search results).
    NoteBatch(Arc<Vec<NoteDocument>>),
    /// A path on the local file system.
    FilePath(PathBuf),
    /// Structured data (JSON answers, routing payloads).
    Json(Arc<Value>),
    /// Result of a console command or a CLI agent.
    CommandOutput {
        exit_code: i32,
        stdout: Arc<str>,
        stderr: Arc<str>,
        duration_ms: u64,
    },
}

impl NodeValue {
    pub fn text(value: impl Into<String>) -> Self {
        Self::Text(Arc::from(value.into()))
    }

    pub fn json(value: Value) -> Self {
        Self::Json(Arc::new(value))
    }

    pub fn note(note: NoteDocument) -> Self {
        Self::NoteRef(Arc::new(note))
    }

    pub fn note_batch(notes: Vec<NoteDocument>) -> Self {
        Self::NoteBatch(Arc::new(notes))
    }

    pub fn path(path: impl Into<PathBuf>) -> Self {
        Self::FilePath(path.into())
    }

    pub fn command_output(
        exit_code: i32,
        stdout: impl Into<String>,
        stderr: impl Into<String>,
        duration_ms: u64,
    ) -> Self {
        Self::CommandOutput {
            exit_code,
            stdout: Arc::from(stdout.into()),
            stderr: Arc::from(stderr.into()),
            duration_ms,
        }
    }

    pub fn is_empty(&self) -> bool {
        matches!(self, Self::Signal)
    }

    /// Text form of the payload, used when a node consumes a value as a
    /// prompt, stdin or note body.
    pub fn to_prompt_context(&self) -> String {
        match self {
            Self::Signal => String::new(),
            Self::Text(text) => text.to_string(),
            Self::NoteRef(note) => note.prompt_context(),
            Self::NoteBatch(notes) => notes
                .iter()
                .map(NoteDocument::prompt_context)
                .collect::<Vec<_>>()
                .join("\n\n---\n\n"),
            Self::FilePath(path) => path.to_string_lossy().into_owned(),
            Self::Json(value) => {
                serde_json::to_string_pretty(value).unwrap_or_else(|_| value.to_string())
            }
            Self::CommandOutput { stdout, stderr, .. } => {
                if stdout.trim().is_empty() {
                    stderr.to_string()
                } else {
                    stdout.to_string()
                }
            }
        }
    }

    /// Short human readable form for debug/inspection UI.
    pub fn to_display_string(&self) -> String {
        match self {
            Self::Signal => String::new(),
            Self::Text(text) => text.to_string(),
            Self::NoteRef(note) => note.title.clone(),
            Self::NoteBatch(notes) => format!("{} notes", notes.len()),
            Self::FilePath(path) => path.to_string_lossy().into_owned(),
            Self::Json(value) => value.to_string(),
            Self::CommandOutput { exit_code, .. } => {
                format!(
                    "exit {exit_code}: {}",
                    first_line(&self.to_prompt_context())
                )
            }
        }
    }
}

/// Join the payloads of several incoming edges into one prompt context.
pub fn prompt_context_join(values: &[NodeValue]) -> String {
    values
        .iter()
        .map(NodeValue::to_prompt_context)
        .filter(|text| !text.trim().is_empty())
        .collect::<Vec<_>>()
        .join("\n\n")
}

fn first_line(text: &str) -> String {
    let line = text.lines().next().unwrap_or_default().trim();
    if line.chars().count() > 80 {
        format!("{}…", line.chars().take(80).collect::<String>())
    } else {
        line.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn note(path: &str, title: &str, content: &str) -> NoteDocument {
        NoteDocument {
            relative_path: PathBuf::from(path),
            title: title.to_owned(),
            frontmatter: serde_json::json!({}),
            tags: Vec::new(),
            outgoing_links: Vec::new(),
            content: content.to_owned(),
            modified_unix_ms: 0,
        }
    }

    #[test]
    fn values_are_cheap_to_clone() {
        let text = NodeValue::text("привет");
        let shared = Arc::new(text.clone());
        let cloned = Arc::clone(&shared);
        assert_eq!(cloned.to_display_string(), "привет");
        assert_eq!(NodeValue::Signal.to_display_string(), "");
    }

    #[test]
    fn notes_render_with_title_and_path() {
        let value = NodeValue::note(note("notes/a.md", "A", "body"));
        let text = value.to_prompt_context();
        assert!(text.contains("## A"), "{text}");
        assert!(text.contains("notes/a.md"), "{text}");
        assert!(text.contains("body"), "{text}");
    }

    #[test]
    fn batches_join_every_note() {
        let value = NodeValue::note_batch(vec![
            note("a.md", "A", "first"),
            note("b.md", "B", "second"),
        ]);
        let text = value.to_prompt_context();
        assert!(text.contains("## A") && text.contains("## B"), "{text}");
        assert!(text.contains("---"), "{text}");
        assert_eq!(value.to_display_string(), "2 notes");
    }

    #[test]
    fn command_output_prefers_stdout() {
        let ok = NodeValue::command_output(0, "out", "err", 12);
        assert_eq!(ok.to_prompt_context(), "out");
        let failed = NodeValue::command_output(1, "   ", "boom", 5);
        assert_eq!(failed.to_prompt_context(), "boom");
        assert_eq!(failed.to_display_string(), "exit 1: boom");
    }

    #[test]
    fn prompt_join_skips_blank_payloads() {
        let joined = prompt_context_join(&[
            NodeValue::Signal,
            NodeValue::text("a"),
            NodeValue::text("b"),
        ]);
        assert_eq!(joined, "a\n\nb");
    }

    #[test]
    fn json_and_paths_render_as_text() {
        let json = NodeValue::json(serde_json::json!({"answer": 42}));
        assert!(json.to_prompt_context().contains("\"answer\": 42"));
        let path = NodeValue::path("C:/vault/a.md");
        assert_eq!(path.to_display_string(), "C:/vault/a.md");
    }
}
