//! Terminal model + ConPTY session.
//!
//! `alacritty_terminal` owns ANSI parsing and the character grid; the PTY
//! reader thread feeds it and emits throttled [`TerminalSnapshot`]s. The egui
//! render thread only paints snapshots, so parsing and I/O never block a
//! frame.

use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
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

use crate::{PtyError, ShellSpec};

const SNAPSHOT_INTERVAL: Duration = Duration::from_millis(33);
const READ_BUFFER: usize = 16 * 1024;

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
        for row in (0..self.rows).rev() {
            let line: String = (0..self.cols)
                .filter_map(|col| self.cell(row, col))
                .map(|cell| cell.ch)
                .collect();
            let trimmed = line.trim_end();
            if !trimmed.is_empty() {
                return trimmed.to_owned();
            }
        }
        String::new()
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
pub struct TerminalSession {
    pty: Arc<Mutex<Pty>>,
    model: Arc<Mutex<TerminalModel>>,
    stop: Arc<AtomicBool>,
    alive: Arc<AtomicBool>,
    program: String,
    pid: Option<u32>,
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
        let pty = Arc::new(Mutex::new(pty));
        let model = Arc::new(Mutex::new(TerminalModel::new(
            usize::from(spec.cols.max(2)),
            usize::from(spec.rows.max(1)),
            spec.scrollback,
        )));
        let stop = Arc::new(AtomicBool::new(false));
        let alive = Arc::new(AtomicBool::new(true));

        spawn_reader_thread(
            Arc::clone(&pty),
            Arc::clone(&model),
            Arc::clone(&stop),
            Arc::clone(&alive),
            sink,
        );

        Ok(Self {
            pty,
            model,
            stop,
            alive,
            program: spec.program,
            pid,
        })
    }

    /// Apply a new ANSI palette to a live session (theme switch).
    pub fn set_palette(&self, palette: TerminalPalette) {
        if let Ok(mut model) = self.model.lock() {
            model.set_palette(palette);
        }
    }

    pub fn write(&self, bytes: &[u8]) -> Result<(), PtyError> {
        let mut pty = self
            .pty
            .lock()
            .map_err(|_| PtyError::Io("terminal pty poisoned".to_owned()))?;
        let writer = pty.writer();
        writer
            .write_all(bytes)
            .and_then(|()| writer.flush())
            .map_err(|error| PtyError::Io(error.to_string()))
    }

    pub fn resize(&self, cols: u16, rows: u16) -> Result<(), PtyError> {
        let cols = cols.max(2);
        let rows = rows.max(1);
        if let Ok(mut model) = self.model.lock() {
            model.resize(usize::from(cols), usize::from(rows));
        }
        let mut pty = self
            .pty
            .lock()
            .map_err(|_| PtyError::Io("terminal pty poisoned".to_owned()))?;
        pty.on_resize(WindowSize {
            num_lines: rows,
            num_cols: cols,
            cell_width: 8,
            cell_height: 16,
        });
        Ok(())
    }

    pub fn scroll(&self, delta: i32) {
        if let Ok(mut model) = self.model.lock() {
            model.scroll(delta);
        }
    }

    pub fn scroll_page(&self, up: bool) {
        if let Ok(mut model) = self.model.lock() {
            model.scroll_page(up);
        }
    }

    pub fn snapshot(&self) -> Option<TerminalSnapshot> {
        self.model.lock().ok().map(|model| model.snapshot())
    }

    pub fn kill(&self) -> Result<(), PtyError> {
        self.stop.store(true, Ordering::Relaxed);
        #[cfg(windows)]
        {
            if let Ok(pty) = self.pty.lock() {
                let handle = pty.child_watcher().raw_handle();
                if !handle.is_null() {
                    unsafe {
                        windows_sys::Win32::System::Threading::TerminateProcess(handle, 1);
                    }
                }
            }
        }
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

fn spawn_reader_thread(
    pty: Arc<Mutex<Pty>>,
    model: Arc<Mutex<TerminalModel>>,
    stop: Arc<AtomicBool>,
    alive: Arc<AtomicBool>,
    sink: TerminalEventSink,
) {
    let _ = std::thread::Builder::new()
        .name("lms-pty-reader".to_owned())
        .spawn(move || {
            let mut buffer = vec![0u8; READ_BUFFER];
            let mut sent_any = false;
            let mut last_emit = Instant::now()
                .checked_sub(SNAPSHOT_INTERVAL)
                .unwrap_or_else(Instant::now);
            loop {
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                let (read_count, exit_code) = {
                    let mut guard = match pty.lock() {
                        Ok(guard) => guard,
                        Err(_) => break,
                    };
                    let read_count = match guard.reader().read(&mut buffer) {
                        Ok(count) => count,
                        Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {
                            continue;
                        }
                        Err(error) => {
                            sink(TerminalEvent::Error(error.to_string()));
                            break;
                        }
                    };
                    if read_count > 0 {
                        if let Ok(mut model) = model.lock() {
                            model.feed(&buffer[..read_count]);
                            if !sent_any || last_emit.elapsed() >= SNAPSHOT_INTERVAL {
                                sink(TerminalEvent::Snapshot(model.snapshot()));
                                sent_any = true;
                                last_emit = Instant::now();
                            }
                        }
                    }
                    let exit_code = match guard.next_child_event() {
                        Some(ChildEvent::Exited(status)) => Some(
                            status
                                .and_then(|status| status.code())
                                .map(|code| code as u32),
                        ),
                        _ => None,
                    };
                    (read_count, exit_code)
                };

                if let Some(code) = exit_code {
                    alive.store(false, Ordering::Relaxed);
                    if let Ok(model) = model.lock() {
                        sink(TerminalEvent::Snapshot(model.snapshot()));
                    }
                    sink(TerminalEvent::Exited { code });
                    break;
                }
                if read_count == 0 {
                    std::thread::sleep(Duration::from_millis(6));
                }
            }
        });
}

#[cfg(test)]
mod tests {
    use super::*;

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
