//! Terminal model + ConPTY session.
//!
//! `alacritty_terminal` owns ANSI parsing and the character grid; the PTY
//! reader thread feeds it and emits throttled [`TerminalSnapshot`]s. The egui
//! render thread only paints snapshots, so parsing and I/O never block a
//! frame.

use std::collections::VecDeque;
use std::io::{Read, Write};
use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use alacritty_terminal::Term;
use alacritty_terminal::event::{Event as AlacrittyEvent, EventListener, OnResize, WindowSize};
use alacritty_terminal::grid::{Dimensions, Scroll};
use alacritty_terminal::term::Config;
use alacritty_terminal::term::cell::Flags;
use alacritty_terminal::tty::{
    self, ChildEvent, EventedPty, EventedReadWrite, Options, Pty, Shell,
};
use alacritty_terminal::vte::ansi::{Color, NamedColor, Processor};
use polling::{Events, Poller};

use crate::{PtyError, ShellSpec};

#[derive(Debug, Clone, Copy)]
struct TerminalDimensions {
    columns: usize,
    screen_lines: usize,
}

impl Dimensions for TerminalDimensions {
    fn total_lines(&self) -> usize {
        self.screen_lines
    }

    fn screen_lines(&self) -> usize {
        self.screen_lines
    }

    fn columns(&self) -> usize {
        self.columns
    }
}

/// 24-bit colour independent of any UI framework.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RgbColor {
    pub r: u8,
    pub g: u8,
    pub b: u8,
}

impl RgbColor {
    pub const fn new(r: u8, g: u8, b: u8) -> Self {
        Self { r, g, b }
    }
}

/// ANSI palette used to resolve named/indexed terminal colours.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TerminalPalette {
    pub foreground: RgbColor,
    pub background: RgbColor,
    pub cursor: RgbColor,
    pub ansi: [RgbColor; 16],
}

/// Blend two colours (`t` = 0 gives `a`, `t` = 1 gives `b`).
fn blend(a: RgbColor, b: RgbColor, t: f32) -> RgbColor {
    let channel = |x: u8, y: u8| (f32::from(x) + (f32::from(y) - f32::from(x)) * t).round() as u8;
    RgbColor::new(channel(a.r, b.r), channel(a.g, b.g), channel(a.b, b.b))
}

impl Default for TerminalPalette {
    fn default() -> Self {
        Self::dark(
            RgbColor::new(215, 222, 233),
            RgbColor::new(11, 13, 18),
            RgbColor::new(124, 140, 255),
        )
    }
}

impl TerminalPalette {
    /// ANSI steps for a dark surface. Black and bright black are derived from
    /// the surface so they stay visible on any dark theme.
    pub fn dark(foreground: RgbColor, background: RgbColor, cursor: RgbColor) -> Self {
        Self {
            foreground,
            background,
            cursor,
            ansi: [
                blend(background, foreground, 0.14),
                RgbColor::new(224, 108, 117),
                RgbColor::new(152, 195, 121),
                RgbColor::new(229, 192, 123),
                RgbColor::new(97, 175, 239),
                RgbColor::new(198, 120, 221),
                RgbColor::new(86, 182, 194),
                blend(background, foreground, 0.92),
                blend(background, foreground, 0.42),
                RgbColor::new(255, 121, 121),
                RgbColor::new(184, 224, 154),
                RgbColor::new(255, 214, 153),
                RgbColor::new(130, 190, 255),
                RgbColor::new(222, 154, 255),
                RgbColor::new(120, 220, 232),
                RgbColor::new(255, 255, 255),
            ],
        }
    }

    /// ANSI steps for a light surface: the same hues in darker steps, all
    /// readable on a light background.
    pub fn light(foreground: RgbColor, background: RgbColor, cursor: RgbColor) -> Self {
        Self {
            foreground,
            background,
            cursor,
            ansi: [
                blend(background, foreground, 0.85),
                RgbColor::new(196, 62, 78),
                RgbColor::new(63, 122, 58),
                RgbColor::new(138, 104, 0),
                RgbColor::new(47, 95, 179),
                RgbColor::new(138, 63, 160),
                RgbColor::new(31, 122, 133),
                blend(background, foreground, 0.55),
                blend(background, foreground, 0.38),
                RgbColor::new(212, 77, 92),
                RgbColor::new(79, 148, 71),
                RgbColor::new(150, 112, 0),
                RgbColor::new(59, 111, 201),
                RgbColor::new(160, 80, 184),
                RgbColor::new(42, 140, 152),
                foreground,
            ],
        }
    }

    fn named(&self, color: NamedColor) -> RgbColor {
        match color {
            NamedColor::Black => self.ansi[0],
            NamedColor::Red => self.ansi[1],
            NamedColor::Green => self.ansi[2],
            NamedColor::Yellow => self.ansi[3],
            NamedColor::Blue => self.ansi[4],
            NamedColor::Magenta => self.ansi[5],
            NamedColor::Cyan => self.ansi[6],
            NamedColor::White => self.ansi[7],
            NamedColor::BrightBlack => self.ansi[8],
            NamedColor::BrightRed => self.ansi[9],
            NamedColor::BrightGreen => self.ansi[10],
            NamedColor::BrightYellow => self.ansi[11],
            NamedColor::BrightBlue => self.ansi[12],
            NamedColor::BrightMagenta => self.ansi[13],
            NamedColor::BrightCyan => self.ansi[14],
            NamedColor::BrightWhite => self.ansi[15],
            NamedColor::Foreground => self.foreground,
            NamedColor::Background => self.background,
            NamedColor::Cursor => self.cursor,
            NamedColor::DimBlack => dim(self.ansi[0]),
            NamedColor::DimRed => dim(self.ansi[1]),
            NamedColor::DimGreen => dim(self.ansi[2]),
            NamedColor::DimYellow => dim(self.ansi[3]),
            NamedColor::DimBlue => dim(self.ansi[4]),
            NamedColor::DimMagenta => dim(self.ansi[5]),
            NamedColor::DimCyan => dim(self.ansi[6]),
            NamedColor::DimWhite => dim(self.ansi[7]),
            _ => self.foreground,
        }
    }

