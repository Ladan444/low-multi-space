//! Card ports and the Bezier links drawn between them.
//!
//! Ports are pure geometry: every non-group card exposes an input port on its
//! left edge and an output port on its right edge, both centred vertically.
//! Links never execute anything — they are a visual/spatial relation stored in
//! the `.canvas` file.

use egui::{Color32, Painter, Pos2, Rect, Stroke, Vec2, pos2};
use lms_types::{CanvasNode, NodeSide};

/// Radius of a drawn port, in screen pixels.
pub const PORT_RADIUS: f32 = 4.5;
/// Radius of the invisible port hit area, in screen pixels.
pub const PORT_HIT_RADIUS: f32 = 11.0;
/// Maximum distance between a click and a curve that still selects a link.
pub const EDGE_HIT_DISTANCE: f32 = 8.0;
const CURVE_SEGMENTS: usize = 28;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PortKind {
    Input,
    Output,
}

impl PortKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Input => "вход",
            Self::Output => "выход",
        }
    }

    pub fn side(self) -> NodeSide {
        match self {
            Self::Input => NodeSide::Left,
            Self::Output => NodeSide::Right,
        }
    }
}

/// Whether a card shows ports at all.
pub fn node_has_ports(node: &CanvasNode) -> bool {
    node.node_type != lms_types::NodeType::Group
}

/// Short type label shown when a port is hovered.
pub fn node_port_label(node: &CanvasNode) -> &'static str {
    if node.is_scratchpad() {
        "scratchpad"
    } else if node.is_terminal() {
        "terminal"
    } else if node.is_runner() {
        "runner"
    } else {
        match node.node_type {
            lms_types::NodeType::File => "note",
            lms_types::NodeType::Link => "link",
            lms_types::NodeType::Text => "text",
            lms_types::NodeType::Group => "group",
        }
    }
}

pub fn port_pos(rect: Rect, kind: PortKind) -> Pos2 {
    match kind {
        PortKind::Input => rect.left_center(),
        PortKind::Output => rect.right_center(),
    }
}

/// Anchor point for a stored side, falling back to the horizontal centre.
pub fn side_pos(rect: Rect, side: NodeSide) -> Pos2 {
    match side {
        NodeSide::Top => rect.center_top(),
        NodeSide::Right => rect.right_center(),
        NodeSide::Bottom => rect.center_bottom(),
        NodeSide::Left => rect.left_center(),
    }
}

/// Control points of the link curve between two ports.
pub fn curve_points(from: Pos2, to: Pos2) -> [Pos2; 4] {
    let distance = (to.x - from.x).abs().max(60.0) * 0.5;
    let offset = distance.min(260.0);
    [
        from,
        pos2(from.x + offset, from.y),
        pos2(to.x - offset, to.y),
        to,
    ]
}

pub fn cubic_at(points: [Pos2; 4], t: f32) -> Pos2 {
    let t = t.clamp(0.0, 1.0);
    let u = 1.0 - t;
    let (a, b, c, d) = (u * u * u, 3.0 * u * u * t, 3.0 * u * t * t, t * t * t);
    let x = a * points[0].x + b * points[1].x + c * points[2].x + d * points[3].x;
    let y = a * points[0].y + b * points[1].y + c * points[2].y + d * points[3].y;
    pos2(x, y)
}

/// Distance from `point` to the curve, in screen pixels. Allocation free so
/// it can run for every edge on every frame.
pub fn distance_to_curve(points: [Pos2; 4], point: Pos2) -> f32 {
    let mut best = f32::INFINITY;
    let mut previous = points[0];
    for step in 1..=CURVE_SEGMENTS {
        let current = cubic_at(points, step as f32 / CURVE_SEGMENTS as f32);
        best = best.min(distance_to_segment(point, previous, current));
        previous = current;
    }
    best
}

/// Nearest sampled point on the curve and the distance to it.
pub fn closest_point(points: [Pos2; 4], point: Pos2) -> (Pos2, f32) {
    let mut best = (points[0], f32::INFINITY);
    for step in 0..=CURVE_SEGMENTS {
        let candidate = cubic_at(points, step as f32 / CURVE_SEGMENTS as f32);
        let distance = (point - candidate).length();
        if distance < best.1 {
            best = (candidate, distance);
        }
    }
    best
}

fn distance_to_segment(point: Pos2, a: Pos2, b: Pos2) -> f32 {
    let ab = b - a;
    let length_sq = ab.length_sq();
    if length_sq <= f32::EPSILON {
        return (point - a).length();
    }
    let t = ((point - a).dot(ab) / length_sq).clamp(0.0, 1.0);
    let projection = a + ab * t;
    (point - projection).length()
}

