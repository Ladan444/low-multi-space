//! Workflow node catalog: which canvas cards take part in a run, and how their
//! ports are typed.
//!
//! The mapping is deliberately data-driven so the canvas (link creation), the
//! engine (validation before a run) and the UI (badges) share one source of
//! truth.

use crate::canvas::CanvasNode;

/// Type of a value that can travel along a link.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum PortType {
    Signal,
    Text,
    NoteRef,
    NoteBatch,
    FilePath,
    Json,
    CommandOutput,
}

impl PortType {
    pub fn label(self) -> &'static str {
        match self {
            Self::Signal => "signal",
            Self::Text => "text",
            Self::NoteRef => "note",
            Self::NoteBatch => "notes",
            Self::FilePath => "path",
            Self::Json => "json",
            Self::CommandOutput => "command",
        }
    }
}

/// Cards that the workflow engine knows how to execute.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NodeKind {
    Trigger,
    Input,
    CliAgent,
    VaultWrite,
}

impl NodeKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Trigger => "Trigger",
            Self::Input => "Input",
            Self::CliAgent => "CLI Agent",
            Self::VaultWrite => "Vault Write",
        }
    }
}

/// Static port contract of a node.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NodePorts {
    pub kind: NodeKind,
    pub inputs: &'static [PortType],
    pub outputs: &'static [PortType],
}

const TRIGGER_OUT: &[PortType] = &[PortType::Signal, PortType::FilePath];
const INPUT_IN: &[PortType] = &[PortType::Signal, PortType::Text, PortType::FilePath];
const INPUT_OUT: &[PortType] = &[PortType::Text];
const CLI_IN: &[PortType] = &[PortType::Text, PortType::NoteBatch, PortType::FilePath];
const CLI_OUT: &[PortType] = &[PortType::CommandOutput, PortType::Text];
const WRITE_IN: &[PortType] = &[PortType::Text, PortType::Json];
const WRITE_OUT: &[PortType] = &[PortType::NoteRef, PortType::FilePath];

/// Port contract for a card, or `None` when the card is not part of a run
/// (terminal, plain link cards, groups).
pub fn ports_for(node: &CanvasNode) -> Option<NodePorts> {
    if node.is_trigger() {
        return Some(NodePorts {
            kind: NodeKind::Trigger,
            inputs: &[],
            outputs: TRIGGER_OUT,
        });
    }
    if node.is_runner() {
        return Some(NodePorts {
            kind: NodeKind::CliAgent,
            inputs: CLI_IN,
            outputs: CLI_OUT,
        });
    }
    if node.is_vault_write() {
        return Some(NodePorts {
            kind: NodeKind::VaultWrite,
            inputs: WRITE_IN,
            outputs: WRITE_OUT,
        });
    }
    if node.is_markdown() || node.is_scratchpad() || node.lms_kind.is_none() {
        return Some(NodePorts {
            kind: NodeKind::Input,
            inputs: INPUT_IN,
            outputs: INPUT_OUT,
        });
    }
    None
}

/// Whether at least one output type of `from` can feed an input of `to`.
pub fn ports_compatible(from: &NodePorts, to: &NodePorts) -> bool {
    from.outputs.iter().any(|output| to.inputs.contains(output))
}

/// Human readable reason why a link would be rejected.
pub fn incompatibility_reason(from: &NodePorts, to: &NodePorts) -> String {
    let outputs = from
        .outputs
        .iter()
        .map(|port| port.label())
        .collect::<Vec<_>>()
        .join(", ");
    let inputs = to
        .inputs
        .iter()
        .map(|port| port.label())
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "{} отдаёт [{outputs}], а {} принимает [{inputs}]",
        from.kind.label(),
        to.kind.label()
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::canvas::CanvasNode;
    use crate::ids::NodeId;

    fn node(kind: NodeKind) -> CanvasNode {
        let id = NodeId::new(kind.label()).expect("id");
        match kind {
            NodeKind::Trigger => CanvasNode::new_trigger(id, 0.0, 0.0, 200.0, 120.0),
            NodeKind::Input => CanvasNode::new_text(id, 0.0, 0.0, 300.0, 200.0, "text"),
            NodeKind::CliAgent => CanvasNode::new_runner(id, "echo hi", 0.0, 0.0, 300.0, 200.0),
            NodeKind::VaultWrite => CanvasNode::new_vault_write(id, 0.0, 0.0, 300.0, 200.0),
        }
    }

    #[test]
    fn catalog_maps_cards_to_nodes() {
        assert_eq!(
            ports_for(&node(NodeKind::Trigger)).map(|p| p.kind),
            Some(NodeKind::Trigger)
        );
        assert_eq!(
            ports_for(&node(NodeKind::Input)).map(|p| p.kind),
            Some(NodeKind::Input)
        );
        assert_eq!(
            ports_for(&node(NodeKind::CliAgent)).map(|p| p.kind),
            Some(NodeKind::CliAgent)
        );
        assert_eq!(
            ports_for(&node(NodeKind::VaultWrite)).map(|p| p.kind),
            Some(NodeKind::VaultWrite)
        );

        let terminal =
            CanvasNode::new_terminal(NodeId::new("t").expect("id"), "", 0.0, 0.0, 300.0, 200.0);
        assert!(ports_for(&terminal).is_none(), "terminals stay visual");
    }

    #[test]
    fn port_compatibility_follows_the_catalog() {
        let trigger = ports_for(&node(NodeKind::Trigger)).expect("trigger");
        let input = ports_for(&node(NodeKind::Input)).expect("input");
        let cli = ports_for(&node(NodeKind::CliAgent)).expect("cli");
        let write = ports_for(&node(NodeKind::VaultWrite)).expect("write");

        assert!(ports_compatible(&trigger, &input));
        assert!(ports_compatible(&input, &cli));
        assert!(ports_compatible(&cli, &write));
        assert!(
            !ports_compatible(&trigger, &write),
            "a bare signal is not note text"
        );
        assert!(
            !ports_compatible(&input, &trigger),
            "a trigger takes no input"
        );
    }

    #[test]
    fn incompatibility_reason_lists_both_sides() {
        let write = ports_for(&node(NodeKind::VaultWrite)).expect("write");
        let cli = ports_for(&node(NodeKind::CliAgent)).expect("cli");
        let reason = incompatibility_reason(&write, &cli);
        assert!(reason.contains("Vault Write"), "{reason}");
        assert!(reason.contains("CLI Agent"), "{reason}");
        assert!(reason.contains("note"), "{reason}");
    }
}
