//! Undo/redo for the canvas document.
//!
//! The history stores diffs, not snapshots: one record per gesture, and the
//! current document is only cloned once per gesture (as the pending `before`).
//! Text edits merge into a single record while the user keeps typing.

use std::collections::{BTreeSet, HashMap, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

use lms_types::{CanvasEdge, CanvasFile, CanvasNode, NodeId};

/// Maximum number of undo records.
pub const MAX_ENTRIES: usize = 200;
/// Idle time after which a text/command edit is committed as one record.
pub const TEXT_MERGE_WINDOW: Duration = Duration::from_millis(1_000);
/// Idle time after which a burst of arrow-key nudges is committed.
pub const NUDGE_MERGE_WINDOW: Duration = Duration::from_millis(300);

/// Direction of a diff application.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    Forward,
    Backward,
}

/// Kind of an edit, used to merge consecutive changes into one record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EditKind {
    Drag,
    Resize,
    Text,
    Command,
    Nudge,
    Discrete,
}

impl EditKind {
    /// Consecutive changes of these kinds merge while the field keeps focus.
    pub fn merges(self) -> bool {
        matches!(self, Self::Text | Self::Command | Self::Nudge)
    }
}

/// One reversible change of the document.
#[derive(Debug, Clone, PartialEq)]
pub enum Change {
    NodeAdded(CanvasNode),
    NodeRemoved(CanvasNode),
    NodeChanged {
        before: CanvasNode,
        after: CanvasNode,
    },
    EdgeAdded(CanvasEdge),
    EdgeRemoved(CanvasEdge),
    Reordered {
        nodes_before: Arc<[NodeId]>,
        nodes_after: Arc<[NodeId]>,
        edges_before: Arc<[NodeId]>,
        edges_after: Arc<[NodeId]>,
    },
}

impl Change {
    /// The same change in the opposite direction (undo ↔ redo).
    pub fn reversed(&self) -> Self {
        match self {
            Self::NodeAdded(node) => Self::NodeRemoved(node.clone()),
            Self::NodeRemoved(node) => Self::NodeAdded(node.clone()),
            Self::NodeChanged { before, after } => Self::NodeChanged {
                before: after.clone(),
                after: before.clone(),
            },
            Self::EdgeAdded(edge) => Self::EdgeRemoved(edge.clone()),
            Self::EdgeRemoved(edge) => Self::EdgeAdded(edge.clone()),
            Self::Reordered {
                nodes_before,
                nodes_after,
                edges_before,
                edges_after,
            } => Self::Reordered {
                nodes_before: Arc::clone(nodes_after),
                nodes_after: Arc::clone(nodes_before),
                edges_before: Arc::clone(edges_after),
                edges_after: Arc::clone(edges_before),
            },
        }
    }
}

/// One undo record.
#[derive(Debug, Clone)]
pub struct Entry {
    pub label: &'static str,
    pub changes: Vec<Change>,
    pub selection_before: BTreeSet<NodeId>,
    pub selection_after: BTreeSet<NodeId>,
}

/// Result of an undo/redo, used by the app to resync runtime state.
#[derive(Debug, Clone, Default)]
pub struct HistoryReport {
    pub label: &'static str,
    /// Cards that reappeared (their runtime was rebuilt).
    pub restored: Vec<NodeId>,
    /// Cards that disappeared (their PTY/runner was stopped).
    pub removed: Vec<NodeId>,
    /// Markdown files that should be read again for the restored cards.
    pub notes: Vec<String>,
}

/// A gesture that is still in progress.
#[derive(Debug, Clone)]
pub struct Pending {
    pub before: CanvasFile,
    pub selection: BTreeSet<NodeId>,
    pub kind: EditKind,
    pub label: &'static str,
    pub focus: Option<NodeId>,
    pub last_change: Instant,
}

/// Undo/redo stacks plus the pending gesture.
#[derive(Debug, Default)]
pub struct History {
    undo: VecDeque<Entry>,
    redo: Vec<Entry>,
    pending: Option<Pending>,
    /// While muted (workflow results, implicit cards) nothing is recorded.
    muted: u32,
    /// While a transaction is open, commits are deferred to its end.
    defer: u32,
}