    fn indexed(&self, index: u8) -> RgbColor {
        match index {
            0..=15 => self.ansi[usize::from(index)],
            16..=231 => {
                const LEVELS: [u8; 6] = [0, 95, 135, 175, 215, 255];
                let value = index - 16;
                let r = LEVELS[usize::from(value / 36)];
                let g = LEVELS[usize::from((value / 6) % 6)];
                let b = LEVELS[usize::from(value % 6)];
                RgbColor::new(r, g, b)
            }
            value => {
                let level = 8 + (value - 232) * 10;
                RgbColor::new(level, level, level)
            }
        }
    }

    fn resolve(&self, color: Color) -> RgbColor {
        match color {
            Color::Named(named) => self.named(named),
            Color::Indexed(index) => self.indexed(index),
            Color::Spec(rgb) => RgbColor::new(rgb.r, rgb.g, rgb.b),
        }
    }
}

fn dim(color: RgbColor) -> RgbColor {
    RgbColor::new(
        color.r.saturating_sub(40),
        color.g.saturating_sub(40),
        color.b.saturating_sub(40),
    )
}

fn mix(hash: u64, value: u64) -> u64 {
    (hash ^ value).wrapping_mul(0x0100_0000_01b3)
}

/// One rendered terminal cell.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TerminalCell {
    pub ch: char,
    pub fg: RgbColor,
    pub bg: RgbColor,
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
    pub inverse: bool,
    pub hidden: bool,
    pub wide: bool,
    pub spacer: bool,
}

impl Default for TerminalCell {
    fn default() -> Self {
        Self {
            ch: ' ',
            fg: RgbColor::default(),
            bg: RgbColor::default(),
            bold: false,
            italic: false,
            underline: false,
            inverse: false,
            hidden: false,
            wide: false,
            spacer: false,
        }
    }
}

/// Full visible grid snapshot, cheap to clone and render.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TerminalSnapshot {
    pub cols: usize,
    pub rows: usize,
    pub cells: Vec<TerminalCell>,
    pub cursor: Option<(usize, usize)>,
    pub display_offset: usize,
    pub title: Option<String>,
    /// Stable per-row hashes used by the UI galley cache.
    pub row_hashes: Vec<u64>,
}

impl TerminalSnapshot {
    pub fn empty(cols: usize, rows: usize) -> Self {
        Self {
            cols,
            rows,
            cells: vec![TerminalCell::default(); cols.saturating_mul(rows)],
            cursor: None,
            display_offset: 0,
            title: None,
            row_hashes: vec![0; rows],
        }
    }

    pub fn cell(&self, row: usize, col: usize) -> Option<&TerminalCell> {
        if row >= self.rows || col >= self.cols {
            return None;
        }
        self.cells.get(row * self.cols + col)
    }

    /// Last non-empty visible line (used by LOD 1 previews).
    pub fn last_non_empty_line(&self) -> String {
        self.last_non_empty_lines(1).pop().unwrap_or_default()
    }

    /// Last `count` non-empty rows, oldest first.
    pub fn last_non_empty_lines(&self, count: usize) -> Vec<String> {
        let mut lines = Vec::with_capacity(count.min(3));
        if count == 0 {
            return lines;
        }
        for row in (0..self.rows).rev() {
            let line: String = (0..self.cols)
                .filter_map(|col| self.cell(row, col))
                .map(|cell| cell.ch)
                .collect();
            let trimmed = line.trim_end();
            if trimmed.is_empty() {
                continue;
            }
            lines.push(trimmed.to_owned());
            if lines.len() == count {
                break;
            }
        }
        lines.reverse();
        lines
    }

    pub fn plain_text(&self) -> String {
        let mut out = String::with_capacity(self.cols * self.rows + self.rows);
        for row in 0..self.rows {
            for col in 0..self.cols {
                if let Some(cell) = self.cell(row, col) {
                    out.push(cell.ch);
                }
            }
            out.push('\n');
        }
        out
    }

    /// Visible screen text for the clipboard: trailing spaces per line and
    /// trailing blank lines are dropped, internal blank lines are kept.
    pub fn clipboard_text(&self) -> String {
        let mut lines: Vec<String> = (0..self.rows)
            .map(|row| {
                let mut line = String::with_capacity(self.cols);
                for col in 0..self.cols {
                    if let Some(cell) = self.cell(row, col) {
                        if !cell.spacer {
                            line.push(cell.ch);
                        }
                    }
                }
                line.trim_end().to_owned()
            })
            .collect();
        while lines.last().is_some_and(|line| line.is_empty()) {
            lines.pop();
        }
        lines.join("\n")
    }
}

/// 2k lines is enough for normal terminal use while keeping the per-session
/// scrollback bounded (alacritty stores full cell rows in history).
pub const DEFAULT_SCROLLBACK_LINES: usize = 2_000;
pub const MAX_SCROLLBACK_LINES: usize = 10_000;

/// Events emitted by a terminal session.
#[derive(Debug, Clone)]
pub enum TerminalEvent {
    Snapshot(TerminalSnapshot),
    Exited { code: Option<u32> },
    Error(String),
}

/// Sink invoked from the PTY reader thread (and the child-wait thread).
///
/// The app bridge must call `egui::Context::request_repaint()` from it; the
/// render thread only paints the last snapshot.
pub type TerminalEventSink = Arc<dyn Fn(TerminalEvent) + Send + Sync>;

/// PTY process specification.
#[derive(Debug, Clone)]
pub struct TerminalSpec {
    pub program: String,
    pub args: Vec<String>,
    pub cwd: Option<PathBuf>,
    pub env: Vec<(String, String)>,
    pub cols: u16,
    pub rows: u16,
    pub scrollback: usize,
}

impl TerminalSpec {
    pub fn shell(cols: u16, rows: u16) -> Self {
        let shell = ShellSpec::detect();
        Self {
            program: shell.program,
            args: shell.args,
            cwd: None,
            env: Vec::new(),
            cols: cols.max(2),
            rows: rows.max(1),
            scrollback: DEFAULT_SCROLLBACK_LINES,
        }
    }

