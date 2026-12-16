//! End-to-end tests for the A1 node catalog and the run scheduler.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use lms_types::{CanvasEdge, CanvasFile, CanvasNode, NodeId, NodeSide, WorldPos};
use lms_vault::Vault;
use lms_workflow::demo::demo_workflow;
use lms_workflow::engine::{
    NodeReport, NodeStatus, RunObserver, RunOutcome, RunRequest, run_workflow,
};
use lms_workflow::{GraphError, WorkflowGraph};
use tokio_util::sync::CancellationToken;

#[derive(Default)]
struct Recorder {
    reports: Mutex<Vec<(NodeId, NodeStatus, Option<String>)>>,
    lines: Mutex<Vec<(NodeId, String)>>,
    cards: Mutex<Vec<(String, f64, f64)>>,
    pids: Mutex<Vec<(NodeId, Option<u32>)>>,
    warnings: Mutex<Vec<String>>,
}

impl RunObserver for Recorder {
    fn node_report(&self, report: &NodeReport) {
        if let Ok(mut reports) = self.reports.lock() {
            reports.push((report.node.clone(), report.status, report.message.clone()));
        }
    }

    fn node_line(&self, node: &NodeId, line: &str, _stderr: bool) {
        if let Ok(mut lines) = self.lines.lock() {
            lines.push((node.clone(), line.to_owned()));
        }
    }

    fn node_started(&self, node: &NodeId, pid: Option<u32>) {
        if let Ok(mut pids) = self.pids.lock() {
            pids.push((node.clone(), pid));
        }
    }

    fn card_written(&self, rel_path: &str, x: f64, y: f64) {
        if let Ok(mut cards) = self.cards.lock() {
            cards.push((rel_path.to_owned(), x, y));
        }
    }

    fn run_warning(&self, message: &str) {
        if let Ok(mut warnings) = self.warnings.lock() {
            warnings.push(message.to_owned());
        }
    }
}

impl Recorder {
    fn status_of(&self, node: &NodeId) -> Option<NodeStatus> {
        self.reports
            .lock()
            .ok()?
            .iter()
            .filter(|(id, _, _)| id == node)
            .map(|(_, status, _)| *status)
            .last()
    }
}

fn shell_echo_command() -> &'static str {
    if cfg!(windows) { "more" } else { "cat" }
}

fn shell_sleep_command() -> &'static str {
    if cfg!(windows) {
        "ping -n 30 127.0.0.1"
    } else {
        "sleep 30"
    }
}

fn doc_from(demo: &lms_workflow::demo::DemoWorkflow) -> CanvasFile {
    let mut doc = CanvasFile::default();
    doc.nodes = demo.nodes.clone();
    for (index, (from, to)) in demo.edges.iter().enumerate() {
        let mut edge = CanvasEdge::new(
            NodeId::new(format!("demo-edge-{index}")).expect("id"),
            from.clone(),
            to.clone(),
        );
        edge.from_side = Some(NodeSide::Right);
        edge.to_side = Some(NodeSide::Left);
        doc.edges.push(edge);
    }
    doc
}

