//! Obsidian JSON Canvas (`.canvas`) document model.
//!
//! Mirrors the open JSON Canvas 1.0 format:
//! <https://jsoncanvas.org/spec/1.0/>
//!
//! Unknown fields are preserved in an `extra` map so that opening and saving a
//! canvas authored by Obsidian (or a plugin) never silently drops data.
//! Coordinates are `f64` in memory but serialized as integers when they are
//! whole numbers, which is what Obsidian itself writes.

use std::collections::BTreeMap;
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::geom::WorldRect;
use crate::ids::NodeId;

/// Default minimum node size accepted by the editor (world units).
pub const MIN_NODE_WIDTH: f64 = 80.0;
pub const MIN_NODE_HEIGHT: f64 = 60.0;

/// The four node kinds defined by JSON Canvas.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum NodeType {
    Text,
    File,
    Link,
    Group,
}

/// Optional application-specific hint stored as `lmsKind`.
///
/// Obsidian ignores unknown fields, so the file stays a valid Obsidian canvas.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum LmsKind {
    Scratchpad,
    Markdown,
    Terminal,
    Runner,
    Trigger,
    VaultWrite,
}

/// Edge anchor sides.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum NodeSide {
    Top,
    Right,
    Bottom,
    Left,
}

fn is_none<T>(value: &Option<T>) -> bool {
    value.is_none()
}

/// Serde helpers that write whole `f64` coordinates as JSON integers.
mod json_number {
    use serde::de::{self, Visitor};
    use serde::{Deserializer, Serializer};
    use std::fmt;

    pub fn serialize<S>(value: &f64, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        if !value.is_finite() {
            return serializer.serialize_f64(0.0);
        }
        let rounded = value.round();
        let fits = rounded >= i64::MIN as f64 && rounded <= i64::MAX as f64;
        if fits && (value - rounded).abs() <= 1e-9 {
            serializer.serialize_i64(rounded as i64)
        } else {
            serializer.serialize_f64(*value)
        }
    }

    struct NumberVisitor;

    impl Visitor<'_> for NumberVisitor {
        type Value = f64;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("a finite number")
        }

        fn visit_f64<E: de::Error>(self, value: f64) -> Result<f64, E> {
            Ok(if value.is_finite() { value } else { 0.0 })
        }

        fn visit_i64<E: de::Error>(self, value: i64) -> Result<f64, E> {
            Ok(value as f64)
        }

        fn visit_u64<E: de::Error>(self, value: u64) -> Result<f64, E> {
            Ok(value as f64)
        }
    }

    pub fn deserialize<'de, D>(deserializer: D) -> Result<f64, D::Error>
    where
        D: Deserializer<'de>,
    {
        deserializer.deserialize_any(NumberVisitor)
    }
}

/// A JSON Canvas node.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CanvasNode {
    pub id: NodeId,
    #[serde(rename = "type")]
    pub node_type: NodeType,
    #[serde(with = "json_number")]
    pub x: f64,
    #[serde(with = "json_number")]
    pub y: f64,
    #[serde(with = "json_number")]
    pub width: f64,
    #[serde(with = "json_number")]
    pub height: f64,
    #[serde(default, skip_serializing_if = "is_none")]
    pub color: Option<String>,
    #[serde(default, skip_serializing_if = "is_none")]
    pub text: Option<String>,
    #[serde(default, skip_serializing_if = "is_none")]
    pub file: Option<String>,
    #[serde(default, skip_serializing_if = "is_none")]
    pub subpath: Option<String>,
    #[serde(default, skip_serializing_if = "is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "is_none")]
    pub background: Option<String>,
    #[serde(default, rename = "backgroundStyle", skip_serializing_if = "is_none")]
    pub background_style: Option<String>,
    #[serde(default, rename = "lmsKind", skip_serializing_if = "is_none")]
    pub lms_kind: Option<LmsKind>,
    /// Unknown keys from other tools, preserved verbatim.
    #[serde(default, flatten)]
    pub extra: BTreeMap<String, Value>,
}