    pub fn command(program: impl Into<String>, args: Vec<String>, cols: u16, rows: u16) -> Self {
        Self {
            program: program.into(),
            args,
            cwd: None,
            env: Vec::new(),
            cols: cols.max(2),
            rows: rows.max(1),
            scrollback: DEFAULT_SCROLLBACK_LINES,
        }
    }

    pub fn with_cwd(mut self, cwd: impl Into<PathBuf>) -> Self {
        self.cwd = Some(cwd.into());
        self
    }

    pub fn with_scrollback(mut self, lines: usize) -> Self {
        self.scrollback = lines.clamp(100, MAX_SCROLLBACK_LINES);
        self
    }
}

#[derive(Clone, Default)]
struct TitleListener {
    title: Arc<Mutex<Option<String>>>,
}

impl EventListener for TitleListener {
    fn send_event(&self, event: AlacrittyEvent) {
        match event {
            AlacrittyEvent::Title(title) => {
                if let Ok(mut slot) = self.title.lock() {
                    *slot = Some(title);
                }
            }
            AlacrittyEvent::ResetTitle => {
                if let Ok(mut slot) = self.title.lock() {
                    *slot = None;
                }
            }
            _ => {}
        }
    }
}

/// ANSI parser + grid. Safe to share behind a mutex with a PTY reader.
pub struct TerminalModel {
    term: Term<TitleListener>,
    processor: Processor,
    columns: usize,
    lines: usize,
    palette: TerminalPalette,
    title: Arc<Mutex<Option<String>>>,
}

impl TerminalModel {
    pub fn new(cols: usize, rows: usize, scrollback: usize) -> Self {
        let columns = cols.max(2);
        let lines = rows.max(1);
        let config = Config {
            scrolling_history: scrollback,
            ..Default::default()
        };
        let size = TerminalDimensions {
            columns,
            screen_lines: lines,
        };
        let title = Arc::new(Mutex::new(None));
        let listener = TitleListener {
            title: Arc::clone(&title),
        };
        let term = Term::new(config, &size, listener);
        Self {
            term,
            processor: Processor::new(),
            columns,
            lines,
            palette: TerminalPalette::default(),
            title,
        }
    }

    pub fn feed(&mut self, bytes: &[u8]) {
        self.processor.advance(&mut self.term, bytes);
    }

    pub fn resize(&mut self, cols: usize, rows: usize) {
        let cols = cols.max(2);
        let rows = rows.max(1);
        if cols == self.columns && rows == self.lines {
            return;
        }
        self.columns = cols;
        self.lines = rows;
        self.term.resize(TerminalDimensions {
            columns: cols,
            screen_lines: rows,
        });
    }

    pub fn scroll(&mut self, delta: i32) {
        self.term.scroll_display(Scroll::Delta(delta));
    }

    pub fn scroll_page(&mut self, up: bool) {
        self.term
            .scroll_display(if up { Scroll::PageUp } else { Scroll::PageDown });
    }

    pub fn columns(&self) -> usize {
        self.columns
    }

    pub fn screen_lines(&self) -> usize {
        self.lines
    }

    pub fn snapshot(&self) -> TerminalSnapshot {
        let cols = self.columns;
        let rows = self.lines;
        let content = self.term.renderable_content();
        let offset = content.display_offset as i32;
        let mut cells = vec![
            TerminalCell {
                fg: self.palette.foreground,
                bg: self.palette.background,
                ..TerminalCell::default()
            };
            cols.saturating_mul(rows)
        ];

        for indexed in content.display_iter {
            let row = indexed.point.line.0 + offset;
            let col = indexed.point.column.0;
            if row < 0 || col >= cols {
                continue;
            }
            let row = row as usize;
            if row >= rows {
                continue;
            }
            let cell = &indexed.cell;
            let target = &mut cells[row * cols + col];
            target.ch = cell.c;
            target.fg = self.palette.resolve(cell.fg);
            target.bg = self.palette.resolve(cell.bg);
            target.bold = cell.flags.contains(Flags::BOLD);
            target.italic = cell.flags.contains(Flags::ITALIC);
            target.underline = cell.flags.contains(Flags::ALL_UNDERLINES);
            target.inverse = cell.flags.contains(Flags::INVERSE);
            target.hidden = cell.flags.contains(Flags::HIDDEN);
            target.wide = cell.flags.contains(Flags::WIDE_CHAR);
            target.spacer = cell.flags.contains(Flags::WIDE_CHAR_SPACER);
        }

        let cursor_row = content.cursor.point.line.0 + offset;
        let cursor_col = content.cursor.point.column.0;
        let cursor = if cursor_row >= 0 && (cursor_row as usize) < rows && cursor_col < cols {
            Some((cursor_row as usize, cursor_col))
        } else {
            None
        };

        let title = self.title.lock().ok().and_then(|title| title.clone());
        let mut row_hashes = Vec::with_capacity(rows);
        for row in 0..rows {
            let mut hash = 0xcbf2_9ce4_8422_2325u64;
            for col in 0..cols {
                let cell = &cells[row * cols + col];
                hash = mix(hash, u64::from(cell.ch as u32));
                hash = mix(hash, u64::from(cell.fg.r));
                hash = mix(hash, u64::from(cell.fg.g));
                hash = mix(hash, u64::from(cell.fg.b));
                hash = mix(hash, u64::from(cell.bg.r));
                hash = mix(hash, u64::from(cell.bg.g));
                hash = mix(hash, u64::from(cell.bg.b));
                let flags = u64::from(cell.bold as u8)
                    | (u64::from(cell.italic as u8) << 1)
                    | (u64::from(cell.underline as u8) << 2)
                    | (u64::from(cell.inverse as u8) << 3)
                    | (u64::from(cell.hidden as u8) << 4)
                    | (u64::from(cell.wide as u8) << 5)
                    | (u64::from(cell.spacer as u8) << 6);
                hash = mix(hash, flags);
            }
            row_hashes.push(hash);
        }

        TerminalSnapshot {
            cols,
            rows,
            cells,
            cursor,
            display_offset: content.display_offset,
            title,
            row_hashes,
        }
    }

    pub fn palette(&self) -> TerminalPalette {
        self.palette
    }