pub fn paint_edge(painter: &Painter, points: [Pos2; 4], color: Color32, width: f32) {
    let shape = egui::epaint::CubicBezierShape::from_points_stroke(
        points,
        false,
        Color32::TRANSPARENT,
        Stroke::new(width, color),
    );
    painter.add(shape);
}

/// Small arrow head at the input end of a link.
pub fn paint_arrow(painter: &Painter, points: [Pos2; 4], color: Color32) {
    let tip = points[3];
    let direction = tip - cubic_at(points, 0.96);
    if direction.length_sq() <= f32::EPSILON {
        return;
    }
    let direction = direction.normalized();
    let back = tip - direction * 9.0;
    let normal = Vec2::new(-direction.y, direction.x) * 4.0;
    painter.add(egui::Shape::convex_polygon(
        vec![tip, back + normal, back - normal],
        color,
        Stroke::NONE,
    ));
}

pub fn paint_port(painter: &Painter, center: Pos2, kind: PortKind, color: Color32, hovered: bool) {
    let radius = if hovered {
        PORT_RADIUS + 1.6
    } else {
        PORT_RADIUS
    };
    painter.circle_filled(
        center,
        radius + 1.5,
        Color32::from_rgba_unmultiplied(0, 0, 0, 120),
    );
    painter.circle_filled(center, radius, color);
    if hovered {
        painter.circle_stroke(
            center,
            radius + 4.0,
            Stroke::new(1.5, Color32::from_white_alpha(150)),
        );
    } else {
        let _ = kind;
    }
}

/// Screen-space hit area of a port.
pub fn port_hit_rect(center: Pos2) -> Rect {
    Rect::from_center_size(center, Vec2::splat(PORT_HIT_RADIUS * 2.0))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect() -> Rect {
        Rect::from_min_size(pos2(10.0, 20.0), Vec2::new(200.0, 100.0))
    }

    #[test]
    fn ports_sit_on_the_horizontal_edges() {
        let rect = rect();
        assert_eq!(port_pos(rect, PortKind::Input), pos2(10.0, 70.0));
        assert_eq!(port_pos(rect, PortKind::Output), pos2(210.0, 70.0));
        assert_eq!(side_pos(rect, NodeSide::Left), pos2(10.0, 70.0));
        assert_eq!(side_pos(rect, NodeSide::Right), pos2(210.0, 70.0));
        assert_eq!(side_pos(rect, NodeSide::Top), pos2(110.0, 20.0));
        assert_eq!(side_pos(rect, NodeSide::Bottom), pos2(110.0, 120.0));
    }

    #[test]
    fn curve_starts_and_ends_on_the_ports() {
        let from = pos2(210.0, 70.0);
        let to = pos2(400.0, 150.0);
        let points = curve_points(from, to);
        assert_eq!(points[0], from);
        assert_eq!(points[3], to);
        assert!(
            points[1].x > from.x,
            "control point must leave to the right"
        );
        assert!(
            points[2].x < to.x,
            "control point must arrive from the left"
        );
        assert_eq!(cubic_at(points, 0.0), from);
        assert_eq!(cubic_at(points, 1.0), to);
    }

    #[test]
    fn curve_hit_testing_measures_distance() {
        let from = pos2(0.0, 0.0);
        let to = pos2(200.0, 0.0);
        let points = curve_points(from, to);
        let on_curve = cubic_at(points, 0.5);
        assert!(distance_to_curve(points, on_curve) < 0.5);
        assert!(distance_to_curve(points, pos2(100.0, 40.0)) > EDGE_HIT_DISTANCE);
        assert!(distance_to_curve(points, pos2(100.0, 4.0)) < EDGE_HIT_DISTANCE);
    }

    #[test]
    fn closest_point_finds_the_curve_sample() {
        let from = pos2(0.0, 0.0);
        let to = pos2(200.0, 0.0);
        let points = curve_points(from, to);
        let middle = cubic_at(points, 0.5);
        let (nearest, distance) = closest_point(points, middle + Vec2::new(0.0, 6.0));
        assert!(distance <= 6.5, "{distance}");
        assert!(
            (nearest - middle).length() <= 12.0,
            "{nearest:?} vs {middle:?}"
        );
    }

    #[test]
    fn port_hit_rect_is_centred_on_the_port() {
        let center = pos2(12.0, 34.0);
        let rect = port_hit_rect(center);
        assert_eq!(rect.center(), center);
        assert_eq!(rect.width(), PORT_HIT_RADIUS * 2.0);
    }
}
