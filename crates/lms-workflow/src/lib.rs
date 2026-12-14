//! Headless command runtime and the internal value bus.
//!
//! This is the foundation of the Dual-Mode Terminal / CLI AI Runtime:
//! commands are executed with `tokio::process::Command` (never on the render
//! thread) and results are published as [`NodeValue`] payloads over a
//! `tokio::sync::broadcast` bus. No MCP, no external daemons.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use lms_types::{NodeId, NodeValue};
use thiserror::Error;
use tokio::sync::broadcast;

#[derive(Debug, Clone)]
pub struct RunSpec {
    pub program: String,
    pub args: Vec<String>,
    pub cwd: Option<PathBuf>,
    pub env: Vec<(String, String)>,
    pub timeout: Duration,
}

impl RunSpec {
    pub fn new(program: impl Into<String>) -> Self {
        Self {
            program: program.into(),
            args: Vec::new(),
            cwd: None,
            env: Vec::new(),
            timeout: Duration::from_secs(60),
        }
    }

    pub fn arg(mut self, arg: impl Into<String>) -> Self {
        self.args.push(arg.into());
        self
    }

    pub fn args<I, S>(mut self, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.args.extend(args.into_iter().map(Into::into));
        self
    }

    pub fn cwd(mut self, cwd: impl Into<PathBuf>) -> Self {
        self.cwd = Some(cwd.into());
        self
    }

    pub fn env(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.env.push((key.into(), value.into()));
        self
    }

    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Run a raw shell command line (`cmd /C` on Windows, `sh -c` elsewhere).
    pub fn shell(command: impl Into<String>) -> Self {
        let command = command.into();
        if cfg!(windows) {
            Self::new("cmd").args(["/C", command.as_str()])
        } else {
            Self::new("sh").args(["-c", command.as_str()])
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct RunOutput {
    pub success: bool,
    pub code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

#[derive(Debug, Error)]
pub enum WorkflowError {
    #[error("failed to spawn {program}: {source}")]
    Spawn {
        program: String,
        #[source]
        source: std::io::Error,
    },
    #[error("failed to wait for {program}: {source}")]
    Wait {
        program: String,
        #[source]
        source: std::io::Error,
    },
    #[error("command {program} timed out after {timeout:?}")]
    Timeout { program: String, timeout: Duration },
    #[error("command produced no output pipe")]
    MissingPipe,
}

/// Execute a command headlessly and capture its output.
///
/// The child is killed if it exceeds the configured timeout.
pub async fn run_headless(spec: RunSpec) -> Result<RunOutput, WorkflowError> {
    let mut command = tokio::process::Command::new(&spec.program);
    command
        .args(&spec.args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    if let Some(cwd) = &spec.cwd {
        command.current_dir(cwd);
    }
    for (key, value) in &spec.env {
        command.env(key, value);
    }

    let child = command.spawn().map_err(|source| WorkflowError::Spawn {
        program: spec.program.clone(),
        source,
    })?;

    let output = match tokio::time::timeout(spec.timeout, child.wait_with_output()).await {
        Ok(Ok(output)) => output,
        Ok(Err(source)) => {
            return Err(WorkflowError::Wait {
                program: spec.program,
                source,
            });
        }
        Err(_) => {
            // `kill_on_drop(true)` kills the child when the future is dropped.
            return Err(WorkflowError::Timeout {
                program: spec.program,
                timeout: spec.timeout,
            });
        }
    };

    Ok(RunOutput {
        success: output.status.success(),
        code: output.status.code(),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    })
}

/// A published bus event.
#[derive(Debug, Clone)]
pub struct NodeEvent {
    pub node: NodeId,
    pub value: Arc<NodeValue>,
}

/// Fan-out bus for node values (Zero-MCP data path).
#[derive(Debug, Clone)]
pub struct WorkflowBus {
    sender: broadcast::Sender<NodeEvent>,
}

impl WorkflowBus {
    pub fn new(capacity: usize) -> Self {
        let (sender, _) = broadcast::channel(capacity.max(1));
        Self { sender }
    }

    pub fn subscribe(&self) -> broadcast::Receiver<NodeEvent> {
        self.sender.subscribe()
    }

    /// Publish a value; returns the number of active receivers.
    pub fn publish(&self, node: NodeId, value: Arc<NodeValue>) -> usize {
        self.sender.send(NodeEvent { node, value }).unwrap_or(0)
    }

    pub fn receiver_count(&self) -> usize {
        self.sender.receiver_count()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn echo_spec() -> RunSpec {
        if cfg!(windows) {
            RunSpec::new("cmd").args(["/C", "echo", "hello"]).timeout(Duration::from_secs(10))
        } else {
            RunSpec::new("sh")
                .args(["-c", "echo hello"])
                .timeout(Duration::from_secs(10))
        }
    }

    #[tokio::test]
    async fn captures_stdout_and_success() {
        let output = run_headless(echo_spec()).await.expect("run");
        assert!(output.success);
        assert_eq!(output.code, Some(0));
        assert!(output.stdout.contains("hello"), "{:?}", output.stdout);
    }

    #[tokio::test]
    async fn reports_nonzero_exit_code() {
        let spec = if cfg!(windows) {
            RunSpec::new("cmd").args(["/C", "exit", "3"])
        } else {
            RunSpec::new("sh").args(["-c", "exit 3"])
        };
        let output = run_headless(spec).await.expect("run");
        assert!(!output.success);
        assert_eq!(output.code, Some(3));
    }

    #[tokio::test]
    async fn reports_missing_program() {
        let spec = RunSpec::new("lms-definitely-missing-binary");
        assert!(matches!(
            run_headless(spec).await,
            Err(WorkflowError::Spawn { .. })
        ));
    }

    #[tokio::test]
    async fn times_out_long_commands() {
        let spec = if cfg!(windows) {
            RunSpec::new("cmd")
                .args(["/C", "ping", "-n", "10", "127.0.0.1"])
                .timeout(Duration::from_millis(80))
        } else {
            RunSpec::new("sh")
                .args(["-c", "sleep 5"])
                .timeout(Duration::from_millis(80))
        };
        let started = std::time::Instant::now();
        let result = run_headless(spec).await;
        assert!(started.elapsed() < Duration::from_secs(3));
        assert!(
            matches!(result, Err(WorkflowError::Timeout { .. })),
            "{result:?}"
        );
    }

    #[tokio::test]
    async fn bus_fans_out_values() {
        let bus = WorkflowBus::new(8);
        let mut rx = bus.subscribe();
        let node = NodeId::new("n1").expect("id");
        let value = Arc::new(NodeValue::text("payload"));
        assert_eq!(bus.publish(node.clone(), Arc::clone(&value)), 1);
        let event = rx.recv().await.expect("event");
        assert_eq!(event.node, node);
        assert_eq!(event.value.as_ref(), value.as_ref());
    }
}
