//! Semantic zoom levels.

/// Level of detail based on camera zoom.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default, Hash)]
pub enum Lod {
    /// `zoom < 0.35`: pure painter blocks, no widgets.
    #[default]
    Zero,
    /// `0.35 <= zoom < 0.85`: painted card with title and text snippet.
    One,
    /// `zoom >= 0.85`: interactive widgets (editors, markdown preview).
    Two,
}

pub const LOD_ONE_ZOOM: f32 = 0.35;
pub const LOD_TWO_ZOOM: f32 = 0.85;

impl Lod {
    pub fn from_zoom(zoom: f32) -> Self {
        if zoom < LOD_ONE_ZOOM {
            Self::Zero
        } else if zoom < LOD_TWO_ZOOM {
            Self::One
        } else {
            Self::Two
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Zero => "LOD 0",
            Self::One => "LOD 1",
            Self::Two => "LOD 2",
        }
    }

    /// True when full interactive widgets should be shown.
    pub fn interactive(self) -> bool {
        self == Self::Two
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn thresholds_are_exact() {
        assert_eq!(Lod::from_zoom(0.05), Lod::Zero);
        assert_eq!(Lod::from_zoom(0.349), Lod::Zero);
        assert_eq!(Lod::from_zoom(0.35), Lod::One);
        assert_eq!(Lod::from_zoom(0.849), Lod::One);
        assert_eq!(Lod::from_zoom(0.85), Lod::Two);
        assert_eq!(Lod::from_zoom(3.0), Lod::Two);
    }

    #[test]
    fn only_top_lod_is_interactive() {
        assert!(!Lod::Zero.interactive());
        assert!(!Lod::One.interactive());
        assert!(Lod::Two.interactive());
    }
}