impl History {
    pub fn clear(&mut self) {
        self.undo.clear();
        self.redo.clear();
        self.pending = None;
    }

    pub fn is_empty(&self) -> bool {
        self.undo.is_empty() && self.redo.is_empty() && self.pending.is_none()
    }

    pub fn can_undo(&self) -> bool {
        !self.undo.is_empty()
    }

    pub fn can_redo(&self) -> bool {
        !self.redo.is_empty()
    }

    pub fn undo_label(&self) -> Option<&'static str> {
        self.undo.back().map(|entry| entry.label)
    }

    pub fn redo_label(&self) -> Option<&'static str> {
        self.redo.last().map(|entry| entry.label)
    }

    pub fn is_muted(&self) -> bool {
        self.muted > 0
    }

    pub(crate) fn mute(&mut self) {
        self.muted = self.muted.saturating_add(1);
    }

    pub(crate) fn unmute(&mut self) {
        self.muted = self.muted.saturating_sub(1);
    }

    pub fn pending(&self) -> Option<&Pending> {
        self.pending.as_ref()
    }

    pub fn pending_kind(&self) -> Option<EditKind> {
        self.pending.as_ref().map(|pending| pending.kind)
    }

    pub fn pending_matches(&self, kind: EditKind, focus: Option<&NodeId>) -> bool {
        self.pending
            .as_ref()
            .is_some_and(|pending| pending.kind == kind && pending.focus.as_ref() == focus)
    }

    pub fn pending_idle(&self) -> Duration {
        self.pending
            .as_ref()
            .map(|pending| pending.last_change.elapsed())
            .unwrap_or_default()
    }

    /// Start a gesture. A pending gesture of another kind is committed first.
    ///
    /// Returns `true` when a new pending gesture was created.
    pub fn begin(
        &mut self,
        doc: &CanvasFile,
        selection: &BTreeSet<NodeId>,
        kind: EditKind,
        label: &'static str,
        focus: Option<NodeId>,
    ) -> bool {
        if self.is_muted() {
            return false;
        }
        if self.pending_matches(kind, focus.as_ref()) {
            self.touch();
            return false;
        }
        if self.pending.is_some() {
            self.commit(doc, selection);
        }
        self.begin_with_snapshot(doc.clone(), selection, kind, label, focus);
        true
    }

    /// Start a gesture with an explicit `before` snapshot.
    pub fn begin_with_snapshot(
        &mut self,
        before: CanvasFile,
        selection: &BTreeSet<NodeId>,
        kind: EditKind,
        label: &'static str,
        focus: Option<NodeId>,
    ) {
        if self.is_muted() {
            return;
        }
        if self.pending.is_some() {
            self.pending = None;
        }
        self.pending = Some(Pending {
            before,
            selection: selection.clone(),
            kind,
            label,
            focus,
            last_change: Instant::now(),
        });
    }

    /// Mark activity of the pending gesture (text merge window).
    pub fn touch(&mut self) {
        if let Some(pending) = &mut self.pending {
            pending.last_change = Instant::now();
        }
    }

    /// Test seam: make the pending gesture look idle by `by`.
    #[cfg(test)]
    pub(crate) fn age_pending(&mut self, by: Duration) {
        if let Some(pending) = &mut self.pending {
            pending.last_change = Instant::now()
                .checked_sub(by)
                .unwrap_or(pending.last_change);
        }
    }

    /// Commit the pending gesture if it changed the document.
    pub fn commit(
        &mut self,
        doc: &CanvasFile,
        selection: &BTreeSet<NodeId>,
    ) -> Option<&'static str> {
        if self.is_muted() || self.defer > 0 {
            return None;
        }
        let pending = self.pending.take()?;
        let changes = diff(&pending.before, doc);
        if changes.is_empty() {
            return None;
        }
        let label = pending.label;
        self.redo.clear();
        self.undo.push_back(Entry {
            label,
            changes,
            selection_before: pending.selection,
            selection_after: selection.clone(),
        });
        while self.undo.len() > MAX_ENTRIES {
            self.undo.pop_front();
        }
        Some(label)
    }

    /// Abort the pending gesture: the document goes back to its `before`.
    pub fn cancel(&mut self, doc: &mut CanvasFile) -> bool {
        let Some(pending) = self.pending.take() else {
            return false;
        };
        *doc = pending.before;
        true
    }

    /// Group several discrete edits into one record (demo workflow insertion).
    pub fn begin_transaction(
        &mut self,
        doc: &CanvasFile,
        selection: &BTreeSet<NodeId>,
        label: &'static str,
    ) {
        if self.is_muted() {
            return;
        }
        if self.defer == 0 {
            self.begin(doc, selection, EditKind::Discrete, label, None);
        }
        self.defer = self.defer.saturating_add(1);
    }

    pub fn end_transaction(&mut self, doc: &CanvasFile, selection: &BTreeSet<NodeId>) {
        self.defer = self.defer.saturating_sub(1);
        if self.defer == 0 {
            self.commit(doc, selection);
        }
    }

    pub fn pop_undo(&mut self) -> Option<Entry> {
        self.undo.pop_back()
    }

    pub fn pop_redo(&mut self) -> Option<Entry> {
        self.redo.pop()
    }

    pub fn push_undo(&mut self, entry: Entry) {
        self.undo.push_back(entry);
        while self.undo.len() > MAX_ENTRIES {
            self.undo.pop_front();
        }
    }

    pub fn push_redo(&mut self, entry: Entry) {
        self.redo.push(entry);
    }

    pub fn undo_len(&self) -> usize {
        self.undo.len()
    }

    pub fn redo_len(&self) -> usize {
        self.redo.len()
    }
}

