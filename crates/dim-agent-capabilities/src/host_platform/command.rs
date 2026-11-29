//! One started command: its merged capture, its supervision and its terminal.

use super::output::{
    EXIT_STDIO_GRACE, OUTPUT_FILE_BYTE_LIMIT, OutputSink, bounded_preview, capture_preview,
    head_bytes, pump, truncate_preview,
};
use super::{
    HostPlatform, Isolation, OutputRecord, ProcessSpec, ProcessSpecError, ProcessTree,
    SpawnConfine, SpawnStderr, SpawnStdin, TaskFailure, TaskKind, TaskRecord, TaskStatus, Terminal,
    signal_name,
};
use std::{
    io,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::ChildStdin,
    sync::{Mutex, Notify},
    task::JoinHandle,
};
use tokio_util::sync::CancellationToken;

const INLINE_OUTPUT_CHAR_LIMIT: usize = 30_000;

/// Merged canonical output of one command, inline until it outgrows the
/// budget, then in the output file (TS `ExecOutputCapture`).
struct Capture {
    path: PathBuf,
    inline: String,
    inline_units: usize,
    preview: String,
    file: Option<tokio::fs::File>,
    file_bytes: u64,
    output_bytes: u64,
    truncated: bool,
    failure: Option<TaskFailure>,
}
impl Capture {
    async fn process(&mut self, text: &str) -> io::Result<()> {
        self.output_bytes += text.len() as u64;
        if self.file.is_none() {
            self.inline.push_str(text);
            self.inline_units += text.encode_utf16().count();
            if self.inline_units > INLINE_OUTPUT_CHAR_LIMIT {
                self.create_file().await?;
            }
            return Ok(());
        }
        self.append(text).await
    }
    async fn create_file(&mut self) -> io::Result<()> {
        if self.file.is_some() {
            return Ok(());
        }
        let initial = head_bytes(&self.inline, OUTPUT_FILE_BYTE_LIMIT as usize);
        let mut directory = tokio::fs::DirBuilder::new();
        directory.recursive(true);
        #[cfg(unix)]
        directory.mode(0o700);
        directory
            .create(self.path.parent().expect("output file has a directory"))
            .await?;
        let mut options = tokio::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        options.mode(0o600);
        let mut file = options.open(&self.path).await?;
        tokio::io::AsyncWriteExt::write_all(&mut file, initial.as_bytes()).await?;
        file.sync_all().await?;
        self.file_bytes = initial.len() as u64;
        if initial.len() < self.inline.len() {
            self.truncated = true;
        }
        self.file = Some(file);
        self.inline = String::new();
        self.inline_units = 0;
        Ok(())
    }
    async fn append(&mut self, text: &str) -> io::Result<()> {
        if self.truncated {
            return Ok(());
        }
        let remaining = OUTPUT_FILE_BYTE_LIMIT.saturating_sub(self.file_bytes);
        if remaining == 0 {
            self.truncated = true;
            return Ok(());
        }
        let writable = head_bytes(text, remaining as usize);
        if !writable.is_empty() {
            let file = self.file.as_mut().expect("appending needs the file");
            tokio::io::AsyncWriteExt::write_all(file, writable.as_bytes()).await?;
            self.file_bytes += writable.len() as u64;
        }
        if writable.len() < text.len() {
            self.truncated = true;
        }
        Ok(())
    }
    fn output_path(&self) -> Option<String> {
        self.file
            .as_ref()
            .map(|_| self.path.to_string_lossy().into_owned())
    }
}

pub(crate) struct Output {
    capture: Mutex<Capture>,
    /// Cancelled when the capture failed; the command is then terminated.
    failed: CancellationToken,
    /// Woken after every push, so a waiting read sees the new bytes.
    changed: Notify,
    /// The stdout pipe reached EOF; no more output can arrive.
    stdout_closed: AtomicBool,
}
impl Output {
    async fn ensure_file(&self) -> Result<String, String> {
        let mut capture = self.capture.lock().await;
        if let Some(failure) = &capture.failure {
            return Err(failure.to_string());
        }
        match capture.create_file().await {
            Ok(()) => Ok(capture.path.to_string_lossy().into_owned()),
            Err(error) => {
                let error = error.to_string();
                capture.failure = Some(TaskFailure::OutputWriteFailed {
                    message: error.clone(),
                });
                Err(error)
            }
        }
    }
}
#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OutputTail {
    pub text: String,
    pub total_bytes: u64,
    pub truncated: bool,
}

