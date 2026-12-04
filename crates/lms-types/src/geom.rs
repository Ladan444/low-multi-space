//! World-space geometry.
//!
//! Canvas coordinates are stored as `f64` so that panning across a very large
//! (effectively infinite) plane keeps sub-pixel precision. Screen-space
//! conversion happens in `lms-canvas`.

/// A point in world space (f64, canvas units).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WorldPos {
    pub x: f64,
    pub y: f64,
}

impl WorldPos {
    pub const ZERO: Self = Self { x: 0.0, y: 0.0 };

    #[inline]
    pub const fn new(x: f64, y: f64) -> Self {
        Self { x, y }
    }

    #[inline]
    pub fn distance(self, other: Self) -> f64 {
        ((self.x - other.x).powi(2) + (self.y - other.y).powi(2)).sqrt()
    }
}

/// An axis-aligned rectangle in world space.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WorldRect {
    pub min: WorldPos,
    pub max: WorldPos,
}

impl WorldRect {
    /// Build a rectangle from an origin and a size, normalizing negative sizes.
    pub fn from_xywh(x: f64, y: f64, width: f64, height: f64) -> Self {
        let (x1, x2) = if width >= 0.0 {
            (x, x + width)
        } else {
            (x + width, x)
        };
        let (y1, y2) = if height >= 0.0 {
            (y, y + height)
        } else {
            (y + height, y)
        };
        Self {
            min: WorldPos::new(x1, y1),
            max: WorldPos::new(x2, y2),
        }
    }

    /// Build a normalized rectangle from two arbitrary corners.
    pub fn from_points(a: WorldPos, b: WorldPos) -> Self {
        Self {
            min: WorldPos::new(a.x.min(b.x), a.y.min(b.y)),
            max: WorldPos::new(a.x.max(b.x), a.y.max(b.y)),
        }
    }

    pub fn width(&self) -> f64 {
        self.max.x - self.min.x
    }

    pub fn height(&self) -> f64 {
        self.max.y - self.min.y
    }

    pub fn center(&self) -> WorldPos {
        WorldPos::new(
            (self.min.x + self.max.x) * 0.5,
            (self.min.y + self.max.y) * 0.5,
        )
    }

    pub fn is_finite(&self) -> bool {
        self.min.x.is_finite()
            && self.min.y.is_finite()
            && self.max.x.is_finite()
            && self.max.y.is_finite()
    }

    /// Strict intersection test (touching edges do not count).
    pub fn intersects(&self, other: &Self) -> bool {
        self.min.x < other.max.x
            && self.max.x > other.min.x
            && self.min.y < other.max.y
            && self.max.y > other.min.y
    }

    pub fn contains(&self, point: WorldPos) -> bool {
        point.x >= self.min.x
            && point.x <= self.max.x
            && point.y >= self.min.y
            && point.y <= self.max.y
    }

    /// Smallest rectangle containing both.
    pub fn union(&self, other: &Self) -> Self {
        Self {
            min: WorldPos::new(self.min.x.min(other.min.x), self.min.y.min(other.min.y)),
            max: WorldPos::new(self.max.x.max(other.max.x), self.max.y.max(other.max.y)),
        }
    }

    /// Grow the rectangle by `margin` world units on every side.
    pub fn expand(&self, margin: f64) -> Self {
        Self {
            min: WorldPos::new(self.min.x - margin, self.min.y - margin),
            max: WorldPos::new(self.max.x + margin, self.max.y + margin),
        }
    }

    pub fn translate(&mut self, dx: f64, dy: f64) {
        self.min.x += dx;
        self.min.y += dy;
        self.max.x += dx;
        self.max.y += dy;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rect_normalizes_negative_sizes() {
        let rect = WorldRect::from_xywh(10.0, 20.0, -4.0, -6.0);
        assert_eq!(rect.min, WorldPos::new(6.0, 14.0));
        assert_eq!(rect.max, WorldPos::new(10.0, 20.0));
        assert_eq!(rect.width(), 4.0);
        assert_eq!(rect.height(), 6.0);
    }

    #[test]
    fn intersection_and_union() {
        let a = WorldRect::from_xywh(0.0, 0.0, 10.0, 10.0);
        let b = WorldRect::from_xywh(5.0, 5.0, 10.0, 10.0);
        let c = WorldRect::from_xywh(20.0, 20.0, 5.0, 5.0);
        assert!(a.intersects(&b));
        assert!(!a.intersects(&c));
        let union = a.union(&c);
        assert_eq!(union.min, WorldPos::new(0.0, 0.0));
        assert_eq!(union.max, WorldPos::new(25.0, 25.0));
    }

    #[test]
    fn contains_and_expand() {
        let rect = WorldRect::from_xywh(0.0, 0.0, 100.0, 50.0);
        assert!(rect.contains(WorldPos::new(50.0, 25.0)));
        assert!(!rect.contains(WorldPos::new(-1.0, 25.0)));
        let grown = rect.expand(10.0);
        assert!(grown.contains(WorldPos::new(-10.0, -10.0)));
    }
}
