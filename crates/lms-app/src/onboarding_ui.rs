//! Onboarding wizard window (stage 6.2).
//!
//! The modal is deliberately non-dismissible: only its buttons produce a
//! [`WizardAction`]. It never saves anything and never touches `LmsApp`.

use egui::{
    Align, Align2, CornerRadius, CursorIcon, FontId, Frame, Grid, Id, Label, Layout, Margin, Modal,
    RichText, Sense, Stroke, StrokeKind, TextEdit, Ui, pos2, vec2,
};
use lms_canvas::{Palette, ThemeId};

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
    let _response = Modal::new(Id::unique("lms-onboarding"))
        .backdrop_color(palette.scrim)
        .frame(Frame::popup(ctx.style_of(ctx.theme()).as_ref()).inner_margin(Margin::same(24)))
        .show(ctx, |ui| {
            ui.set_min_width(552.0);
            ui.set_max_width(552.0);

            ui.label(
                RichText::new("Настройка LOW-MULTI-SPACE")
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
                    .corner_radius(CornerRadius::same(8))
                    .inner_margin(Margin::same(10))
                    .show(ui, |ui| {
                        for note in notes {
                            ui.add(Label::new(RichText::new(note).color(palette.text)).wrap());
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
            ui.add_space(8.0);

            ui.label(RichText::new("Тема").color(palette.text_weak));
            Grid::new("lms-onboarding-themes")
                .num_columns(3)
                .spacing([8.0, 8.0])
                .show(ui, |ui| {
                    for (index, theme) in ThemeId::ALL.into_iter().enumerate() {
                        if theme_tile(ui, theme, wizard.theme(), palette) {
                            wizard.preview_theme(theme);
                        }
                        if (index + 1) % 3 == 0 {
                            ui.end_row();
                        }
                    }
                });

            if let Some(error) = wizard.error() {
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    let (bar, _) = ui.allocate_exact_size(vec2(3.0, 18.0), Sense::hover());
                    ui.painter().rect_filled(bar, 1, palette.danger);
                    ui.label(RichText::new(error.to_string()).color(palette.text));
                });
            }

            ui.add_space(12.0);
            ui.horizontal(|ui| {
                if action.is_none() && bar_button(ui, "Пропустить", palette, false).clicked()
                {
                    action = Some(WizardAction::Skip);
                }
                if wizard.step().previous().is_some()
                    && action.is_none()
                    && bar_button(ui, "Назад", palette, false).clicked()
                {
                    action = Some(WizardAction::Back);
                }
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let last = wizard.step().is_last();
                    let label = if last { "Готово" } else { "Далее" };
                    if action.is_none() && bar_button(ui, label, palette, last).clicked() {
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

/// One 176x72 theme tile. Returns `true` when it was clicked.
fn theme_tile(ui: &mut Ui, theme: ThemeId, selected: ThemeId, palette: &Palette) -> bool {
    let tile_palette = theme.palette();
    let (rect, response) = ui.allocate_exact_size(vec2(176.0, 72.0), Sense::click());
    let response = response.on_hover_cursor(CursorIcon::PointingHand);

    let border = if theme == selected {
        Stroke::new(2.0, palette.accent)
    } else if response.hovered() {
        Stroke::new(1.0, palette.card_border_hover)
    } else {
        Stroke::new(1.0, palette.card_border)
    };
    let painter = ui.painter();
    painter.rect_filled(rect, CornerRadius::same(8), tile_palette.canvas_bg);
    painter.rect_stroke(rect, CornerRadius::same(8), border, StrokeKind::Inside);

    let mini = egui::Rect::from_min_size(rect.min + vec2(10.0, 16.0), vec2(56.0, 40.0));
    painter.rect_filled(mini, CornerRadius::same(4), tile_palette.card_bg);
    painter.rect_stroke(
        mini,
        CornerRadius::same(4),
        Stroke::new(1.0, tile_palette.card_border),
        StrokeKind::Inside,
    );
    painter.circle_filled(mini.min + vec2(12.0, 13.0), 4.0, tile_palette.accent);
    painter.rect_filled(
        egui::Rect::from_min_size(mini.min + vec2(22.0, 10.0), vec2(24.0, 3.0)),
        1,
        tile_palette.text,
    );
    painter.rect_filled(
        egui::Rect::from_min_size(mini.min + vec2(22.0, 18.0), vec2(18.0, 3.0)),
        1,
        tile_palette.text_weak,
    );

    painter.text(
        pos2(mini.right() + 12.0, rect.center().y),
        Align2::LEFT_CENTER,
        theme.name(),
        FontId::proportional(13.0),
        tile_palette.text,
    );

    response.clicked()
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
