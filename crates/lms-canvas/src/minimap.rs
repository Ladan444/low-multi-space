//! Interactive minimap in the bottom-right corner.
//!
//! Clicking or dragging inside the minimap re-centers the camera; the current
//! viewport is drawn as an accent frame.

use std::collections::BTreeSet;

use egui::{
    Color32, CornerRadius, CursorIcon, Painter, Pos2, Rect, Response, Sense, Stroke, StrokeKind,
    Ui, pos2, vec2,
};
use lms_types::{CanvasFile, NodeId, NodeType, WorldPos, WorldRect};

use crate::camera::Camera;
use crate::palette::Palette;

const MARGIN: f32 = 14.0;

/// Compute the minimap rectangle, or `None` if the canvas is too small.
pub fn rect_for(canvas: Rect, enabled: bool) -> Option<Rect> {
    if !enabled || canvas.width() < 380.0 || canvas.height() < 280.0 {
        return None;
    }
    let width = (canvas.width() * 0.18).clamp(180.0, 260.0);
    let height = width * 0.62;
    Some(Rect::from_min_size(
        pos2(
            canvas.right() - width - MARGIN,
            canvas.bottom() - height - MARGIN,
        ),
        vec2(width, height),
    ))
}

/// Expand `bounds` to the aspect ratio of `map` (plus a small margin).
pub fn padded_world(bounds: WorldRect, map: Rect) -> WorldRect {
    let aspect = f64::from(map.width().max(1.0) / map.height().max(1.0));
    let mut width = bounds.width().max(1.0);
    let mut height = bounds.height().max(1.0);
    if width / height < aspect {
        width = height * aspect;
    } else {
        height = width / aspect;
    }
    let center = bounds.center();
    let margin = 1.12;
    WorldRect::from_xywh(
        center.x - width * margin * 0.5,
        center.y - height * margin * 0.5,
        width * margin,
        height * margin,
    )
}

pub fn world_to_map(world: WorldRect, map: Rect, point: WorldPos) -> Pos2 {
    let w = world.width().max(1e-9);
    let h = world.height().max(1e-9);
    pos2(
        map.left() + ((point.x - world.min.x) / w) as f32 * map.width(),
        map.top() + ((point.y - world.min.y) / h) as f32 * map.height(),
    )
}

pub fn map_to_world(world: WorldRect, map: Rect, point: Pos2) -> WorldPos {
    let w = map.width().max(1e-6);
    let h = map.height().max(1e-6);
    WorldPos::new(
        world.min.x + f64::from(point.x - map.left()) / f64::from(w) * world.width(),
        world.min.y + f64::from(point.y - map.top()) / f64::from(h) * world.height(),
    )
}

/// Paint the minimap and return its interaction response.
#[allow(clippy::too_many_arguments)]
pub fn show(
    painter: &Painter,
    ui: &mut Ui,
    map_rect: Rect,
    doc: &CanvasFile,
    camera: &Camera,
    viewport: Rect,
    palette: &Palette,
    selection: &BTreeSet<NodeId>,
) -> Response {
    let response = ui.interact(
        map_rect,
        ui.scope_id().with("lms-minimap"),
        Sense::click_and_drag(),
    );
    if response.hovered() || response.dragged() {
        ui.ctx().set_cursor_icon(CursorIcon::Crosshair);
    }

    let painter = painter.with_clip_rect(map_rect);
    painter.rect_filled(map_rect, CornerRadius::same(8), palette.minimap_bg);
    painter.rect_stroke(
        map_rect,
        CornerRadius::same(8),
        Stroke::new(1.0, palette.minimap_border),
        StrokeKind::Inside,
    );

    let inner = map_rect.shrink(6.0);
    if inner.width() < 20.0 || inner.height() < 16.0 {
        return response;
    }

    let view = camera.visible_world(viewport);
    let world = padded_world(doc.bounds().unwrap_or(view), inner);

    for node in &doc.nodes {
        let rect = node.world_rect();
        let min = world_to_map(world, inner, rect.min);
        let max = world_to_map(world, inner, rect.max);
        let mapped = Rect::from_min_max(min, max);
        if !mapped.intersects(inner) {
            continue;
        }
        let color = if node.node_type == NodeType::Group {
            palette.minimap_group
        } else if selection.contains(&node.id) {
            palette.accent
        } else if node.is_scratchpad() {
            palette.accent_scratch
        } else {
            palette.minimap_node
        };
        painter.rect_filled(mapped.intersect(inner), CornerRadius::same(1), color);
    }

    let view_min = world_to_map(world, inner, view.min);
    let view_max = world_to_map(world, inner, view.max);
    let view_rect = Rect::from_min_max(view_min, view_max);
    painter.rect_stroke(
        view_rect.intersect(inner),
        CornerRadius::same(2),
        Stroke::new(1.5, palette.minimap_viewport),
        StrokeKind::Inside,
    );

    // Corner ticks for an industrial feel.
    let tick = Color32::from_rgba_unmultiplied(124, 140, 255, 120);
    painter.line_segment(
        [
            pos2(map_rect.left() + 6.0, map_rect.top() + 6.0),
            pos2(map_rect.left() + 18.0, map_rect.top() + 6.0),
        ],
        Stroke::new(1.0, tick),
    );
    painter.line_segment(
        [
            pos2(map_rect.left() + 6.0, map_rect.top() + 6.0),
            pos2(map_rect.left() + 6.0, map_rect.top() + 18.0),
        ],
        Stroke::new(1.0, tick),
    );

    response
}

/// Camera center targeted by a minimap pointer position.
pub fn target_center(
    map_rect: Rect,
    doc: &CanvasFile,
    camera: &Camera,
    viewport: Rect,
    pointer: Pos2,
) -> WorldPos {
    let inner = map_rect.shrink(6.0);
    let view = camera.visible_world(viewport);
    let world = padded_world(doc.bounds().unwrap_or(view), inner);
    map_to_world(world, inner, pointer)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn map() -> Rect {
        Rect::from_min_size(pos2(100.0, 200.0), vec2(220.0, 140.0))
    }

    #[test]
    fn world_map_round_trip() {
        let world = WorldRect::from_xywh(-500.0, -300.0, 1600.0, 1000.0);
        let map = map();
        for point in [
            WorldPos::new(-500.0, -300.0),
            WorldPos::new(0.0, 0.0),
            WorldPos::new(1100.0, 700.0),
        ] {
            let screen = world_to_map(world, map, point);
            let back = map_to_world(world, map, screen);
            assert!((back.x - point.x).abs() < 1e-3, "{back:?} vs {point:?}");
            assert!((back.y - point.y).abs() < 1e-3);
        }
    }

    #[test]
    fn padded_world_matches_map_aspect() {
        let map = map();
        let bounds = WorldRect::from_xywh(0.0, 0.0, 400.0, 900.0);
        let world = padded_world(bounds, map);
        let map_aspect = f64::from(map.width() / map.height());
        let world_aspect = world.width() / world.height();
        assert!((map_aspect - world_aspect).abs() < 1e-6);
        assert!(world.width() >= bounds.width());
        assert!(world.height() >= bounds.height());
    }

    #[test]
    fn minimap_hidden_on_small_canvas() {
        let small = Rect::from_min_size(Pos2::ZERO, vec2(320.0, 240.0));
        assert!(rect_for(small, true).is_none());
        let big = Rect::from_min_size(Pos2::ZERO, vec2(1920.0, 1080.0));
        let rect = rect_for(big, true).expect("minimap");
        assert!(rect.right() < big.right());
        assert!(rect.bottom() < big.bottom());
        assert!(rect_for(big, false).is_none());
    }
}
