//! World <-> screen camera with smooth zoom-to-cursor and fly-to.

use egui::{Pos2, Rect, Vec2};
use lms_types::{WorldPos, WorldRect};

pub const MIN_ZOOM: f32 = 0.05;
pub const MAX_ZOOM: f32 = 3.0;

/// A 2D camera over an infinite canvas.
///
/// `center` is the world position displayed at the viewport center. World
/// units are `f64`, screen units `f32`, which keeps panning precise at large
/// coordinates without costing GPU precision.
#[derive(Debug, Clone)]
pub struct Camera {
    pub center: WorldPos,
    zoom: f32,
    target_zoom: f32,
    anchor_screen: Option<Pos2>,
    anchor_world: WorldPos,
    fly_center: Option<WorldPos>,
    fly_zoom: Option<f32>,
}

impl Default for Camera {
    fn default() -> Self {
        Self::new(WorldPos::ZERO, 1.0)
    }
}

impl Camera {
    pub fn new(center: WorldPos, zoom: f32) -> Self {
        let zoom = zoom.clamp(MIN_ZOOM, MAX_ZOOM);
        Self {
            center,
            zoom,
            target_zoom: zoom,
            anchor_screen: None,
            anchor_world: center,
            fly_center: None,
            fly_zoom: None,
        }
    }

    #[inline]
    pub fn zoom(&self) -> f32 {
        self.zoom
    }

    #[inline]
    pub fn target_zoom(&self) -> f32 {
        self.target_zoom
    }

    pub fn is_animating(&self) -> bool {
        self.fly_center.is_some()
            || self.fly_zoom.is_some()
            || (self.target_zoom - self.zoom).abs() > 0.0005
    }

    pub fn world_to_screen(&self, world: WorldPos, viewport: Rect) -> Pos2 {
        let center = viewport.center();
        let scale = self.zoom as f64;
        Pos2::new(
            center.x + ((world.x - self.center.x) * scale) as f32,
            center.y + ((world.y - self.center.y) * scale) as f32,
        )
    }

    pub fn screen_to_world(&self, screen: Pos2, viewport: Rect) -> WorldPos {
        let center = viewport.center();
        let scale = self.zoom as f64;
        WorldPos::new(
            self.center.x + f64::from(screen.x - center.x) / scale,
            self.center.y + f64::from(screen.y - center.y) / scale,
        )
    }

    /// Screen-space rectangle for a world rectangle (normalized, positive size).
    pub fn world_to_screen_rect(&self, world: WorldRect, viewport: Rect) -> Rect {
        let min = self.world_to_screen(world.min, viewport);
        let max = self.world_to_screen(world.max, viewport);
        Rect::from_min_max(
            Pos2::new(min.x.min(max.x), min.y.min(max.y)),
            Pos2::new(min.x.max(max.x), min.y.max(max.y)),
        )
    }

    /// Visible world rectangle for a viewport (frustum culling).
    pub fn visible_world(&self, viewport: Rect) -> WorldRect {
        let min = self.screen_to_world(viewport.min, viewport);
        let max = self.screen_to_world(viewport.max, viewport);
        WorldRect::from_points(min, max)
    }

    /// Set zoom immediately (used by tests, toolbar presets, restoration).
    pub fn set_zoom_immediate(&mut self, zoom: f32) {
        let zoom = zoom.clamp(MIN_ZOOM, MAX_ZOOM);
        self.zoom = zoom;
        self.target_zoom = zoom;
        self.fly_zoom = None;
        self.anchor_screen = None;
    }

    /// Pan by a screen-space delta (drag direction).
    pub fn pan_screen(&mut self, delta: Vec2) {
        let scale = self.zoom as f64;
        if scale <= 0.0 {
            return;
        }
        self.cancel_flight();
        self.center.x -= f64::from(delta.x) / scale;
        self.center.y -= f64::from(delta.y) / scale;
    }

    /// Jump the camera center without animation (minimap dragging).
    pub fn set_center_immediate(&mut self, center: WorldPos) {
        self.cancel_flight();
        self.center = center;
        self.target_zoom = self.zoom;
        self.anchor_screen = None;
    }

    /// Zoom around a screen anchor (usually the pointer), clamped to
    /// [`MIN_ZOOM`]..=[`MAX_ZOOM`].
    pub fn zoom_by(&mut self, factor: f32, anchor_screen: Pos2, viewport: Rect) {
        if !factor.is_finite() || factor <= 0.0 {
            return;
        }
        self.cancel_flight();
        self.anchor_world = self.screen_to_world(anchor_screen, viewport);
        self.anchor_screen = Some(anchor_screen);
        self.target_zoom = (self.target_zoom * factor).clamp(MIN_ZOOM, MAX_ZOOM);
    }

    /// Smoothly move the camera to a target center and zoom.
    pub fn fly_to(&mut self, center: WorldPos, zoom: f32) {
        let zoom = zoom.clamp(MIN_ZOOM, MAX_ZOOM);
        self.target_zoom = zoom;
        self.fly_center = Some(center);
        self.fly_zoom = Some(zoom);
        self.anchor_screen = None;
    }

    /// Frame `bounds` inside `viewport` with a little padding.
    pub fn fit(&mut self, bounds: WorldRect, viewport: Rect) {
        let vw = viewport.width().max(64.0) as f64;
        let vh = viewport.height().max(64.0) as f64;
        let bw = bounds.width().max(1.0);
        let bh = bounds.height().max(1.0);
        let zoom =
            ((vw / bw).min(vh / bh) * 0.82).clamp(f64::from(MIN_ZOOM), f64::from(MAX_ZOOM)) as f32;
        self.fly_to(bounds.center(), zoom);
    }

