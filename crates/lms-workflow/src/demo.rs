//! Built-in demo workflow: Trigger → Input → CLI Agent/Shell → Vault Write.

use lms_types::{CanvasNode, NodeId, WorldPos};

/// Cards and links of the demo pipeline.
#[derive(Debug, Clone)]
pub struct DemoWorkflow {
    pub nodes: Vec<CanvasNode>,
    pub edges: Vec<(NodeId, NodeId)>,
}

impl DemoWorkflow {
    pub fn trigger(&self) -> Option<&CanvasNode> {
        self.nodes.iter().find(|node| node.is_trigger())
    }

    pub fn cli(&self) -> Option<&CanvasNode> {
        self.nodes.iter().find(|node| node.is_runner())
    }

    pub fn writer(&self) -> Option<&CanvasNode> {
        self.nodes.iter().find(|node| node.is_vault_write())
    }
}

/// Default shell command that echoes stdin, so the demo does something useful
/// before the user points it at a real agent.
pub fn default_shell_command() -> &'static str {
    if cfg!(windows) { "more" } else { "cat" }
}

/// Build the demo pipeline with its top-left corner at `origin`.
pub fn demo_workflow(origin: WorldPos) -> DemoWorkflow {
    let x = origin.x.round() as f64;
    let y = origin.y.round() as f64;

    let trigger = CanvasNode::new_trigger(NodeId::new_random(), x, y, 220.0, 130.0);

    let mut input = CanvasNode::new_text(
        NodeId::new_random(),
        x + 280.0,
        y,
        360.0,
        210.0,
        "# Brief\n\n{{input}}\n\nDate: {{date}}\n",
    );
    input.label = Some("Brief".to_owned());
    input.set_lms_template("# Brief\n\n{{input}}\n\nDate: {{date}}\n");

    let mut cli = CanvasNode::new_runner(
        NodeId::new_random(),
        default_shell_command(),
        x + 700.0,
        y,
        520.0,
        300.0,
    );
    cli.label = Some("Agent / Shell".to_owned());

    let mut writer = CanvasNode::new_vault_write(NodeId::new_random(), x + 1280.0, y, 340.0, 210.0);
    writer.label = Some("Save result".to_owned());
    writer.set_lms_vault_path("inbox/{{date}} brief.md");
    writer.set_lms_place_card(true);

    let edges = vec![
        (trigger.id.clone(), input.id.clone()),
        (input.id.clone(), cli.id.clone()),
        (cli.id.clone(), writer.id.clone()),
    ];

    DemoWorkflow {
        nodes: vec![trigger, input, cli, writer],
        edges,
    }
}
