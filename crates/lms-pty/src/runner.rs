//! Streaming headless command runner.
//!
//! This lives in `lms-pty` because it owns process lifecycle: stdin feeding,
//! line-by-line stdout/stderr streaming, timeouts and process-tree termination.
//! The sink is invoked from Tokio worker tasks; the app bridges it to
//! `ctx.request_repaint()` so no UI frame ever waits on a child process.

use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use thiserror::Error;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWriteExt, BufReader};
use tokio::sync::Notify;

const MAX_CAPTURE_BYTES: usize = 8 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct RunnerContext {
    pub vault_root: PathBuf,
    pub active_dir: PathBuf,
    pub context_file: Option<PathBuf>,
}

impl RunnerContext {
    pub fn new(vault_root: impl Into<PathBuf>, active_dir: impl Into<PathBuf>) -> Self {
        Self {
            vault_root: vault_root.into(),
            active_dir: active_dir.into(),
            context_file: None,
        }
    }

    pub fn with_context_file(mut self, context_file: impl Into<PathBuf>) -> Self {
        self.context_file = Some(context_file.into());
        self
    }
}

#[derive(Debug, Clone)]
pub struct RunnerSpec {
    pub program: String,
    pub args: Vec<String>,
    pub cwd: Option<PathBuf>,
    pub env: Vec<(String, String)>,
    pub stdin: Vec<u8>,
    pub timeout: Duration,
}

impl RunnerSpec {
    pub fn command(program: impl Into<String>, args: Vec<String>) -> Self {
        Self {
            program: program.into(),
            args,
            cwd: None,
            env: Vec::new(),
            stdin: Vec::new(),
            timeout: Duration::from_secs(300),
        }
    }

    /// Run a raw shell command line (`cmd /C` on Windows, `sh -c` elsewhere).
    pub fn shell(command: impl Into<String>) -> Self {
        let command = command.into();
        if cfg!(windows) {
            Self::command("cmd", vec!["/C".to_owned(), command])
        } else {
            Self::command("sh", vec!["-c".to_owned(), command])
        }
    }

    pub fn cwd(mut self, cwd: impl Into<PathBuf>) -> Self {
        self.cwd = Some(cwd.into());
        self
    }

    pub fn env(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.env.push((key.into(), value.into()));
        self
    }

    pub fn stdin(mut self, stdin: impl Into<Vec<u8>>) -> Self {
        self.stdin = stdin.into();
        self
    }

    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Inject the shared LMS context variables consumed by agents/scripts.
    pub fn with_lms_context(mut self, context: &RunnerContext) -> Self {
        self.env.push((
            "LMS_VAULT_ROOT".to_owned(),
            context.vault_root.to_string_lossy().into_owned(),
        ));
        self.env.push((
            "LMS_ACTIVE_DIR".to_owned(),
            context.active_dir.to_string_lossy().into_owned(),
        ));
        self.env.push((
            "LMS_CONTEXT_FILE".to_owned(),
            context
                .context_file
                .as_ref()
                .map(|path| path.to_string_lossy().into_owned())
                .unwrap_or_default(),
        ));
        self
    }
}

#[derive(Debug, Clone)]
pub enum RunnerEvent {
    Started { pid: Option<u32> },
    StdoutLine(String),
    StderrLine(String),
}

