//! Run scheduler: one run per trigger, parallel independent branches,
//! cancellation that also stops child processes.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use lms_types::{CanvasFile, NodeId, NodeValue};
use lms_vault::{Vault, WriteSuppressionRegistry};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

use crate::graph::WorkflowGraph;
use crate::nodes::{self, NodeEnv, NodeError};
use crate::time;

/// Sequence for run tags, so two runs in the same millisecond stay distinct.
static RUN_SEQUENCE: AtomicU64 = AtomicU64::new(0);

/// Status of a node inside a run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum NodeStatus {
    #[default]
    Idle,
    Running,
    Success,
    Error,
}

impl NodeStatus {
    pub fn label(self) -> &'static str {
        match self {
            Self::Idle => "Idle",
            Self::Running => "Running",
            Self::Success => "Done",
            Self::Error => "Error",
        }
    }
}

/// One status transition reported to the UI.
#[derive(Debug, Clone)]
pub struct NodeReport {
    pub node: NodeId,
    pub status: NodeStatus,
    pub message: Option<String>,
    pub duration_ms: Option<u64>,
}

/// Receives everything the run produces. Implemented by the app core, which
/// forwards it to the render thread through the bounded event channel.
pub trait RunObserver: Send + Sync {
    fn node_report(&self, report: &NodeReport);
    fn node_line(&self, node: &NodeId, line: &str, stderr: bool);
    fn node_started(&self, node: &NodeId, pid: Option<u32>);
    fn card_written(&self, rel_path: &str, x: f64, y: f64);
    fn run_warning(&self, message: &str);
}

/// What to run.
#[derive(Debug, Clone)]
pub struct RunRequest {
    pub vault_root: PathBuf,
    pub doc: CanvasFile,
    pub trigger: NodeId,
}

/// Final result of a run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunOutcome {
    Success { nodes: usize, duration_ms: u64 },
    Failed { message: String },
    Cancelled,
}

type NodeResult = Result<(NodeId, Result<NodeValue, NodeError>, u64), tokio::task::JoinError>;

/// Execute the subgraph reachable from `request.trigger`.
pub async fn run_workflow(
    request: RunRequest,
    observer: Arc<dyn RunObserver>,
    cancel: CancellationToken,
) -> RunOutcome {
    let started = Instant::now();
    let graph = match WorkflowGraph::build(&request.doc) {
        Ok(graph) => graph,
        Err(error) => {
            return RunOutcome::Failed {
                message: format!("Валидация: {error}"),
            };
        }
    };
    if let Err(error) = graph.validate_run(&request.trigger) {
        return RunOutcome::Failed {
            message: format!("Валидация: {error}"),
        };
    }
    let unreachable = graph.unreachable(&request.trigger);
    if !unreachable.is_empty() {
        observer.run_warning(&format!(
            "{} нод(ы) не достижимы от Trigger и не запускались",
            unreachable.len()
        ));
    }

    let vault = match Vault::open(&request.vault_root) {
        Ok(vault) => vault,
        Err(error) => {
            return RunOutcome::Failed {
                message: format!("Vault: {error}"),
            };
        }
    };
    let env = Arc::new(NodeEnv::new(
        vault,
        Arc::new(WriteSuppressionRegistry::new()),
    ));

    let run_nodes = graph.reachable_from(&request.trigger);
    let run_set: HashSet<NodeId> = run_nodes.iter().cloned().collect();
    // Only predecessors inside the run count. A card that feeds this node but
    // is not reachable from the trigger will never run, so waiting for it
    // would deadlock the branch.
    let mut indegree: HashMap<NodeId, usize> = run_nodes
        .iter()
        .map(|id| {
            let pending = graph
                .predecessors(id)
                .into_iter()
                .filter(|pred| run_set.contains(pred))
                .count();
            (id.clone(), pending)
        })
        .collect();
    let mut ready: Vec<NodeId> = run_nodes
        .iter()
        .filter(|id| indegree.get(*id).copied().unwrap_or(0) == 0)
        .cloned()
        .collect();
    let mut values: HashMap<NodeId, NodeValue> = HashMap::new();
    let mut set: JoinSet<(NodeId, Result<NodeValue, NodeError>, u64)> = JoinSet::new();
    // Unique per run: two runs of one trigger must not overwrite each other's
    // log file.
    let run_tag = format!(
        "{}-{}-{}",
        request.trigger.as_str(),
        time::unix_ms_now(),
        RUN_SEQUENCE.fetch_add(1, Ordering::Relaxed)
    );

    while !ready.is_empty() || !set.is_empty() {
        while let Some(id) = ready.pop() {
            let Some(node) = graph.node(&id) else {
                continue;
            };
            let inputs: Vec<NodeValue> = graph
                .predecessors(&id)
                .into_iter()
                .filter_map(|pred| values.get(&pred).cloned())
                .collect();
            observer.node_report(&NodeReport {
                node: id.clone(),
                status: NodeStatus::Running,
                message: None,
                duration_ms: None,
            });
            let canvas_node = node.node.clone();
            let task_env = Arc::clone(&env);
            let task_observer = Arc::clone(&observer);
            let token = cancel.clone();
            let tag = run_tag.clone();
            let task_id = id.clone();
            set.spawn(async move {
                let started = Instant::now();
                let result = nodes::execute(
                    &canvas_node,
                    inputs,
                    &task_env,
                    &task_observer,
                    &token,
                    &tag,
                )
                .await;
                (task_id, result, nodes::elapsed_ms(started))
            });
        }
        if set.is_empty() {
            break;
        }

        let joined: NodeResult = tokio::select! {
            _ = cancel.cancelled() => {
                drain(&mut set).await;
                return RunOutcome::Cancelled;
            }
            joined = set.join_next() => match joined {
                Some(joined) => joined,
                None => break,
            },
        };

        match joined {
            Ok((id, Ok(value), duration_ms)) => {
                observer.node_report(&NodeReport {
                    node: id.clone(),
                    status: NodeStatus::Success,
                    message: None,
                    duration_ms: Some(duration_ms),
                });
                values.insert(id.clone(), value);
                for successor in graph.successors(&id) {
                    if let Some(degree) = indegree.get_mut(&successor) {
                        *degree = degree.saturating_sub(1);
                        if *degree == 0 {
                            ready.push(successor);
                        }
                    }
                }
            }
            Ok((id, Err(error), duration_ms)) => {
                observer.node_report(&NodeReport {
                    node: id.clone(),
                    status: NodeStatus::Error,
                    message: Some(error.to_string()),
                    duration_ms: Some(duration_ms),
                });
                // Stop sibling branches and their child processes.
                cancel.cancel();
                drain(&mut set).await;
                return RunOutcome::Failed {
                    message: format!("{id}: {error}"),
                };
            }
            Err(join_error) => {
                cancel.cancel();
                drain(&mut set).await;
                return RunOutcome::Failed {
                    message: format!("задача ноды упала: {join_error}"),
                };
            }
        }
    }

    if cancel.is_cancelled() {
        return RunOutcome::Cancelled;
    }
    RunOutcome::Success {
        nodes: run_nodes.len(),
        duration_ms: nodes::elapsed_ms(started),
    }
}

/// Wait for running nodes to observe the cancellation (and kill their
/// process trees) instead of aborting them mid-cleanup.
async fn drain(set: &mut JoinSet<(NodeId, Result<NodeValue, NodeError>, u64)>) {
    while set.join_next().await.is_some() {}
}