impl CanvasNode {
    fn base(id: NodeId, node_type: NodeType, x: f64, y: f64, width: f64, height: f64) -> Self {
        Self {
            id,
            node_type,
            x,
            y,
            width: width.max(MIN_NODE_WIDTH),
            height: height.max(MIN_NODE_HEIGHT),
            color: None,
            text: None,
            file: None,
            subpath: None,
            url: None,
            label: None,
            background: None,
            background_style: None,
            lms_kind: None,
            extra: BTreeMap::new(),
        }
    }

    pub fn new_text(
        id: NodeId,
        x: f64,
        y: f64,
        width: f64,
        height: f64,
        text: impl Into<String>,
    ) -> Self {
        let mut node = Self::base(id, NodeType::Text, x, y, width, height);
        node.text = Some(text.into());
        node
    }

    pub fn new_scratchpad(
        id: NodeId,
        x: f64,
        y: f64,
        width: f64,
        height: f64,
        text: impl Into<String>,
    ) -> Self {
        let mut node = Self::new_text(id, x, y, width, height, text);
        node.lms_kind = Some(LmsKind::Scratchpad);
        node
    }

    /// A markdown card backed by a vault file (relative, `/`-separated path).
    pub fn new_markdown(
        id: NodeId,
        file: impl Into<String>,
        x: f64,
        y: f64,
        width: f64,
        height: f64,
    ) -> Self {
        let mut node = Self::base(id, NodeType::File, x, y, width, height);
        node.file = Some(file.into());
        node.lms_kind = Some(LmsKind::Markdown);
        node
    }

    pub fn new_link(
        id: NodeId,
        url: impl Into<String>,
        x: f64,
        y: f64,
        width: f64,
        height: f64,
    ) -> Self {
        let mut node = Self::base(id, NodeType::Link, x, y, width, height);
        node.url = Some(url.into());
        node
    }

    /// Interactive PTY terminal card (`lmsKind: terminal`).
    ///
    /// The command line lives in the canvas `extra` map under `lmsCommand`, so
    /// the file remains a valid Obsidian JSON Canvas.
    pub fn new_terminal(
        id: NodeId,
        command: impl Into<String>,
        x: f64,
        y: f64,
        width: f64,
        height: f64,
    ) -> Self {
        let mut node = Self::base(id, NodeType::Text, x, y, width, height);
        node.lms_kind = Some(LmsKind::Terminal);
        node.text = Some(String::new());
        node.extra
            .insert("lmsCommand".to_owned(), Value::String(command.into()));
        node
    }

    /// Headless command runner card (`lmsKind: runner`).
    pub fn new_runner(
        id: NodeId,
        command: impl Into<String>,
        x: f64,
        y: f64,
        width: f64,
        height: f64,
    ) -> Self {
        let mut node = Self::base(id, NodeType::Text, x, y, width, height);
        node.lms_kind = Some(LmsKind::Runner);
        node.text = Some(String::new());
        node.extra
            .insert("lmsCommand".to_owned(), Value::String(command.into()));
        node
    }

    pub fn new_group(
        id: NodeId,
        label: impl Into<String>,
        x: f64,
        y: f64,
        width: f64,
        height: f64,
    ) -> Self {
        let mut node = Self::base(id, NodeType::Group, x, y, width, height);
        node.label = Some(label.into());
        node
    }

    /// Workflow trigger card (`lmsKind: trigger`): manual Run/Stop.
    pub fn new_trigger(id: NodeId, x: f64, y: f64, width: f64, height: f64) -> Self {
        let mut node = Self::base(id, NodeType::Text, x, y, width, height);
        node.lms_kind = Some(LmsKind::Trigger);
        node.text = Some(String::new());
        node
    }

    /// Workflow vault writer (`lmsKind: vault-write`).
    pub fn new_vault_write(id: NodeId, x: f64, y: f64, width: f64, height: f64) -> Self {
        let mut node = Self::base(id, NodeType::Text, x, y, width, height);
        node.lms_kind = Some(LmsKind::VaultWrite);
        node.text = Some(String::new());
        node
    }