    fn cancel_flight(&mut self) {
        self.fly_center = None;
        self.fly_zoom = None;
    }

    /// Advance animations. Returns `true` while another frame is required.
    pub fn update(&mut self, dt: f32, viewport: Rect) -> bool {
        let dt = dt.clamp(0.0, 0.1);
        let smoothing = 1.0 - (-dt * 16.0).exp();
        let mut animating = false;

        if let Some(target) = self.fly_center {
            let dx = target.x - self.center.x;
            let dy = target.y - self.center.y;
            let dist = (dx * dx + dy * dy).sqrt();
            if dist < 0.25 {
                self.center = target;
                self.fly_center = None;
            } else {
                self.center.x += dx * f64::from(smoothing);
                self.center.y += dy * f64::from(smoothing);
                animating = true;
            }
        }

        if let Some(target) = self.fly_zoom {
            let zoom = self.zoom + (target - self.zoom) * smoothing;
            if (target - zoom).abs() < 0.0005 {
                self.zoom = target;
                self.fly_zoom = None;
            } else {
                self.zoom = zoom;
                animating = true;
            }
        } else if (self.target_zoom - self.zoom).abs() > 0.0005 {
            let new_zoom = self.zoom + (self.target_zoom - self.zoom) * smoothing;
            let settled = (self.target_zoom - new_zoom).abs() < 0.001;
            self.zoom = if settled { self.target_zoom } else { new_zoom };
            if let Some(anchor_screen) = self.anchor_screen {
                let viewport_center = viewport.center();
                let offset_x =
                    f64::from(anchor_screen.x - viewport_center.x) / f64::from(self.zoom);
                let offset_y =
                    f64::from(anchor_screen.y - viewport_center.y) / f64::from(self.zoom);
                self.center.x = self.anchor_world.x - offset_x;
                self.center.y = self.anchor_world.y - offset_y;
                if settled {
                    self.anchor_screen = None;
                }
            }
            animating = !settled;
        } else {
            self.zoom = self.target_zoom;
            if self.anchor_screen.take().is_some() {
                animating = false;
            }
        }

        animating
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn viewport() -> Rect {
        Rect::from_min_size(Pos2::new(0.0, 0.0), Vec2::new(1280.0, 800.0))
    }

    fn settle(camera: &mut Camera, viewport: Rect) -> usize {
        for frame in 0..600 {
            if !camera.update(1.0 / 60.0, viewport) {
                return frame;
            }
        }
        panic!("camera did not settle");
    }

    #[test]
    fn round_trips_world_and_screen() {
        let mut camera = Camera::new(WorldPos::new(120.0, -55.5), 1.7);
        camera.set_zoom_immediate(1.7);
        let viewport = viewport();
        let world = WorldPos::new(333.25, -128.75);
        let screen = camera.world_to_screen(world, viewport);
        let back = camera.screen_to_world(screen, viewport);
        assert!((back.x - world.x).abs() < 1e-3);
        assert!((back.y - world.y).abs() < 1e-3);
    }

    #[test]
    fn zoom_is_clamped() {
        let mut camera = Camera::default();
        let viewport = viewport();
        camera.zoom_by(1e6, viewport.center(), viewport);
        assert_eq!(camera.target_zoom(), MAX_ZOOM);
        camera.zoom_by(1e-9, viewport.center(), viewport);
        assert_eq!(camera.target_zoom(), MIN_ZOOM);
    }

    #[test]
    fn zoom_keeps_pointer_anchor_fixed() {
        let viewport = viewport();
        let mut camera = Camera::new(WorldPos::new(50.0, -20.0), 1.0);
        let anchor = Pos2::new(1050.0, 640.0);
        let world_under_cursor = camera.screen_to_world(anchor, viewport);
        camera.zoom_by(2.4, anchor, viewport);
        settle(&mut camera, viewport);
        let after = camera.screen_to_world(anchor, viewport);
        assert!((after.x - world_under_cursor.x).abs() < 1e-3, "{after:?}");
        assert!((after.y - world_under_cursor.y).abs() < 1e-3, "{after:?}");
        assert!((camera.zoom() - 2.4).abs() < 1e-3);
    }

    #[test]
    fn pan_moves_center_in_world_units() {
        let mut camera = Camera::new(WorldPos::ZERO, 2.0);
        camera.pan_screen(Vec2::new(100.0, -50.0));
        assert!((camera.center.x + 50.0).abs() < 1e-9);
        assert!((camera.center.y - 25.0).abs() < 1e-9);
    }

    #[test]
    fn fit_frames_bounds_and_clamps_zoom() {
        let viewport = viewport();
        let mut camera = Camera::default();
        let bounds = WorldRect::from_xywh(-400.0, -300.0, 1600.0, 1000.0);
        camera.fit(bounds, viewport);
        settle(&mut camera, viewport);
        assert!(camera.zoom() >= MIN_ZOOM && camera.zoom() <= MAX_ZOOM);
        let tl = camera.world_to_screen(bounds.min, viewport);
        let br = camera.world_to_screen(bounds.max, viewport);
        assert!(tl.x >= 0.0 && tl.y >= 0.0, "{tl:?}");
        assert!(
            br.x <= viewport.width() && br.y <= viewport.height(),
            "{br:?}"
        );
    }

    #[test]
    fn visible_world_covers_viewport() {
        let viewport = viewport();
        let camera = Camera::new(WorldPos::new(10.0, 20.0), 0.5);
        let visible = camera.visible_world(viewport);
        let center = camera.screen_to_world(viewport.center(), viewport);
        assert!(visible.contains(center));
        assert!((visible.width() - f64::from(viewport.width()) / 0.5).abs() < 1e-3);
    }
}
