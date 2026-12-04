//! LOW-MULTI-SPACE application shell: theme, fonts, non-blocking core bridge,
//! spatial canvas, scratchpad and (Phase 2) vault tree + Spotlight.

use std::path::PathBuf;
use std::time::Instant;

use egui::{
    Align, Align2, Color32, FontId, Frame, Layout, Margin, RichText, ScrollArea, Stroke, TextEdit,
};
use lms_canvas::{CanvasState, Palette};
use lms_types::{CanvasFile, CanvasNode, NodeId};
use lms_vault::Vault;

use crate::core::{
    CoreBridge, CoreEvent, CoreRequest, NotePayload, SAVE_DEBOUNCE, SCRATCH_DEBOUNCE,
};
use crate::fonts::FontReport;

pub struct LmsApp {
    state: CanvasState,
    core: CoreBridge,
    fonts: FontReport,
    vault_root: Option<PathBuf>,
    requested_root: PathBuf,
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
}

impl LmsApp {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        let ctx = cc.egui_ctx.clone();
        let font_report = crate::fonts::install(&ctx);
        let palette = Palette::industrial_dark();
        crate::theme::install(&ctx, &palette);

        let core = CoreBridge::new(ctx.clone());
        let error = core.startup_error().map(str::to_owned);
        let requested_root = resolve_vault_root();
        log::info!("vault root: {}", requested_root.display());
        if error.is_none() {
            core.send(CoreRequest::LoadWorkspace {
                root: requested_root.clone(),
            });
        }

        let mut state = CanvasState::new();
        state.palette = palette;

        Self {
            state,
            core,
            fonts: font_report,
            vault_root: None,
            requested_root,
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
        }
    }

    fn poll_core(&mut self) {
        for event in self.core.drain() {
            match event {
                CoreEvent::WorkspaceLoaded {
                    root,
                    canvas,
                    notes,
                    scratchpad,
                    warnings,
                } => self.apply_workspace(root, canvas, notes, scratchpad, warnings),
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
                CoreEvent::NoteSaved { rel, bytes } => {
                    self.status = format!("{rel} · сохранено ({bytes} Б)");
                    self.clear_note_dirty(&rel);
                }
                CoreEvent::ScratchpadSaved { bytes } => {
                    self.scratch_saving = false;
                    self.scratch_saved_at = Some(Instant::now());
                    self.status = format!("Scratchpad · автосохранение ({bytes} Б)");
                }
                CoreEvent::SearchResults { .. } | CoreEvent::IndexRefreshed { .. } => {}
                CoreEvent::Failed { context, message } => {
                    log::warn!("{context}: {message}");
                    self.error = Some(format!("{context}: {message}"));
                    self.saving = false;
                    self.scratch_saving = false;
                }
            }
        }
    }

    fn clear_note_dirty(&mut self, rel: &str) {
        self.state.clear_notes_dirty(&[rel.to_owned()]);
    }

    fn apply_workspace(
        &mut self,
        root: PathBuf,
        canvas: Option<CanvasFile>,
        notes: Vec<NotePayload>,
        scratchpad: Option<String>,
        warnings: Vec<String>,
    ) {
        if !warnings.is_empty() {
            self.error = Some(warnings.join(" · "));
        }
        self.vault_root = Some(root.clone());
        self.workspace_loaded = true;

        match canvas {
            Some(doc) => {
                let rels: Vec<String> = doc.nodes.iter().filter_map(|node| node.file.clone()).collect();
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
                    self.core.send(CoreRequest::ReadNotes { root, rels: missing });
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
    }

    fn take_shortcuts(&mut self, ctx: &egui::Context) {
        if ctx.input_mut(|i| i.consume_key(egui::Modifiers::ALT, egui::Key::S)) {
            self.scratchpad_open = !self.scratchpad_open;
            self.state.ensure_scratchpad();
        }
    }

    fn take_save_shortcut(&mut self, ctx: &egui::Context) {
        if ctx.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, egui::Key::S)) {
            self.save_all();
        }
    }

    fn save_all(&mut self) {
        self.send_save_canvas();
        self.send_dirty_notes();
        self.send_scratchpad();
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
            self.core.send(CoreRequest::WriteNote { root: root.clone(), rel, text });
        }
    }

    fn send_scratchpad(&mut self) {
        let Some(root) = self.vault_root.clone() else {
            return;
        };
        let text = self.state.scratchpad_text().to_owned();
        self.core
            .send(CoreRequest::WriteScratchpad { root, text: text.clone() });
        self.last_scratch_text = text;
        self.scratch_dirty_since = None;
        self.scratch_saving = true;
    }

    fn autosave(&mut self, ctx: &egui::Context) {
        // Canvas document.
        if self.state.dirty {
            let since = *self.doc_dirty_since.get_or_insert_with(Instant::now);
            if since.elapsed() >= SAVE_DEBOUNCE && !self.saving {
                self.send_save_canvas();
            }
        } else {
            self.doc_dirty_since = None;
        }

        // Scratchpad text (also detects edits made inside the canvas card).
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
    }

    fn top_bar(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.label(
                RichText::new("◈")
                    .size(18.0)
                    .color(self.state.palette.accent),
            );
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
                    .color(self.state.palette.text_faint),
            );
            ui.separator();
            let vault = self
                .vault_root
                .as_ref()
                .map(|path| path.display().to_string())
                .unwrap_or_else(|| self.requested_root.display().to_string());
            ui.label(RichText::new(vault).small().color(self.state.palette.text_weak));

            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ui
                    .button("Блокнот")
                    .on_hover_text("Alt+S — быстрый блокнот")
                    .clicked()
                {
                    self.scratchpad_open = !self.scratchpad_open;
                    self.state.ensure_scratchpad();
                }
                if ui
                    .button("Вписать")
                    .on_hover_text("Показать все карточки")
                    .clicked()
                {
                    self.state.fit_camera();
                }
                if ui
                    .button("+ Карточка")
                    .on_hover_text("Новая текстовая карточка по центру")
                    .clicked()
                {
                    self.state.add_text_card_centered();
                }
                ui.label(
                    RichText::new(format!("{:.0}%", self.state.camera.zoom() * 100.0))
                        .monospace()
                        .color(self.state.palette.text_weak),
                );
            });
        });
    }

    fn status_bar(&mut self, ui: &mut egui::Ui) {
        let palette = self.state.palette;
        ui.horizontal(|ui| {
            let (label, color) = if let Some(error) = &self.error {
                (
                    format!("Ошибка: {error}"),
                    Color32::from_rgb(255, 107, 107),
                )
            } else if self.saving {
                ("Сохранение…".to_owned(), palette.text_weak)
            } else if self.state.dirty {
                ("Изменено · автосохранение".to_owned(), palette.accent_scratch)
            } else if let Some(saved) = self.last_saved_at {
                (
                    format!("Сохранено {:.0} с назад", saved.elapsed().as_secs_f32()),
                    palette.accent,
                )
            } else {
                (self.status.clone(), palette.text_weak)
            };
            ui.label(RichText::new(label).small().color(color))
                .on_hover_text(self.status.clone());

            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let stats = self.state.stats;
                ui.label(
                    RichText::new(format!("{:.0} FPS", stats.fps.max(0.0)))
                        .small()
                        .monospace()
                        .color(palette.text_faint),
                );
                ui.label(
                    RichText::new(stats.lod.as_str())
                        .small()
                        .monospace()
                        .color(palette.text_faint),
                );
                ui.label(
                    RichText::new(format!(
                        "{} / {} узлов · {} видимых",
                        stats.total_nodes, stats.total_nodes, stats.visible_nodes
                    ))
                    .small()
                    .color(palette.text_faint),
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
                    .color(palette.text_faint),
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
                .color(palette.text_faint),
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
                        [available.x, (available.y - 54.0).max(64.0)],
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
        ui.horizontal(|ui| {
            ui.label(
                RichText::new(format!("{} символов · {} строк", text.chars().count(), lines))
                    .small()
                    .color(palette.text_faint),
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
                    ("Автосохранение включено".to_owned(), palette.text_faint)
                };
                ui.label(RichText::new(label).small().color(color));
            });
        });
    }
}