    pub fn world_rect(&self) -> WorldRect {
        WorldRect::from_xywh(self.x, self.y, self.width, self.height)
    }

    pub fn is_markdown(&self) -> bool {
        self.lms_kind == Some(LmsKind::Markdown)
            || (self.node_type == NodeType::File
                && self
                    .file
                    .as_deref()
                    .is_some_and(|f| f.to_ascii_lowercase().ends_with(".md")))
    }

    pub fn is_scratchpad(&self) -> bool {
        self.lms_kind == Some(LmsKind::Scratchpad)
    }

    pub fn is_terminal(&self) -> bool {
        self.lms_kind == Some(LmsKind::Terminal)
    }

    pub fn is_runner(&self) -> bool {
        self.lms_kind == Some(LmsKind::Runner)
    }

    pub fn is_trigger(&self) -> bool {
        self.lms_kind == Some(LmsKind::Trigger)
    }

    pub fn is_vault_write(&self) -> bool {
        self.lms_kind == Some(LmsKind::VaultWrite)
    }

    /// Command line stored on terminal/runner cards.
    pub fn lms_command(&self) -> Option<&str> {
        self.extra.get("lmsCommand").and_then(Value::as_str)
    }

    pub fn set_lms_command(&mut self, command: impl Into<String>) {
        self.extra
            .insert("lmsCommand".to_owned(), Value::String(command.into()));
    }

    /// Input/Notepad template (`{{input}}`, `{{date}}`).
    pub fn lms_template(&self) -> Option<&str> {
        self.extra.get("lmsTemplate").and_then(Value::as_str)
    }

    pub fn set_lms_template(&mut self, template: impl Into<String>) {
        self.extra
            .insert("lmsTemplate".to_owned(), Value::String(template.into()));
    }

    /// Command timeout in seconds (CLI Agent / Shell node).
    pub fn lms_timeout_secs(&self) -> Option<u64> {
        self.extra.get("lmsTimeoutSec").and_then(Value::as_u64)
    }

    pub fn set_lms_timeout_secs(&mut self, seconds: u64) {
        self.extra
            .insert("lmsTimeoutSec".to_owned(), Value::from(seconds));
    }

    /// Vault-relative destination template of a Vault Write node.
    pub fn lms_vault_path(&self) -> Option<&str> {
        self.extra.get("lmsPath").and_then(Value::as_str)
    }

    pub fn set_lms_vault_path(&mut self, path: impl Into<String>) {
        self.extra
            .insert("lmsPath".to_owned(), Value::String(path.into()));
    }

    /// Place the written note as a card to the right of the node.
    pub fn lms_place_card(&self) -> bool {
        self.extra
            .get("lmsPlaceCard")
            .and_then(Value::as_bool)
            .unwrap_or(false)
    }

    pub fn set_lms_place_card(&mut self, place: bool) {
        self.extra
            .insert("lmsPlaceCard".to_owned(), Value::Bool(place));
    }

    /// How a CLI node receives its input: `stdin` (default) or `file`
    /// (`{{context_file}}` in the command line).
    pub fn lms_context_mode(&self) -> &str {
        self.extra
            .get("lmsContextMode")
            .and_then(Value::as_str)
            .unwrap_or("stdin")
    }