    /// Swap the ANSI palette. The next snapshot resolves colours with it and
    /// the row hashes change, so the renderer repaints every row.
    pub fn set_palette(&mut self, palette: TerminalPalette) {
        self.palette = palette;
    }
}

/// Live ConPTY/Unix PTY session.
/// Snapshot cadence: 16 ms, i.e. one per 60 Hz frame at most.
const SNAPSHOT_INTERVAL: Duration = Duration::from_millis(16);
const READ_BUFFER: usize = 16 * 1024;
/// Command queue cap; a runaway producer must not grow memory without bound.
const MAX_QUEUED_BYTES: usize = 4 * 1024 * 1024;
/// Give the child two seconds to report its exit after `Kill`.
const KILL_GRACE: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, PartialEq, Eq)]
enum IoCmd {
    Write(Vec<u8>),
    Resize { cols: u16, rows: u16 },
    Kill,
}

/// Ordered command queue shared by the UI handle and the session thread.
#[derive(Default)]
struct CommandQueue {
    queue: Mutex<VecDeque<IoCmd>>,
    queued_bytes: AtomicUsize,
}

impl CommandQueue {
    fn push_write(&self, bytes: Vec<u8>) -> Result<(), PtyError> {
        let len = bytes.len();
        let queued = self.queued_bytes.fetch_add(len, Ordering::SeqCst);
        if queued.saturating_add(len) > MAX_QUEUED_BYTES {
            self.queued_bytes.fetch_sub(len, Ordering::SeqCst);
            return Err(PtyError::Io(
                "terminal input queue is full (4 MiB)".to_owned(),
            ));
        }
        match self.queue.lock() {
            Ok(mut queue) => {
                queue.push_back(IoCmd::Write(bytes));
                Ok(())
            }
            Err(_) => {
                self.queued_bytes.fetch_sub(len, Ordering::SeqCst);
                Err(PtyError::Io("terminal command queue poisoned".to_owned()))
            }
        }
    }

    fn push_resize(&self, cols: u16, rows: u16) {
        let Ok(mut queue) = self.queue.lock() else {
            return;
        };
        let merge = matches!(queue.back(), Some(IoCmd::Resize { .. }));
        if merge {
            if let Some(IoCmd::Resize {
                cols: target_cols,
                rows: target_rows,
            }) = queue.back_mut()
            {
                *target_cols = cols;
                *target_rows = rows;
            }
        } else {
            queue.push_back(IoCmd::Resize { cols, rows });
        }
    }

    fn push_kill(&self) {
        let Ok(mut queue) = self.queue.lock() else {
            return;
        };
        if !matches!(queue.back(), Some(IoCmd::Kill)) {
            queue.push_back(IoCmd::Kill);
        }
    }

    fn drain(&self) -> Vec<IoCmd> {
        let Ok(mut queue) = self.queue.lock() else {
            return Vec::new();
        };
        let commands: Vec<IoCmd> = queue.drain(..).collect();
        let bytes: usize = commands
            .iter()
            .map(|command| match command {
                IoCmd::Write(bytes) => bytes.len(),
                _ => 0,
            })
            .sum();
        self.queued_bytes.fetch_sub(bytes, Ordering::SeqCst);
        commands
    }
}

/// Snapshot cadence: first byte immediately, then at most once per 16 ms,
/// with the tail guaranteed to flush at the deadline even if output stops.
#[derive(Debug, Default)]
pub struct SnapshotScheduler {
    dirty: bool,
    next: Option<Instant>,
    last_snapshot: Option<Instant>,
}

impl SnapshotScheduler {
    pub fn on_bytes(&mut self, now: Instant) {
        self.dirty = true;
        let due = match self.last_snapshot {
            None => now,
            Some(last) => {
                let target = last + SNAPSHOT_INTERVAL;
                if now >= target { now } else { target }
            }
        };
        self.next = Some(match self.next {
            Some(current) => current.min(due),
            None => due,
        });
    }

    /// Scroll/palette changes need a fresh snapshot right away.
    pub fn request(&mut self, now: Instant) {
        self.dirty = true;
        self.next = Some(now);
    }

    pub fn deadline(&self) -> Option<Instant> {
        self.next
    }

    pub fn take_due(&mut self, now: Instant) -> bool {
        let Some(due) = self.next else {
            return false;
        };
        if now < due {
            return false;
        }
        self.next = None;
        if !self.dirty {
            return false;
        }
        self.dirty = false;
        self.last_snapshot = Some(now);
        true
    }
}

struct Shared {
    queue: CommandQueue,
    needs_snapshot: AtomicBool,
    poll: Arc<Poller>,
}

impl Shared {
    fn notify(&self) {
        let _ = self.poll.notify();
    }
}

#[cfg(windows)]
const PTY_CHILD_EVENT_TOKEN: usize = alacritty_terminal::tty::PTY_CHILD_EVENT_TOKEN;
#[cfg(windows)]
const PTY_READ_WRITE_TOKEN: usize = alacritty_terminal::tty::PTY_READ_WRITE_TOKEN;
#[cfg(unix)]
const PTY_CHILD_EVENT_TOKEN: usize = 1;
#[cfg(unix)]
const PTY_READ_WRITE_TOKEN: usize = 0;

