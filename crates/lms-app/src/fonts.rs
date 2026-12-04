//! Windows system fonts with guaranteed Cyrillic coverage.
//!
//! Segoe UI is the primary proportional face; Cascadia Mono (falling back to
//! Consolas and a JetBrains Nerd Font, if installed) is the primary monospace
//! face. Every font is loaded from `%WINDIR%\Fonts`; a missing file never
//! aborts startup — egui's bundled fonts stay as the final fallback.

use std::path::PathBuf;
use std::sync::Arc;

use egui::{FontData, FontDefinitions, FontFamily};

#[derive(Debug, Clone, Default)]
pub struct FontReport {
    pub proportional: Option<String>,
    pub monospace: Option<String>,
    pub warnings: Vec<String>,
}

pub fn install(ctx: &egui::Context) -> FontReport {
    let mut report = FontReport::default();
    let mut fonts = FontDefinitions::default();
    let dir = fonts_dir();

    let proportional = load_first(
        &dir,
        &["segoeui.ttf", "arial.ttf", "tahoma.ttf"],
        &mut report.warnings,
    );
    if let Some((name, bytes)) = proportional {
        fonts
            .font_data
            .insert(name.clone(), Arc::new(FontData::from_owned(bytes)));
        if let Some(family) = fonts.families.get_mut(&FontFamily::Proportional) {
            family.insert(0, name.clone());
        }
        report.proportional = Some(name);
    } else {
        report
            .warnings
            .push("Segoe UI не найден: используется встроенный шрифт".to_owned());
    }

    // Primary monospace + Cyrillic-safe fallback + optional Nerd Font icons.
    let monospace_candidates = [
        "CascadiaMono.ttf",
        "CascadiaCode.ttf",
        "consola.ttf",
        "JetBrainsMonoNerdFontMono-Regular.ttf",
    ];
    let mut inserted: Vec<String> = Vec::new();
    for file in monospace_candidates {
        let (name, bytes) = match read_font(&dir, file) {
            Some(font) => font,
            None => continue,
        };
        if inserted.contains(&name) {
            continue;
        }
        fonts
            .font_data
            .insert(name.clone(), Arc::new(FontData::from_owned(bytes)));
        inserted.push(name);
    }
    if !inserted.is_empty() {
        if let Some(family) = fonts.families.get_mut(&FontFamily::Monospace) {
            // Keep the bundled fallbacks at the end.
            for (offset, name) in inserted.iter().enumerate().rev() {
                family.insert(offset, name.clone());
            }
        }
        report.monospace = inserted.first().cloned();
    } else {
        report
            .warnings
            .push("Моноширинный шрифт не найден: используется Hack".to_owned());
    }

    // Consolas as a hard Cyrillic fallback for both families if available.
    if let Some((name, bytes)) = read_font(&dir, "consola.ttf") {
        if !fonts.font_data.contains_key(&name) {
            fonts
                .font_data
                .insert(name.clone(), Arc::new(FontData::from_owned(bytes)));
            if let Some(family) = fonts.families.get_mut(&FontFamily::Proportional) {
                family.push(name.clone());
            }
            if let Some(family) = fonts.families.get_mut(&FontFamily::Monospace) {
                family.push(name);
            }
        }
    }

    ctx.set_fonts(fonts);
    report
}

fn fonts_dir() -> PathBuf {
    std::env::var_os("WINDIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"))
        .join("Fonts")
}

fn read_font(dir: &std::path::Path, file: &str) -> Option<(String, Vec<u8>)> {
    let path = dir.join(file);
    let bytes = std::fs::read(&path).ok()?;
    if bytes.len() < 16 {
        return None;
    }
    let name = path
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_else(|| file.to_owned());
    Some((name, bytes))
}

fn load_first(
    dir: &std::path::Path,
    candidates: &[&str],
    warnings: &mut Vec<String>,
) -> Option<(String, Vec<u8>)> {
    for file in candidates {
        if let Some(font) = read_font(dir, file) {
            return Some(font);
        }
    }
    warnings.push(format!(
        "основной UI-шрифт не найден ({}) — используется встроенный",
        candidates.join(", ")
    ));
    None
}