    /// Human readable card title, derived from the node payload.
    ///
    /// An explicit `label` (set through the rename action) always wins, so
    /// renaming never mutates the underlying file/command.
    pub fn title(&self) -> String {
        if let Some(label) = self
            .label
            .as_deref()
            .map(str::trim)
            .filter(|label| !label.is_empty())
        {
            return label.to_owned();
        }
        if self.is_scratchpad() {
            return "Scratchpad".to_owned();
        }
        if self.is_terminal() {
            return self
                .lms_command()
                .and_then(|command| command.split_whitespace().next())
                .map(|program| {
                    Path::new(program)
                        .file_stem()
                        .map(|stem| stem.to_string_lossy().into_owned())
                        .unwrap_or_else(|| program.to_owned())
                })
                .filter(|program| !program.is_empty())
                .unwrap_or_else(|| "Terminal".to_owned());
        }
        if self.is_runner() {
            return "Runner".to_owned();
        }
        if self.is_trigger() {
            return "Trigger".to_owned();
        }
        if self.is_vault_write() {
            return "Vault Write".to_owned();
        }
        match self.node_type {
            NodeType::File => self
                .file
                .as_deref()
                .map(file_stem)
                .filter(|stem| !stem.is_empty())
                .unwrap_or_else(|| "Note".to_owned()),
            NodeType::Link => self
                .url
                .as_deref()
                .map(|url| {
                    url.trim_start_matches("https://")
                        .trim_start_matches("http://")
                        .trim_end_matches('/')
                        .to_owned()
                })
                .filter(|url| !url.is_empty())
                .unwrap_or_else(|| "Link".to_owned()),
            NodeType::Group => self
                .label
                .clone()
                .filter(|label| !label.trim().is_empty())
                .unwrap_or_else(|| "Group".to_owned()),
            NodeType::Text => self
                .text
                .as_deref()
                .and_then(|text| text.lines().find(|line| !line.trim().is_empty()))
                .map(|line| line.trim().trim_start_matches('#').trim().to_owned())
                .filter(|line| !line.is_empty())
                .unwrap_or_else(|| "Text".to_owned()),
        }
    }

    /// Clamp size and coordinates into sane, finite values.
    pub fn sanitize(&mut self) {
        if !self.x.is_finite() {
            self.x = 0.0;
        }
        if !self.y.is_finite() {
            self.y = 0.0;
        }
        if !self.width.is_finite() {
            self.width = MIN_NODE_WIDTH;
        }
        if !self.height.is_finite() {
            self.height = MIN_NODE_HEIGHT;
        }
        self.width = self.width.max(MIN_NODE_WIDTH);
        self.height = self.height.max(MIN_NODE_HEIGHT);
        let title_len = self.title().chars().count();
        if title_len > 512 {
            // Titles are rendered; keep pathological payloads bounded.
            if let Some(text) = self.text.as_mut() {
                *text = text.chars().take(4096).collect();
            }
        }
    }
}

fn file_stem(path: &str) -> String {
    Path::new(path)
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.to_owned())
}

/// A JSON Canvas edge.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CanvasEdge {
    pub id: NodeId,
    #[serde(rename = "fromNode")]
    pub from_node: NodeId,
    #[serde(default, rename = "fromSide", skip_serializing_if = "is_none")]
    pub from_side: Option<NodeSide>,
    #[serde(rename = "toNode")]
    pub to_node: NodeId,
    #[serde(default, rename = "toSide", skip_serializing_if = "is_none")]
    pub to_side: Option<NodeSide>,
    #[serde(default, skip_serializing_if = "is_none")]
    pub color: Option<String>,
    #[serde(default, skip_serializing_if = "is_none")]
    pub label: Option<String>,
    #[serde(default, flatten)]
    pub extra: BTreeMap<String, Value>,
}

impl CanvasEdge {
    pub fn new(id: NodeId, from_node: NodeId, to_node: NodeId) -> Self {
        Self {
            id,
            from_node,
            from_side: None,
            to_node,
            to_side: None,
            color: None,
            label: None,
            extra: BTreeMap::new(),
        }
    }
}

/// A complete `.canvas` document.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CanvasFile {
    #[serde(default)]
    pub nodes: Vec<CanvasNode>,
    #[serde(default)]
    pub edges: Vec<CanvasEdge>,
    #[serde(default, flatten)]
    pub extra: BTreeMap<String, Value>,
}

impl CanvasFile {
    pub fn new_empty() -> Self {
        Self::default()
    }

    pub fn node(&self, id: &NodeId) -> Option<&CanvasNode> {
        self.nodes.iter().find(|node| &node.id == id)
    }

