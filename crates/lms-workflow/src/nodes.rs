//! Node executors for the A1 catalog: Trigger, Input, CLI Agent/Shell and
//! Vault Write.
//!
//! Every executor receives the payloads of its incoming links (one per edge)
//! and returns exactly one [`NodeValue`].

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use lms_pty::{
    RunnerContext, RunnerControl, RunnerError, RunnerEvent, RunnerEventSink, RunnerSpec,
    run_headless,
};
use lms_types::{CanvasNode, NodeValue, NoteDocument, prompt_context_join};
use lms_vault::{NoteMeta, Vault, WriteSuppressionRegistry};
use serde_json::{Map, Value};
use tokio_util::sync::CancellationToken;

use crate::engine::RunObserver;
use crate::time;

/// Captured stdout/stderr is bounded so a runaway script cannot OOM the app.
pub const MAX_CAPTURE_BYTES: usize = 10 * 1024 * 1024;
const DEFAULT_TIMEOUT_SECS: u64 = 300;

/// Shared, I/O-capable environment of a run.
pub struct NodeEnv {
    pub vault: Vault,
    pub registry: Arc<WriteSuppressionRegistry>,
}

impl NodeEnv {
    pub fn new(vault: Vault, registry: Arc<WriteSuppressionRegistry>) -> Self {
        Self { vault, registry }
    }
}

/// Why a single node failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NodeError {
    EmptyCommand,
    EmptyInput,
    EmptyPath,
    Cancelled,
    Vault(String),
    Command(String),
}

impl std::fmt::Display for NodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::EmptyCommand => write!(f, "у CLI-ноды пустая команда"),
            Self::EmptyInput => write!(f, "нода получила пустой вход"),
            Self::EmptyPath => write!(f, "у Vault Write пустой путь"),
            Self::Cancelled => write!(f, "выполнение отменено"),
            Self::Vault(message) => write!(f, "vault: {message}"),
            Self::Command(message) => write!(f, "команда: {message}"),
        }
    }
}

impl std::error::Error for NodeError {}

/// Run one node and produce its output packet.
pub async fn execute(
    node: &CanvasNode,
    inputs: Vec<NodeValue>,
    env: &NodeEnv,
    observer: &Arc<dyn RunObserver>,
    cancel: &CancellationToken,
    run_tag: &str,
) -> Result<NodeValue, NodeError> {
    if node.is_trigger() {
        return Ok(NodeValue::Signal);
    }
    if node.is_runner() {
        return run_cli(node, &inputs, env, observer, cancel, run_tag).await;
    }
    if node.is_vault_write() {
        return run_vault_write(node, &inputs, env, observer).await;
    }
    run_input(node, &inputs, env).await
}

async fn run_input(
    node: &CanvasNode,
    inputs: &[NodeValue],
    env: &NodeEnv,
) -> Result<NodeValue, NodeError> {
    let template = if node.is_markdown() {
        let Some(rel) = node.file.clone() else {
            return Err(NodeError::EmptyInput);
        };
        let vault = env.vault.clone();
        tokio::task::spawn_blocking(move || vault.read_text(&rel))
            .await
            .map_err(|error| NodeError::Vault(error.to_string()))?
            .map_err(|error| NodeError::Vault(error.to_string()))?
    } else {
        node.text.clone().unwrap_or_default()
    };
    let template = node
        .lms_template()
        .filter(|template| !template.trim().is_empty())
        .map(str::to_owned)
        .unwrap_or(template);
    let prompt = prompt_context_join(inputs);
    let rendered = time::render_template(
        &template,
        &prompt,
        &time::format_date(time::unix_secs_now()),
    );
    if rendered.trim().is_empty() {
        return Err(NodeError::EmptyInput);
    }
    Ok(NodeValue::text(rendered))
}

