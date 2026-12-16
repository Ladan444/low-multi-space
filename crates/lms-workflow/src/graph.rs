//! Canvas → workflow graph projection and pre-run validation.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;

use lms_types::{
    CanvasFile, CanvasNode, NodeId, NodeKind, NodePorts, incompatibility_reason, ports_compatible,
    ports_for,
};
use petgraph::Direction;
use petgraph::algo::{is_cyclic_directed, tarjan_scc};
use petgraph::stable_graph::{NodeIndex, StableDiGraph};

/// A card that participates in a run.
#[derive(Debug, Clone)]
pub struct WorkflowNode {
    pub id: NodeId,
    pub ports: NodePorts,
    pub node: CanvasNode,
}

/// Projection of the canvas into an executable graph.
///
/// Cards that are not workflow nodes (terminal, groups, link cards) are simply
/// absent: links to them stay visual and are ignored by the engine.
pub struct WorkflowGraph {
    graph: StableDiGraph<WorkflowNode, ()>,
    index: HashMap<NodeId, NodeIndex>,
}

impl fmt::Debug for WorkflowGraph {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WorkflowGraph")
            .field("nodes", &self.graph.node_count())
            .field("edges", &self.graph.edge_count())
            .finish()
    }
}

/// Why a canvas cannot be executed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GraphError {
    MissingTrigger(NodeId),
    NotATrigger(NodeId),
    EmptyRun(NodeId),
    MissingInput {
        node: NodeId,
        kind: NodeKind,
    },
    Cycle(Vec<NodeId>),
    IncompatiblePort {
        from: NodeId,
        to: NodeId,
        reason: String,
    },
}

impl fmt::Display for GraphError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingTrigger(id) => write!(f, "Trigger {id} не найден на холсте"),
            Self::NotATrigger(id) => write!(f, "Карточка {id} не является Trigger"),
            Self::EmptyRun(id) => write!(f, "Trigger {id} ни с одной нодой не связан"),
            Self::MissingInput { node, kind } => {
                write!(f, "{} {node} без обязательного входа", kind.label())
            }
            Self::Cycle(nodes) => {
                let list = nodes
                    .iter()
                    .map(NodeId::as_str)
                    .collect::<Vec<_>>()
                    .join(", ");
                write!(f, "Цикл в графе: {list}")
            }
            Self::IncompatiblePort { from, to, reason } => {
                write!(f, "Несовместимые порты {from} → {to}: {reason}")
            }
        }
    }
}

impl std::error::Error for GraphError {}

impl WorkflowGraph {
    /// Build the graph from a canvas document.
    ///
    /// Invalid port pairs and duplicate links between the same cards are
    /// rejected here, before anything executes.
    pub fn build(doc: &CanvasFile) -> Result<Self, GraphError> {
        let mut graph: StableDiGraph<WorkflowNode, ()> = StableDiGraph::new();
        let mut index: HashMap<NodeId, NodeIndex> = HashMap::new();
        for node in &doc.nodes {
            let Some(ports) = ports_for(node) else {
                continue;
            };
            let node_index = graph.add_node(WorkflowNode {
                id: node.id.clone(),
                ports,
                node: node.clone(),
            });
            index.insert(node.id.clone(), node_index);
        }

        for edge in &doc.edges {
            let (Some(&from), Some(&to)) = (index.get(&edge.from_node), index.get(&edge.to_node))
            else {
                // Visual link to/from a card outside the workflow.
                continue;
            };
            let from_ports = graph[from].ports;
            let to_ports = graph[to].ports;
            if !ports_compatible(&from_ports, &to_ports) {
                return Err(GraphError::IncompatiblePort {
                    from: edge.from_node.clone(),
                    to: edge.to_node.clone(),
                    reason: incompatibility_reason(&from_ports, &to_ports),
                });
            }
            if graph.find_edge(from, to).is_none() {
                graph.add_edge(from, to, ());
            }
        }

        Ok(Self { graph, index })
    }

    pub fn node(&self, id: &NodeId) -> Option<&WorkflowNode> {
        self.index.get(id).map(|index| &self.graph[*index])
    }

    pub fn contains(&self, id: &NodeId) -> bool {
        self.index.contains_key(id)
    }

    pub fn node_count(&self) -> usize {
        self.graph.node_count()
    }