/// Diff two documents by id. `Reordered` is emitted whenever the id sequence
/// changes (not only the relative order of shared cards), because undo must
/// restore the exact placement of a removed card as well.
pub fn diff(before: &CanvasFile, after: &CanvasFile) -> Vec<Change> {
    let mut changes = Vec::new();

    let before_nodes: HashMap<&NodeId, &CanvasNode> =
        before.nodes.iter().map(|node| (&node.id, node)).collect();
    let after_nodes: HashMap<&NodeId, &CanvasNode> =
        after.nodes.iter().map(|node| (&node.id, node)).collect();

    for node in &after.nodes {
        match before_nodes.get(&node.id) {
            None => changes.push(Change::NodeAdded(node.clone())),
            Some(old) if *old != node => changes.push(Change::NodeChanged {
                before: (*old).clone(),
                after: node.clone(),
            }),
            _ => {}
        }
    }
    for node in &before.nodes {
        if !after_nodes.contains_key(&node.id) {
            changes.push(Change::NodeRemoved(node.clone()));
        }
    }

    let before_edges: HashMap<&NodeId, &CanvasEdge> =
        before.edges.iter().map(|edge| (&edge.id, edge)).collect();
    let after_edges: HashMap<&NodeId, &CanvasEdge> =
        after.edges.iter().map(|edge| (&edge.id, edge)).collect();

    for edge in &after.edges {
        match before_edges.get(&edge.id) {
            None => changes.push(Change::EdgeAdded(edge.clone())),
            Some(old) if *old != edge => {
                // Edge payload edits (labels, ports) are not exposed in the UI;
                // record them as a remove+add pair so undo still works.
                changes.push(Change::EdgeRemoved((*old).clone()));
                changes.push(Change::EdgeAdded(edge.clone()));
            }
            _ => {}
        }
    }
    for edge in &before.edges {
        if !after_edges.contains_key(&edge.id) {
            changes.push(Change::EdgeRemoved(edge.clone()));
        }
    }

    let nodes_before: Vec<NodeId> = before.nodes.iter().map(|node| node.id.clone()).collect();
    let nodes_after: Vec<NodeId> = after.nodes.iter().map(|node| node.id.clone()).collect();
    let edges_before: Vec<NodeId> = before.edges.iter().map(|edge| edge.id.clone()).collect();
    let edges_after: Vec<NodeId> = after.edges.iter().map(|edge| edge.id.clone()).collect();
    if nodes_before != nodes_after || edges_before != edges_after {
        changes.push(Change::Reordered {
            nodes_before: nodes_before.into(),
            nodes_after: nodes_after.into(),
            edges_before: edges_before.into(),
            edges_after: edges_after.into(),
        });
    }

    changes
}

