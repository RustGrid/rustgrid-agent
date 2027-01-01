use std::{
    collections::BTreeSet,
    ffi::OsStr,
    io::{Read, Write},
    path::Path,
    process::{Child, Command, ExitStatus, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{self, SyncSender},
    },
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, bail};

use crate::shutdown;

#[derive(Debug)]
pub struct CommandOutput {
    pub status: ExitStatus,
    pub stdout: String,
    pub stderr: String,
}

#[derive(Clone, Copy, Debug)]
pub struct CommandActivity {
    pub elapsed: Duration,
    pub last_output_age: Duration,
    pub bytes_emitted: u64,
}

#[derive(Clone, Copy, Debug)]
pub struct ChildLimits {
    pub address_space_bytes: u64,
    pub file_bytes: u64,
    pub open_files: u64,
    pub cpu_seconds: u64,
}

pub struct StreamingCommand<'a> {
    pub args: &'a [String],
    pub cwd: &'a Path,
    pub stdin_text: Option<&'a str>,
    pub running: &'a AtomicBool,
    pub timeout: Duration,
    pub idle_timeout: Option<Duration>,
    pub output_is_activity: Option<fn(&str) -> bool>,
    pub max_output_bytes: usize,
    pub environment_allowlist: Option<&'a [String]>,
    /// Values the worker sets explicitly, such as a run-scoped gateway token.
    /// They are applied after the allowlist and never read from the host.
    pub extra_environment: &'a [(String, String)],
    pub limits: Option<ChildLimits>,
    /// Whose processes the command's are, for stopping it.
    pub owner: ProcessOwner<'a>,
    /// Called whenever the command has printed nothing for a moment, so a
    /// caller can pick up work that arrives outside its output.
    pub on_quiet: Option<&'a dyn Fn()>,
}

/// Whose processes a command's are, which decides how the worker stops it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProcessOwner<'a> {
    /// The worker's own user: it signals the command's process group.
    Worker,
    /// Another user the worker runs commands as through sudo. The worker's
    /// own signal ends only the sudo in between: the command itself runs on,
    /// orphaned and holding its output open, so its processes are killed
    /// through sudo as that user.
    SudoUser(&'a str),
    /// A test's command that no signal reaches.
    #[cfg(test)]
    Unkillable,
}

/// Absolute so the lookup does not depend on a cleared child `PATH`.
pub(crate) const SUDO: &str = "/usr/bin/sudo";

/// How long a stopped command may take to disappear, and its output to
/// close, before the worker goes on without it. A run must always reach its
/// terminal report, so nothing waits on a stopped command without a limit.
#[cfg(not(test))]
const STOP_LIMIT: Duration = Duration::from_secs(20);
#[cfg(test)]
const STOP_LIMIT: Duration = Duration::from_secs(3);
/// How long one signal is given before the command is signalled again.
const STOP_RETRY: Duration = Duration::from_secs(1);
/// Limit on each helper (`ps`, the kill through sudo) the worker runs to stop
/// a command, within the stop's own [`STOP_LIMIT`].
const STOP_HELPER_LIMIT: Duration = Duration::from_secs(5);
/// How long a killed helper may take to be reaped.
const STOP_HELPER_REAP: Duration = Duration::from_millis(500);
/// Most output kept of a helper: a process listing is far smaller.
const STOP_HELPER_OUTPUT: usize = 4 * 1024 * 1024;
/// Kills the user `$2`'s processes in the sessions `$3`, unless it is past
/// `$1` (Unix seconds). Killing a helper's sudo does not end what it already
/// started as that user, so a kill that gets here late must do nothing.
const KILL_SESSIONS: &str = r#"[ "$(date +%s)" -lt "$1" ] || { echo "too late to stop the command" >&2; exit 124; }
exec pkill -KILL -U "$2" -s "$3""#;

#[derive(Debug)]
pub enum CommandFailure {
    Cancelled,
    TimedOut { seconds: u64 },
    IdleTimedOut { seconds: u64 },
    OutputLimit { detail: String },
}

impl std::fmt::Display for CommandFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Cancelled => write!(formatter, "command cancelled"),
            Self::TimedOut { seconds } => {
                write!(formatter, "command timed out after {seconds} seconds")
            }
            Self::IdleTimedOut { seconds } => {
                write!(
                    formatter,
                    "command produced no output for {seconds} seconds"
                )
            }
            Self::OutputLimit { detail } => formatter.write_str(detail),
        }
    }
}

impl std::error::Error for CommandFailure {}

pub fn is_timeout(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<CommandFailure>()
        .is_some_and(|failure| {
            matches!(
                failure,
                CommandFailure::TimedOut { .. } | CommandFailure::IdleTimedOut { .. }
            )
        })
}

pub fn is_idle_timeout(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<CommandFailure>()
        .is_some_and(|failure| matches!(failure, CommandFailure::IdleTimedOut { .. }))
}

pub fn parse(command: &str) -> Result<Vec<String>> {
    let parts = shlex::split(command).context("command contains invalid shell quoting")?;
    if parts.is_empty() {
        bail!("command cannot be empty");
    }
    Ok(parts)
}

pub fn capture<I, S>(program: &str, args: I, cwd: &Path) -> Result<CommandOutput>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let mut command = Command::new(program);
    command.args(args).current_dir(cwd);
    sanitize_child_environment(&mut command);
    let output = command
        .output()
        .with_context(|| format!("failed to start {program}"))?;
    Ok(CommandOutput {
        status: output.status,
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    })
}

pub fn capture_cancellable(
    command: &str,
    cwd: &Path,
    running: &AtomicBool,
    timeout: Duration,
    max_output_bytes: usize,
) -> Result<CommandOutput> {
    capture_cancellable_with_environment(
        command,
        cwd,
        running,
        timeout,
        max_output_bytes,
        None,
        None,
    )
}

pub fn capture_cancellable_with_environment(
    command: &str,
    cwd: &Path,
    running: &AtomicBool,
    timeout: Duration,
    max_output_bytes: usize,
    environment_allowlist: Option<&[String]>,
    limits: Option<ChildLimits>,
) -> Result<CommandOutput> {
    capture_cancellable_observed(
        command,
        cwd,
        running,
        timeout,
        max_output_bytes,
        environment_allowlist,
        &[],
        limits,
        ProcessOwner::Worker,
        None,
        &mut |_| {},
        None,
        None,
    )
}