    pub fn nodes(&self) -> impl Iterator<Item = &WorkflowNode> {
        self.graph.node_weights()
    }

    /// Ids of the cards a node feeds.
    pub fn successors(&self, id: &NodeId) -> Vec<NodeId> {
        let Some(&index) = self.index.get(id) else {
            return Vec::new();
        };
        self.graph
            .neighbors_directed(index, Direction::Outgoing)
            .filter_map(|neighbour| self.graph.node_weight(neighbour).map(|n| n.id.clone()))
            .collect()
    }

    /// Ids of the cards feeding a node.
    pub fn predecessors(&self, id: &NodeId) -> Vec<NodeId> {
        let Some(&index) = self.index.get(id) else {
            return Vec::new();
        };
        self.graph
            .neighbors_directed(index, Direction::Incoming)
            .filter_map(|neighbour| self.graph.node_weight(neighbour).map(|n| n.id.clone()))
            .collect()
    }

    /// Cards reachable from the trigger (the run subgraph).
    pub fn reachable_from(&self, trigger: &NodeId) -> Vec<NodeId> {
        let Some(&start) = self.index.get(trigger) else {
            return Vec::new();
        };
        let mut seen: HashSet<NodeIndex> = HashSet::new();
        let mut queue = VecDeque::new();
        queue.push_back(start);
        seen.insert(start);
        let mut out = Vec::new();
        while let Some(index) = queue.pop_front() {
            if let Some(node) = self.graph.node_weight(index) {
                out.push(node.id.clone());
            }
            for neighbour in self.graph.neighbors_directed(index, Direction::Outgoing) {
                if seen.insert(neighbour) {
                    queue.push_back(neighbour);
                }
            }
        }
        out
    }

    /// Validate everything that must hold before a run.
    pub fn validate_run(&self, trigger: &NodeId) -> Result<(), GraphError> {
        let Some(node) = self.node(trigger) else {
            return Err(GraphError::MissingTrigger(trigger.clone()));
        };
        if node.ports.kind != NodeKind::Trigger {
            return Err(GraphError::NotATrigger(trigger.clone()));
        }
        if is_cyclic_directed(&self.graph) {
            return Err(GraphError::Cycle(self.cycle_nodes()));
        }

        // Cards that require an input must have one: an agent or a writer with
        // only an outgoing link would silently do nothing. Input/Notepad cards
        // are sources by design and may stand alone.
        for node in self.nodes() {
            if !matches!(node.ports.kind, NodeKind::CliAgent | NodeKind::VaultWrite) {
                continue;
            }
            let has_links =
                !self.predecessors(&node.id).is_empty() || !self.successors(&node.id).is_empty();
            if has_links && self.predecessors(&node.id).is_empty() {
                return Err(GraphError::MissingInput {
                    node: node.id.clone(),
                    kind: node.ports.kind,
                });
            }
        }

        if self.successors(trigger).is_empty() {
            return Err(GraphError::EmptyRun(trigger.clone()));
        }
        Ok(())
    }

    /// Workflow cards that exist on the canvas but are not part of this run.
    pub fn unreachable(&self, trigger: &NodeId) -> Vec<NodeId> {
        let reachable: HashSet<NodeId> = self.reachable_from(trigger).into_iter().collect();
        self.nodes()
            .filter(|node| !reachable.contains(&node.id))
            .map(|node| node.id.clone())
            .collect()
    }

