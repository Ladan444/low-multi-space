//! Core domain types shared by every LOW-MULTI-SPACE crate.
//!
//! This crate is deliberately I/O-free: it contains the serializable
//! Obsidian JSON Canvas document model, geometry primitives and the
//! `NodeValue` payload used by the internal data bus.

pub mod canvas;
pub mod config;
pub mod geom;
pub mod ids;
pub mod value;
pub mod workflow;

pub use canvas::{
    CanvasEdge, CanvasFile, CanvasNode, LmsKind, MIN_NODE_HEIGHT, MIN_NODE_WIDTH, NodeSide,
    NodeType, ValidationIssue,
};
pub use geom::{WorldPos, WorldRect};
pub use ids::{IdError, NodeId};
pub use value::{NodeValue, NoteDocument, prompt_context_join};
pub use workflow::{
    NodeKind, NodePorts, PortType, incompatibility_reason, ports_compatible, ports_for,
};