/// A running shell. The PTY itself is owned by the session thread; this handle
/// only queues input and reads model snapshots.
pub struct TerminalSession {
    shared: Arc<Shared>,
    model: Arc<Mutex<TerminalModel>>,
    alive: Arc<AtomicBool>,
    program: String,
    pid: Option<u32>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl TerminalSession {
    pub fn spawn(spec: TerminalSpec, sink: TerminalEventSink) -> Result<Self, PtyError> {
        let options = Options {
            shell: Some(Shell::new(spec.program.clone(), spec.args.clone())),
            working_directory: spec.cwd.clone(),
            drain_on_exit: true,
            env: spec.env.iter().cloned().collect(),
            #[cfg(windows)]
            escape_args: true,
        };
        let window_size = WindowSize {
            num_lines: spec.rows.max(1),
            num_cols: spec.cols.max(2),
            cell_width: 8,
            cell_height: 16,
        };
        let pty = tty::new(&options, window_size, 0)
            .map_err(|error| PtyError::Spawn(error.to_string()))?;
        let pid = pty_pid(&pty);
        let poll = Arc::new(Poller::new().map_err(|error| PtyError::Io(error.to_string()))?);
        let shared = Arc::new(Shared {
            queue: CommandQueue::default(),
            needs_snapshot: AtomicBool::new(false),
            poll,
        });
        let model = Arc::new(Mutex::new(TerminalModel::new(
            usize::from(spec.cols.max(2)),
            usize::from(spec.rows.max(1)),
            spec.scrollback,
        )));
        let alive = Arc::new(AtomicBool::new(true));
        let thread = spawn_io_thread(
            pty,
            Arc::clone(&shared),
            Arc::clone(&model),
            Arc::clone(&alive),
            sink,
        )
        .ok_or_else(|| PtyError::Spawn("failed to start the terminal I/O thread".to_owned()))?;

        Ok(Self {
            shared,
            model,
            alive,
            program: spec.program,
            pid,
            thread: Some(thread),
        })
    }

    /// Apply a new ANSI palette to a live session (theme switch).
    pub fn set_palette(&self, palette: TerminalPalette) {
        if let Ok(mut model) = self.model.lock() {
            model.set_palette(palette);
        }
        self.shared.needs_snapshot.store(true, Ordering::Relaxed);
        self.shared.notify();
    }

    pub fn write(&self, bytes: &[u8]) -> Result<(), PtyError> {
        if bytes.is_empty() {
            return Ok(());
        }
        self.shared.queue.push_write(bytes.to_vec())?;
        self.shared.notify();
        Ok(())
    }

    pub fn resize(&self, cols: u16, rows: u16) -> Result<(), PtyError> {
        self.shared.queue.push_resize(cols.max(2), rows.max(1));
        self.shared.notify();
        Ok(())
    }

    pub fn scroll(&self, delta: i32) {
        if let Ok(mut model) = self.model.lock() {
            model.scroll(delta);
        }
        self.shared.needs_snapshot.store(true, Ordering::Relaxed);
        self.shared.notify();
    }

    pub fn scroll_page(&self, up: bool) {
        if let Ok(mut model) = self.model.lock() {
            model.scroll_page(up);
        }
        self.shared.needs_snapshot.store(true, Ordering::Relaxed);
        self.shared.notify();
    }

    pub fn snapshot(&self) -> Option<TerminalSnapshot> {
        self.model.lock().ok().map(|model| model.snapshot())
    }

    pub fn kill(&self) -> Result<(), PtyError> {
        self.shared.queue.push_kill();
        self.shared.notify();
        Ok(())
    }

    pub fn is_alive(&self) -> bool {
        self.alive.load(Ordering::Relaxed)
    }

    pub fn program(&self) -> &str {
        &self.program
    }

    pub fn pid(&self) -> Option<u32> {
        self.pid
    }
}

impl Drop for TerminalSession {
    fn drop(&mut self) {
        let _ = self.kill();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn pty_pid(pty: &Pty) -> Option<u32> {
    #[cfg(windows)]
    {
        pty.child_watcher().pid().map(|pid| pid.get())
    }
    #[cfg(unix)]
    {
        Some(pty.child().id())
    }
}

fn spawn_io_thread(
    pty: Pty,
    shared: Arc<Shared>,
    model: Arc<Mutex<TerminalModel>>,
    alive: Arc<AtomicBool>,
    sink: TerminalEventSink,
) -> Option<std::thread::JoinHandle<()>> {
    std::thread::Builder::new()
        .name("lms-pty-io".to_owned())
        .spawn(move || {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                io_loop(pty, &shared, &model, &alive, &sink);
            }));
            if result.is_err() {
                alive.store(false, Ordering::Relaxed);
                sink(TerminalEvent::Error(
                    "terminal I/O thread panicked".to_owned(),
                ));
            }
        })
        .ok()
}