    fn cycle_nodes(&self) -> Vec<NodeId> {
        for component in tarjan_scc(&self.graph) {
            let self_loop = component
                .first()
                .is_some_and(|index| self.graph.find_edge(*index, *index).is_some());
            if component.len() > 1 || self_loop {
                return component
                    .iter()
                    .filter_map(|index| self.graph.node_weight(*index).map(|n| n.id.clone()))
                    .take(6)
                    .collect();
            }
        }
        Vec::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lms_types::{CanvasEdge, CanvasNode, NodeSide};

    fn doc_with(nodes: Vec<CanvasNode>, pairs: &[(usize, usize)]) -> CanvasFile {
        let mut doc = CanvasFile::default();
        for node in nodes {
            doc.nodes.push(node);
        }
        for (from, to) in pairs {
            let mut edge = CanvasEdge::new(
                NodeId::new(format!("e-{from}-{to}")).expect("id"),
                doc.nodes[*from].id.clone(),
                doc.nodes[*to].id.clone(),
            );
            edge.from_side = Some(NodeSide::Right);
            edge.to_side = Some(NodeSide::Left);
            doc.edges.push(edge);
        }
        doc
    }

    fn trigger() -> CanvasNode {
        CanvasNode::new_trigger(NodeId::new("trigger").expect("id"), 0.0, 0.0, 200.0, 120.0)
    }

    fn runner(id: &str) -> CanvasNode {
        CanvasNode::new_runner(
            NodeId::new(id).expect("id"),
            "echo hi",
            0.0,
            0.0,
            300.0,
            200.0,
        )
    }

    fn writer() -> CanvasNode {
        CanvasNode::new_vault_write(NodeId::new("write").expect("id"), 0.0, 0.0, 300.0, 200.0)
    }

    #[test]
    fn builds_a_graph_and_ignores_visual_cards() {
        let doc = doc_with(vec![trigger(), runner("cli"), writer()], &[(0, 1), (1, 2)]);
        let graph = WorkflowGraph::build(&doc).expect("graph");
        assert_eq!(graph.node_count(), 3);
        assert_eq!(
            graph.successors(&NodeId::new("trigger").expect("id")),
            vec![NodeId::new("cli").expect("id")]
        );
    }

    #[test]
    fn rejects_incompatible_ports_at_build_time() {
        // Trigger emits Signal/FilePath, Vault Write only takes Text/Json.
        let doc = doc_with(vec![trigger(), writer()], &[(0, 1)]);
        let error = WorkflowGraph::build(&doc).expect_err("incompatible");
        assert!(
            matches!(error, GraphError::IncompatiblePort { .. }),
            "{error}"
        );
    }

    #[test]
    fn rejects_cycles_and_lists_the_cards() {
        let a = CanvasNode::new_text(NodeId::new("a").expect("id"), 0.0, 0.0, 300.0, 200.0, "a");
        let b = CanvasNode::new_text(NodeId::new("b").expect("id"), 0.0, 0.0, 300.0, 200.0, "b");
        let doc = doc_with(vec![trigger(), a, b], &[(1, 2), (2, 1)]);
        let graph = WorkflowGraph::build(&doc).expect("graph");
        let error = graph
            .validate_run(&NodeId::new("trigger").expect("id"))
            .expect_err("cycle");
        assert!(matches!(error, GraphError::Cycle(_)), "{error}");
    }

    #[test]
    fn missing_input_is_reported_for_a_linked_node() {
        // CLI has an outgoing link but nothing feeds it.
        let doc = doc_with(vec![trigger(), runner("cli"), writer()], &[(1, 2)]);
        let graph = WorkflowGraph::build(&doc).expect("graph");
        let error = graph
            .validate_run(&NodeId::new("trigger").expect("id"))
            .expect_err("missing input");
        assert!(
            matches!(
                error,
                GraphError::MissingInput {
                    kind: NodeKind::CliAgent,
                    ..
                }
            ),
            "{error}"
        );
    }

    #[test]
    fn trigger_without_links_is_an_empty_run() {
        let doc = doc_with(vec![trigger()], &[]);
        let graph = WorkflowGraph::build(&doc).expect("graph");
        let error = graph
            .validate_run(&NodeId::new("trigger").expect("id"))
            .expect_err("empty");
        assert!(matches!(error, GraphError::EmptyRun(_)), "{error}");
    }

    #[test]
    fn unreachable_nodes_are_listed() {
        let doc = doc_with(vec![trigger(), runner("cli"), writer()], &[(0, 1)]);
        let graph = WorkflowGraph::build(&doc).expect("graph");
        let unreachable = graph.unreachable(&NodeId::new("trigger").expect("id"));
        assert_eq!(unreachable, vec![NodeId::new("write").expect("id")]);
    }

    #[test]
    fn a_non_trigger_card_cannot_start_a_run() {
        let doc = doc_with(vec![trigger(), runner("cli")], &[(0, 1)]);
        let graph = WorkflowGraph::build(&doc).expect("graph");
        let error = graph
            .validate_run(&NodeId::new("cli").expect("id"))
            .expect_err("not a trigger");
        assert!(matches!(error, GraphError::NotATrigger(_)), "{error}");
    }
}