async fn run_cli(
    node: &CanvasNode,
    inputs: &[NodeValue],
    env: &NodeEnv,
    observer: &Arc<dyn RunObserver>,
    cancel: &CancellationToken,
    run_tag: &str,
) -> Result<NodeValue, NodeError> {
    let mut command = node.lms_command().unwrap_or("").trim().to_owned();
    if command.is_empty() {
        return Err(NodeError::EmptyCommand);
    }
    let prompt = prompt_context_join(inputs);
    let date = time::format_date(time::unix_secs_now());
    command = command
        .replace("{{input}}", &prompt)
        .replace("{{date}}", &date);

    let mut context_file: Option<PathBuf> = None;
    let wants_file = command.contains("{{context_file}}") || node.lms_context_mode() == "file";
    if wants_file {
        let rel = format!(".low-multi-space/context/{}-{run_tag}.md", node.id.as_str());
        let vault = env.vault.clone();
        let registry = Arc::clone(&env.registry);
        let body = prompt.clone();
        let path =
            tokio::task::spawn_blocking(move || vault.write_text_atomic(&rel, &body, &registry))
                .await
                .map_err(|error| NodeError::Vault(error.to_string()))?
                .map_err(|error| NodeError::Vault(error.to_string()))?
                .path;
        command = command.replace("{{context_file}}", &quote_path(&path));
        context_file = Some(path);
    }

    let mut context = RunnerContext::new(env.vault.root(), env.vault.root());
    if let Some(path) = context_file.clone() {
        context = context.with_context_file(path);
    }
    let timeout = Duration::from_secs(node.lms_timeout_secs().unwrap_or(DEFAULT_TIMEOUT_SECS));
    let spec = RunnerSpec::shell(command)
        .cwd(env.vault.root())
        .with_lms_context(&context)
        .stdin(prompt.clone())
        .timeout(timeout);

    let node_id = node.id.clone();
    let sink_observer = Arc::clone(observer);
    let sink_node = node_id.clone();
    // Full output goes to `.low-multi-space/logs`, while the in-memory capture
    // is capped so a runaway script cannot OOM the app.
    let log_path = env
        .vault
        .root()
        .join(".low-multi-space")
        .join("logs")
        .join(format!("{}-{run_tag}.log", node.id.as_str()));
    if let Some(parent) = log_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let log_file = std::fs::File::create(&log_path).ok();
    let log_sink =
        log_file.map(|file| Arc::new(std::sync::Mutex::new(std::io::BufWriter::new(file))));
    let log_for_sink = log_sink.clone();
    let sink: RunnerEventSink = Arc::new(move |event| match event {
        RunnerEvent::Started { pid } => sink_observer.node_started(&sink_node, pid),
        RunnerEvent::StdoutLine(line) => {
            sink_observer.node_line(&sink_node, &line, false);
            write_log(&log_for_sink, "out", &line);
        }
        RunnerEvent::StderrLine(line) => {
            sink_observer.node_line(&sink_node, &line, true);
            write_log(&log_for_sink, "err", &line);
        }
    });

    let control = RunnerControl::new();
    let cancel_control = control.clone();
    let mut handle = tokio::spawn(async move { run_headless(spec, control, sink).await });
    let result = tokio::select! {
        result = &mut handle => match result {
            Ok(result) => result,
            Err(error) => Err(RunnerError::Join(error.to_string())),
        },
        _ = cancel.cancelled() => {
            // Kill the process tree, then let the runner task observe it.
            cancel_control.cancel();
            let _ = tokio::time::timeout(Duration::from_secs(3), &mut handle).await;
            Err(RunnerError::Cancelled)
        }
    };

    if let Some(path) = context_file {
        let _ = std::fs::remove_file(path);
    }

    match result {
        Ok(output) => {
            let code = output.code.unwrap_or(if output.success { 0 } else { 1 });
            Ok(NodeValue::command_output(
                code,
                cap_capture(&output.stdout),
                cap_capture(&output.stderr),
                output.duration.as_millis().min(u64::MAX as u128) as u64,
            ))
        }
        Err(RunnerError::Cancelled) => Err(NodeError::Cancelled),
        Err(error) => Err(NodeError::Command(error.to_string())),
    }
}