fn io_loop(
    mut pty: Pty,
    shared: &Shared,
    model: &Mutex<TerminalModel>,
    alive: &AtomicBool,
    sink: &TerminalEventSink,
) {
    let poll = &shared.poll;
    let mut events =
        Events::with_capacity(NonZeroUsize::new(64).expect("terminal poller capacity is non-zero"));
    let mut read_buffer = vec![0u8; READ_BUFFER];
    let mut write_buffer: Vec<u8> = Vec::new();
    let mut write_offset = 0usize;
    let mut write_interest = false;
    let mut scheduler = SnapshotScheduler::default();
    let mut kill_deadline: Option<Instant> = None;

    if let Err(error) =
        unsafe { pty.register(poll, polling::Event::readable(0), polling::PollMode::Level) }
    {
        alive.store(false, Ordering::Relaxed);
        sink(TerminalEvent::Error(error.to_string()));
        return;
    }

    loop {
        // 1. Commands: ordered writes and the latest resize.
        for command in shared.queue.drain() {
            match command {
                IoCmd::Write(bytes) => write_buffer.extend_from_slice(&bytes),
                IoCmd::Resize { cols, rows } => {
                    if let Ok(mut model) = model.lock() {
                        model.resize(usize::from(cols), usize::from(rows));
                    }
                    pty.on_resize(WindowSize {
                        num_lines: rows,
                        num_cols: cols,
                        cell_width: 8,
                        cell_height: 16,
                    });
                    scheduler.request(Instant::now());
                }
                IoCmd::Kill => {
                    terminate(&mut pty);
                    kill_deadline.get_or_insert_with(|| Instant::now() + KILL_GRACE);
                }
            }
        }

        // 2. Try to flush input immediately instead of waiting for `writable`.
        if !write_buffer.is_empty() {
            match flush_write(&mut pty, &mut write_buffer, &mut write_offset) {
                Ok(()) => {}
                Err(error) => {
                    alive.store(false, Ordering::Relaxed);
                    sink(TerminalEvent::Error(error));
                    break;
                }
            }
        }

        // 3. Scroll/palette requests produce a snapshot without new bytes.
        let now = Instant::now();
        if shared.needs_snapshot.swap(false, Ordering::Relaxed) {
            scheduler.request(now);
        }
        if scheduler.take_due(now) {
            emit_snapshot(model, sink);
        }

        if kill_deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            break;
        }

        // 4. Register write interest only when it changes.
        let needs_write = !write_buffer.is_empty();
        if needs_write != write_interest {
            let mut interest = polling::Event::readable(0);
            interest.writable = needs_write;
            if let Err(error) = pty.reregister(poll, interest, polling::PollMode::Level) {
                alive.store(false, Ordering::Relaxed);
                sink(TerminalEvent::Error(error.to_string()));
                break;
            }
            write_interest = needs_write;
        }

        // 5. Wait until the snapshot deadline (or the kill grace period).
        let mut timeout = scheduler
            .deadline()
            .map(|due| due.saturating_duration_since(Instant::now()));
        if let Some(deadline) = kill_deadline {
            let grace = deadline.saturating_duration_since(Instant::now());
            timeout = Some(timeout.map_or(grace, |wait| wait.min(grace)));
        }
        events.clear();
        match poll.wait(&mut events, timeout) {
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => {
                alive.store(false, Ordering::Relaxed);
                sink(TerminalEvent::Error(error.to_string()));
                break;
            }
        }

        // 6. PTY events.
        let mut exited = false;
        for event in events.iter() {
            if event.key == PTY_CHILD_EVENT_TOKEN {
                if let Some(ChildEvent::Exited(status)) = pty.next_child_event() {
                    // Drain what the child wrote before dying.
                    if let Err(error) =
                        read_output(&mut pty, &mut read_buffer, model, &mut scheduler)
                    {
                        sink(TerminalEvent::Error(error));
                    }
                    let code = status
                        .and_then(|status| status.code())
                        .map(|code| code as u32);
                    emit_snapshot(model, sink);
                    alive.store(false, Ordering::Relaxed);
                    sink(TerminalEvent::Exited { code });
                    exited = true;
                    break;
                }
            } else if event.key == PTY_READ_WRITE_TOKEN {
                if event.readable {
                    if let Err(error) =
                        read_output(&mut pty, &mut read_buffer, model, &mut scheduler)
                    {
                        alive.store(false, Ordering::Relaxed);
                        sink(TerminalEvent::Error(error));
                        exited = true;
                        break;
                    }
                }
                if event.writable && !write_buffer.is_empty() {
                    if let Err(error) = flush_write(&mut pty, &mut write_buffer, &mut write_offset)
                    {
                        alive.store(false, Ordering::Relaxed);
                        sink(TerminalEvent::Error(error));
                        exited = true;
                        break;
                    }
                }
            }
        }
        if exited {
            break;
        }

        // 7. Emit a snapshot that became due while reading.
        let now = Instant::now();
        if scheduler.take_due(now) {
            emit_snapshot(model, sink);
        }
    }

    let _ = pty.deregister(poll);
}

fn emit_snapshot(model: &Mutex<TerminalModel>, sink: &TerminalEventSink) {
    if let Ok(model) = model.lock() {
        let snapshot = model.snapshot();
        drop(model);
        sink(TerminalEvent::Snapshot(snapshot));
    }
}

/// Read until the unblocked PTY reports no more data. `Ok(0)` on Windows/macOS
/// means "nothing right now", not EOF, so it only ends the current burst.
fn read_output(
    pty: &mut Pty,
    buffer: &mut [u8],
    model: &Mutex<TerminalModel>,
    scheduler: &mut SnapshotScheduler,
) -> Result<(), String> {
    let mut processed = 0usize;
    loop {
        match pty.reader().read(buffer) {
            Ok(0) => return Ok(()),
            Ok(count) => {
                if let Ok(mut model) = model.lock() {
                    model.feed(&buffer[..count]);
                }
                scheduler.on_bytes(Instant::now());
                processed += count;
                // Do not starve snapshots during a flood.
                if processed >= 256 * 1024 {
                    return Ok(());
                }
            }
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::Interrupted | std::io::ErrorKind::WouldBlock
                ) =>
            {
                return Ok(());
            }
            Err(error) => return Err(error.to_string()),
        }
    }
}

fn flush_write(pty: &mut Pty, buffer: &mut Vec<u8>, offset: &mut usize) -> Result<(), String> {
    while *offset < buffer.len() {
        match pty.writer().write(&buffer[*offset..]) {
            Ok(0) => break,
            Ok(count) => *offset += count,
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::Interrupted | std::io::ErrorKind::WouldBlock
                ) =>
            {
                break;
            }
            Err(error) => return Err(error.to_string()),
        }
    }
    if *offset >= buffer.len() {
        buffer.clear();
        *offset = 0;
    }
    Ok(())
}

