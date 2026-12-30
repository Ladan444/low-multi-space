//! Local monospace stack for the native UI and terminal.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use egui::{FontData, FontDefinitions, FontFamily};

#[derive(Debug, Clone, Default)]
pub struct FontReport {
    pub monospace: Option<String>,
    pub warnings: Vec<String>,
}

pub fn install(ctx: &egui::Context) -> FontReport {
    let mut report = FontReport::default();
    let mut fonts = FontDefinitions::default();
    let system = std::env::var_os("WINDIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"))
        .join("Fonts");
    let user = std::env::var_os("LOCALAPPDATA")
        .map(|dir| PathBuf::from(dir).join(r"Microsoft\Windows\Fonts"));
    let candidates = [
        "CascadiaMono.ttf",
        "CascadiaMono-Regular.ttf",
        "JetBrainsMono-Regular.ttf",
        "consola.ttf",
        "JetBrainsMonoNerdFontMono-Regular.ttf",
        "CaskaydiaMonoNerdFontMono-Regular.ttf",
        "SymbolsNerdFontMono-Regular.ttf",
    ];
    let mut stack = Vec::new();
    for file in candidates {
        if let Some(bytes) = read_font(&system, file)
            .or_else(|| user.as_deref().and_then(|dir| read_font(dir, file)))
        {
            if !file.contains("NerdFont") && report.monospace.is_none() {
                report.monospace = Some(file.to_owned());
            }
            stack.push(file.to_owned());
            fonts
                .font_data
                .insert(file.to_owned(), Arc::new(FontData::from_owned(bytes)));
        }
    }
    if report.monospace.is_none() {
        report
            .warnings
            .push("Локальный моноширинный шрифт не найден: используется встроенный".to_owned());
    }
    // Keep egui's bundled fallbacks (including fallback glyphs). Alias the
    // proportional family for Markdown and widgets that request it directly.
    let bundled = fonts
        .families
        .remove(&FontFamily::Monospace)
        .unwrap_or_default();
    if report.monospace.is_none() {
        stack.splice(0..0, bundled);
    } else {
        stack.extend(bundled);
    }
    fonts
        .families
        .insert(FontFamily::Proportional, stack.clone());
    fonts.families.insert(FontFamily::Monospace, stack);
    ctx.set_fonts(fonts);
    report
}

fn read_font(dir: &Path, file: &str) -> Option<Vec<u8>> {
    let bytes = std::fs::read(dir.join(file)).ok()?;
    (bytes.len() >= 16).then_some(bytes)
}