    pub fn node_mut(&mut self, id: &NodeId) -> Option<&mut CanvasNode> {
        self.nodes.iter_mut().find(|node| &node.id == id)
    }

    pub fn scratchpad(&self) -> Option<&CanvasNode> {
        self.nodes.iter().find(|node| node.is_scratchpad())
    }

    pub fn scratchpad_mut(&mut self) -> Option<&mut CanvasNode> {
        self.nodes.iter_mut().find(|node| node.is_scratchpad())
    }

    pub fn markdown_nodes(&self) -> impl Iterator<Item = &CanvasNode> {
        self.nodes.iter().filter(|node| node.is_markdown())
    }

    /// Remove a node and every edge touching it.
    pub fn remove_node(&mut self, id: &NodeId) -> bool {
        let before = self.nodes.len();
        self.nodes.retain(|node| &node.id != id);
        self.edges
            .retain(|edge| &edge.from_node != id && &edge.to_node != id);
        self.nodes.len() != before
    }

    /// Bounding box of all non-group nodes (groups usually wrap other nodes).
    pub fn bounds(&self) -> Option<WorldRect> {
        let mut iter = self
            .nodes
            .iter()
            .filter(|node| node.node_type != NodeType::Group);
        let first = iter.next()?;
        let mut bounds = first.world_rect();
        for node in iter {
            bounds = bounds.union(&node.world_rect());
        }
        Some(bounds)
    }

    /// Normalize every node and reject structurally broken documents.
    pub fn sanitize(&mut self) {
        for node in &mut self.nodes {
            node.sanitize();
        }
        let ids: std::collections::BTreeSet<&NodeId> =
            self.nodes.iter().map(|node| &node.id).collect();
        self.edges
            .retain(|edge| ids.contains(&edge.from_node) && ids.contains(&edge.to_node));
    }

