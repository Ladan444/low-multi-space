//! Adaptive dot/line grid for the infinite canvas.
//!
//! The grid keeps a roughly constant on-screen density: minor cells are
//! multiplied by 5 when they get too dense and divided by 5 when they get too
//! sparse. When minor cells are too small to be legible we only draw the major
//! lines, which keeps vertex counts low at 180 Hz.

use egui::{CornerRadius, Mesh, Painter, Rect, Stroke, StrokeKind, Vec2};
use lms_types::WorldPos;

use crate::camera::Camera;
use crate::palette::Palette;

/// Grid spacing in world units.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GridSpec {
    pub minor: f64,
    pub major: f64,
    /// Draw dots at minor intersections.
    pub draw_minor: bool,
}

const BASE_STEP: f64 = 20.0;
const MIN_SCREEN_SPACING: f64 = 12.0;
const MAX_SCREEN_SPACING: f64 = 100.0;
const MIN_DOT_SPACING: f64 = 18.0;
const MAX_DOTS: usize = 6000;

/// Pick grid spacing for the current zoom level.
pub fn grid_for_zoom(zoom: f32) -> GridSpec {
    let zoom = f64::from(zoom.max(0.001));
    let mut minor = BASE_STEP;
    while minor * zoom < MIN_SCREEN_SPACING {
        minor *= 5.0;
    }
    while minor * zoom > MAX_SCREEN_SPACING {
        minor /= 5.0;
    }
    GridSpec {
        minor,
        major: minor * 5.0,
        draw_minor: minor * zoom >= MIN_DOT_SPACING,
    }
}

/// Paint the visible part of the grid.
pub fn paint(painter: &Painter, rect: Rect, camera: &Camera, palette: &Palette) {
    let spec = grid_for_zoom(camera.zoom());
    let visible = camera.visible_world(rect);
    let zoom = f64::from(camera.zoom());
    if zoom <= 0.0 {
        return;
    }

    // Major lines first (they are few and anchor the composition).
    let major_screen = spec.major * zoom;
    if major_screen >= 4.0 {
        let major = spec.major;
        let start_x = (visible.min.x / major).floor() * major;
        let start_y = (visible.min.y / major).floor() * major;
        let mut x = start_x;
        let mut guard = 0;
        while x <= visible.max.x && guard < 512 {
            let sx = camera.world_to_screen(WorldPos::new(x, 0.0), rect).x;
            painter.line_segment(
                [egui::pos2(sx, rect.top()), egui::pos2(sx, rect.bottom())],
                Stroke::new(1.0, palette.grid_major),
            );
            x += major;
            guard += 1;
        }
        let mut y = start_y;
        guard = 0;
        while y <= visible.max.y && guard < 512 {
            let sy = camera.world_to_screen(WorldPos::new(0.0, y), rect).y;
            painter.line_segment(
                [egui::pos2(rect.left(), sy), egui::pos2(rect.right(), sy)],
                Stroke::new(1.0, palette.grid_major),
            );
            y += major;
            guard += 1;
        }
    }

    if !spec.draw_minor {
        return;
    }

    let minor_count_x = (visible.width() / spec.minor).ceil().max(0.0) as usize;
    let minor_count_y = (visible.height() / spec.minor).ceil().max(0.0) as usize;
    if minor_count_x.saturating_mul(minor_count_y) > MAX_DOTS {
        return;
    }

    let radius = (camera.zoom() * 1.1).clamp(0.6, 1.8);
    let start_x = (visible.min.x / spec.minor).floor() * spec.minor;
    let start_y = (visible.min.y / spec.minor).floor() * spec.minor;
    let dot = palette.grid_dot;
    let mut mesh = Mesh::default();
    let mut y = start_y;
    let mut rows = 0;
    while y <= visible.max.y && rows < 1024 {
        let mut x = start_x;
        let mut cols = 0;
        while x <= visible.max.x && cols < 1024 {
            let p = camera.world_to_screen(WorldPos::new(x, y), rect);
            mesh.add_colored_rect(Rect::from_center_size(p, Vec2::splat(radius * 2.0)), dot);
            x += spec.minor;
            cols += 1;
        }
        y += spec.minor;
        rows += 1;
    }
    if !mesh.is_empty() {
        painter.add(mesh);
    }
}

/// Debug helper: number of dots that would be painted (used in tests).
pub fn dot_budget(rect: Rect, camera: &Camera) -> usize {
    let spec = grid_for_zoom(camera.zoom());
    if !spec.draw_minor {
        return 0;
    }
    let visible = camera.visible_world(rect);
    let nx = (visible.width() / spec.minor).ceil().max(0.0) as usize;
    let ny = (visible.height() / spec.minor).ceil().max(0.0) as usize;
    nx.saturating_mul(ny)
}

/// Subtle inner border for the canvas area.
pub fn paint_canvas_edge(painter: &Painter, rect: Rect, palette: &Palette) {
    painter.rect_stroke(
        rect,
        CornerRadius::ZERO,
        Stroke::new(1.0, palette.canvas_border),
        StrokeKind::Inside,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{Pos2, Vec2};

    fn rect() -> Rect {
        Rect::from_min_size(Pos2::ZERO, Vec2::new(1920.0, 1080.0))
    }

    #[test]
    fn spacing_stays_legible_across_zoom_range() {
        for zoom in [0.05_f32, 0.1, 0.34, 0.5, 1.0, 2.0, 3.0] {
            let spec = grid_for_zoom(zoom);
            let screen = spec.minor * f64::from(zoom);
            assert!(
                (MIN_SCREEN_SPACING..=MAX_SCREEN_SPACING).contains(&screen),
                "zoom {zoom}: {screen}"
            );
            assert!((spec.major - spec.minor * 5.0).abs() < 1e-9);
        }
    }

    #[test]
    fn dots_are_skipped_when_dense() {
        let dense = grid_for_zoom(0.7);
        assert!(!dense.draw_minor, "{dense:?}");
        let comfortable = grid_for_zoom(1.0);
        assert!(comfortable.draw_minor, "{comfortable:?}");
    }

    #[test]
    fn dot_budget_is_bounded_at_min_zoom() {
        let camera = Camera::new(WorldPos::ZERO, 0.05);
        let dots = dot_budget(rect(), &camera);
        assert!(dots <= MAX_DOTS, "{dots}");
    }
}