/// Like [`capture_cancellable_with_environment`], setting
/// `extra_environment` on the command after the allowlist, as
/// [`streaming_args`] does, and calling `on_tick` about four times a second
/// while the command runs. Time spent in `on_tick` counts against `timeout`.
#[allow(clippy::too_many_arguments)]
pub fn capture_cancellable_with_tick(
    command: &str,
    cwd: &Path,
    running: &AtomicBool,
    timeout: Duration,
    max_output_bytes: usize,
    environment_allowlist: Option<&[String]>,
    extra_environment: &[(String, String)],
    limits: Option<ChildLimits>,
    owner: ProcessOwner<'_>,
    on_tick: Option<&dyn Fn()>,
) -> Result<CommandOutput> {
    capture_cancellable_observed(
        command,
        cwd,
        running,
        timeout,
        max_output_bytes,
        environment_allowlist,
        extra_environment,
        limits,
        owner,
        None,
        &mut |_| {},
        on_tick,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn capture_cancellable_observed(
    command: &str,
    cwd: &Path,
    running: &AtomicBool,
    timeout: Duration,
    max_output_bytes: usize,
    environment_allowlist: Option<&[String]>,
    extra_environment: &[(String, String)],
    limits: Option<ChildLimits>,
    owner: ProcessOwner<'_>,
    inactivity_timeout: Option<Duration>,
    on_activity: &mut dyn FnMut(CommandActivity),
    on_tick: Option<&dyn Fn()>,
    progress: Option<crate::gate_progress::Output>,
) -> Result<CommandOutput> {
    let parts = parse(command)?;
    println!("  $ {}", display_command(&parts));
    let mut command = Command::new(&parts[0]);
    // No input, as with `output()`: an inherited stdin is the worker's own
    // terminal, where a tool that asks a question (`cargo llvm-cov` offering
    // to install llvm-tools-preview) would wait for an answer forever.
    command
        .args(&parts[1..])
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    sanitize_child_environment(&mut command);
    if let Some(allowlist) = environment_allowlist {
        apply_environment_allowlist(&mut command, allowlist);
    }
    command.envs(extra_environment.iter().map(|(name, value)| (name, value)));
    configure_child(&mut command, limits);
    let mut child = command
        .spawn()
        .with_context(|| format!("failed to start {}", parts[0]))?;
    let mut stdout = child
        .stdout
        .take()
        .context("failed to capture command stdout")?;
    let mut stderr = child
        .stderr
        .take()
        .context("failed to capture command stderr")?;
    let stream_limit = max_output_bytes / 2;
    let bytes_emitted = Arc::new(AtomicU64::new(0));
    let last_output_at = Arc::new(Mutex::new(std::time::Instant::now()));
    let stdout_bytes = Arc::clone(&bytes_emitted);
    let stdout_last_output = Arc::clone(&last_output_at);
    let stderr_bytes = Arc::clone(&bytes_emitted);
    let stderr_last_output = Arc::clone(&last_output_at);
    let stdout_progress = progress.clone();
    let stdout_reader = thread::spawn(move || {
        read_bounded_observed(
            &mut stdout,
            stream_limit,
            &stdout_bytes,
            &stdout_last_output,
            stdout_progress,
        )
    });
    let stderr_reader = thread::spawn(move || {
        read_bounded_observed(
            &mut stderr,
            stream_limit,
            &stderr_bytes,
            &stderr_last_output,
            progress,
        )
    });
    let started = std::time::Instant::now();
    let mut observed_bytes = 0;
    let mut last_activity_report = None::<std::time::Instant>;
    let status = loop {
        if !running.load(Ordering::SeqCst) || shutdown::requested() {
            stop_command(&mut child, owner);
            return Err(CommandFailure::Cancelled.into());
        }
        if started.elapsed() >= timeout {
            stop_command(&mut child, owner);
            return Err(CommandFailure::TimedOut {
                seconds: timeout.as_secs(),
            }
            .into());
        }
        let last_output_age = last_output_at
            .lock()
            .map(|last| last.elapsed())
            .unwrap_or_default();
        // A short-lived command may complete between polling ticks, especially
        // on a loaded macOS runner. Observe terminal state before classifying
        // the same tick as idle so completed work is never reported as an
        // inactivity timeout merely because the polling interval crossed the
        // configured boundary.
        if let Some(status) = child.try_wait().context("failed while checking command")? {
            break status;
        }
        if inactivity_timeout
            .is_some_and(|limit| started.elapsed() >= limit && last_output_age >= limit)
        {
            stop_command(&mut child, owner);
            return Err(CommandFailure::IdleTimedOut {
                seconds: inactivity_timeout.unwrap_or_default().as_secs(),
            }
            .into());
        }
        let current_bytes = bytes_emitted.load(Ordering::Relaxed);
        if current_bytes != observed_bytes
            && last_activity_report.is_none_or(|last| last.elapsed() >= Duration::from_secs(5))
        {
            observed_bytes = current_bytes;
            last_activity_report = Some(std::time::Instant::now());
            on_activity(CommandActivity {
                elapsed: started.elapsed(),
                last_output_age,
                bytes_emitted: current_bytes,
            });
        }
        if let Some(on_tick) = on_tick {
            on_tick();
        }
        thread::sleep(Duration::from_millis(250));
    };
    // A repository command can leave background descendants in its process
    // group. Kill the group before joining output readers so they cannot hold
    // the pipes open.
    let mut stopper = Stopper::new(&child, owner);
    stopper.signal();
    let stdout = join_reader(stdout_reader, "stdout", &mut stopper)?;
    let stderr = join_reader(stderr_reader, "stderr", &mut stopper)?;
    // Reader threads can observe the final stdout/stderr bytes after the
    // process exits and after the polling loop emitted its last throttled
    // update. Always publish that post-drain snapshot when it advances the
    // byte count so completion telemetry cannot omit trailing output.
    let final_bytes = bytes_emitted.load(Ordering::Relaxed);
    if final_bytes != observed_bytes {
        let last_output_age = last_output_at
            .lock()
            .map(|last| last.elapsed())
            .unwrap_or_default();
        on_activity(CommandActivity {
            elapsed: started.elapsed(),
            last_output_age,
            bytes_emitted: final_bytes,
        });
    }
    if stdout.truncated || stderr.truncated {
        return Err(CommandFailure::OutputLimit {
            detail: format!("command output exceeded {max_output_bytes} bytes"),
        }
        .into());
    }
    Ok(CommandOutput {
        status,
        stdout: String::from_utf8_lossy(&stdout.bytes).into_owned(),
        stderr: String::from_utf8_lossy(&stderr.bytes).into_owned(),
    })
}

pub fn capture_with_env<I, S, E, K, V>(
    program: &str,
    args: I,
    cwd: &Path,
    env: E,
) -> Result<CommandOutput>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
    E: IntoIterator<Item = (K, V)>,
    K: AsRef<OsStr>,
    V: AsRef<OsStr>,
{
    let mut command = Command::new(program);
    command.args(args).current_dir(cwd);
    sanitize_child_environment(&mut command);
    let output = command
        .envs(env)
        .output()
        .with_context(|| format!("failed to start {program}"))?;
    Ok(CommandOutput {
        status: output.status,
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    })
}

pub fn checked<I, S>(program: &str, args: I, cwd: &Path) -> Result<String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let output = capture(program, args, cwd)?;
    if !output.status.success() {
        let detail = if output.stderr.is_empty() {
            output.stdout
        } else {
            output.stderr
        };
        bail!("{program} exited with {}: {detail}", output.status);
    }
    Ok(output.stdout.trim().to_owned())
}

pub fn streaming(command: &str, cwd: &Path, stdin_text: Option<&str>) -> Result<ExitStatus> {
    let parts = parse(command)?;
    println!("  $ {}", display_command(&parts));
    let mut child = Command::new(&parts[0])
        .args(&parts[1..])
        .current_dir(cwd)
        .stdin(if stdin_text.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .spawn()
        .with_context(|| format!("failed to start {}", parts[0]))?;

    if let Some(input) = stdin_text {
        child
            .stdin
            .take()
            .context("failed to open child stdin")?
            .write_all(input.as_bytes())
            .context("failed to write command stdin")?;
    }
    child.wait().context("failed while waiting for command")
}

/// Runs a command with line-buffered stdout so callers can process machine-readable
/// progress without waiting for the child to exit. Codex commands automatically get
/// `--json`; compatible custom commands may emit their own JSONL or plain text lines.
pub fn streaming_lines<F>(
    command: &str,
    cwd: &Path,
    stdin_text: Option<&str>,
    on_line: F,
) -> Result<ExitStatus>
where
    F: FnMut(&str) -> Result<()>,
{
    let running = Arc::new(AtomicBool::new(true));
    streaming_lines_cancellable(
        command,
        cwd,
        stdin_text,
        &running,
        Duration::from_secs(24 * 60 * 60),
        8 * 1024 * 1024,
        on_line,
    )
}

pub fn streaming_lines_cancellable<F>(
    command: &str,
    cwd: &Path,
    stdin_text: Option<&str>,
    running: &AtomicBool,
    timeout: Duration,
    max_output_bytes: usize,
    on_line: F,
) -> Result<ExitStatus>
where
    F: FnMut(&str) -> Result<()>,
{
    let parts = parse(command)?;
    streaming_args(
        StreamingCommand {
            args: &parts,
            cwd,
            stdin_text,
            running,
            timeout,
            idle_timeout: None,
            output_is_activity: None,
            max_output_bytes,
            environment_allowlist: None,
            extra_environment: &[],
            limits: None,
            owner: ProcessOwner::Worker,
            on_quiet: None,
        },
        on_line,
    )
    .map(|exit| exit.status)
}

/// How a streamed command ended, with its stderr for diagnosing a failure.
#[derive(Debug)]
pub struct StreamedExit {
    pub status: ExitStatus,
    pub stderr: String,
}

pub fn streaming_args<F>(execution: StreamingCommand<'_>, mut on_line: F) -> Result<StreamedExit>
where
    F: FnMut(&str) -> Result<()>,
{
    let StreamingCommand {
        args,
        cwd,
        stdin_text,
        running,
        timeout,
        idle_timeout,
        output_is_activity,
        max_output_bytes,
        environment_allowlist,
        extra_environment,
        limits,
        owner,
        on_quiet,
    } = execution;
    if args.is_empty() {
        bail!("command cannot be empty");
    }
    let mut parts = args.to_vec();
    add_codex_json_flag(&mut parts);
    println!("  $ {}", display_command(&parts));
    let mut command = Command::new(&parts[0]);
    command
        .args(&parts[1..])
        .current_dir(cwd)
        .stdin(if stdin_text.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    sanitize_child_environment(&mut command);
    if let Some(allowlist) = environment_allowlist {
        apply_environment_allowlist(&mut command, allowlist);
    }
    command.envs(extra_environment.iter().map(|(name, value)| (name, value)));
    configure_child(&mut command, limits);
    let mut child = command
        .spawn()
        .with_context(|| format!("failed to start {}", parts[0]))?;

    if let Some(input) = stdin_text {
        child
            .stdin
            .take()
            .context("failed to open child stdin")?
            .write_all(input.as_bytes())
            .context("failed to write command stdin")?;
    }

    let stdout = child.stdout.take().context("failed to open child stdout")?;
    let mut stderr = child.stderr.take().context("failed to open child stderr")?;
    let stream_limit = max_output_bytes / 2;
    let (sender, receiver) = mpsc::sync_channel(32);
    let reader = spawn_bounded_line_reader(stdout, stream_limit, 64 * 1024, sender);
    let stderr_reader = thread::spawn(move || read_bounded(&mut stderr, stream_limit));
    let started = std::time::Instant::now();
    let mut last_activity = started;
    loop {
        if !running.load(Ordering::SeqCst) || shutdown::requested() {
            stop_command(&mut child, owner);
            return Err(CommandFailure::Cancelled.into());
        }
        if started.elapsed() >= timeout {
            stop_command(&mut child, owner);
            return Err(CommandFailure::TimedOut {
                seconds: timeout.as_secs(),
            }
            .into());
        }
        if idle_timeout.is_some_and(|limit| last_activity.elapsed() >= limit) {
            stop_command(&mut child, owner);
            return Err(CommandFailure::IdleTimedOut {
                seconds: idle_timeout.unwrap_or_default().as_secs(),
            }
            .into());
        }
        match receiver.recv_timeout(Duration::from_millis(250)) {
            Ok(StreamMessage::Line(line)) => {
                if output_is_activity.is_none_or(|filter| filter(&line)) {
                    last_activity = std::time::Instant::now();
                }
                if let Err(error) = on_line(&line) {
                    stop_command(&mut child, owner);
                    return Err(error);
                }
            }
            Ok(StreamMessage::OversizedLine { bytes }) => {
                last_activity = std::time::Instant::now();
                eprintln!(
                    "[warning] omitted oversized command output line ({bytes} bytes); continuing stream"
                );
            }
            Ok(StreamMessage::Failure(error)) => {
                stop_command(&mut child, owner);
                return Err(CommandFailure::OutputLimit { detail: error }.into());
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if let Some(on_quiet) = on_quiet {
                    on_quiet();
                }
                if child
                    .try_wait()
                    .context("failed while checking command")?
                    .is_some()
                {
                    Stopper::new(&child, owner).signal();
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    let _ = reader.join();
    // The command closed its output but may still run: the run's stop and
    // the command's limit hold until it exits.
    let status = loop {
        if let Some(status) = child
            .try_wait()
            .context("failed while waiting for command")?
        {
            break status;
        }
        if !running.load(Ordering::SeqCst) || shutdown::requested() {
            stop_command(&mut child, owner);
            return Err(CommandFailure::Cancelled.into());
        }
        if started.elapsed() >= timeout {
            stop_command(&mut child, owner);
            return Err(CommandFailure::TimedOut {
                seconds: timeout.as_secs(),
            }
            .into());
        }
        thread::sleep(Duration::from_millis(20));
    };
    let mut stopper = Stopper::new(&child, owner);
    stopper.signal();
    let stderr = join_reader(stderr_reader, "stderr", &mut stopper)?;
    if stderr.truncated {
        return Err(CommandFailure::OutputLimit {
            detail: format!("command stderr exceeded {stream_limit} bytes"),
        }
        .into());
    }
    let stderr = String::from_utf8_lossy(&stderr.bytes).into_owned();
    if !stderr.is_empty() {
        eprint!("{stderr}");
    }
    Ok(StreamedExit { status, stderr })
}

enum StreamMessage {
    Line(String),
    OversizedLine { bytes: usize },
    Failure(String),
}

fn spawn_bounded_line_reader<R: Read + Send + 'static>(
    mut reader: R,
    max_bytes: usize,
    max_line_bytes: usize,
    sender: SyncSender<StreamMessage>,
) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        let mut buffer = [0u8; 8 * 1024];
        let mut pending = Vec::new();
        let mut current_line_bytes = 0usize;
        let mut discarding_oversized_line = false;
        let mut total = 0usize;
        loop {
            let read = match reader.read(&mut buffer) {
                Ok(read) => read,
                Err(error) => {
                    let _ = sender.send(StreamMessage::Failure(format!(
                        "failed to read command stdout: {error}"
                    )));
                    return;
                }
            };
            if read == 0 {
                if discarding_oversized_line {
                    let _ = sender.send(StreamMessage::OversizedLine {
                        bytes: current_line_bytes,
                    });
                } else if !pending.is_empty() {
                    let line = String::from_utf8_lossy(&pending).into_owned();
                    let _ = sender.send(StreamMessage::Line(line));
                }
                return;
            }
            total = total.saturating_add(read);
            if total > max_bytes {
                let _ = sender.send(StreamMessage::Failure(format!(
                    "command stdout exceeded {max_bytes} bytes"
                )));
                return;
            }
            for segment in buffer[..read].split_inclusive(|byte| *byte == b'\n') {
                let terminated = segment.last() == Some(&b'\n');
                let content = if terminated {
                    &segment[..segment.len() - 1]
                } else {
                    segment
                };
                current_line_bytes = current_line_bytes.saturating_add(content.len());
                if !discarding_oversized_line {
                    if pending.len().saturating_add(content.len()) > max_line_bytes {
                        pending.clear();
                        discarding_oversized_line = true;
                    } else {
                        pending.extend_from_slice(content);
                    }
                }
                if terminated {
                    if discarding_oversized_line {
                        if sender
                            .send(StreamMessage::OversizedLine {
                                bytes: current_line_bytes,
                            })
                            .is_err()
                        {
                            return;
                        }
                    } else {
                        if pending.last() == Some(&b'\r') {
                            pending.pop();
                        }
                        let line = String::from_utf8_lossy(&pending).into_owned();
                        if sender.send(StreamMessage::Line(line)).is_err() {
                            return;
                        }
                    }
                    pending.clear();
                    current_line_bytes = 0;
                    discarding_oversized_line = false;
                }
            }
        }
    })
}

#[cfg(unix)]
fn configure_child(command: &mut Command, limits: Option<ChildLimits>) {
    use std::os::unix::process::CommandExt;
    // SAFETY: pre_exec performs only async-signal-safe setsid/setrlimit syscalls.
    unsafe {
        command.pre_exec(move || {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            if let Some(limits) = limits {
                // Darwin does not enforce RLIMIT_AS and refuses a value
                // below the child's (large) virtual size with EINVAL, which
                // made every limited command fail to start on macOS. The
                // file, descriptor and CPU limits still apply there.
                #[cfg(not(target_os = "macos"))]
                set_limit(libc::RLIMIT_AS, limits.address_space_bytes)?;
                set_limit(libc::RLIMIT_FSIZE, limits.file_bytes)?;
                set_limit(libc::RLIMIT_NOFILE, limits.open_files)?;
                set_limit(libc::RLIMIT_CPU, limits.cpu_seconds)?;
            }
            Ok(())
        });
    }
}

#[cfg(not(unix))]
fn configure_child(_command: &mut Command, _limits: Option<ChildLimits>) {}

#[cfg(unix)]
#[cfg(any(target_os = "linux", target_os = "android"))]
type RlimitResource = libc::__rlimit_resource_t;

#[cfg(unix)]
#[cfg(not(any(target_os = "linux", target_os = "android")))]
type RlimitResource = libc::c_int;

#[cfg(unix)]
fn set_limit(resource: RlimitResource, value: u64) -> std::io::Result<()> {
    let mut inherited = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: inherited points to writable initialized storage for getrlimit.
    if unsafe { libc::getrlimit(resource, &mut inherited) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    let requested = value as libc::rlim_t;
    let effective = requested.min(inherited.rlim_max);
    let limit = libc::rlimit {
        rlim_cur: effective,
        rlim_max: effective,
    };
    // SAFETY: resource is a supported RLIMIT constant and limit points to a
    // fully initialized rlimit value that lives for the syscall duration.
    if unsafe { libc::setrlimit(resource, &limit) } == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

/// Stops a command and everything it started, waiting at most
/// [`STOP_LIMIT`]. A command that outlives its signals is logged and left
/// behind: the run that is stopping still has to report how it ended.
fn stop_command(child: &mut Child, owner: ProcessOwner<'_>) {
    let mut stopper = Stopper::new(child, owner);
    while !stopper.expired() {
        stopper.signal();
        let signalled = Instant::now();
        while signalled.elapsed() < STOP_RETRY && !stopper.expired() {
            // An error means there is no child left to wait for.
            if !matches!(child.try_wait(), Ok(None)) {
                stopper.signal();
                return;
            }
            thread::sleep(Duration::from_millis(20));
        }
    }
    eprintln!(
        "[warning] command process {} is still running {}s after the worker killed it ({owner:?}); the run goes on without waiting for it",
        child.id(),
        STOP_LIMIT.as_secs()
    );
}

/// Takes what an output reader collected. What the ended command left
/// running can hold its pipe open, so that is signalled again and the wait
/// ends at the stopper's deadline, which all of a command's readers share.
fn join_reader(
    reader: thread::JoinHandle<std::io::Result<BoundedBytes>>,
    stream: &str,
    stopper: &mut Stopper<'_>,
) -> Result<BoundedBytes> {
    let mut signalled = Instant::now();
    while !reader.is_finished() {
        if stopper.expired() {
            bail!(
                "the command exited, but a process it left behind kept its {stream} open for {}s",
                STOP_LIMIT.as_secs()
            );
        }
        if signalled.elapsed() >= STOP_RETRY {
            stopper.signal();
            signalled = Instant::now();
        }
        thread::sleep(Duration::from_millis(5));
    }
    Ok(reader
        .join()
        .map_err(|_| anyhow::anyhow!("{stream} reader panicked"))??)
}

/// Kills a command's processes, as often as asked until its deadline.
struct Stopper<'a> {
    root: u32,
    owner: ProcessOwner<'a>,
    /// Sessions the command's processes were seen in. sudo may give the
    /// command a session of its own, whose processes no longer lead back to
    /// the worker's child once their parents are gone.
    sessions: BTreeSet<u32>,
    /// When stopping ends, for every signal, helper and wait together.
    deadline: Instant,
    /// The last helper failure, logged once rather than on every retry.
    failure: Option<String>,
}

impl<'a> Stopper<'a> {
    fn new(child: &Child, owner: ProcessOwner<'a>) -> Self {
        Self {
            root: child.id(),
            owner,
            sessions: BTreeSet::from([child.id()]),
            deadline: Instant::now() + STOP_LIMIT,
            failure: None,
        }
    }

    fn expired(&self) -> bool {
        Instant::now() >= self.deadline
    }

    fn signal(&mut self) {
        match self.owner {
            ProcessOwner::Worker => kill_process_group(self.root),
            ProcessOwner::SudoUser(user) => {
                kill_process_group(self.root);
                if let Err(error) = self.signal_as(user, &[SUDO, "-n", "-u", user, "--"]) {
                    let failure = format!("{error:#}");
                    if self.failure.as_ref() != Some(&failure) {
                        eprintln!(
                            "[warning] could not stop a command's processes as {user}: {failure}"
                        );
                        self.failure = Some(failure);
                    }
                }
            }
            #[cfg(test)]
            ProcessOwner::Unkillable => {}
        }
    }

    /// Kills the command's processes that belong to `user`, through `prefix`.
    /// The sudo that started them is not that user's; it ends with the
    /// worker's own signal, or by itself once they are gone.
    fn signal_as(&mut self, user: &str, prefix: &[&str]) -> Result<()> {
        let listing =
            run_helper(list_processes(), self.helper_deadline()).context("listing processes")?;
        if !listing.status.success() {
            bail!("listing processes: {}", helper_failure(&listing));
        }
        let listing = String::from_utf8_lossy(&listing.stdout);
        if command_processes(&listing, self.root, &mut self.sessions).is_empty() {
            return Ok(());
        }
        let deadline = self.helper_deadline();
        let mut kill = Command::new(prefix[0]);
        kill.args(&prefix[1..])
            .args(kill_sessions_args(user, &self.sessions, deadline));
        let killed = run_helper(kill, deadline).context("killing them")?;
        // pkill exits 1, silently, when the processes ended by themselves.
        let none_left = killed.status.code() == Some(1) && killed.stderr.is_empty();
        if !killed.status.success() && !none_left {
            bail!("killing them: {}", helper_failure(&killed));
        }
        Ok(())
    }

    fn helper_deadline(&self) -> Instant {
        self.deadline.min(Instant::now() + STOP_HELPER_LIMIT)
    }
}

/// The command that kills `user`'s processes in `sessions` before `deadline`.
fn kill_sessions_args(user: &str, sessions: &BTreeSet<u32>, deadline: Instant) -> Vec<String> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    let expires_at = SystemTime::now()
        .checked_add(remaining)
        .and_then(|at| at.duration_since(UNIX_EPOCH).ok())
        .unwrap_or_default();
    let sessions = sessions
        .iter()
        .map(u32::to_string)
        .collect::<Vec<_>>()
        .join(",");
    vec![
        "/bin/sh".into(),
        "-c".into(),
        KILL_SESSIONS.into(),
        "rustgrid-stop".into(),
        expires_at.as_secs().to_string(),
        user.to_owned(),
        sessions,
    ]
}

/// Lists every process as pid, parent, group and session, without a header.
fn list_processes() -> Command {
    let mut list = Command::new("ps");
    // One `-o` each: a header given with `=` runs to the end of its argument.
    list.args([
        "-A", "-o", "pid=", "-o", "ppid=", "-o", "pgid=", "-o", "sess=",
    ]);
    list
}

/// The processes of the command `root` in a `ps` listing of pid, parent,
/// group and session: its descendants and whatever is in its group or in a
/// session one of them was seen in, which `sessions` remembers. `root`
/// itself is left out: it is the sudo the worker started.
fn command_processes(listing: &str, root: u32, sessions: &mut BTreeSet<u32>) -> Vec<u32> {
    let processes = listing
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace().map(|field| field.parse::<u32>());
            match (
                fields.next()?,
                fields.next()?,
                fields.next()?,
                fields.next()?,
            ) {
                (Ok(pid), Ok(parent), Ok(group), Ok(session)) => {
                    Some((pid, parent, group, session))
                }
                _ => None,
            }
        })
        .collect::<Vec<_>>();
    let mut found = BTreeSet::from([root]);
    loop {
        let before = (found.len(), sessions.len());
        for &(pid, parent, group, session) in &processes {
            if pid > 1
                && (found.contains(&parent) || group == root || sessions.contains(&session))
                && found.insert(pid)
                && session > 1
            {
                sessions.insert(session);
            }
        }
        if before == (found.len(), sessions.len()) {
            break;
        }
    }
    found.remove(&root);
    found.into_iter().collect()
}

/// How a helper ended, and what it said.
struct HelperOutput {
    status: ExitStatus,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

fn helper_failure(output: &HelperOutput) -> String {
    format!(
        "{}: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr).trim()
    )
}

/// Runs a short helper without input until `deadline`. One that is still
/// running then is killed with its process group and reaped.
fn run_helper(mut command: Command, deadline: Instant) -> Result<HelperOutput> {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    configure_child(&mut command, None);
    let mut child = command.spawn().context("it did not start")?;
    let (Some(mut stdout), Some(mut stderr)) = (child.stdout.take(), child.stderr.take()) else {
        bail!("its output was not captured");
    };
    let stdout = thread::spawn(move || read_bounded(&mut stdout, STOP_HELPER_OUTPUT));
    let stderr = thread::spawn(move || read_bounded(&mut stderr, STOP_HELPER_OUTPUT));
    let mut status = None;
    while Instant::now() < deadline {
        if status.is_none() {
            status = child.try_wait().context("waiting for it")?;
        }
        if let Some(status) = status
            && stdout.is_finished()
            && stderr.is_finished()
        {
            let bytes = |reader: thread::JoinHandle<std::io::Result<BoundedBytes>>| {
                Ok::<_, anyhow::Error>(
                    reader
                        .join()
                        .map_err(|_| anyhow::anyhow!("its output reader panicked"))??
                        .bytes,
                )
            };
            return Ok(HelperOutput {
                status,
                stdout: bytes(stdout)?,
                stderr: bytes(stderr)?,
            });
        }
        thread::sleep(Duration::from_millis(5));
    }
    kill_process_group(child.id());
    let killed = Instant::now();
    while status.is_none() && killed.elapsed() < STOP_HELPER_REAP {
        status = child.try_wait().context("waiting for it")?;
        thread::sleep(Duration::from_millis(5));
    }
    if status.is_none() {
        bail!(
            "it did not finish in time and could not be killed; its own deadline keeps it from acting later"
        );
    }
    bail!("it did not finish in time and was killed")
}

#[cfg(unix)]
fn kill_process_group(leader: u32) {
    // SAFETY: the child created its own session/process group immediately before
    // exec, and kill receives only that known process-group identifier.
    unsafe {
        libc::kill(-(leader as i32), libc::SIGKILL);
    }
}

fn sanitize_child_environment(command: &mut Command) {
    for (name, _) in std::env::vars_os()
        .filter(|(name, _)| protected_child_environment_name(&name.to_string_lossy()))
    {
        command.env_remove(&name);
    }
}

fn protected_child_environment_name(name: &str) -> bool {
    let name = name.to_ascii_uppercase();
    name.starts_with("RUSTGRID_")
        || name.starts_with("ACTIONS_")
        || name.starts_with("OPENAI_")
        || name.starts_with("CODEX_")
        || name.starts_with("CHATGPT_")
        || name.starts_with("ANTHROPIC_")
        || name.starts_with("CLAUDE_CODE_")
        || name.starts_with("GIT_CONFIG_")
        || matches!(
            name.as_str(),
            "GITHUB_TOKEN"
                | "GH_TOKEN"
                | "SSH_AUTH_SOCK"
                | "GIT_ASKPASS"
                | "SSH_ASKPASS"
                | "GIT_SSH"
                | "GIT_SSH_COMMAND"
                | "GIT_PROXY_COMMAND"
        )
}

fn apply_environment_allowlist(command: &mut Command, allowlist: &[String]) {
    let values = allowlist
        .iter()
        .filter_map(|name| std::env::var_os(name).map(|value| (name, value)))
        .collect::<Vec<_>>();
    command.env_clear();
    for (name, value) in values {
        command.env(name, value);
    }
}

struct BoundedBytes {
    bytes: Vec<u8>,
    truncated: bool,
}

fn read_bounded(reader: &mut impl Read, limit: usize) -> std::io::Result<BoundedBytes> {
    let mut output = Vec::with_capacity(limit.min(64 * 1024));
    let mut buffer = [0u8; 16 * 1024];
    let mut truncated = false;
    loop {
        let read = reader.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        let remaining = limit.saturating_sub(output.len());
        if remaining > 0 {
            output.extend_from_slice(&buffer[..read.min(remaining)]);
        }
        truncated |= read > remaining;
    }
    if truncated {
        output.extend_from_slice(b"\n[output truncated by rustgrid-agent]\n");
    }
    Ok(BoundedBytes {
        bytes: output,
        truncated,
    })
}

fn read_bounded_observed(
    reader: &mut impl Read,
    limit: usize,
    bytes_emitted: &AtomicU64,
    last_output_at: &Mutex<std::time::Instant>,
    mut progress: Option<crate::gate_progress::Output>,
) -> std::io::Result<BoundedBytes> {
    let mut output = Vec::with_capacity(limit.min(64 * 1024));
    let mut buffer = [0u8; 16 * 1024];
    let mut truncated = false;
    loop {
        let read = reader.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        if let Some(output) = &mut progress {
            output.observe(&buffer[..read]);
        }
        bytes_emitted.fetch_add(u64::try_from(read).unwrap_or(u64::MAX), Ordering::Relaxed);
        if let Ok(mut last) = last_output_at.lock() {
            *last = std::time::Instant::now();
        }
        let remaining = limit.saturating_sub(output.len());
        if remaining > 0 {
            output.extend_from_slice(&buffer[..read.min(remaining)]);
        }
        truncated |= read > remaining;
    }
    if truncated {
        output.extend_from_slice(b"\n[output truncated by rustgrid-agent]\n");
    }
    Ok(BoundedBytes {
        bytes: output,
        truncated,
    })
}

#[cfg(not(unix))]
fn kill_process_group(_leader: u32) {}

pub(crate) fn add_codex_json_flag(parts: &mut Vec<String>) {
    let is_codex = Path::new(&parts[0])
        .file_name()
        .and_then(OsStr::to_str)
        .is_some_and(|name| name == "codex");
    if !is_codex || parts.iter().any(|part| part == "--json") {
        return;
    }
    let prompt_index = parts
        .iter()
        .position(|part| part == "-")
        .unwrap_or(parts.len());
    parts.insert(prompt_index, "--json".to_owned());
}

fn display_command(parts: &[String]) -> String {
    parts
        .iter()
        .enumerate()
        .map(|(index, part)| {
            if index > 0 && parts[index - 1] == "-e" {
                return part
                    .split_once('=')
                    .map_or_else(|| part.clone(), |(key, _)| format!("{key}=<redacted>"));
            }
            let part = &redact_usage_token(part);
            if part
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "-._/:=".contains(c))
            {
                part.clone()
            } else {
                format!("{:?}", part)
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Hides the Codex usage receiver's token in a `-c otel.exporter=...` value.
fn redact_usage_token(part: &str) -> String {
    let marker = format!("\"{}\"=\"", crate::codex_usage::TOKEN_HEADER);
    let Some(start) = part.find(&marker).map(|index| index + marker.len()) else {
        return part.to_owned();
    };
    let end = part[start..]
        .find('"')
        .map_or(part.len(), |offset| start + offset);
    format!("{}<redacted>{}", &part[..start], &part[end..])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn printed_commands_hide_the_codex_usage_token() {
        let parts = [
            "codex".to_owned(),
            "-c".into(),
            "otel.exporter={otlp-http={endpoint=\"http://127.0.0.1:4318/v1/logs\",protocol=\"json\",headers={\"x-rustgrid-usage-token\"=\"abc123\"}}}".into(),
        ];
        let shown = display_command(&parts);
        assert!(!shown.contains("abc123"), "{shown}");
        assert!(shown.contains("<redacted>"));
        assert!(shown.contains("127.0.0.1:4318"));
    }

    #[test]
    fn parses_without_a_shell() {
        assert_eq!(
            parse("npm run 'test unit'").unwrap(),
            ["npm", "run", "test unit"]
        );
        assert!(parse("echo '").is_err());
    }

    #[test]
    fn adds_json_before_the_stdin_prompt_for_codex() {
        let mut parts = parse("/usr/local/bin/codex exec --full-auto -").unwrap();
        add_codex_json_flag(&mut parts);
        assert_eq!(
            parts,
            ["/usr/local/bin/codex", "exec", "--full-auto", "--json", "-"]
        );

        add_codex_json_flag(&mut parts);
        assert_eq!(parts.iter().filter(|part| *part == "--json").count(), 1);
    }

    /// Set in the child [`captured_commands_read_no_input`] starts.
    const STDIN_PROBE: &str = "RUSTGRID_TEST_STDIN_PROBE";

    /// Runs only in that child, whose own stdin is a pipe that stays open:
    /// the command must not inherit it.
    #[cfg(unix)]
    #[test]
    fn captured_command_in_a_process_with_open_stdin() {
        if std::env::var_os(STDIN_PROBE).is_none() {
            return;
        }
        let output = capture_cancellable(
            "sh -c 'if [ /dev/stdin -ef /dev/null ]; then echo none; else echo inherited; fi; read answer; echo \"read $?\"'",
            Path::new("."),
            &AtomicBool::new(true),
            Duration::from_secs(10),
            1024 * 1024,
        )
        .unwrap();
        assert_eq!(output.stdout, "none\nread 1\n");
    }

    #[cfg(unix)]
    #[test]
    fn captured_commands_read_no_input() {
        // The worker's stdin is often its terminal; an open pipe stands in
        // for it, held open until the child is done.
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "command::tests::captured_command_in_a_process_with_open_stdin",
                "--test-threads=1",
            ])
            .env(STDIN_PROBE, "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let stdin = child.stdin.take();
        let output = child.wait_with_output().unwrap();
        drop(stdin);
        let report = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success(), "{report}");
        assert!(report.contains("1 passed"), "{report}");
    }

    #[test]
    fn captured_commands_honor_cancellation() {
        let running = AtomicBool::new(false);
        let error = capture_cancellable(
            "rustc --version",
            Path::new("."),
            &running,
            Duration::from_secs(30),
            1024 * 1024,
        )
        .unwrap_err();
        assert!(matches!(
            error.downcast_ref::<CommandFailure>(),
            Some(CommandFailure::Cancelled)
        ));
    }

    #[test]
    fn captured_command_timeouts_are_typed() {
        let running = AtomicBool::new(true);
        let error = capture_cancellable(
            "rustc --version",
            Path::new("."),
            &running,
            Duration::ZERO,
            1024 * 1024,
        )
        .unwrap_err();
        assert!(is_timeout(&error));
        assert!(!is_idle_timeout(&error));
    }

    #[test]
    fn provider_credentials_are_protected_child_environment() {
        for name in [
            "RUSTGRID_EXECUTION_TOKEN",
            "RUSTGRID_OIDC_REQUEST_TOKEN",
            "ACTIONS_ID_TOKEN_REQUEST_TOKEN",
            "ACTIONS_RUNTIME_TOKEN",
            "OPENAI_API_KEY",
            "CODEX_API_KEY",
            "CHATGPT_TOKEN",
            "ANTHROPIC_API_KEY",
            "ANTHROPIC_AUTH_TOKEN",
            "CLAUDE_CODE_OAUTH_TOKEN",
            "GITHUB_TOKEN",
            "GH_TOKEN",
            "SSH_AUTH_SOCK",
            "GIT_ASKPASS",
            "GIT_CONFIG_VALUE_0",
            "GIT_SSH_COMMAND",
        ] {
            assert!(protected_child_environment_name(name), "{name}");
        }
        assert!(!protected_child_environment_name("PATH"));
        assert!(!protected_child_environment_name("RUSTUP_HOME"));
    }

    #[cfg(unix)]
    #[test]
    fn cancellable_commands_do_not_leave_detached_descendants_running() {
        let directory = tempfile::tempdir().unwrap();
        let running = AtomicBool::new(true);
        let started = std::time::Instant::now();
        let output = capture_cancellable(
            "sh -c 'sleep 3 >/dev/null 2>&1 &'",
            directory.path(),
            &running,
            Duration::from_secs(5),
            4_096,
        )
        .unwrap();
        assert!(output.status.success());
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn streaming_commands_time_out_after_output_goes_idle() {
        let running = AtomicBool::new(true);
        let args = [
            "sh".to_owned(),
            "-c".to_owned(),
            "printf 'started\\n'; sleep 5".to_owned(),
        ];
        let started = std::time::Instant::now();
        let error = streaming_args(
            StreamingCommand {
                args: &args,
                cwd: Path::new("."),
                stdin_text: None,
                running: &running,
                timeout: Duration::from_secs(5),
                idle_timeout: Some(Duration::from_millis(100)),
                output_is_activity: None,
                max_output_bytes: 1024 * 1024,
                environment_allowlist: None,
                extra_environment: &[],
                limits: None,
                owner: ProcessOwner::Worker,
                on_quiet: None,
            },
            |_| Ok(()),
        )
        .unwrap_err();

        assert!(is_timeout(&error));
        assert!(is_idle_timeout(&error));
        assert!(matches!(
            error.downcast_ref::<CommandFailure>(),
            Some(CommandFailure::IdleTimedOut { .. })
        ));
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn streaming_commands_call_back_while_the_command_prints_nothing() {
        let running = AtomicBool::new(true);
        let args = [
            "sh".to_owned(),
            "-c".to_owned(),
            "printf 'started\\n'; sleep 1; printf 'done\\n'".to_owned(),
        ];
        let quiet_calls = std::cell::Cell::new(0u32);
        let lines = std::cell::RefCell::new(Vec::new());
        let on_quiet = || quiet_calls.set(quiet_calls.get() + 1);
        let exit = streaming_args(
            StreamingCommand {
                args: &args,
                cwd: Path::new("."),
                stdin_text: None,
                running: &running,
                timeout: Duration::from_secs(10),
                idle_timeout: None,
                output_is_activity: None,
                max_output_bytes: 1024 * 1024,
                environment_allowlist: None,
                extra_environment: &[],
                limits: None,
                owner: ProcessOwner::Worker,
                on_quiet: Some(&on_quiet),
            },
            |line| {
                // Each quiet callback came between the two lines.
                lines
                    .borrow_mut()
                    .push((line.to_owned(), quiet_calls.get()));
                Ok(())
            },
        )
        .unwrap();

        assert!(exit.status.success());
        let lines = lines.into_inner();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0], ("started".to_owned(), 0));
        assert!(
            lines[1].1 >= 2,
            "the silent second should be reported as quiet: {lines:?}"
        );
    }

    #[test]
    fn streaming_commands_return_their_exit_status_and_stderr() {
        let running = AtomicBool::new(true);
        let args = [
            "sh".to_owned(),
            "-c".to_owned(),
            "printf 'out\\n'; printf 'boom\\n' >&2; exit 3".to_owned(),
        ];
        let exit = streaming_args(
            StreamingCommand {
                args: &args,
                cwd: Path::new("."),
                stdin_text: None,
                running: &running,
                timeout: Duration::from_secs(10),
                idle_timeout: None,
                output_is_activity: None,
                max_output_bytes: 1024 * 1024,
                environment_allowlist: None,
                extra_environment: &[],
                limits: None,
                owner: ProcessOwner::Worker,
                on_quiet: None,
            },
            |_| Ok(()),
        )
        .unwrap();

        assert_eq!(exit.status.code(), Some(3));
        assert_eq!(exit.stderr, "boom\n");
    }

    #[test]
    fn bounded_reader_drains_and_marks_truncation() {
        let mut input = std::io::Cursor::new(vec![b'x'; 1024]);
        let output = read_bounded(&mut input, 32).unwrap();
        assert!(output.bytes.starts_with(&[b'x'; 32]));
        assert!(output.truncated);
        assert!(String::from_utf8_lossy(&output.bytes).contains("output truncated"));
    }

    #[test]
    fn streaming_reader_omits_an_oversized_line_and_continues() {
        let (sender, receiver) = mpsc::sync_channel(4);
        let mut output = vec![b'x'; 1024];
        output.extend_from_slice(b"\nkept\n");
        let reader = spawn_bounded_line_reader(std::io::Cursor::new(output), 4096, 128, sender);
        assert!(matches!(
            receiver.recv().unwrap(),
            StreamMessage::OversizedLine { bytes: 1024 }
        ));
        match receiver.recv().unwrap() {
            StreamMessage::Line(line) => assert_eq!(line, "kept"),
            StreamMessage::OversizedLine { .. } | StreamMessage::Failure(_) => {
                panic!("expected the line following oversized output")
            }
        }
        reader.join().unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn incremental_stdout_and_stderr_refresh_process_activity() {
        let running = AtomicBool::new(true);
        let directory = tempfile::tempdir().unwrap();
        let mut activity = Vec::new();
        let output = capture_cancellable_observed(
            "sh -c 'printf \"first\\n\"; sleep 0.1; printf \"second\\n\" >&2; sleep 0.1; printf \"third\\n\"'",
            directory.path(),
            &running,
            Duration::from_secs(2),
            64 * 1024,
            None,
            &[],
            None,
            ProcessOwner::Worker,
            None,
            &mut |observation| activity.push(observation),
            None,
            None,
        )
        .unwrap();
        assert!(output.status.success());
        assert!(
            activity
                .iter()
                .any(|observation| observation.bytes_emitted >= 5)
        );
        assert!(activity.last().unwrap().bytes_emitted >= 19);
        assert!(activity.last().unwrap().last_output_age <= activity.last().unwrap().elapsed);
    }

    /// Runs a command no signal reaches, as a gate running as the sandbox
    /// user was for the worker, and returns how the wait ended and when.
    fn stop_unkillable(running: bool, timeout: Duration) -> (CommandFailure, Duration) {
        let started = std::time::Instant::now();
        let error = capture_cancellable_with_tick(
            "sleep 15",
            Path::new("."),
            &AtomicBool::new(running),
            timeout,
            1024,
            None,
            &[],
            None,
            ProcessOwner::Unkillable,
            None,
        )
        .unwrap_err();
        (error.downcast().unwrap(), started.elapsed())
    }

    #[test]
    fn a_stopped_command_that_cannot_be_killed_does_not_hold_the_run() {
        // Run 1096101e: the time budget stopped the run, the gate survived
        // the kill and the worker waited for it until its server was deleted.
        let (failure, elapsed) = stop_unkillable(false, Duration::from_secs(60));
        assert!(matches!(failure, CommandFailure::Cancelled), "{failure:?}");
        assert!(elapsed < Duration::from_secs(12), "{elapsed:?}");
    }

    #[test]
    fn a_timed_out_command_that_cannot_be_killed_still_times_out() {
        let (failure, elapsed) = stop_unkillable(true, Duration::from_millis(300));
        assert!(
            matches!(failure, CommandFailure::TimedOut { .. }),
            "{failure:?}"
        );
        assert!(elapsed < Duration::from_secs(12), "{elapsed:?}");
    }

    #[test]
    fn a_streamed_command_that_cannot_be_killed_does_not_hold_the_run() {
        // The second closes its output first, so only its exit is awaited.
        for script in ["sleep 15", "exec >&- 2>&-; sleep 15"] {
            let args = ["sh".to_owned(), "-c".to_owned(), script.to_owned()];
            let started = std::time::Instant::now();
            let error = streaming_args(
                StreamingCommand {
                    args: &args,
                    cwd: Path::new("."),
                    stdin_text: None,
                    running: &AtomicBool::new(true),
                    timeout: Duration::from_millis(300),
                    idle_timeout: None,
                    output_is_activity: None,
                    max_output_bytes: 1024,
                    environment_allowlist: None,
                    extra_environment: &[],
                    limits: None,
                    owner: ProcessOwner::Unkillable,
                    on_quiet: None,
                },
                |_| Ok(()),
            )
            .unwrap_err();
            assert!(is_timeout(&error), "{script}: {error:#}");
            assert!(started.elapsed() < Duration::from_secs(12), "{script}");
        }
    }

    #[test]
    fn a_sudo_command_is_stopped_through_its_whole_process_tree() {
        // sudo (100, root) with its monitor (101) in the worker's child
        // session, the gate (102) in the session sudo's pty gave it.
        let listing = "\
              1     0     1     1\n\
             50     1    50    50\n\
            100    50   100   100\n\
            101   100   100   100\n\
            102   101   102   102\n\
            103   102   102   102\n\
            104   103   104   102\n\
            200     1   200   200\n\
            201   200   200   200\n";
        let mut sessions = BTreeSet::from([100]);
        assert_eq!(
            command_processes(listing, 100, &mut sessions),
            [101, 102, 103, 104],
            "neither the worker (50) nor another command's server (200)"
        );
        // The gate's shell is gone; its orphan is still found by session.
        let orphan = "50 1 50 50\n104 1 104 102\n200 1 200 200\n";
        assert_eq!(command_processes(orphan, 100, &mut sessions), [104]);
        // A command that ended takes nothing else with it: the gate's
        // Postgres runs in a session of its own.
        let ended = "50 1 50 50\n200 1 200 200\n201 200 200 200\n";
        assert!(command_processes(ended, 300, &mut BTreeSet::from([300])).is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn the_worker_can_list_processes_the_way_it_reads_them() {
        let list = list_processes();
        let listing = run_helper(list, Instant::now() + STOP_HELPER_LIMIT).unwrap();
        assert!(listing.status.success(), "{}", helper_failure(&listing));
        // This test process is found as a descendant of its own parent.
        let own = std::process::id();
        let listing = String::from_utf8(listing.stdout).unwrap();
        let parent = std::os::unix::process::parent_id();
        let found = command_processes(&listing, parent, &mut BTreeSet::from([parent]));
        assert!(found.contains(&own), "{own} is not in {found:?}");
    }

    fn shell(script: &str) -> Command {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", script]);
        command
    }

    #[cfg(unix)]
    fn alive(pid: u32) -> bool {
        // SAFETY: signal 0 only checks that the process exists.
        unsafe { libc::kill(pid as i32, 0) == 0 }
    }

    #[test]
    fn a_stop_helper_reports_its_output_and_exit() {
        let limit = || Instant::now() + Duration::from_secs(10);
        let done = run_helper(shell("echo listed"), limit()).unwrap();
        assert!(done.status.success());
        assert_eq!(done.stdout, b"listed\n");
        let failed = run_helper(shell("echo refused >&2; exit 3"), limit()).unwrap();
        assert_eq!(failed.status.code(), Some(3));
        let failure = helper_failure(&failed);
        assert!(failure.contains("refused"), "{failure}");
        assert!(run_helper(Command::new("/no/such/helper"), limit()).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn a_stop_helper_that_hangs_is_killed_and_acts_no_more() {
        let directory = tempfile::tempdir().unwrap();
        let pids = directory.path().join("pids");
        let late = directory.path().join("late");
        let mut unrelated = shell("sleep 30").spawn().unwrap();
        let script = format!(
            "sleep 3 & echo $$ $! > {}; wait; touch {}",
            pids.display(),
            late.display()
        );
        let started = Instant::now();
        let result = run_helper(shell(&script), started + Duration::from_secs(1));
        assert!(result.is_err());
        assert!(started.elapsed() < Duration::from_secs(3));
        let pids = std::fs::read_to_string(pids).unwrap();
        let helper = pids.split_whitespace().next().unwrap().parse().unwrap();
        assert!(!alive(helper), "the helper was killed and reaped");
        thread::sleep(Duration::from_millis(2_500));
        assert!(!late.exists(), "nothing of it ran on");
        assert!(unrelated.try_wait().unwrap().is_none(), "untouched");
        unrelated.kill().unwrap();
        unrelated.wait().unwrap();
    }

    /// Runs the kill with a `pkill` that records its arguments and exits
    /// with `code`, and returns those arguments and the helper's exit.
    #[cfg(unix)]
    fn recorded_kill(deadline: Instant, code: i32) -> (Option<String>, HelperOutput) {
        use std::os::unix::fs::PermissionsExt;
        let directory = tempfile::tempdir().unwrap();
        let calls = directory.path().join("calls");
        let pkill = directory.path().join("pkill");
        std::fs::write(
            &pkill,
            format!(
                "#!/bin/sh\necho \"$@\" > {}\nexit {code}\n",
                calls.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&pkill, std::fs::Permissions::from_mode(0o755)).unwrap();
        let args = kill_sessions_args("rustgrid-run", &BTreeSet::from([100, 102]), deadline);
        let mut kill = Command::new(&args[0]);
        kill.args(&args[1..]).env(
            "PATH",
            format!("{}:/usr/bin:/bin", directory.path().display()),
        );
        let output = run_helper(kill, Instant::now() + Duration::from_secs(10)).unwrap();
        (std::fs::read_to_string(calls).ok(), output)
    }

    #[cfg(unix)]
    #[test]
    fn a_kill_that_starts_late_does_nothing() {
        let (calls, output) = recorded_kill(Instant::now() + Duration::from_secs(30), 0);
        assert_eq!(calls.as_deref(), Some("-KILL -U rustgrid-run -s 100,102\n"));
        assert!(output.status.success());

        let (calls, output) = recorded_kill(Instant::now(), 0);
        assert_eq!(calls, None);
        assert_eq!(output.status.code(), Some(124));
        assert!(helper_failure(&output).contains("too late"));
    }

    /// Stops a real command in its own session through `prefix`, next to an
    /// unrelated process of the same user.
    #[cfg(target_os = "linux")]
    fn stops_only_its_command(user: &str, prefix: &[&str]) {
        let start = || {
            let mut command = Command::new(prefix.first().copied().unwrap_or("/bin/sh"));
            command.args(prefix.iter().skip(1));
            if !prefix.is_empty() {
                command.arg("/bin/sh");
            }
            command.args(["-c", "sleep 60 & sleep 60; true"]);
            configure_child(&mut command, None);
            command.spawn().unwrap()
        };
        let (mut command, mut unrelated) = (start(), start());
        thread::sleep(Duration::from_millis(500));
        let mut stopper = Stopper::new(&command, ProcessOwner::Unkillable);
        let env = ["/usr/bin/env"];
        let prefix = if prefix.is_empty() { &env[..] } else { prefix };
        stopper.signal_as(user, prefix).unwrap();
        while !stopper.expired() && command.try_wait().unwrap().is_none() {
            thread::sleep(Duration::from_millis(20));
        }
        assert!(command.try_wait().unwrap().is_some(), "stopped");
        assert!(unrelated.try_wait().unwrap().is_none(), "untouched");
        Stopper::new(&unrelated, ProcessOwner::Unkillable)
            .signal_as(user, prefix)
            .unwrap();
        unrelated.wait().unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_real_command_is_stopped_by_its_sessions() {
        // SAFETY: getuid only reads this process's user.
        let user = unsafe { libc::getuid() }.to_string();
        stops_only_its_command(&user, &[]);
    }

    /// The hosted VM's case. Run it on a disposable Linux machine as a user
    /// whose sudoers entry allows commands as `RUSTGRID_TEST_SUDO_USER`.
    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "needs passwordless sudo to RUSTGRID_TEST_SUDO_USER"]
    fn a_real_sudo_command_is_stopped_as_its_user() {
        let user = std::env::var("RUSTGRID_TEST_SUDO_USER").expect("set RUSTGRID_TEST_SUDO_USER");
        stops_only_its_command(&user, &[SUDO, "-n", "-u", &user, "--"]);
    }

    /// The hosted VM's stop, end to end, with the same setup as above. The
    /// worker's signal ends only sudo; the command must go too, at once.
    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "needs passwordless sudo to RUSTGRID_TEST_SUDO_USER"]
    fn a_real_sudo_gate_does_not_outlive_its_stop() {
        let user = std::env::var("RUSTGRID_TEST_SUDO_USER").expect("set RUSTGRID_TEST_SUDO_USER");
        let command = format!("{SUDO} -n -H -u {user} -- /bin/sh -c 'echo $$; sleep 30; true'");
        let run = |running: bool, timeout| {
            let started = Instant::now();
            let error = capture_cancellable_with_tick(
                &command,
                Path::new("/"),
                &AtomicBool::new(running),
                timeout,
                1024,
                None,
                &[],
                None,
                ProcessOwner::SudoUser(&user),
                None,
            )
            .unwrap_err();
            assert!(started.elapsed() < Duration::from_secs(10), "{error:#}");
            error
        };
        assert!(is_timeout(&run(true, Duration::from_secs(1))));
        assert!(
            run(false, Duration::from_secs(60))
                .to_string()
                .contains("cancelled")
        );
        let left = Command::new("pgrep")
            .args(["-U", &user, "-f", "sleep 30"])
            .output()
            .unwrap();
        assert!(left.stdout.is_empty(), "nothing of it runs on: {left:?}");
    }
}
