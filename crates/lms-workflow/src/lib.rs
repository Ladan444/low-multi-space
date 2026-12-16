//! Zero-MCP workflow engine: typed `NodeValue` packets, a validated
//! `StableDiGraph` and a Tokio scheduler with cancellation.
//!
//! Execution is run-based, not streaming: a trigger starts one run of the
//! subgraph reachable from it, every node emits exactly one packet when it
//! finishes, and only final packets travel along the links. Live command
//! output is streamed to the node card only.

mod bus;
pub mod demo;
pub mod engine;
pub mod graph;
pub mod nodes;
pub mod time;

pub use bus::{NodeEvent, WorkflowBus};
pub use engine::{NodeReport, NodeStatus, RunObserver, RunOutcome, RunRequest, run_workflow};
pub use graph::{GraphError, WorkflowGraph, WorkflowNode};
pub use nodes::NodeError;