    /// Structural checks used by tests and the loader.
    pub fn validate(&self) -> Vec<ValidationIssue> {
        let mut issues = Vec::new();
        let mut seen = std::collections::BTreeSet::new();
        for node in &self.nodes {
            if !seen.insert(node.id.clone()) {
                issues.push(ValidationIssue::DuplicateNodeId(node.id.clone()));
            }
            if !node.world_rect().is_finite() {
                issues.push(ValidationIssue::NonFiniteGeometry(node.id.clone()));
            }
            if node.width < MIN_NODE_WIDTH || node.height < MIN_NODE_HEIGHT {
                issues.push(ValidationIssue::TooSmall(node.id.clone()));
            }
            match node.node_type {
                NodeType::Text if node.text.is_none() => {
                    issues.push(ValidationIssue::MissingText(node.id.clone()));
                }
                NodeType::File if node.file.as_deref().is_none_or(str::is_empty) => {
                    issues.push(ValidationIssue::MissingFile(node.id.clone()));
                }
                NodeType::Link if node.url.as_deref().is_none_or(str::is_empty) => {
                    issues.push(ValidationIssue::MissingUrl(node.id.clone()));
                }
                _ => {}
            }
        }
        let mut edge_ids = std::collections::BTreeSet::new();
        for edge in &self.edges {
            if !edge_ids.insert(edge.id.clone()) {
                issues.push(ValidationIssue::DuplicateEdgeId(edge.id.clone()));
            }
            if self.node(&edge.from_node).is_none() {
                issues.push(ValidationIssue::DanglingEdge(edge.id.clone()));
            }
            if self.node(&edge.to_node).is_none() {
                issues.push(ValidationIssue::DanglingEdge(edge.id.clone()));
            }
        }
        issues
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ValidationIssue {
    DuplicateNodeId(NodeId),
    DuplicateEdgeId(NodeId),
    DanglingEdge(NodeId),
    NonFiniteGeometry(NodeId),
    TooSmall(NodeId),
    MissingText(NodeId),
    MissingFile(NodeId),
    MissingUrl(NodeId),
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_document() -> CanvasFile {
        let scratch_id = NodeId::new("aaaa1111bbbb2222").expect("id");
        let note_id = NodeId::new("cccc3333dddd4444").expect("id");
        let link_id = NodeId::new("eeee5555ffff6666").expect("id");
        let group_id = NodeId::new("9999888877776666").expect("id");

        let mut scratch = CanvasNode::new_scratchpad(
            scratch_id.clone(),
            -420.0,
            -260.0,
            340.0,
            280.0,
            "# Мысли\nкириллица ✓",
        );
        scratch.color = Some("4".to_owned());

        let mut note =
            CanvasNode::new_markdown(note_id.clone(), "План_MVP.md", 0.0, -260.0, 420.0, 300.0);
        note.color = Some("#4F8CFF".to_owned());

        let mut link = CanvasNode::new_link(
            link_id.clone(),
            "https://jsoncanvas.org",
            500.0,
            40.5,
            260.0,
            120.0,
        );
        link.extra
            .insert("customFlag".to_owned(), Value::Bool(true));

        let group = CanvasNode::new_group(group_id.clone(), "MVP", -500.0, -340.0, 1320.0, 820.0);

        let mut doc = CanvasFile {
            nodes: vec![scratch, note, link, group],
            edges: vec![],
            extra: BTreeMap::new(),
        };
        let mut edge = CanvasEdge::new(
            NodeId::new("edge000000000001").expect("id"),
            note_id,
            scratch_id,
        );
        edge.from_side = Some(NodeSide::Left);
        edge.to_side = Some(NodeSide::Right);
        edge.label = Some("связано".to_owned());
        doc.edges.push(edge);
        doc.extra.insert(
            "pluginData".to_owned(),
            Value::String("preserved".to_owned()),
        );
        doc
    }

    #[test]
    fn round_trip_preserves_every_field() {
        let doc = sample_document();
        let json = serde_json::to_string(&doc).expect("serialize");
        let back: CanvasFile = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(doc, back);
        assert!(doc.validate().is_empty(), "{:?}", doc.validate());
    }

    #[test]
    fn writes_integer_coordinates() {
        let doc = sample_document();
        let json = serde_json::to_value(&doc).expect("to value");
        assert_eq!(json["nodes"][0]["x"], serde_json::json!(-420));
        assert_eq!(json["nodes"][2]["y"], serde_json::json!(40.5));
        assert_eq!(json["nodes"][0]["type"], serde_json::json!("text"));
        assert_eq!(json["nodes"][0]["lmsKind"], serde_json::json!("scratchpad"));
        assert_eq!(
            json["edges"][0],
            serde_json::json!({
                "id": "edge000000000001",
                "fromNode": "cccc3333dddd4444",
                "fromSide": "left",
                "toNode": "aaaa1111bbbb2222",
                "toSide": "right",
                "label": "связано",
            })
        );
    }

    #[test]
    fn minimal_obsidian_document_deserializes_with_defaults() {
        let doc: CanvasFile =
            serde_json::from_str(r#"{"nodes":[],"edges":[]}"#).expect("parse minimal");
        assert!(doc.nodes.is_empty());
        assert!(doc.edges.is_empty());
        assert!(doc.extra.is_empty());

        let only_nodes: CanvasFile =
            serde_json::from_str(r#"{"nodes":[]}"#).expect("edges default");
        assert!(only_nodes.edges.is_empty());
    }

    #[test]
    fn unknown_fields_survive_round_trip() {
        let json = r#"{
            "nodes": [
                {"id":"n1","type":"text","x":0,"y":0,"width":300,"height":200,
                 "text":"hi","futureField":{"nested":[1,2,3]}}
            ],
            "edges": [],
            "schemaVersion": "1.1",
            "workspace": {"name":"test"}
        }"#;
        let doc: CanvasFile = serde_json::from_str(json).expect("parse");
        assert_eq!(
            doc.nodes[0].extra.get("futureField"),
            Some(&serde_json::json!({"nested":[1,2,3]}))
        );
        assert_eq!(
            doc.extra.get("schemaVersion"),
            Some(&serde_json::json!("1.1"))
        );
        let reserialized = serde_json::to_string(&doc).expect("serialize");
        let back: CanvasFile = serde_json::from_str(&reserialized).expect("reparse");
        assert_eq!(doc, back);
    }

    #[test]
    fn validation_catches_broken_documents() {
        let id = NodeId::new("n1").expect("id");
        let mut doc = CanvasFile {
            nodes: vec![CanvasNode::new_text(
                id.clone(),
                0.0,
                0.0,
                100.0,
                100.0,
                "a",
            )],
            ..CanvasFile::default()
        };
        doc.nodes.push(CanvasNode::new_text(
            id.clone(),
            0.0,
            0.0,
            100.0,
            100.0,
            "b",
        ));
        let dangling = CanvasEdge::new(
            NodeId::new("e1").expect("id"),
            id.clone(),
            NodeId::new("missing").expect("id"),
        );
        doc.edges.push(dangling);
        let issues = doc.validate();
        assert!(issues.contains(&ValidationIssue::DuplicateNodeId(id.clone())));
        assert!(
            issues
                .iter()
                .any(|issue| matches!(issue, ValidationIssue::DanglingEdge(_)))
        );
    }

    #[test]
    fn bounds_ignore_groups() {
        let mut doc = CanvasFile::default();
        doc.nodes.push(CanvasNode::new_text(
            NodeId::new_random(),
            0.0,
            0.0,
            100.0,
            100.0,
            "a",
        ));
        doc.nodes.push(CanvasNode::new_text(
            NodeId::new_random(),
            200.0,
            50.0,
            100.0,
            100.0,
            "b",
        ));
        doc.nodes.push(CanvasNode::new_group(
            NodeId::new_random(),
            "g",
            -1000.0,
            -1000.0,
            4000.0,
            4000.0,
        ));
        let bounds = doc.bounds().expect("bounds");
        assert_eq!(bounds.min.x, 0.0);
        assert_eq!(bounds.max.x, 300.0);
        assert_eq!(bounds.max.y, 150.0);
    }

    #[test]
    fn terminal_and_runner_nodes_are_valid_json_canvas() {
        let mut doc = CanvasFile::default();
        let terminal =
            CanvasNode::new_terminal(NodeId::new("term").expect("id"), "", 0.0, 0.0, 600.0, 400.0);
        let runner = CanvasNode::new_runner(
            NodeId::new("runner").expect("id"),
            "cargo test",
            700.0,
            0.0,
            600.0,
            400.0,
        );
        assert!(terminal.is_terminal());
        assert!(runner.is_runner());
        assert_eq!(runner.title(), "Runner");
        assert_eq!(runner.lms_command(), Some("cargo test"));
        doc.nodes.push(terminal);
        doc.nodes.push(runner);
        assert!(doc.validate().is_empty(), "{:?}", doc.validate());
        let json = serde_json::to_string(&doc).expect("serialize");
        assert!(json.contains("\"lmsKind\":\"terminal\""));
        assert!(json.contains("\"lmsKind\":\"runner\""));
        let back: CanvasFile = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(doc, back);
    }

    #[test]
    fn scratchpad_and_markdown_detection() {
        let doc = sample_document();
        assert!(doc.scratchpad().is_some());
        assert_eq!(doc.markdown_nodes().count(), 1);
        assert_eq!(doc.nodes[1].title(), "План_MVP");
    }

    #[test]
    fn explicit_label_overrides_derived_title() {
        let mut note = CanvasNode::new_text(
            NodeId::new("n-label").expect("id"),
            0.0,
            0.0,
            300.0,
            200.0,
            "# Derived title\nbody",
        );
        assert_eq!(note.title(), "Derived title");
        note.label = Some("  Renamed  ".to_owned());
        assert_eq!(note.title(), "Renamed");
        note.label = Some("   ".to_owned());
        assert_eq!(note.title(), "Derived title");

        let json = serde_json::to_string(&note).expect("serialize");
        assert!(json.contains("\"label\":\"   \""), "{json}");
        let back: CanvasNode = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(back, note);
    }
}
