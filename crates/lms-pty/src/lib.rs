//! Terminal primitives: terminal sizing, shell discovery, bounded scrollback,
//! an `alacritty_terminal` ANSI model and a ConPTY/Unix PTY session.
//!
//! I/O and ANSI parsing run on dedicated threads; the UI consumes immutable
//! [`TerminalSnapshot`] values only.

mod agents;
mod runner;
mod terminal;

use std::collections::VecDeque;
use std::path::PathBuf;

use thiserror::Error;

pub use agents::AgentPreset;
pub use runner::{
    RunOutput, RunnerContext, RunnerControl, RunnerError, RunnerEvent, RunnerEventSink,
    RunnerSpec, run_headless,
};

pub use terminal::{
    RgbColor, TerminalCell, TerminalEvent, TerminalEventSink, TerminalModel, TerminalPalette,
    TerminalSession, TerminalSnapshot, TerminalSpec,
};

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum PtyError {
    #[error("terminal must have at least one row and one column")]
    EmptySize,
    #[error("terminal size {rows}x{cols} exceeds the supported maximum of {max}x{max}")]
    SizeTooLarge { rows: u16, cols: u16, max: u16 },
    #[error("scrollback capacity must be greater than zero")]
    ZeroCapacity,
    #[error("failed to spawn terminal process: {0}")]
    Spawn(String),
    #[error("terminal i/o error: {0}")]
    Io(String),
}

/// Maximum supported rows/columns per dimension.
pub const MAX_DIMENSION: u16 = 1000;

/// Size of a terminal in character cells and optional pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PtySize {
    pub rows: u16,
    pub cols: u16,
    pub pixel_width: u16,
    pub pixel_height: u16,
}

impl Default for PtySize {
    fn default() -> Self {
        Self {
            rows: 24,
            cols: 80,
            pixel_width: 0,
            pixel_height: 0,
        }
    }
}

impl PtySize {
    pub fn new(rows: u16, cols: u16) -> Result<Self, PtyError> {
        if rows == 0 || cols == 0 {
            return Err(PtyError::EmptySize);
        }
        if rows > MAX_DIMENSION || cols > MAX_DIMENSION {
            return Err(PtyError::SizeTooLarge {
                rows,
                cols,
                max: MAX_DIMENSION,
            });
        }
        Ok(Self {
            rows,
            cols,
            pixel_width: 0,
            pixel_height: 0,
        })
    }

    pub fn with_pixels(mut self, width: u16, height: u16) -> Self {
        self.pixel_width = width;
        self.pixel_height = height;
        self
    }
}

/// Bounded line-oriented scrollback buffer.
///
/// Handles `\n`, `\r\n` and chunks split in the middle of an escape sequence
/// boundary (the partial line stays visible until a newline arrives).
#[derive(Debug)]
pub struct ScrollbackBuffer {
    capacity: usize,
    lines: VecDeque<String>,
    partial: String,
    pending_cr: bool,
}

impl ScrollbackBuffer {
    pub fn new(capacity: usize) -> Result<Self, PtyError> {
        if capacity == 0 {
            return Err(PtyError::ZeroCapacity);
        }
        Ok(Self {
            capacity,
            lines: VecDeque::with_capacity(capacity.min(4096)),
            partial: String::new(),
            pending_cr: false,
        })
    }

    pub fn capacity(&self) -> usize {
        self.capacity
    }

    /// Number of completed lines currently retained.
    pub fn len(&self) -> usize {
        self.lines.len()
    }

    pub fn is_empty(&self) -> bool {
        self.lines.is_empty() && self.partial.is_empty()
    }

    /// Feed raw terminal bytes (already UTF-8 decoded).
    pub fn push_chunk(&mut self, chunk: &str) {
        for ch in chunk.chars() {
            match ch {
                '\r' => self.pending_cr = true,
                '\n' => {
                    self.pending_cr = false;
                    let line = std::mem::take(&mut self.partial);
                    self.push_line(line);
                }
                other => {
                    if self.pending_cr {
                        // Bare CR means "return to column 0": overwrite the
                        // current partial line (progress bars, prompts).
                        self.pending_cr = false;
                        self.partial.clear();
                    }
                    self.partial.push(other);
                }
            }
        }
    }

    /// Push a complete line, bypassing newline parsing.
    pub fn push_line(&mut self, line: impl Into<String>) {
        if self.lines.len() == self.capacity {
            self.lines.pop_front();
        }
        self.lines.push_back(line.into());
    }

    /// Iterate completed lines.
    pub fn lines(&self) -> impl Iterator<Item = &str> {
        self.lines.iter().map(String::as_str)
    }

    /// Current unfinished line (may be empty).
    pub fn partial(&self) -> &str {
        &self.partial
    }

    /// Last `count` lines, including the unfinished line when non-empty.
    pub fn tail(&self, count: usize) -> Vec<String> {
        let mut out: Vec<String> = self
            .lines
            .iter()
            .rev()
            .take(count)
            .cloned()
            .collect::<Vec<_>>();
        out.reverse();
        if count > out.len() && !self.partial.is_empty() {
            out.push(self.partial.clone());
        }
        out
    }

    pub fn clear(&mut self) {
        self.lines.clear();
        self.partial.clear();
        self.pending_cr = false;
    }
}