/// Apply a diff in either direction.
///
/// Structural changes run first; the reorder is applied last so it can put a
/// restored card (or edge) back at its original index.
pub fn apply(doc: &mut CanvasFile, changes: &[Change], direction: Direction) {
    let forward = direction == Direction::Forward;
    let mut reorder: Option<&Change> = None;

    for change in changes {
        match change {
            Change::NodeAdded(node) => {
                if forward {
                    push_node(doc, node.clone());
                } else {
                    remove_node(doc, &node.id);
                }
            }
            Change::NodeRemoved(node) => {
                if forward {
                    remove_node(doc, &node.id);
                } else {
                    push_node(doc, node.clone());
                }
            }
            Change::NodeChanged { before, after } => {
                let target = if forward { after } else { before };
                if let Some(slot) = doc.node_mut(&target.id) {
                    *slot = target.clone();
                }
            }
            Change::EdgeAdded(edge) => {
                if forward {
                    push_edge(doc, edge.clone());
                } else {
                    remove_edge(doc, &edge.id);
                }
            }
            Change::EdgeRemoved(edge) => {
                if forward {
                    remove_edge(doc, &edge.id);
                } else {
                    push_edge(doc, edge.clone());
                }
            }
            Change::Reordered { .. } => reorder = Some(change),
        }
    }

    if let Some(Change::Reordered {
        nodes_before,
        nodes_after,
        edges_before,
        edges_after,
    }) = reorder
    {
        let (target_nodes, target_edges) = if forward {
            (nodes_after, edges_after)
        } else {
            (nodes_before, edges_before)
        };
        sort_by_ids(&mut doc.nodes, target_nodes, |node| &node.id);
        sort_by_ids(&mut doc.edges, target_edges, |edge| &edge.id);
    }
}

fn push_node(doc: &mut CanvasFile, node: CanvasNode) {
    if doc.node(&node.id).is_none() {
        doc.nodes.push(node);
    }
}

fn remove_node(doc: &mut CanvasFile, id: &NodeId) {
    doc.remove_node(id);
}

fn push_edge(doc: &mut CanvasFile, edge: CanvasEdge) {
    if !doc.edges.iter().any(|existing| existing.id == edge.id) {
        doc.edges.push(edge);
    }
}

fn remove_edge(doc: &mut CanvasFile, id: &NodeId) {
    doc.edges.retain(|edge| &edge.id != id);
}

fn sort_by_ids<T>(items: &mut [T], order: &[NodeId], id: impl Fn(&T) -> &NodeId) {
    let rank: HashMap<&NodeId, usize> = order.iter().enumerate().map(|(i, id)| (id, i)).collect();
    items.sort_by_key(|item| rank.get(id(item)).copied().unwrap_or(usize::MAX));
}

#[cfg(test)]
mod tests {
    use super::*;
    use lms_types::{CanvasEdge, CanvasNode, NodeId, NodeSide};

    fn card(id: &str, x: f64) -> CanvasNode {
        CanvasNode::new_text(NodeId::new(id).expect("id"), x, 0.0, 300.0, 200.0, id)
    }

    fn doc(nodes: Vec<CanvasNode>) -> CanvasFile {
        CanvasFile {
            nodes,
            ..CanvasFile::default()
        }
    }

    #[test]
    fn diff_detects_add_remove_change_and_reorder() {
        let before = doc(vec![card("a", 0.0), card("b", 400.0)]);
        let mut after = doc(vec![card("b", 500.0), card("c", 800.0)]);
        after.nodes[0].y = 40.0;
        let changes = diff(&before, &after);

        assert!(
            changes
                .iter()
                .any(|change| matches!(change, Change::NodeAdded(node) if node.id.as_str() == "c"))
        );
        assert!(
            changes.iter().any(
                |change| matches!(change, Change::NodeRemoved(node) if node.id.as_str() == "a")
            )
        );
        assert!(
            changes
                .iter()
                .any(|change| matches!(change, Change::NodeChanged { .. }))
        );
        assert!(
            changes
                .iter()
                .any(|change| matches!(change, Change::Reordered { .. }))
        );
    }