#[derive(Debug, thiserror::Error)]
pub enum CaptureError {
    #[error("Unknown execution task")]
    Unknown,
    #[error("{0}")]
    Unavailable(String),
}

pub(super) struct StartCommand<'a> {
    pub task_id: &'a str,
    pub spec: ProcessSpec,
    pub roots: &'a [PathBuf],
    pub output_dir: &'a Path,
    pub timeout: Option<u64>,
    pub confine: SpawnConfine,
    pub stdin: SpawnStdin,
    pub stderr: SpawnStderr,
}

impl HostPlatform {
    pub(super) async fn start_command(
        &self,
        request: StartCommand<'_>,
    ) -> Result<(), ProcessSpecError> {
        let StartCommand {
            task_id,
            spec,
            roots,
            output_dir,
            timeout,
            confine,
            stdin,
            stderr,
        } = request;
        if tokio::fs::create_dir_all(output_dir).await.is_err() {
            return Err(ProcessSpecError {
                code: "invalid_request",
                reason: "output directory is not usable".into(),
            });
        }
        if std::fs::symlink_metadata(output_dir.join(format!("{task_id}.log"))).is_ok() {
            return Err(ProcessSpecError {
                code: "task_exists",
                reason: "Execution task already exists".into(),
            });
        }
        let (spec, temporary, isolation) = match confine {
            SpawnConfine::Settings => self.prepare_isolated_process(spec, roots, None).await?,
            SpawnConfine::None => (spec, None, None),
        };
        let stderr_file = match &stderr {
            SpawnStderr::Merge => None,
            SpawnStderr::File { path } => {
                let mut options = tokio::fs::OpenOptions::new();
                options.write(true).create(true).truncate(true);
                #[cfg(unix)]
                options.mode(0o600);
                let file = options.open(path).await.map_err(|error| ProcessSpecError {
                    code: "invalid_request",
                    reason: format!("stderr file is not writable: {error}"),
                })?;
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    tokio::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
                        .await
                        .map_err(|error| ProcessSpecError {
                            code: "invalid_request",
                            reason: format!("stderr file is not private: {error}"),
                        })?;
                }
                Some(file)
            }
        };
        let path = output_dir.join(format!("{task_id}.log"));
        let output = Arc::new(Output {
            capture: Mutex::new(Capture {
                path: path.clone(),
                inline: String::new(),
                inline_units: 0,
                preview: String::new(),
                file: None,
                file_bytes: 0,
                output_bytes: 0,
                truncated: false,
                failure: None,
            }),
            failed: CancellationToken::new(),
            changed: Notify::new(),
            stdout_closed: AtomicBool::new(false),
        });
        let task = Arc::new(CommandTask {
            output: output.clone(),
            path,
            isolation,
            kill: CancellationToken::new(),
            stdin: Mutex::new(None),
        });
        let record = TaskRecord::new(task_id.to_owned(), TaskKind::Command(task.clone()));
        {
            let mut commands = self.commands.lock().unwrap();
            if self.command_shutdown.is_cancelled() {
                return Err(ProcessSpecError {
                    code: "cancelled",
                    reason: "Execution host closed".into(),
                });
            }
            if commands.contains_key(task_id) {
                return Err(ProcessSpecError {
                    code: "task_exists",
                    reason: "Execution task already exists".into(),
                });
            }
            commands.insert(task_id.to_owned(), record.clone());
        }
        let spawned = match stdin {
            SpawnStdin::Null => self.spawn_tree(spec),
            SpawnStdin::Pipe => self.spawn_tree_with_stdin(spec),
        };
        let mut tree = match spawned {
            Ok(tree) => tree,
            Err(error) => {
                let output = task.output_record().await;
                record.finish(crate::host_platform::Terminal {
                    status: crate::host_platform::TaskStatus::Failed,
                    exit_code: None,
                    signal: None,
                    duration_ms: record.started.elapsed().as_millis() as u64,
                    failure: Some(crate::host_platform::TaskFailure::CommandFailed),
                    output,
                    note: None,
                });
                self.commands.lock().unwrap().remove(task_id);
                return Err(ProcessSpecError {
                    code: "exec_invalid_request",
                    reason: format!("Failed to spawn process: {error}"),
                });
            }
        };
        tree.hold(temporary);
        if matches!(stdin, SpawnStdin::Pipe) {
            *task.stdin.lock().await = tree.stdin();
        }
        let stop_pumps = CancellationToken::new();
        let stdout = tree.stdout();
        let stderr_pipe = tree.stderr();
        let stdout_output = output.clone();
        let stdout_stop = stop_pumps.clone();
        let mut pumps = vec![tokio::spawn(async move {
            pump(stdout, stdout_output.clone(), stdout_stop).await;
            stdout_output.stdout_closed.store(true, Ordering::SeqCst);
        })];
        match stderr_file {
            Some(file) => pumps.push(tokio::spawn(pump_file(
                stderr_pipe,
                file,
                stop_pumps.clone(),
            ))),
            None => pumps.push(tokio::spawn(pump(
                stderr_pipe,
                output.clone(),
                stop_pumps.clone(),
            ))),
        }
        let running = RunningCommand {
            tree,
            stop_pumps,
            pumps,
            output: output.clone(),
        };
        let worker = task.clone();
        let supervised = record.clone();
        let shutdown = self.command_shutdown.clone();
        record.start();
        self.command_workers.spawn(async move {
            running
                .supervise(supervised, &worker, timeout, shutdown)
                .await;
        });
        Ok(())
    }

    pub(super) fn command_task(&self, task_id: &str) -> Result<Arc<CommandTask>, CaptureError> {
        match &self.task(task_id).ok_or(CaptureError::Unknown)?.kind {
            TaskKind::Command(task) => Ok(task.clone()),
            _ => Err(CaptureError::Unknown),
        }
    }

    pub(super) async fn retain_output_by_id(&self, task_id: &str) -> Result<String, CaptureError> {
        self.command_task(task_id)?
            .output
            .ensure_file()
            .await
            .map_err(CaptureError::Unavailable)
    }
    pub(super) async fn tail_by_id(&self, task_id: &str) -> Result<OutputTail, CaptureError> {
        let task = self.command_task(task_id)?;
        let output = &task.output;
        let capture = output.capture.lock().await;
        Ok(OutputTail {
            text: truncate_preview(&capture.preview),
            total_bytes: capture.output_bytes,
            truncated: capture.truncated,
        })
    }
}

