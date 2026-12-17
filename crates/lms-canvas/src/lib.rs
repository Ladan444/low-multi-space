//! Infinite spatial canvas: camera, adaptive grid, semantic zoom (LOD 0/1/2),
//! frustum culling, selection/marquee, card drag & resize, minimap and
//! scratchpad/markdown card widgets.
//!
//! The crate is UI-only: it never performs file I/O.

mod camera;
mod card;
mod grid;
mod history;
mod links;
mod lod;
pub mod minimap;
mod palette;
mod state;

pub use camera::{Camera, MAX_ZOOM, MIN_ZOOM};
pub use card::{
    CardMenuCommand, CardMode, CardOutcome, CardRuntime, CardWorkflowState, RunnerRuntime,
    TerminalView, WorkflowView,
};
pub use grid::{GridSpec, dot_budget, grid_for_zoom};
pub use history::{Change, Direction, EditKind, History, HistoryReport};
pub use links::{PortKind, curve_points, distance_to_curve, port_pos};
pub use lod::{LOD_ONE_ZOOM, LOD_TWO_ZOOM, Lod};
pub use minimap::{map_to_world, padded_world, world_to_map};
pub use palette::{Palette, ThemeId};
pub use state::{CanvasClipboard, CanvasRequest, CanvasState, CanvasStats};