impl eframe::App for LmsApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.poll_core();
        self.take_shortcuts(&ctx);

        egui::Panel::top("lms-top")
            .resizable(false)
            .frame(
                Frame::NONE
                    .fill(Color32::from_rgb(13, 16, 22))
                    .inner_margin(Margin::symmetric(12, 8))
                    .stroke(Stroke::new(1.0, Color32::from_rgb(30, 36, 48))),
            )
            .show(ui, |ui| self.top_bar(ui));

        egui::Panel::bottom("lms-status")
            .resizable(false)
            .frame(
                Frame::NONE
                    .fill(Color32::from_rgb(11, 14, 19))
                    .inner_margin(Margin::symmetric(12, 4))
                    .stroke(Stroke::new(1.0, Color32::from_rgb(26, 32, 42))),
            )
            .show(ui, |ui| self.status_bar(ui));

        let mut scratchpad_open = self.scratchpad_open;
        let mut close_scratchpad = false;
        egui::Panel::right("lms-scratchpad")
            .resizable(true)
            .default_size(380.0)
            .frame(
                Frame::NONE
                    .fill(Color32::from_rgb(15, 19, 26))
                    .inner_margin(Margin::symmetric(14, 12))
                    .stroke(Stroke::new(1.0, Color32::from_rgb(30, 37, 49))),
            )
            .show_collapsible(ui, &mut scratchpad_open, |ui| {
                self.scratchpad_panel(ui, &mut close_scratchpad)
            });
        self.scratchpad_open = scratchpad_open && !close_scratchpad;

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

        self.take_save_shortcut(&ctx);
        self.autosave(&ctx);
    }

    fn on_exit(&mut self) {
        let Some(root) = self.vault_root.clone() else {
            return;
        };
        let Ok(vault) = Vault::open(&root) else {
            return;
        };
        let registry = self.core.registry();
        let _ = vault.write_canvas(&self.state.doc, registry.as_ref());
        let scratchpad = self.state.scratchpad_text().to_owned();
        let _ = vault.write_text_atomic(
            ".lms/scratchpad.md",
            &scratchpad,
            registry.as_ref(),
        );
        for (rel, text) in self.state.dirty_notes() {
            let _ = vault.write_text_atomic(&rel, &text, registry.as_ref());
        }
    }

    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        Color32::from_rgb(11, 13, 18).to_normalized_gamma_f32()
    }
}

fn resolve_vault_root() -> PathBuf {
    if let Ok(value) = std::env::var("LMS_VAULT") {
        if !value.trim().is_empty() {
            return PathBuf::from(value);
        }
    }
    let default = PathBuf::from(r"C:\dev\test-vault");
    if default.is_dir() {
        return default;
    }
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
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