impl OutputSink for Output {
    async fn push(&self, text: &str) {
        if text.is_empty() {
            return;
        }
        let mut capture = self.capture.lock().await;
        capture_preview(&mut capture.preview, text);
        if capture.failure.is_some() {
            return;
        }
        if let Err(error) = capture.process(text).await {
            capture.failure = Some(TaskFailure::OutputWriteFailed {
                message: error.to_string(),
            });
            self.failed.cancel();
        }
        drop(capture);
        self.changed.notify_one();
    }
}

/// What ended the wait for a running command.
#[derive(Clone, Debug)]
pub(crate) struct CommandExit {
    pub(crate) code: Option<i32>,
    pub(crate) signal: Option<String>,
}
impl CommandExit {
    pub(crate) fn success(&self) -> bool {
        self.signal.is_none() && self.code == Some(0)
    }
}

#[derive(Clone)]
enum Observed {
    Cancelled,
    OwnerUnloaded,
    Exited(CommandExit),
    TimedOut,
    OutputFailed,
}

/// Summary of a settled command's output.
#[derive(Clone)]
pub(crate) struct Settled {
    pub(crate) output_path: Option<String>,
    pub(crate) output_bytes: u64,
    pub(crate) truncated: bool,
    pub(crate) preview: String,
    /// The preview bounds left output out of `preview`.
    pub(crate) preview_truncated: bool,
    pub(crate) inline: String,
    pub(crate) failure: Option<TaskFailure>,
}
impl Settled {
    /// The output text that the result shows.
    pub(crate) fn shown(&self) -> &str {
        match self.output_path {
            Some(_) => &self.preview,
            None => &self.inline,
        }
    }
}

pub(crate) struct CommandTask {
    pub(crate) output: Arc<Output>,
    pub(crate) path: PathBuf,
    pub(crate) isolation: Option<Isolation>,
    pub(crate) kill: CancellationToken,
    stdin: Mutex<Option<ChildStdin>>,
}

