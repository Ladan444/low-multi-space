//! Onboarding wizard window (stage 6.2).
//!
//! The modal is deliberately non-dismissible: only its buttons produce a
//! [`WizardAction`]. It never saves anything and never touches `LmsApp`.

use egui::{Frame, Id, Label, Margin, Modal, RichText, ScrollArea, Stroke, TextEdit};
use lms_canvas::Palette;

use crate::app::bar_button;
use crate::onboarding::Wizard;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WizardAction {
    Skip,
    Back,
    Next,
    Finish,
}

/// Draw the wizard and return at most one button action for this frame.
pub fn show(
    ctx: &egui::Context,
    wizard: &mut Wizard,
    palette: &Palette,
    notes: &[String],
) -> Option<WizardAction> {
    let mut action = None;
    let screen = ctx.content_rect();
    let width = (screen.width() - 64.0).clamp(120.0, 552.0);
    let _response = Modal::new(Id::unique("lms-onboarding"))
        .backdrop_color(palette.scrim)
        .frame(Frame::popup(ctx.style_of(ctx.theme()).as_ref()).inner_margin(Margin::same(24)))
        .show(ctx, |ui| {
            ui.set_width(width);
            ScrollArea::vertical()
                .max_height((screen.height() * 0.88 - 48.0).max(80.0))
                .show(ui, |ui| {
                    ui.heading(
                        RichText::new("Настройка LOW / MULTI SPACE")
                            .strong()
                            .color(palette.text),
                    );
                    ui.label(
                        RichText::new(format!(
                            "Шаг {} · {}",
                            wizard.step().index() + 1,
                            wizard.step().title()
                        ))
                        .color(palette.text_weak),
                    );
                    ui.add_space(8.0);

                    if !notes.is_empty() {
                        Frame::NONE
                            .fill(palette.card_bg)
                            .stroke(Stroke::new(1.0, palette.danger))
                            .inner_margin(Margin::same(8))
                            .show(ui, |ui| {
                                for note in notes {
                                    ui.add(
                                        Label::new(RichText::new(note).color(palette.text)).wrap(),
                                    );
                                }
                            });
                        ui.add_space(8.0);
                    }

                    ui.label(RichText::new("Имя узла").color(palette.text_weak));
                    ui.add(
                        TextEdit::singleline(wizard.name_mut())
                            .desired_width(f32::INFINITY)
                            .hint_text("например, DESKTOP-01"),
                    );
                    ui.add_space(6.0);

                    ui.label(RichText::new("О себе").color(palette.text_weak));
                    ui.add(
                        TextEdit::multiline(wizard.bio_mut())
                            .desired_rows(4)
                            .hint_text("необязательно"),
                    );

                    if let Some(error) = wizard.error() {
                        ui.add_space(6.0);
                        ui.label(RichText::new(format!("Ошибка: {error}")).color(palette.danger));
                    }

                    ui.add_space(12.0);
                    ui.horizontal_wrapped(|ui| {
                        if bar_button(ui, "Пропустить", palette, false).clicked() {
                            action = Some(WizardAction::Skip);
                        }
                        if wizard.step().previous().is_some()
                            && bar_button(ui, "Назад", palette, false).clicked()
                        {
                            action = Some(WizardAction::Back);
                        }
                        let last = wizard.step().is_last();
                        let label = if last { "Готово" } else { "Далее" };
                        if bar_button(ui, label, palette, true).clicked() {
                            action = Some(if last {
                                WizardAction::Finish
                            } else {
                                WizardAction::Next
                            });
                        }
                    });
                });
        });
    action
}

/// Truncate a status note to `limit` characters, keeping the tooltip full.
pub(crate) fn compact_note(note: &str, limit: usize) -> String {
    let flat = note.replace('\r', " ").replace('\n', " ");
    let count = flat.chars().count();
    if count <= limit {
        return flat;
    }
    let mut out: String = flat.chars().take(limit.saturating_sub(1)).collect();
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notes_are_flattened_and_truncated() {
        assert_eq!(compact_note("one\ntwo", 20), "one two");
        let long = "я".repeat(130);
        let compact = compact_note(&long, 120);
        assert_eq!(compact.chars().count(), 120);
        assert!(compact.ends_with('…'));
    }
}