    #[test]
    fn apply_restores_exact_order() {
        let before = doc(vec![card("a", 0.0), card("b", 400.0), card("c", 800.0)]);
        let after = doc(vec![card("c", 0.0), card("a", 400.0)]);
        let changes = diff(&before, &after);

        let mut working = before.clone();
        apply(&mut working, &changes, Direction::Forward);
        assert_eq!(working, after);

        apply(&mut working, &changes, Direction::Backward);
        assert_eq!(working, before);
        assert_eq!(
            working
                .nodes
                .iter()
                .map(|node| node.id.as_str())
                .collect::<Vec<_>>(),
            vec!["a", "b", "c"]
        );
    }

    #[test]
    fn edges_round_trip_with_order() {
        let mut before = doc(vec![card("a", 0.0), card("b", 400.0)]);
        before.edges.push(CanvasEdge::new(
            NodeId::new("e1").expect("id"),
            NodeId::new("a").expect("id"),
            NodeId::new("b").expect("id"),
        ));
        let mut after = doc(vec![card("a", 0.0), card("b", 400.0)]);
        let mut second = CanvasEdge::new(
            NodeId::new("e2").expect("id"),
            NodeId::new("b").expect("id"),
            NodeId::new("a").expect("id"),
        );
        second.from_side = Some(NodeSide::Right);
        after.edges.push(second);

        let changes = diff(&before, &after);
        let mut working = before.clone();
        apply(&mut working, &changes, Direction::Forward);
        assert_eq!(working, after);
        apply(&mut working, &changes, Direction::Backward);
        assert_eq!(working, before);
    }

    #[test]
    fn history_merges_and_limits() {
        let mut history = History::default();
        let selection = BTreeSet::new();
        let mut document = doc(vec![card("a", 0.0)]);
        history.begin(&document, &selection, EditKind::Discrete, "one", None);
        document.nodes.push(card("b", 400.0));
        history.commit(&document, &selection);
        assert_eq!(history.undo_len(), 1);
        assert_eq!(history.undo_label(), Some("one"));

        // A second identical begin+commit appends a second entry.
        history.begin(&document, &selection, EditKind::Discrete, "two", None);
        document.nodes.push(card("c", 800.0));
        history.commit(&document, &selection);
        assert_eq!(history.undo_len(), 2);

        // Redo stack is cleared by a new edit.
        let entry = history.pop_undo().expect("entry");
        history.push_redo(entry);
        assert!(history.can_redo());
        history.begin(&document, &selection, EditKind::Discrete, "three", None);
        document.nodes.push(card("d", 1200.0));
        history.commit(&document, &selection);
        assert!(!history.can_redo());
    }

    #[test]
    fn limit_drops_the_oldest_entry() {
        let mut history = History::default();
        let selection = BTreeSet::new();
        let mut document = doc(Vec::new());
        for index in 0..(MAX_ENTRIES + 5) {
            history.begin(&document, &selection, EditKind::Discrete, "add", None);
            document
                .nodes
                .push(card(&format!("n{index}"), index as f64 * 400.0));
            history.commit(&document, &selection);
        }
        assert_eq!(history.undo_len(), MAX_ENTRIES);
    }

    #[test]
    fn empty_commit_creates_nothing_and_cancel_restores() {
        let mut history = History::default();
        let selection = BTreeSet::new();
        let mut document = doc(vec![card("a", 0.0)]);
        history.begin(&document, &selection, EditKind::Drag, "move", None);
        history.commit(&document, &selection);
        assert_eq!(history.undo_len(), 0);

        history.begin(&document, &selection, EditKind::Drag, "move", None);
        document.nodes[0].x = 999.0;
        assert!(history.cancel(&mut document));
        assert_eq!(document.nodes[0].x, 0.0);
        assert_eq!(history.undo_len(), 0);
    }

    #[test]
    fn muted_history_ignores_everything() {
        let mut history = History::default();
        let selection = BTreeSet::new();
        let mut document = doc(vec![card("a", 0.0)]);
        history.mute();
        assert!(!history.begin(&document, &selection, EditKind::Discrete, "x", None));
        document.nodes.push(card("b", 400.0));
        assert_eq!(history.commit(&document, &selection), None);
        history.unmute();
        assert_eq!(history.undo_len(), 0);
    }
}