struct RunningCommand {
    tree: ProcessTree,
    output: Arc<Output>,
    pumps: Vec<JoinHandle<()>>,
    stop_pumps: CancellationToken,
}

impl RunningCommand {
    async fn supervise(
        mut self,
        record: Arc<TaskRecord>,
        task: &CommandTask,
        timeout: Option<u64>,
        shutdown: CancellationToken,
    ) {
        let deadline = timeout.map(|ms| record.started + Duration::from_millis(ms));
        let observed = tokio::select! {
            biased;
            status = self.tree.wait() => status
                .map(|status| {
                    let code = status.code();
                    Observed::Exited(CommandExit { code, signal: signal_name(status) })
                })
                .map_err(|error| error.to_string()),
            _ = async { tokio::time::sleep_until(deadline.expect("guarded").into()).await }, if deadline.is_some() => Ok(Observed::TimedOut),
            _ = self.output.failed.cancelled() => Ok(Observed::OutputFailed),
            _ = task.kill.cancelled() => Ok(Observed::Cancelled),
            _ = shutdown.cancelled() => Ok(Observed::OwnerUnloaded),
        };
        let termination_error = if matches!(observed, Ok(Observed::Exited(_))) {
            None
        } else {
            self.tree
                .terminate()
                .await
                .err()
                .map(|error| error.to_string())
        };
        let output = self.close().await;
        drop(self);
        record.finish(command_terminal(
            &record,
            observed,
            termination_error,
            output,
            task,
        ));
    }

    /// Starts the bounded pipe drain and waits for output writes to finish.
    async fn close(&mut self) -> Settled {
        let mut pumps = std::mem::take(&mut self.pumps);
        let mut drained = Box::pin(futures_util::future::join_all(pumps.iter_mut()));
        tokio::select! {
            _ = &mut drained => {}
            _ = tokio::time::sleep(EXIT_STDIO_GRACE) => {
                self.stop_pumps.cancel();
                drained.await;
            }
        }
        let mut capture = self.output.capture.lock().await;
        if let Some(file) = capture.file.as_mut()
            && let Err(error) = tokio::io::AsyncWriteExt::flush(file).await
            && capture.failure.is_none()
        {
            capture.failure = Some(TaskFailure::OutputWriteFailed {
                message: error.to_string(),
            });
        }
        let (preview, preview_truncated) = bounded_preview(
            &capture.preview,
            usize::try_from(capture.output_bytes).unwrap_or(usize::MAX),
        );
        Settled {
            output_path: capture.output_path(),
            output_bytes: capture.output_bytes,
            truncated: capture.truncated,
            preview,
            preview_truncated,
            inline: capture.inline.clone(),
            failure: capture.failure.clone(),
        }
    }
}

fn command_terminal(
    record: &TaskRecord,
    observed: Result<Observed, String>,
    termination_error: Option<String>,
    output: Settled,
    task: &CommandTask,
) -> Terminal {
    let (mut status, exit_code, signal, failed_exit) = match &observed {
        Ok(Observed::Exited(exit)) => (
            if exit.signal.is_some() {
                TaskStatus::Signaled
            } else {
                TaskStatus::Exited
            },
            exit.code,
            exit.signal.clone(),
            !exit.success(),
        ),
        Ok(Observed::TimedOut) => (TaskStatus::TimedOut, None, None, false),
        Ok(Observed::Cancelled) => (TaskStatus::Cancelled, None, None, false),
        Ok(Observed::OwnerUnloaded) => (TaskStatus::Cancelled, None, None, false),
        Ok(Observed::OutputFailed) | Err(_) => (TaskStatus::Failed, None, None, false),
    };
    if termination_error.is_some() || output.failure.is_some() {
        status = TaskStatus::Failed;
    }
    let note = failed_exit
        .then(|| {
            task.isolation
                .as_ref()
                .and_then(|isolation| isolation.failure_hint(output.shown()))
        })
        .flatten();
    let failure = if matches!(observed, Ok(Observed::OwnerUnloaded)) {
        Some(TaskFailure::OwnerUnloaded)
    } else {
        match &observed {
            Err(message) if termination_error.is_none() && output.failure.is_none() => {
                Some(TaskFailure::TerminateFailed {
                    message: message.clone(),
                })
            }
            _ => termination_error
                .map(|message| TaskFailure::TerminateFailed { message })
                .or_else(|| output.failure.clone()),
        }
    };
    let output = OutputRecord {
        path: task.path.to_string_lossy().into_owned(),
        bytes: output.output_bytes,
        truncated: output.truncated,
        text: output.output_path.is_none().then(|| output.inline.clone()),
        preview: output.preview.clone(),
        preview_truncated: output.preview_truncated,
    };
    Terminal {
        status,
        exit_code,
        signal,
        duration_ms: record.started.elapsed().as_millis() as u64,
        failure,
        output,
        note,
    }
}