pub type RunnerEventSink = Arc<dyn Fn(RunnerEvent) + Send + Sync>;

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum RunnerError {
    #[error("failed to spawn runner process: {0}")]
    Spawn(String),
    #[error("runner i/o error: {0}")]
    Io(String),
    #[error("runner timed out after {0:?}")]
    Timeout(Duration),
    #[error("runner cancelled")]
    Cancelled,
    #[error("runner task failed: {0}")]
    Join(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunOutput {
    pub stdout: String,
    pub stderr: String,
    pub success: bool,
    pub code: Option<i32>,
    pub duration: Duration,
}

#[derive(Debug, Default)]
struct RunnerControlInner {
    cancelled: AtomicBool,
    pid: Mutex<Option<u32>>,
    notify: Notify,
}

/// Cancellation handle shared with the UI/core dispatcher.
#[derive(Debug, Clone, Default)]
pub struct RunnerControl {
    inner: Arc<RunnerControlInner>,
}

impl RunnerControl {
    pub fn new() -> Self {
        Self::default()
    }

    /// Kill the process tree and wake the waiting runner task.
    pub fn cancel(&self) {
        self.inner.cancelled.store(true, Ordering::SeqCst);
        self.inner.notify.notify_waiters();
        kill_process_tree(self.pid());
    }

    pub fn is_cancelled(&self) -> bool {
        self.inner.cancelled.load(Ordering::SeqCst)
    }

    pub fn pid(&self) -> Option<u32> {
        self.inner.pid.lock().ok().and_then(|pid| *pid)
    }

    /// Whether two handles refer to the same runner instance.
    pub fn same_instance(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.inner, &other.inner)
    }

    fn set_pid(&self, pid: Option<u32>) {
        if let Ok(mut slot) = self.inner.pid.lock() {
            *slot = pid;
        }
    }

    async fn wait_cancelled(&self) {
        loop {
            if self.is_cancelled() {
                return;
            }
            self.inner.notify.notified().await;
        }
    }
}

fn kill_process_tree(pid: Option<u32>) {
    let Some(pid) = pid else {
        return;
    };
    #[cfg(windows)]
    {
        let _ = std::process::Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    #[cfg(unix)]
    {
        let _ = std::process::Command::new("kill")
            .args(["-9", &format!("-{pid}")])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

/// Execute a command with streaming output and cancellation support.
pub async fn run_headless(
    spec: RunnerSpec,
    control: RunnerControl,
    sink: RunnerEventSink,
) -> Result<RunOutput, RunnerError> {
    let started_at = Instant::now();
    let mut command = tokio::process::Command::new(&spec.program);
    command
        .args(&spec.args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    if let Some(cwd) = &spec.cwd {
        command.current_dir(cwd);
    }
    for (key, value) in &spec.env {
        command.env(key, value);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }

    let mut child = command
        .spawn()
        .map_err(|error| RunnerError::Spawn(error.to_string()))?;
    let pid = child.id();
    control.set_pid(pid);
    sink(RunnerEvent::Started { pid });

    if control.is_cancelled() {
        kill_process_tree(pid);
        let _ = child.start_kill();
        let _ = child.wait().await;
        return Err(RunnerError::Cancelled);
    }

    let stdin = child.stdin.take();
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let (Some(stdout), Some(stderr)) = (stdout, stderr) else {
        kill_process_tree(pid);
        let _ = child.start_kill();
        let _ = child.wait().await;
        return Err(RunnerError::Io("missing stdout/stderr pipe".to_owned()));
    };

    let stdin_bytes = spec.stdin.clone();
    let stdin_task = stdin.map(|mut stdin| {
        tokio::spawn(async move {
            if !stdin_bytes.is_empty() {
                let _ = stdin.write_all(&stdin_bytes).await;
            }
            let _ = stdin.shutdown().await;
        })
    });

    let stdout_sink = Arc::clone(&sink);
    let stdout_task = tokio::spawn(read_lines(stdout, stdout_sink, false));
    let stderr_sink = Arc::clone(&sink);
    let stderr_task = tokio::spawn(read_lines(stderr, stderr_sink, true));

    let cancel = control.clone();
    let timeout = spec.timeout;
    let wait_task = tokio::spawn(async move { child.wait().await });
    let status = tokio::select! {
        _ = cancel.wait_cancelled() => {
            kill_process_tree(pid);
            return Err(RunnerError::Cancelled);
        }
        result = tokio::time::timeout(timeout, wait_task) => {
            match result {
                Ok(Ok(Ok(status))) => status,
                Ok(Ok(Err(error))) => {
                    kill_process_tree(pid);
                    return Err(RunnerError::Io(error.to_string()));
                }
                Ok(Err(error)) => {
                    kill_process_tree(pid);
                    return Err(RunnerError::Join(error.to_string()));
                }
                Err(_) => {
                    kill_process_tree(pid);
                    return Err(RunnerError::Timeout(timeout));
                }
            }
        }
    };

    let stdout = stdout_task
        .await
        .map_err(|error| RunnerError::Join(error.to_string()))?
        .map_err(|error| RunnerError::Io(error.to_string()))?;
    let stderr = stderr_task
        .await
        .map_err(|error| RunnerError::Join(error.to_string()))?
        .map_err(|error| RunnerError::Io(error.to_string()))?;
    if let Some(task) = stdin_task {
        let _ = task.await;
    }
    control.set_pid(None);

    Ok(RunOutput {
        stdout,
        stderr,
        success: status.success(),
        code: status.code(),
        duration: started_at.elapsed(),
    })
}

async fn read_lines<R: AsyncRead + Unpin>(
    pipe: R,
    sink: RunnerEventSink,
    stderr: bool,
) -> Result<String, std::io::Error> {
    let mut reader = BufReader::new(pipe);
    let mut collected = String::new();
    let mut buffer = Vec::with_capacity(4096);
    loop {
        buffer.clear();
        let read = reader.read_until(b'\n', &mut buffer).await?;
        if read == 0 {
            break;
        }
        let line = String::from_utf8_lossy(&buffer)
            .trim_end_matches(['\r', '\n'])
            .to_owned();
        if stderr {
            sink(RunnerEvent::StderrLine(line.clone()));
        } else {
            sink(RunnerEvent::StdoutLine(line.clone()));
        }
        if collected.len() < MAX_CAPTURE_BYTES {
            collected.push_str(&line);
            collected.push('\n');
        }
    }
    Ok(collected)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex as StdMutex;
    fn shell_command(command: &str) -> RunnerSpec {
        if cfg!(windows) {
            RunnerSpec::command("cmd", vec!["/C".to_owned(), command.to_owned()])
        } else {
            RunnerSpec::command("sh", vec!["-c".to_owned(), command.to_owned()])
        }
    }

    fn collector() -> (RunnerEventSink, Arc<StdMutex<Vec<String>>>) {
        let lines = Arc::new(StdMutex::new(Vec::new()));
        let sink_lines = Arc::clone(&lines);
        let sink: RunnerEventSink = Arc::new(move |event| {
            if let RunnerEvent::StdoutLine(line) | RunnerEvent::StderrLine(line) = event {
                if let Ok(mut lines) = sink_lines.lock() {
                    lines.push(line);
                }
            }
        });
        (sink, lines)
    }

    #[tokio::test]
    async fn streams_stdout_and_stderr() {
        let spec = shell_command("echo stream-out & echo stream-err 1>&2");
        let (sink, lines) = collector();
        let output = run_headless(spec, RunnerControl::new(), sink)
            .await
            .expect("run");
        assert!(output.stdout.contains("stream-out"));
        assert!(output.stderr.contains("stream-err"), "{:?}", output.stderr);
        let lines = lines.lock().expect("lines");
        assert!(lines.iter().any(|line| line.contains("stream-out")));
        assert!(lines.iter().any(|line| line.contains("stream-err")));
    }

    #[tokio::test]
    async fn feeds_large_stdin() {
        let payload = "x".repeat(256 * 1024);
        let (program, args) = if cfg!(windows) {
            let shell = crate::ShellSpec::detect();
            (
                shell.program,
                vec![
                    "-NoProfile".to_owned(),
                    "-Command".to_owned(),
                    "$s=[Console]::In.ReadToEnd(); [Console]::Out.Write($s.Length)".to_owned(),
                ],
            )
        } else {
            ("sh".to_owned(), vec!["-c".to_owned(), "wc -c".to_owned()])
        };
        let spec = RunnerSpec::command(program, args).stdin(payload.clone());
        let (sink, _) = collector();
        let output = run_headless(spec, RunnerControl::new(), sink)
            .await
            .expect("run");
        let expected = payload.len().to_string();
        assert!(
            output.stdout.contains(&expected),
            "expected {expected}, got {:?}",
            output.stdout
        );
    }

    #[tokio::test]
    async fn cancellation_kills_the_tree() {
        let command = if cfg!(windows) {
            "ping -n 10 127.0.0.1"
        } else {
            "sleep 5"
        };
        let spec = shell_command(command).timeout(Duration::from_secs(30));
        let control = RunnerControl::new();
        let (sink, _) = collector();
        let started = Instant::now();
        let task_control = control.clone();
        let task = tokio::spawn(async move { run_headless(spec, task_control, sink).await });
        tokio::time::sleep(Duration::from_millis(200)).await;
        control.cancel();
        let result = tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .expect("cancel timed out")
            .expect("join");
        assert!(started.elapsed() < Duration::from_secs(4));
        assert_eq!(result, Err(RunnerError::Cancelled));
    }

    #[tokio::test]
    async fn timeout_is_reported() {
        let command = if cfg!(windows) {
            "ping -n 10 127.0.0.1"
        } else {
            "sleep 5"
        };
        let spec = shell_command(command).timeout(Duration::from_millis(120));
        let (sink, _) = collector();
        let result = run_headless(spec, RunnerControl::new(), sink).await;
        assert!(matches!(result, Err(RunnerError::Timeout(_))), "{result:?}");
    }

    #[tokio::test]
    async fn lms_context_env_is_injected() {
        let context = RunnerContext::new("C:/vault", "C:/vault/active")
            .with_context_file("C:/vault/context.md");
        let spec = shell_command("echo %LMS_VAULT_ROOT% %LMS_ACTIVE_DIR% %LMS_CONTEXT_FILE%")
            .with_lms_context(&context);
        let (sink, _) = collector();
        let output = run_headless(spec, RunnerControl::new(), sink)
            .await
            .expect("run");
        assert!(output.stdout.contains("vault"), "{:?}", output.stdout);
        assert!(output.stdout.contains("context.md"), "{:?}", output.stdout);
    }
}