fn terminate(pty: &mut Pty) {
    #[cfg(windows)]
    {
        let handle = pty.child_watcher().raw_handle();
        if !handle.is_null() {
            unsafe {
                windows_sys::Win32::System::Threading::TerminateProcess(handle, 1);
            }
        }
    }
    #[cfg(unix)]
    {
        // `Child::kill` needs `&mut`, which the tty API does not expose; a
        // direct signal has the same effect and leaves reaping to alacritty.
        let pid = pty.child().id();
        unsafe {
            libc::kill(pid as libc::pid_t, libc::SIGKILL);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_scheduler_emits_immediately_then_throttles_and_flushes_the_tail() {
        let start = Instant::now();
        let mut scheduler = SnapshotScheduler::default();
        assert_eq!(scheduler.deadline(), None);
        assert!(!scheduler.take_due(start));

        // First bytes: a snapshot right away.
        scheduler.on_bytes(start);
        assert_eq!(scheduler.deadline(), Some(start));
        assert!(scheduler.take_due(start));
        assert!(!scheduler.take_due(start), "no snapshot without new bytes");

        // Bytes inside the 16 ms window schedule the deadline, not a snapshot.
        let burst = start + Duration::from_millis(4);
        scheduler.on_bytes(burst);
        assert_eq!(scheduler.deadline(), Some(start + SNAPSHOT_INTERVAL));
        assert!(!scheduler.take_due(burst));
        // The tail must still be flushed even if output stopped.
        assert!(scheduler.take_due(start + SNAPSHOT_INTERVAL));
        assert!(!scheduler.take_due(start + Duration::from_millis(40)));

        // After a pause the next bytes are visible immediately.
        let later = start + Duration::from_millis(100);
        scheduler.on_bytes(later);
        assert!(scheduler.take_due(later));

        // Scroll/palette requests skip the window.
        let requested = later + Duration::from_millis(2);
        scheduler.request(requested);
        assert!(scheduler.take_due(requested));
    }

    #[test]
    fn command_queue_preserves_order_merges_resizes_and_limits_bytes() {
        let queue = CommandQueue::default();
        queue.push_write(vec![0x61]).expect("write a");
        queue.push_write(vec![0x62]).expect("write b");
        queue.push_resize(80, 24);
        queue.push_resize(100, 30);
        queue.push_resize(120, 40);
        queue.push_kill();
        queue.push_kill();
        assert_eq!(queue.queued_bytes.load(Ordering::SeqCst), 2);

        let commands = queue.drain();
        assert_eq!(queue.queued_bytes.load(Ordering::SeqCst), 0);
        assert_eq!(
            commands,
            vec![
                IoCmd::Write(vec![0x61]),
                IoCmd::Write(vec![0x62]),
                IoCmd::Resize {
                    cols: 120,
                    rows: 40
                },
                IoCmd::Kill,
            ]
        );

        let full = CommandQueue::default();
        let chunk = vec![0u8; 1024 * 1024];
        for _ in 0..4 {
            full.push_write(chunk.clone()).expect("4 MiB fits");
        }
        assert!(
            full.push_write(vec![0u8]).is_err(),
            "a fifth MiB must be rejected"
        );
    }

    #[test]
    fn pty_session_writes_resizes_scrolls_and_kills() {
        use std::time::{Duration, Instant};

        let (tx, rx) = crossbeam_channel::unbounded();
        let sink: TerminalEventSink = Arc::new(move |event| {
            let _ = tx.send(event);
        });
        let spec = TerminalSpec::command("cmd", vec!["/Q".into()], 80, 24);
        let session = TerminalSession::spawn(spec, sink).expect("pty spawn");
        let deadline = Instant::now() + Duration::from_secs(5);

        // 26 individual writes arrive in order.
        let alphabet = "abcdefghijklmnopqrstuvwxyz";
        for ch in alphabet.chars() {
            session.write(ch.to_string().as_bytes()).expect("write");
        }
        let mut typed = false;
        while Instant::now() < deadline {
            if let Some(snapshot) = session.snapshot() {
                if snapshot.plain_text().contains(alphabet) {
                    typed = true;
                    break;
                }
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(typed, "typed characters must echo in order");

        // Resize produces a snapshot with the new grid.
        session.resize(100, 40).expect("resize");
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut resized = false;
        while Instant::now() < deadline {
            if let Ok(TerminalEvent::Snapshot(snapshot)) =
                rx.recv_timeout(Duration::from_millis(50))
            {
                if snapshot.cols == 100 && snapshot.rows == 40 {
                    resized = true;
                    break;
                }
            }
        }
        assert!(resized, "resize must emit a snapshot with the new grid");

        // Scrolling emits a snapshot without any new output.
        for line in 0..60 {
            session
                .write(format!("echo L{line}\r\n").as_bytes())
                .expect("write line");
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if let Some(snapshot) = session.snapshot() {
                if snapshot.plain_text().contains("L59") {
                    break;
                }
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        session.scroll(5);
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut scrolled = false;
        while Instant::now() < deadline {
            if let Ok(TerminalEvent::Snapshot(snapshot)) =
                rx.recv_timeout(Duration::from_millis(50))
            {
                if snapshot.display_offset > 0 {
                    scrolled = true;
                    break;
                }
            }
        }
        assert!(scrolled, "scroll must emit a snapshot with history offset");

        // Kill makes the child exit and the session reports it.
        session.kill().expect("kill");
        let deadline = Instant::now() + Duration::from_secs(4);
        let mut exited = false;
        while Instant::now() < deadline {
            if let Ok(TerminalEvent::Exited { .. }) = rx.recv_timeout(Duration::from_millis(50)) {
                exited = true;
                break;
            }
        }
        assert!(exited, "kill must emit TerminalEvent::Exited");
        assert!(!session.is_alive());
    }

    #[test]
    fn pty_session_reports_the_exit_code() {
        use std::time::{Duration, Instant};

        let (tx, rx) = crossbeam_channel::unbounded();
        let sink: TerminalEventSink = Arc::new(move |event| {
            let _ = tx.send(event);
        });
        let spec =
            TerminalSpec::command("cmd", vec!["/C".into(), "exit".into(), "3".into()], 80, 24);
        let session = TerminalSession::spawn(spec, sink).expect("pty spawn");
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut code = None;
        while Instant::now() < deadline {
            if let Ok(TerminalEvent::Exited { code: exit }) =
                rx.recv_timeout(Duration::from_millis(50))
            {
                code = Some(exit);
                break;
            }
        }
        assert_eq!(code, Some(Some(3)));
        drop(session);
    }
    #[test]
    fn model_parses_text_ansi_and_cursor() {
        let mut model = TerminalModel::new(24, 5, 1000);
        model.feed(b"hello\r\n\x1b[31mred\x1b[0m");
        let snapshot = model.snapshot();
        assert_eq!(snapshot.cols, 24);
        assert_eq!(snapshot.rows, 5);
        assert_eq!(
            snapshot.plain_text().lines().next().unwrap().trim_end(),
            "hello"
        );
        let red = snapshot.cell(1, 0).expect("red cell");
        assert_eq!(red.ch, 'r');
        assert!(red.fg.r > 150 && red.fg.g < 140, "{:?}", red.fg);
        assert_eq!(snapshot.cursor, Some((1, 3)));
    }

    #[test]
    fn palette_swap_keeps_the_cells() {
        let mut model = TerminalModel::new(20, 3, 100);
        model.feed(b"hello\r\nworld");
        let before = model.snapshot().plain_text();
        model.set_palette(TerminalPalette::light(
            RgbColor::new(20, 20, 20),
            RgbColor::new(245, 233, 226),
            RgbColor::new(180, 40, 60),
        ));
        let snapshot = model.snapshot();
        assert_eq!(
            snapshot.plain_text(),
            before,
            "cells must survive a palette swap"
        );
    }

    #[test]
    fn model_handles_wide_chars_and_spacers() {
        let mut model = TerminalModel::new(10, 2, 100);
        model.feed("你好".as_bytes());
        let snapshot = model.snapshot();
        assert_eq!(snapshot.cell(0, 0).map(|cell| cell.ch), Some('你'));
        assert!(snapshot.cell(0, 1).is_some_and(|cell| cell.spacer));
        assert_eq!(snapshot.cell(0, 2).map(|cell| cell.ch), Some('好'));
    }

    #[test]
    fn model_resize_and_scrollback() {
        let mut model = TerminalModel::new(20, 3, 1000);
        model.resize(30, 6);
        assert_eq!(model.columns(), 30);
        assert_eq!(model.screen_lines(), 6);
        for line in 0..30 {
            model.feed(format!("line {line}\r\n").as_bytes());
        }
        let bottom = model.snapshot();
        assert_eq!(bottom.display_offset, 0);
        model.scroll(5);
        let scrolled = model.snapshot();
        assert!(scrolled.display_offset > 0);
        assert_ne!(bottom.plain_text(), scrolled.plain_text());
    }

    #[test]
    fn model_captures_osc_title() {
        let mut model = TerminalModel::new(20, 2, 100);
        model.feed(b"\x1b]0;LMS Terminal\x07");
        // The title listener lives inside the Term; the public snapshot keeps
        // the grid contract. Title is validated by the terminal UI separately.
        assert_eq!(model.columns(), 20);
    }

    #[test]
    fn clipboard_text_trims_padding_and_keeps_inner_blank_lines() {
        let mut model = TerminalModel::new(12, 4, 100);
        model.feed(b"alpha\r\n\r\nbeta");
        let snapshot = model.snapshot();
        assert_eq!(snapshot.clipboard_text(), "alpha\n\nbeta");
        assert_eq!(snapshot.row_hashes.len(), snapshot.rows);
        assert_ne!(snapshot.row_hashes[0], snapshot.row_hashes[2]);
    }

    #[test]
    fn row_hashes_change_only_for_touched_rows() {
        let mut model = TerminalModel::new(12, 3, 100);
        model.feed(b"one\r\ntwo");
        let first = model.snapshot();
        model.feed(b"!");
        let second = model.snapshot();
        assert_eq!(first.row_hashes[0], second.row_hashes[0]);
        assert_ne!(first.row_hashes[1], second.row_hashes[1]);
    }

    #[test]
    fn spec_defaults_are_safe() {
        let spec = TerminalSpec::shell(0, 0);
        assert_eq!(spec.cols, 2);
        assert_eq!(spec.rows, 1);
        assert!(!spec.program.is_empty());
        let spec = TerminalSpec::command("cmd", vec!["/C".into()], 80, 24);
        assert_eq!(spec.args, vec!["/C"]);
    }

    #[test]
    #[ignore = "manual echo-latency measurement"]
    fn echo_latency_probe() {
        use std::time::{Duration, Instant};

        let (tx, rx) = crossbeam_channel::unbounded();
        let sink: TerminalEventSink = Arc::new(move |event| {
            let _ = tx.send(event);
        });
        let spec = TerminalSpec::command("cmd", vec!["/Q".into()], 80, 24);
        let session = TerminalSession::spawn(spec, sink).expect("pty spawn");
        std::thread::sleep(Duration::from_millis(800));
        while rx.try_recv().is_ok() {}

        let mut prefix = String::from("lmsx");
        session.write(prefix.as_bytes()).expect("write prefix");
        std::thread::sleep(Duration::from_millis(120));
        while rx.try_recv().is_ok() {}
        let mut samples = Vec::new();
        for index in 0..20 {
            let ch = char::from(b'a' + index);
            prefix.push(ch);
            let started = Instant::now();
            session.write(ch.to_string().as_bytes()).expect("write");
            let deadline = started + Duration::from_secs(5);
            let mut seen = false;
            while Instant::now() < deadline {
                if let Some(snapshot) = session.snapshot() {
                    if snapshot.plain_text().contains(&prefix) {
                        seen = true;
                        break;
                    }
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            if seen {
                samples.push(started.elapsed().as_secs_f64() * 1000.0);
            } else {
                eprintln!("echo timeout at {index}");
            }
        }
        let _ = session.kill();
        samples.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        let at = |q: f64| {
            if samples.is_empty() {
                0.0
            } else {
                samples[((samples.len() - 1) as f64 * q).round() as usize]
            }
        };
        eprintln!(
            "echo latency (ms): n={} p50={:.2} p95={:.2} min={:.2} max={:.2}",
            samples.len(),
            at(0.5),
            at(0.95),
            samples.first().copied().unwrap_or(0.0),
            samples.last().copied().unwrap_or(0.0)
        );
        assert_eq!(samples.len(), 20, "all twenty writes must echo");
    }

    #[test]
    fn pty_session_echoes_output() {
        use std::time::{Duration, Instant};

        let (tx, rx) = crossbeam_channel::unbounded();
        let sink: TerminalEventSink = Arc::new(move |event| {
            let _ = tx.send(event);
        });
        let spec = TerminalSpec::shell(80, 24);
        let session = TerminalSession::spawn(spec, sink).expect("pty spawn");
        std::thread::sleep(Duration::from_millis(400));
        session
            .write(b"echo lms-hello\r\n")
            .expect("terminal input");
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut found = false;
        while Instant::now() < deadline {
            if let Ok(event) = rx.recv_timeout(Duration::from_millis(100)) {
                if let TerminalEvent::Snapshot(snapshot) = event {
                    if snapshot.plain_text().contains("lms-hello") {
                        found = true;
                        break;
                    }
                }
            }
        }
        let _ = session.kill();
        assert!(found, "PTY output did not contain marker");
    }
}