impl CommandTask {
    /// Writes `bytes` to the started program's stdin.
    pub(crate) async fn write_stdin(&self, bytes: &[u8]) -> Result<(), super::HostPlatformError> {
        let mut stdin = self.stdin.lock().await;
        let stdin = stdin.as_mut().ok_or_else(|| {
            super::HostPlatformError::Invalid("this task's stdin is not piped".into())
        })?;
        stdin
            .write_all(bytes)
            .await
            .map_err(|error| super::HostPlatformError::Io(error.to_string()))?;
        stdin
            .flush()
            .await
            .map_err(|error| super::HostPlatformError::Io(error.to_string()))
    }

    pub(crate) async fn close_stdin(&self) {
        self.stdin.lock().await.take();
    }

    pub(crate) fn changed(&self) -> &Notify {
        &self.output.changed
    }

    pub(crate) fn stdout_closed(&self) -> bool {
        self.output.stdout_closed.load(Ordering::SeqCst)
    }

    pub(crate) async fn output_record(&self) -> OutputRecord {
        let capture = self.output.capture.lock().await;
        let preview = truncate_preview(&capture.preview);
        OutputRecord {
            path: self.path.to_string_lossy().into_owned(),
            bytes: capture.output_bytes,
            truncated: capture.truncated,
            text: capture.file.is_none().then(|| capture.inline.clone()),
            preview: preview.clone(),
            preview_truncated: preview.len() < capture.preview.len(),
        }
    }

    pub(crate) async fn page(
        &self,
        cursor: u64,
        limit: usize,
    ) -> Result<super::output::OutputPage, super::output::OutputPageError> {
        use super::output::{OutputPageError, PAGE_CHAR_TRAILING_BYTES, decode_page};
        use tokio::io::AsyncSeekExt;
        let capture = self.output.capture.lock().await;
        let truncated = capture.truncated;
        let total_bytes = capture.output_bytes;
        let budget = limit + PAGE_CHAR_TRAILING_BYTES;
        if capture.file.is_none() {
            let bytes = capture.inline.as_bytes();
            let start = usize::try_from(cursor)
                .unwrap_or(usize::MAX)
                .min(bytes.len());
            let end = start.saturating_add(budget).min(bytes.len());
            let mut page = decode_page(&bytes[start..end], cursor, limit, truncated)?;
            page.total_bytes = total_bytes;
            return Ok(page);
        }
        drop(capture);
        let mut file = tokio::fs::File::open(&self.path)
            .await
            .map_err(|_| OutputPageError::Unavailable)?;
        file.seek(io::SeekFrom::Start(cursor))
            .await
            .map_err(|_| OutputPageError::Unavailable)?;
        let mut bytes = Vec::new();
        file.take(budget as u64)
            .read_to_end(&mut bytes)
            .await
            .map_err(|_| OutputPageError::Unavailable)?;
        let mut page = decode_page(&bytes, cursor, limit, truncated)?;
        page.total_bytes = total_bytes;
        Ok(page)
    }
}

/// Copies raw stderr bytes into its file until the pipe closes or draining ends.
async fn pump_file<R: AsyncReadExt + Unpin>(
    mut pipe: R,
    mut file: tokio::fs::File,
    stop: CancellationToken,
) {
    let mut buffer = [0u8; 8192];
    loop {
        let read = tokio::select! {
            read = pipe.read(&mut buffer) => read,
            _ = stop.cancelled() => break,
        };
        match read {
            Ok(0) | Err(_) => break,
            Ok(count) => {
                if file.write_all(&buffer[..count]).await.is_err() {
                    break;
                }
            }
        }
    }
    let _ = file.flush().await;
}