async fn run_vault_write(
    node: &CanvasNode,
    inputs: &[NodeValue],
    env: &NodeEnv,
    observer: &Arc<dyn RunObserver>,
) -> Result<NodeValue, NodeError> {
    let input = prompt_context_join(inputs);
    let date = time::format_date(time::unix_secs_now());
    let template = node.text.clone().unwrap_or_default();
    let content = if template.trim().is_empty() {
        input.clone()
    } else {
        time::render_template(&template, &input, &date)
    };
    if content.trim().is_empty() {
        return Err(NodeError::EmptyInput);
    }
    let path_template = node
        .lms_vault_path()
        .filter(|path| !path.trim().is_empty())
        .unwrap_or("inbox/{{date}} note.md")
        .to_owned();
    let rel = time::render_template(&path_template, &content, &date);
    if rel.trim().is_empty() {
        return Err(NodeError::EmptyPath);
    }

    let vault = env.vault.clone();
    let registry = Arc::clone(&env.registry);
    let body = content.clone();
    let rel_for_write = rel.clone();
    tokio::task::spawn_blocking(move || vault.write_text_atomic(&rel_for_write, &body, &registry))
        .await
        .map_err(|error| NodeError::Vault(error.to_string()))?
        .map_err(|error| NodeError::Vault(error.to_string()))?;

    if node.lms_place_card() {
        observer.card_written(&rel, node.x + node.width + 48.0, node.y);
    }

    let meta = NoteMeta::parse(&rel, &content);
    let note = NoteDocument {
        relative_path: PathBuf::from(&rel),
        title: meta.title,
        frontmatter: frontmatter_json(meta.frontmatter),
        tags: meta.tags,
        outgoing_links: meta.links,
        content,
        modified_unix_ms: time::unix_ms_now(),
    };
    Ok(NodeValue::note(note))
}

fn frontmatter_json(frontmatter: std::collections::BTreeMap<String, String>) -> Value {
    let mut map = Map::new();
    for (key, value) in frontmatter {
        map.insert(key, Value::String(value));
    }
    Value::Object(map)
}

/// Append one line to the run log; failures are ignored (logging must never
/// break a run).
fn write_log(
    log: &Option<Arc<std::sync::Mutex<std::io::BufWriter<std::fs::File>>>>,
    stream: &str,
    line: &str,
) {
    let Some(log) = log else {
        return;
    };
    if let Ok(mut writer) = log.lock() {
        use std::io::Write;
        let _ = writeln!(writer, "[{stream}] {line}");
    }
}

fn quote_path(path: &std::path::Path) -> String {
    let text = path.to_string_lossy();
    if text.contains(' ') {
        format!("\"{text}\"")
    } else {
        text.into_owned()
    }
}

/// Bound a captured stream, keeping the head and marking the truncation.
fn cap_capture(text: &str) -> String {
    if text.len() <= MAX_CAPTURE_BYTES {
        return text.to_owned();
    }
    let mut cut = MAX_CAPTURE_BYTES;
    while !text.is_char_boundary(cut) && cut > 0 {
        cut -= 1;
    }
    format!(
        "{}\n…[truncated at {MAX_CAPTURE_BYTES} bytes]",
        &text[..cut]
    )
}

/// Duration of the whole node execution, reported by the engine.
pub fn elapsed_ms(started: Instant) -> u64 {
    started.elapsed().as_millis().min(u64::MAX as u128) as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn captures_are_capped_on_a_char_boundary() {
        let short = "ok";
        assert_eq!(cap_capture(short), "ok");

        let mut big = "я".repeat(MAX_CAPTURE_BYTES);
        big.push('x');
        let capped = cap_capture(&big);
        assert!(capped.len() <= MAX_CAPTURE_BYTES + 64);
        assert!(capped.contains("truncated"));
    }

    #[test]
    fn paths_with_spaces_are_quoted() {
        let plain = quote_path(std::path::Path::new("C:/vault/ctx.md"));
        assert_eq!(plain, "C:/vault/ctx.md");
        let spaced = quote_path(std::path::Path::new("C:/my vault/ctx.md"));
        assert_eq!(spaced, "\"C:/my vault/ctx.md\"");
    }

    #[test]
    fn frontmatter_becomes_json_object() {
        let mut map = std::collections::BTreeMap::new();
        map.insert("title".to_owned(), "Plan".to_owned());
        let value = frontmatter_json(map);
        assert_eq!(value["title"], "Plan");
    }
}