fn pid_is_alive(pid: u32) -> bool {
    if cfg!(windows) {
        let output = std::process::Command::new("tasklist")
            .args(["/FI", &format!("PID eq {pid}"), "/NH"])
            .output();
        match output {
            Ok(output) => String::from_utf8_lossy(&output.stdout).contains(&pid.to_string()),
            Err(_) => false,
        }
    } else {
        match std::process::Command::new("kill")
            .args(["-0", &pid.to_string()])
            .status()
        {
            Ok(status) => status.success(),
            Err(_) => false,
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn demo_pipeline_writes_a_note_end_to_end() {
    let dir = tempfile::tempdir().expect("tempdir");
    let vault_root = dir.path().to_path_buf();
    let vault = Vault::open(&vault_root).expect("vault");

    let demo = demo_workflow(WorldPos::new(0.0, 0.0));
    let mut doc = doc_from(&demo);
    let trigger = demo.trigger().expect("trigger").id.clone();
    let input_id = demo
        .nodes
        .iter()
        .find(|node| !node.is_trigger() && !node.is_runner() && !node.is_vault_write())
        .expect("input")
        .id
        .clone();
    let cli_id = demo.cli().expect("cli").id.clone();
    let write_id = demo.writer().expect("write").id.clone();
    for node in &mut doc.nodes {
        if node.is_runner() {
            node.set_lms_command(shell_echo_command());
        }
    }

    let recorder = Arc::new(Recorder::default());
    let observer: Arc<dyn RunObserver> = recorder.clone();
    let outcome = run_workflow(
        RunRequest {
            vault_root: vault_root.clone(),
            doc,
            trigger,
        },
        observer,
        CancellationToken::new(),
    )
    .await;
    assert!(
        matches!(outcome, RunOutcome::Success { nodes: 4, .. }),
        "{outcome:?}"
    );

    for id in [&input_id, &cli_id, &write_id] {
        assert_eq!(
            recorder.status_of(id),
            Some(NodeStatus::Success),
            "node {id} did not succeed: {:?}",
            recorder.reports.lock().expect("reports")
        );
    }

    // Live output reached the CLI card.
    assert!(
        recorder
            .lines
            .lock()
            .expect("lines")
            .iter()
            .any(|(id, line)| id == &cli_id && line.contains("Brief")),
        "no live CLI output"
    );

    // The note exists with the rendered template and the command output.
    let inbox = vault_root.join("inbox");
    let mut notes: Vec<_> = std::fs::read_dir(&inbox)
        .expect("inbox")
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path())
        .collect();
    notes.sort();
    assert_eq!(notes.len(), 1, "expected one written note: {notes:?}");
    let content = std::fs::read_to_string(&notes[0]).expect("read note");
    assert!(content.contains("# Brief"), "{content}");
    assert!(content.contains("Date:"), "{content}");

    // The Vault Write node asked the canvas to place the result card.
    let cards = recorder.cards.lock().expect("cards");
    assert_eq!(cards.len(), 1, "{cards:?}");
    assert!(notes[0].ends_with(cards[0].0.replace('/', std::path::MAIN_SEPARATOR_STR)));
    assert!(recorder.warnings.lock().expect("warnings").is_empty());

    // Full CLI output is on disk even though the in-memory capture is capped.
    let logs = vault_root.join(".low-multi-space").join("logs");
    let log_files: Vec<_> = std::fs::read_dir(&logs)
        .expect("logs dir")
        .filter_map(|entry| entry.ok())
        .collect();
    assert_eq!(log_files.len(), 1, "{log_files:?}");
    let log = std::fs::read_to_string(log_files[0].path()).expect("log file");
    assert!(log.contains("[out]"), "{log}");

    // Keep the vault alive until the assertions above are done.
    drop(vault);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancel_stops_a_long_command_and_kills_it() {
    let dir = tempfile::tempdir().expect("tempdir");
    let vault_root = dir.path().to_path_buf();
    Vault::open(&vault_root).expect("vault");

    let trigger =
        CanvasNode::new_trigger(NodeId::new("trigger").expect("id"), 0.0, 0.0, 200.0, 120.0);
    let cli = CanvasNode::new_runner(
        NodeId::new("cli").expect("id"),
        shell_sleep_command(),
        300.0,
        0.0,
        400.0,
        200.0,
    );
    let cli_timeout = 60;
    let mut cli = cli;
    cli.set_lms_timeout_secs(cli_timeout);
    let mut doc = CanvasFile::default();
    doc.nodes.push(trigger.clone());
    doc.nodes.push(cli);
    let mut edge = CanvasEdge::new(
        NodeId::new("edge").expect("id"),
        trigger.id.clone(),
        NodeId::new("cli").expect("id"),
    );
    edge.from_side = Some(NodeSide::Right);
    edge.to_side = Some(NodeSide::Left);
    doc.edges.push(edge);

    let recorder = Arc::new(Recorder::default());
    let observer: Arc<dyn RunObserver> = recorder.clone();
    let cancel = CancellationToken::new();
    let handle = tokio::spawn(run_workflow(
        RunRequest {
            vault_root,
            doc,
            trigger: trigger.id.clone(),
        },
        observer,
        cancel.clone(),
    ));

    tokio::time::sleep(Duration::from_millis(700)).await;
    cancel.cancel();
    let outcome = tokio::time::timeout(Duration::from_secs(10), handle)
        .await
        .expect("run did not stop after cancel")
        .expect("join");
    assert_eq!(outcome, RunOutcome::Cancelled);

    let cli_id = NodeId::new("cli").expect("id");
    assert_eq!(
        recorder.status_of(&cli_id),
        Some(NodeStatus::Running),
        "the node should have been running when cancelled"
    );

    let pid = recorder
        .pids
        .lock()
        .expect("pids")
        .iter()
        .find(|(id, _)| id == &cli_id)
        .and_then(|(_, pid)| *pid);
    let pid = pid.expect("runner pid was not reported");
    tokio::time::sleep(Duration::from_millis(900)).await;
    assert!(
        !pid_is_alive(pid),
        "process {pid} survived the cancellation"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unreachable_inputs_do_not_block_the_run() {
    let dir = tempfile::tempdir().expect("tempdir");
    let vault_root = dir.path().to_path_buf();
    Vault::open(&vault_root).expect("vault");

    let trigger = CanvasNode::new_trigger(NodeId::new("wft").expect("id"), 0.0, 0.0, 200.0, 120.0);
    let b = CanvasNode::new_text(
        NodeId::new("b").expect("id"),
        300.0,
        0.0,
        300.0,
        200.0,
        "B body",
    );
    let c = CanvasNode::new_text(
        NodeId::new("c").expect("id"),
        300.0,
        300.0,
        300.0,
        200.0,
        "C body",
    );
    let mut doc = CanvasFile::default();
    doc.nodes.extend([trigger.clone(), b.clone(), c.clone()]);
    // Trigger feeds B; C also feeds B but C is not reachable from the trigger.
    let doc = linked(doc, &[(0, 1), (2, 1)]);

    let recorder = Arc::new(Recorder::default());
    let observer: Arc<dyn RunObserver> = recorder.clone();
    let outcome = run_workflow(
        RunRequest {
            vault_root,
            doc,
            trigger: trigger.id.clone(),
        },
        observer,
        CancellationToken::new(),
    )
    .await;

    assert!(
        matches!(outcome, RunOutcome::Success { nodes: 2, .. }),
        "B must run without waiting for the unreachable C: {outcome:?}"
    );
    assert_eq!(recorder.status_of(&b.id), Some(NodeStatus::Success));
    assert_eq!(recorder.status_of(&c.id), None, "C must not run");
    let warnings = recorder.warnings.lock().expect("warnings");
    assert!(
        warnings.iter().any(|warning| warning.contains('1')),
        "{warnings:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn runs_of_one_trigger_get_unique_log_files() {
    let dir = tempfile::tempdir().expect("tempdir");
    let vault_root = dir.path().to_path_buf();
    Vault::open(&vault_root).expect("vault");

    let trigger = CanvasNode::new_trigger(NodeId::new("wft").expect("id"), 0.0, 0.0, 200.0, 120.0);
    let mut cli = CanvasNode::new_runner(
        NodeId::new("cli").expect("id"),
        shell_echo_command(),
        300.0,
        0.0,
        400.0,
        200.0,
    );
    cli.set_lms_timeout_secs(30);
    let mut doc = CanvasFile::default();
    doc.nodes.push(trigger.clone());
    doc.nodes.push(cli);
    let doc = linked_long(&doc, trigger.id.clone(), NodeId::new("cli").expect("id"));

    for _ in 0..2 {
        let recorder = Arc::new(Recorder::default());
        let observer: Arc<dyn RunObserver> = recorder.clone();
        let outcome = run_workflow(
            RunRequest {
                vault_root: vault_root.clone(),
                doc: doc.clone(),
                trigger: trigger.id.clone(),
            },
            observer,
            CancellationToken::new(),
        )
        .await;
        assert!(matches!(outcome, RunOutcome::Success { .. }), "{outcome:?}");
    }

    let logs: Vec<_> = std::fs::read_dir(vault_root.join(".low-multi-space").join("logs"))
        .expect("logs")
        .filter_map(|entry| entry.ok())
        .collect();
    assert_eq!(logs.len(), 2, "each run must keep its own log: {logs:?}");
}

fn linked_long(doc: &CanvasFile, from: NodeId, to: NodeId) -> CanvasFile {
    let mut doc = doc.clone();
    let mut edge = CanvasEdge::new(NodeId::new("edge-long").expect("id"), from, to);
    edge.from_side = Some(NodeSide::Right);
    edge.to_side = Some(NodeSide::Left);
    doc.edges.push(edge);
    doc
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

fn linked(mut doc: CanvasFile, pairs: &[(usize, usize)]) -> CanvasFile {
    for (index, (from, to)) in pairs.iter().enumerate() {
        let mut edge = CanvasEdge::new(
            NodeId::new(format!("edge-{index}")).expect("id"),
            doc.nodes[*from].id.clone(),
            doc.nodes[*to].id.clone(),
        );
        edge.from_side = Some(NodeSide::Right);
        edge.to_side = Some(NodeSide::Left);
        doc.edges.push(edge);
    }
    doc
}

#[tokio::test]
async fn cycle_is_rejected_before_a_run() {
    let a = CanvasNode::new_text(NodeId::new("a").expect("id"), 0.0, 0.0, 300.0, 200.0, "a");
    let b = CanvasNode::new_text(NodeId::new("b").expect("id"), 0.0, 0.0, 300.0, 200.0, "b");
    let trigger =
        CanvasNode::new_trigger(NodeId::new("trigger").expect("id"), 0.0, 0.0, 200.0, 120.0);
    let mut doc = CanvasFile::default();
    doc.nodes.extend([trigger, a, b]);
    let doc = linked(doc, &[(0, 1), (1, 2), (2, 1)]);
    let graph = WorkflowGraph::build(&doc).expect("graph");
    let error = graph
        .validate_run(&NodeId::new("trigger").expect("id"))
        .expect_err("cycle must be rejected");
    assert!(matches!(error, GraphError::Cycle(_)), "{error}");
}

#[tokio::test]
async fn missing_input_is_rejected_before_a_run() {
    let trigger =
        CanvasNode::new_trigger(NodeId::new("trigger").expect("id"), 0.0, 0.0, 200.0, 120.0);
    let mut doc = CanvasFile::default();
    doc.nodes.push(trigger);
    doc.nodes.push(runner("cli"));
    doc.nodes.push(writer());
    // CLI feeds the writer but nothing feeds the CLI.
    let doc = linked(doc, &[(1, 2)]);
    let graph = WorkflowGraph::build(&doc).expect("graph");
    let error = graph
        .validate_run(&NodeId::new("trigger").expect("id"))
        .expect_err("missing input must be rejected");
    assert!(matches!(error, GraphError::MissingInput { .. }), "{error}");
}

#[tokio::test]
async fn incompatible_ports_are_rejected_at_link_build_time() {
    let trigger =
        CanvasNode::new_trigger(NodeId::new("trigger").expect("id"), 0.0, 0.0, 200.0, 120.0);
    let mut doc = CanvasFile::default();
    doc.nodes.push(trigger);
    doc.nodes.push(writer());
    let doc = linked(doc, &[(0, 1)]);
    let error = WorkflowGraph::build(&doc).expect_err("incompatible ports");
    assert!(
        matches!(error, GraphError::IncompatiblePort { .. }),
        "{error}"
    );
}