/// A shell command line used to spawn a PTY or headless command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShellSpec {
    pub program: String,
    pub args: Vec<String>,
    pub display_name: String,
}

impl ShellSpec {
    /// Resolve the best available shell for the current platform.
    ///
    /// Windows: PowerShell 7 (`pwsh`) -> Windows PowerShell 5 -> `cmd.exe`.
    /// Unix: `$SHELL` -> `/bin/zsh` -> `/bin/bash` -> `/bin/sh`.
    pub fn detect() -> Self {
        if cfg!(windows) {
            Self::detect_windows()
        } else {
            Self::detect_unix()
        }
    }

    fn detect_windows() -> Self {
        let candidates = [
            ("pwsh.exe", "PowerShell 7"),
            ("powershell.exe", "Windows PowerShell"),
            ("cmd.exe", "Command Prompt"),
        ];
        for (program, display_name) in candidates {
            if let Some(path) = find_on_path(program) {
                return Self {
                    program: path.to_string_lossy().into_owned(),
                    args: Vec::new(),
                    display_name: display_name.to_owned(),
                };
            }
        }
        Self {
            program: "cmd.exe".to_owned(),
            args: Vec::new(),
            display_name: "Command Prompt".to_owned(),
        }
    }

    fn detect_unix() -> Self {
        let from_env = std::env::var("SHELL").ok();
        let candidates = [
            from_env,
            Some("/bin/zsh".to_owned()),
            Some("/bin/bash".to_owned()),
            Some("/bin/sh".to_owned()),
        ];
        for candidate in candidates.into_iter().flatten() {
            let path = PathBuf::from(&candidate);
            if path.is_file() {
                return Self {
                    program: candidate.clone(),
                    args: Vec::new(),
                    display_name: path
                        .file_name()
                        .map(|name| name.to_string_lossy().into_owned())
                        .unwrap_or(candidate),
                };
            }
        }
        Self {
            program: "/bin/sh".to_owned(),
            args: Vec::new(),
            display_name: "sh".to_owned(),
        }
    }
}

/// Minimal `which` implementation (Windows appends PATHEXT candidates).
pub fn find_on_path(program: &str) -> Option<PathBuf> {
    let direct = PathBuf::from(program);
    if direct.is_absolute() && direct.is_file() {
        return Some(direct);
    }
    let path_var = std::env::var_os("PATH")?;
    let mut extensions: Vec<String> = Vec::new();
    if cfg!(windows) {
        extensions = std::env::var("PATHEXT")
            .unwrap_or_else(|_| ".EXE;.CMD;.BAT".to_owned())
            .split(';')
            .filter(|ext| !ext.trim().is_empty())
            .map(|ext| ext.to_ascii_lowercase())
            .collect();
        if !extensions.iter().any(|ext| ext == ".exe") {
            extensions.push(".exe".to_owned());
        }
    }
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(program);
        if candidate.is_file() {
            return Some(candidate);
        }
        for ext in &extensions {
            let with_ext = dir.join(format!("{program}{ext}"));
            if with_ext.is_file() {
                return Some(with_ext);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_invalid_sizes() {
        assert_eq!(PtySize::new(0, 80), Err(PtyError::EmptySize));
        assert_eq!(PtySize::new(24, 0), Err(PtyError::EmptySize));
        assert!(matches!(
            PtySize::new(MAX_DIMENSION + 1, 80),
            Err(PtyError::SizeTooLarge { .. })
        ));
        assert_eq!(PtySize::new(24, 80).expect("valid").rows, 24);
    }

    #[test]
    fn scrollback_handles_crlf_split_across_chunks() {
        let mut buffer = ScrollbackBuffer::new(10).expect("buffer");
        buffer.push_chunk("привет\r");
        buffer.push_chunk("\nмир");
        assert_eq!(buffer.lines().collect::<Vec<_>>(), vec!["привет"]);
        assert_eq!(buffer.partial(), "мир");
        assert_eq!(buffer.tail(5), vec!["привет".to_owned(), "мир".to_owned()]);
    }

    #[test]
    fn scrollback_evicts_oldest_lines() {
        let mut buffer = ScrollbackBuffer::new(2).expect("buffer");
        buffer.push_chunk("one\ntwo\nthree\n");
        assert_eq!(buffer.lines().collect::<Vec<_>>(), vec!["two", "three"]);
        assert_eq!(buffer.len(), 2);
    }

    #[test]
    fn carriage_return_overwrites_partial_line() {
        let mut buffer = ScrollbackBuffer::new(4).expect("buffer");
        buffer.push_chunk("progress 10%\rprogress 90%");
        assert_eq!(buffer.partial(), "progress 90%");
        buffer.push_chunk("\n");
        assert_eq!(buffer.lines().collect::<Vec<_>>(), vec!["progress 90%"]);
    }

    #[test]
    fn zero_capacity_is_rejected() {
        assert_eq!(
            ScrollbackBuffer::new(0).expect_err("must fail"),
            PtyError::ZeroCapacity
        );
    }

    #[test]
    fn shell_spec_always_has_a_program() {
        let shell = ShellSpec::detect();
        assert!(!shell.program.is_empty());
        assert!(!shell.display_name.is_empty());
    }
}
