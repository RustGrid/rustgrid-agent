//! Verification jobs: run a repository's CI gate against one exact pull
//! request commit and report the results. RustGrid uses them to keep merges
//! backed by real checks when GitHub Actions is down.
//!
//! A verification job never starts a coding agent, changes nothing, commits
//! nothing and pushes nothing. Its sandbox and workspace are always removed.

use std::{
    fs,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::{
    agent::AgentProvider,
    api::{RustGridClient, VerificationAssignment, Worker},
    command::{self, CommandFailure},
    config::AppContext,
    execution::{
        PreparationLog, PreparationPolicy, bootstrap_dependencies, bootstrap_playwright,
        child_limits, combine_output, playwright_environment, prepare_rust_toolchain,
    },
    executor::{ExecutionHandle, Executor, RunCommand},
    git::{Repo, github_environment},
    lifecycle::StepStatus,
    reporting::console_event,
    rust_toolchain, shutdown,
    supervisor::{
        LeaseControlPlane, LeaseRenewalError, RunDeadline, RunSupervisor, RunSupervisorConfig,
        StopGrace,
    },
    trace::redact::redact,
    workspace::{directory_size, git_hooks_disabled, validate_run_id},
};

/// Advertised in the worker heartbeat. RustGrid only assigns verification
/// jobs to workers that advertise it, so older workers never receive them.
pub const CAPABILITY: &str = "verification";
/// The `kind` of an assigned verification job.
pub const JOB_KIND: &str = "verification";
/// Reported as the job's `error` when it needs Postgres and the executor
/// cannot provide one.
pub const POSTGRES_UNAVAILABLE: &str = "this worker can't provide Postgres";

const LOG_TAIL_LINES: usize = 200;
const LOG_TAIL_LINE_CHARS: usize = 2_000;
const COMMAND_TIMEOUT: Duration = Duration::from_secs(3_600);
const PREPARATION_TIMEOUT_SECONDS: u64 = 1_800;
const JOB_TIMEOUT_SECONDS: u64 = 4 * 3_600;
const GITHUB_WEB_BASE_URL: &str = "https://github.com";
/// The only Git subcommands a verification checkout may run. None of them
/// commits, pushes or changes a remote.
const READ_ONLY_GIT: &[&str] = &["init", "remote", "fetch", "checkout", "rev-parse"];
/// Host variables commands keep when they run as host processes. Docker
/// Sandboxes never receive host values.
const ENVIRONMENT_ALLOWLIST: &[&str] = &[
    "PATH",
    "HOME",
    "LANG",
    "TMPDIR",
    "CARGO_HOME",
    "RUSTUP_HOME",
];

/// The payload of a `verification` job.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct VerificationJob {
    /// `owner/name`.
    pub repository: String,
    /// The pull request whose head is verified. Zero only for a local
    /// `rustgrid-agent verify` without `--pull-request`, which fetches the
    /// commit directly.
    pub pull_request: u64,
    pub head_sha: String,
    /// The repository's verification gate, run in order.
    pub commands: Vec<String>,
    #[serde(default)]
    pub environment: VerificationEnvironment,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
pub struct VerificationEnvironment {
    #[serde(default)]
    pub postgres: bool,
}

impl VerificationJob {
    /// Parses and validates a job payload RustGrid assigned.
    pub fn from_payload(payload: &Value) -> Result<Self> {
        let job: Self = serde_json::from_value(payload.clone())
            .context("verification job payload is invalid")?;
        job.validate()?;
        if job.pull_request == 0 {
            bail!("verification job has no pull request");
        }
        Ok(job)
    }

    pub fn validate(&self) -> Result<()> {
        let valid_part = |part: &str| {
            !part.is_empty()
                && part != "."
                && part != ".."
                && part
                    .chars()
                    .all(|character| character.is_ascii_alphanumeric() || "-_.".contains(character))
        };
        match self.repository.split_once('/') {
            Some((owner, name)) if valid_part(owner) && valid_part(name) => {}
            _ => bail!(
                "verification repository {:?} is not owner/name",
                self.repository
            ),
        }
        if self.head_sha.len() != 40 || !self.head_sha.bytes().all(|byte| byte.is_ascii_hexdigit())
        {
            bail!("verification head_sha must be a 40-character hexadecimal commit");
        }
        if self.commands.len() > 100 || self.commands.iter().any(|command| command.len() > 4096) {
            bail!("verification gate exceeds 100 commands or 4096 bytes per command");
        }
        if serde_json::to_vec(&self.commands)?.len() > 512 * 1024 {
            bail!("verification command metadata exceeds its report budget");
        }
        if self.commands.is_empty() {
            bail!("verification job has no commands");
        }
        if self
            .commands
            .iter()
            .any(|command| command.trim().is_empty())
        {
            bail!("verification commands cannot be empty");
        }
        Ok(())
    }

    /// The ref fetched for the checkout: the pull request's head, so a pull
    /// request that moved on is refused rather than verified at another commit.
    fn fetch_ref(&self) -> String {
        if self.pull_request == 0 {
            self.head_sha.to_ascii_lowercase()
        } else {
            format!("refs/pull/{}/head", self.pull_request)
        }
    }
}

/// One command's outcome. The log itself stays on the worker and is removed
/// with the workspace; its hash and redacted tail are reported.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct CommandResult {
    pub command: String,
    /// `null` when the command timed out or was killed by a signal.
    pub exit_code: Option<i32>,
    pub duration_ms: u64,
    pub log_sha256: String,
    /// The last 200 lines of the log, secrets redacted.
    pub log_tail: String,
}

impl CommandResult {
    pub fn passed(&self) -> bool {
        self.exit_code == Some(0)
    }
}

/// What a verification job reports to RustGrid, and what
/// `rustgrid-agent verify` prints.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct VerificationResult {
    pub head_sha: String,
    pub commands: Vec<CommandResult>,
    pub passed: bool,
    /// Why the job could not verify the commit, such as a refused checkout or
    /// a missing Postgres. Absent when every command ran or one failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub agent_version: String,
    pub worker_id: String,
}

impl VerificationResult {
    fn new(
        head_sha: &str,
        commands: Vec<CommandResult>,
        error: Option<String>,
        worker_id: &str,
    ) -> Self {
        Self {
            head_sha: head_sha.to_owned(),
            commands,
            passed: false,
            error,
            agent_version: env!("CARGO_PKG_VERSION").to_owned(),
            worker_id: worker_id.to_owned(),
        }
    }

    fn failed(head_sha: &str, error: &anyhow::Error, worker_id: &str) -> Self {
        Self::new(head_sha, Vec::new(), Some(error_message(error)), worker_id)
    }
}

/// One verification job's execution on this worker.
pub(crate) struct VerificationRun<'a> {
    pub app: &'a AppContext,
    pub executor: &'a Executor,
    /// Names the job's workspace directory and sandbox.
    pub workspace_id: &'a str,
    pub worker_id: &'a str,
    pub remote_url: &'a str,
    /// Git configuration for the fetch, such as the GitHub token header.
    pub git_environment: &'a [(&'static str, String)],
    pub running: &'a AtomicBool,
    checkout_credential: Option<&'a CheckoutCredential>,
}

/// Checks out the job's exact commit, prepares the sandbox like a run and
/// runs the commands in order, stopping at the first failure. The sandbox
/// and workspace are removed whatever happens. `git_commands` receives every
/// Git command the checkout ran, which shows none of them writes.
pub(crate) fn run(
    verification: &VerificationRun<'_>,
    job: &VerificationJob,
    git_commands: &mut Vec<String>,
) -> VerificationResult {
    let mut commands = Vec::new();
    let mut sandbox = None;
    let outcome = run_job(verification, job, git_commands, &mut commands, &mut sandbox);
    let workspace = verification
        .app
        .workspace_root
        .join(verification.workspace_id);
    if let Some(handle) = sandbox
        && let Err(error) = verification
            .executor
            .destroy(&handle, &verification.app.workspace_root)
    {
        eprintln!("[warning] could not destroy verification sandbox: {error:#}");
    }
    if workspace.exists()
        && let Err(error) = fs::remove_dir_all(&workspace)
    {
        eprintln!(
            "[warning] could not remove verification workspace {}: {error}",
            workspace.display()
        );
    }
    let error = outcome.err().map(|error| error_message(&error));
    let passed = error.is_none()
        && commands.len() == job.commands.len()
        && commands.iter().all(CommandResult::passed);
    let mut result =
        VerificationResult::new(&job.head_sha, commands, error, verification.worker_id);
    result.passed = passed;
    result
}

fn run_job(
    verification: &VerificationRun<'_>,
    job: &VerificationJob,
    git_commands: &mut Vec<String>,
    results: &mut Vec<CommandResult>,
    sandbox: &mut Option<ExecutionHandle>,
) -> Result<()> {
    let VerificationRun {
        app,
        executor,
        workspace_id,
        remote_url,
        git_environment,
        running,
        ..
    } = *verification;
    job.validate()?;
    if job.environment.postgres && !executor.provides_postgres() {
        bail!(POSTGRES_UNAVAILABLE);
    }
    validate_run_id(workspace_id)?;
    let root = app.workspace_root.join(workspace_id);
    // A workspace left by an interrupted attempt is never reused.
    if root.exists() {
        fs::remove_dir_all(&root)
            .with_context(|| format!("could not reset workspace {}", root.display()))?;
    }
    let repo_root = root.join("repo");
    let log_dir = root.join("logs");
    for directory in [&repo_root, &log_dir] {
        fs::create_dir_all(directory)
            .with_context(|| format!("could not create {}", directory.display()))?;
    }
    console_event(
        "verifying",
        &format!(
            "Checking out {} at {}",
            job.repository,
            job.head_sha.to_ascii_lowercase()
        ),
        "36",
    );
    let checkout_result = checkout(
        &repo_root,
        remote_url,
        &job.fetch_ref(),
        &job.head_sha,
        git_environment,
        git_commands,
        running,
    );
    if let Some(credential) = verification.checkout_credential {
        credential.revoke();
    }
    checkout_result?;
    if !running.load(Ordering::SeqCst) || shutdown::requested() {
        bail!("verification stopped before preparation");
    }
    let bytes = directory_size(&root)?;
    if bytes > app.config.max_workspace_bytes {
        return Err(crate::error::ResourceLimitExceeded {
            detail: format!(
                "verification workspace uses {bytes} bytes, exceeding limit {}",
                app.config.max_workspace_bytes
            ),
        }
        .into());
    }

    // A sandbox left by an interrupted attempt is never reused either.
    let stale = ExecutionHandle::retained_sandbox(Executor::sandbox_name_for_run(workspace_id));
    if matches!(executor, Executor::DockerSandbox { .. }) {
        let _ = executor.destroy(&stale, &root);
    }
    let handle = executor.prepare(
        AgentProvider::Codex,
        &[],
        workspace_id,
        &repo_root,
        repo_root.join("package.json").is_file(),
        None,
        running,
    )?;
    *sandbox = Some(handle.clone());

    let repo = Repo {
        root: repo_root.clone(),
    };
    let allowlist = ENVIRONMENT_ALLOWLIST
        .iter()
        .map(|name| (*name).to_owned())
        .collect::<Vec<_>>();
    let policy = PreparationPolicy {
        timeout_seconds: PREPARATION_TIMEOUT_SECONDS,
        environment_allowlist: &allowlist,
    };
    bootstrap_dependencies(app, &ConsoleLog, &repo, running, policy, executor, &handle)?;
    bootstrap_playwright(app, &ConsoleLog, &repo, running, policy, executor, &handle)?;
    prepare_rust_toolchain(app, &ConsoleLog, &repo, running, policy, executor, &handle)?;

    let mut environment = playwright_environment(app, executor, &handle, &repo_root);
    environment.extend(rust_toolchain::build_environment(&repo_root));
    for (index, command_text) in job.commands.iter().enumerate() {
        console_event(
            "running",
            &format!("Verification command: {command_text}"),
            "36",
        );
        let started = Instant::now();
        let output = executor.captured(
            &handle,
            command_text,
            RunCommand {
                args: &[],
                cwd: &repo_root,
                stdin_text: None,
                running,
                timeout: COMMAND_TIMEOUT,
                idle_timeout: None,
                output_is_activity: None,
                max_output_bytes: app.config.max_command_output_bytes as usize,
                environment_allowlist: &allowlist,
                extra_environment: &environment,
                limits: Some(child_limits(app, COMMAND_TIMEOUT)),
                max_workspace_bytes: app.config.max_workspace_bytes,
                on_quiet: None,
            },
        );
        let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        let (exit_code, log) = match output {
            Ok(output) => (
                output.status.code(),
                combine_output(&output.stdout, &output.stderr),
            ),
            Err(error) if is_failed_check(&error) => (None, format!("{error:#}")),
            Err(error) => return Err(error),
        };
        let result = command_result(command_text, exit_code, duration_ms, &log, &log_dir, index)?;
        let passed = result.passed();
        console_event(
            if passed { "completed" } else { "failed" },
            &format!(
                "`{command_text}` exited with {} in {duration_ms}ms",
                exit_code.map_or_else(|| "no exit code".to_owned(), |code| code.to_string())
            ),
            if passed { "32" } else { "31" },
        );
        results.push(result);
        if !passed {
            break;
        }
    }
    Ok(())
}

/// Writes the command's log and summarizes it for the report.
fn command_result(
    command_text: &str,
    exit_code: Option<i32>,
    duration_ms: u64,
    log: &str,
    log_dir: &Path,
    index: usize,
) -> Result<CommandResult> {
    let path = log_dir.join(format!("{index:03}.log"));
    fs::write(&path, log).with_context(|| format!("could not write {}", path.display()))?;
    Ok(CommandResult {
        command: command_text.to_owned(),
        exit_code,
        duration_ms,
        log_sha256: hex::encode(Sha256::digest(log.as_bytes())),
        log_tail: log_tail(log),
    })
}

/// A timed-out or runaway command is a failed check, not a worker error.
fn is_failed_check(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<CommandFailure>()
        .is_some_and(|failure| {
            matches!(
                failure,
                CommandFailure::TimedOut { .. }
                    | CommandFailure::IdleTimedOut { .. }
                    | CommandFailure::OutputLimit { .. }
            )
        })
}

/// The last lines of a log after secret redaction. The whole log is redacted
/// first, so a secret that starts before the tail is still recognized.
pub(crate) fn log_tail(log: &str) -> String {
    let redacted = crate::error::redact_diagnostic(redact(log));
    let lines = redacted.lines().collect::<Vec<_>>();
    let tail = lines[lines.len().saturating_sub(LOG_TAIL_LINES)..]
        .iter()
        .map(|line| {
            if line.chars().count() <= LOG_TAIL_LINE_CHARS {
                (*line).to_owned()
            } else {
                let mut cut = line.chars().take(LOG_TAIL_LINE_CHARS).collect::<String>();
                cut.push_str(" …[truncated]");
                cut
            }
        })
        .collect::<Vec<_>>()
        .join("\n");
    bounded_text(&tail, 8192)
}

/// Fetches `fetch_ref` and checks out exactly `head_sha`, refusing when the
/// fetched commit is a different one.
fn checkout(
    repo_root: &Path,
    remote_url: &str,
    fetch_ref: &str,
    head_sha: &str,
    environment: &[(&'static str, String)],
    git_commands: &mut Vec<String>,
    running: &AtomicBool,
) -> Result<()> {
    let mut git = |args: &[&str]| {
        read_only_git_cancellable(repo_root, args, environment, git_commands, running)
    };
    git(&["init", "--quiet"])?;
    git(&["remote", "add", "origin", remote_url])?;
    git(&["fetch", "--quiet", "--no-tags", "origin", fetch_ref])?;
    let fetched = git(&["rev-parse", "--verify", "FETCH_HEAD^{commit}"])?;
    if !fetched.eq_ignore_ascii_case(head_sha) {
        bail!(
            "fetched {fetch_ref} is commit {fetched}, not the requested {}; refusing to verify a different commit",
            head_sha.to_ascii_lowercase()
        );
    }
    git(&["checkout", "--quiet", "--detach", &fetched])?;
    let checked_out = git(&["rev-parse", "--verify", "HEAD"])?;
    if !checked_out.eq_ignore_ascii_case(head_sha) {
        bail!("checked out {checked_out} instead of {head_sha}; refusing to verify it");
    }
    Ok(())
}

#[cfg(test)]
fn read_only_git(
    cwd: &Path,
    args: &[&str],
    environment: &[(&'static str, String)],
    git_commands: &mut Vec<String>,
) -> Result<String> {
    read_only_git_cancellable(cwd, args, environment, git_commands, &AtomicBool::new(true))
}

fn read_only_git_cancellable(
    cwd: &Path,
    args: &[&str],
    environment: &[(&'static str, String)],
    git_commands: &mut Vec<String>,
    running: &AtomicBool,
) -> Result<String> {
    let subcommand = args.first().copied().unwrap_or_default();
    if !READ_ONLY_GIT.contains(&subcommand) {
        bail!("a verification job never runs `git {subcommand}`");
    }
    if !running.load(Ordering::SeqCst) || shutdown::requested() {
        bail!("verification checkout was cancelled");
    }
    git_commands.push(args.join(" "));
    let command_args = ["git", "-c", git_hooks_disabled()]
        .into_iter()
        .chain(args.iter().copied())
        .map(str::to_owned)
        .collect::<Vec<_>>();
    let extra_environment = environment
        .iter()
        .map(|(key, value)| ((*key).to_owned(), value.clone()))
        .collect::<Vec<_>>();
    let mut stdout = String::new();
    let output = command::streaming_args(
        command::StreamingCommand {
            args: &command_args,
            cwd,
            stdin_text: None,
            running,
            timeout: Duration::from_secs(PREPARATION_TIMEOUT_SECONDS),
            idle_timeout: None,
            output_is_activity: None,
            max_output_bytes: 1024 * 1024,
            environment_allowlist: None,
            extra_environment: &extra_environment,
            limits: None,
            owner: command::ProcessOwner::Worker,
            on_quiet: None,
        },
        |line| {
            stdout.push_str(line);
            stdout.push('\n');
            Ok(())
        },
    )?;
    if !output.status.success() {
        bail!(
            "git {subcommand} exited with {}: {}",
            output.status,
            redact(output.stderr.trim())
        );
    }
    Ok(stdout.trim().to_owned())
}

fn error_message(error: &anyhow::Error) -> String {
    crate::error::redact_diagnostic(redact(&format!("{error:#}")))
}

/// Preparation progress goes to the console; RustGrid only receives the result.
struct ConsoleLog;

impl PreparationLog for ConsoleLog {
    fn step(
        &self,
        _name: &str,
        status: StepStatus,
        message: &str,
        _metadata: Option<Value>,
    ) -> Result<()> {
        console_event(status.as_str(), message, status.console_color());
        Ok(())
    }
}

fn bounded_text(text: &str, max_bytes: usize) -> String {
    let mut end = text.len().min(max_bytes);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_owned()
}

/// The claim has a fixed server deadline. Recovery polling detects revocation;
/// it never renews an unrelated coding-run lease.
struct VerificationControl {
    api: RustGridClient,
    assignment: VerificationAssignment,
}
impl LeaseControlPlane for VerificationControl {
    type Error = anyhow::Error;
    fn heartbeat(&self, worker: &str) -> Result<()> {
        self.api
            .heartbeat_with_status(worker, crate::lifecycle::WorkerStatus::Busy)
            .map(|_| ())
    }
    fn extend_lease(
        &self,
        _job: &str,
        worker: &str,
        _seconds: u64,
    ) -> Result<i64, LeaseRenewalError<Self::Error>> {
        match self.api.running_verifications(worker) {
            Ok(jobs)
                if jobs.iter().any(|job| {
                    job.id == self.assignment.id
                        && job.payload == self.assignment.payload
                        && job.lease_expires_at_unix == self.assignment.lease_expires_at_unix
                }) =>
            {
                Ok(0)
            }
            Ok(_) => Err(LeaseRenewalError::Lost(anyhow::anyhow!(
                "verification claim is no longer active"
            ))),
            Err(error)
                if crate::api::worker_credential_rejection(&error).is_some()
                    || matches!(crate::api::http_status(&error), Some(401 | 403 | 404)) =>
            {
                Err(LeaseRenewalError::Lost(error))
            }
            Err(error) => Err(LeaseRenewalError::Unavailable(error)),
        }
    }
}

// A separate local timer cannot be delayed by a slow control-plane request.
struct FixedDeadline {
    stop: Arc<AtomicBool>,
    timed_out: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}
impl FixedDeadline {
    fn start(running: Arc<AtomicBool>, timeout: Duration) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let timed_out = Arc::new(AtomicBool::new(false));
        let thread_stop = stop.clone();
        let thread_timeout = timed_out.clone();
        let handle = thread::spawn(move || {
            let started = Instant::now();
            while !thread_stop.load(Ordering::SeqCst) {
                if shutdown::requested() || started.elapsed() >= timeout {
                    thread_timeout.store(started.elapsed() >= timeout, Ordering::SeqCst);
                    running.store(false, Ordering::SeqCst);
                    break;
                }
                thread::sleep(Duration::from_millis(100));
            }
        });
        Self {
            stop,
            timed_out,
            handle: Some(handle),
        }
    }
}
impl Drop for FixedDeadline {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

struct CheckoutCredential {
    token: String,
    revoked: AtomicBool,
}
impl CheckoutCredential {
    fn revoke(&self) {
        self.revoke_at("https://api.github.com/installation/token");
    }

    fn revoke_at(&self, endpoint: &str) {
        if self.revoked.load(Ordering::SeqCst) {
            return;
        }
        let outcome = reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs(5))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .and_then(|client| {
                client
                    .delete(endpoint)
                    .header("User-Agent", "rustgrid-agent")
                    .bearer_auth(&self.token)
                    .send()
            });
        match outcome {
            Ok(response) if matches!(response.status().as_u16(), 204 | 401) => {
                self.revoked.store(true, Ordering::SeqCst);
            }
            _ => eprintln!(
                "[warning] could not revoke the verification checkout credential; it retains its short provider expiry"
            ),
        }
    }
}
impl Drop for CheckoutCredential {
    fn drop(&mut self) {
        self.revoke();
    }
}

#[derive(Serialize, Deserialize)]
struct SavedResult {
    fingerprint: String,
    expires_at: i64,
    result: VerificationResult,
}
const OUTBOX_MAX_BYTES: u64 = 2 * 1024 * 1024;
fn outbox_path(context: &AppContext, job: &str) -> Result<std::path::PathBuf> {
    validate_run_id(job)?;
    Ok(context
        .workspace_root
        .join(".verification-results")
        .join(format!("{job}.json")))
}
fn assignment_fingerprint(worker: &str, assignment: &VerificationAssignment) -> String {
    hex::encode(Sha256::digest(
        serde_json::to_vec(&(
            worker,
            &assignment.id,
            &assignment.payload,
            assignment.lease_expires_at_unix,
        ))
        .expect("assignment serializes"),
    ))
}
fn save_result(path: &Path, saved: &SavedResult) -> Result<()> {
    let bytes = serde_json::to_vec(saved)?;
    if bytes.len() as u64 > OUTBOX_MAX_BYTES {
        bail!("verification report exceeds its private outbox limit");
    }
    crate::credentials::write_private_file_atomic(path, &bytes)
}
fn load_result(path: &Path, fingerprint: &str, now: i64) -> Result<Option<VerificationResult>> {
    if let Ok(metadata) = fs::symlink_metadata(path)
        && metadata.len() > OUTBOX_MAX_BYTES
    {
        bail!("verification outbox is too large");
    }
    let Some(raw) = crate::credentials::read_private_file(path)? else {
        return Ok(None);
    };
    let saved: SavedResult = serde_json::from_str(&raw).context("invalid verification outbox")?;
    if saved.expires_at <= now {
        fs::remove_file(path)?;
        return Ok(None);
    }
    if saved.fingerprint != fingerprint {
        bail!("verification outbox does not match the immutable claim");
    }
    Ok(Some(saved.result))
}

pub(crate) fn sweep_results(context: &AppContext, server_now: i64) {
    let Ok(entries) = fs::read_dir(context.workspace_root.join(".verification-results")) else {
        return;
    };
    for entry in entries.flatten().take(256) {
        let path = entry.path();
        if path.extension().and_then(|v| v.to_str()) != Some("json") {
            continue;
        }
        if fs::symlink_metadata(&path).is_ok_and(|metadata| metadata.len() <= OUTBOX_MAX_BYTES)
            && let Ok(Some(raw)) = crate::credentials::read_private_file(&path)
            && let Ok(saved) = serde_json::from_str::<SavedResult>(&raw)
            && saved.expires_at <= server_now
        {
            let _ = fs::remove_file(path);
        }
    }
}

/// Executes a fixed, owned claim or replays its saved result after report loss.
pub(crate) fn execute_assignment(
    context: &AppContext,
    api: &RustGridClient,
    worker: &Worker,
    assignment: &VerificationAssignment,
    running: Arc<AtomicBool>,
) -> Result<VerificationResult> {
    let outbox = outbox_path(context, &assignment.id)?;
    let fingerprint = assignment_fingerprint(&worker.id, assignment);
    let remaining = assignment
        .deadline
        .saturating_duration_since(Instant::now())
        .as_secs();
    if remaining == 0 {
        let _ = fs::remove_file(&outbox);
        bail!("verification claim expired");
    }
    if let Some(result) = load_result(&outbox, &fingerprint, assignment.server_time_unix)? {
        let head = assignment
            .payload
            .get("head_sha")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if result.worker_id != worker.id || result.head_sha != head {
            bail!("saved verification result does not match the worker and head");
        }
        api.report_verification_result(&assignment.id, &result)?;
        fs::remove_file(&outbox)?;
        return Ok(result);
    }
    if remaining <= 30 {
        bail!("verification claim has insufficient time remaining");
    }
    let timeout = Duration::from_secs((remaining - 30).min(JOB_TIMEOUT_SECONDS));
    let timer = FixedDeadline::start(running.clone(), timeout);
    let supervisor = RunSupervisor::start_control(
        VerificationControl {
            api: api.clone().with_single_attempts(),
            assignment: assignment.clone(),
        },
        worker.id.clone(),
        assignment.id.clone(),
        running.clone(),
        RunSupervisorConfig {
            heartbeat_interval: Duration::from_secs(context.config.heartbeat_interval_seconds),
            lease_seconds: remaining,
            deadline: RunDeadline::fixed(timeout),
            // The claim has a fixed deadline and reports its own result.
            stop_grace: StopGrace::default(),
        },
    );
    let head_sha = assignment
        .payload
        .get("head_sha")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let mut result = match VerificationJob::from_payload(&assignment.payload) {
        Ok(job) => match api.issue_verification_github_token(&worker.id, &assignment.id) {
            Ok(token) => {
                let credential = CheckoutCredential {
                    token: token.token,
                    revoked: AtomicBool::new(false),
                };
                if !token.repository.eq_ignore_ascii_case(&job.repository) {
                    VerificationResult::failed(
                        head_sha,
                        &anyhow::anyhow!(
                            "verification checkout token repository does not match the claim"
                        ),
                        &worker.id,
                    )
                } else {
                    let remote_url = format!("{GITHUB_WEB_BASE_URL}/{}.git", job.repository);
                    let git_environment =
                        github_environment(&credential.token, GITHUB_WEB_BASE_URL);
                    run(
                        &VerificationRun {
                            app: context,
                            executor: &Executor::from_config(&context.config.executor),
                            workspace_id: &assignment.id,
                            worker_id: &worker.id,
                            remote_url: &remote_url,
                            git_environment: &git_environment,
                            running: &running,
                            checkout_credential: Some(&credential),
                        },
                        &job,
                        &mut Vec::new(),
                    )
                }
            }
            Err(error) => VerificationResult::failed(head_sha, &error, &worker.id),
        },
        Err(error) => VerificationResult::failed(head_sha, &error, &worker.id),
    };
    if timer.timed_out.load(Ordering::SeqCst) || supervisor.timed_out() {
        result.passed = false;
        result.error = Some("verification stopped before its fixed claim deadline".to_owned());
    }
    if let Some(error) = &mut result.error {
        *error = bounded_text(&error_message(&anyhow::anyhow!(error.clone())), 4000);
    }
    // JSON escaping can expand arbitrary log bytes. Preserve exact commands
    // and full-log hashes while reducing tails if the aggregate is too large.
    if serde_json::to_vec(&result)?.len() > 1800 * 1024 {
        for command in &mut result.commands {
            command.log_tail = bounded_text(&command.log_tail, 1024);
        }
    }
    save_result(
        &outbox,
        &SavedResult {
            fingerprint,
            expires_at: assignment.lease_expires_at_unix,
            result: result.clone(),
        },
    )?;
    let lease_lost = supervisor.lease_lost();
    drop(supervisor);
    drop(timer);
    if lease_lost || shutdown::requested() {
        bail!("verification execution stopped; saved result awaits a valid claim before reporting");
    }
    if Instant::now() >= assignment.deadline {
        let _ = fs::remove_file(&outbox);
        bail!("verification claim expired before reporting");
    }
    api.report_verification_result(&assignment.id, &result)
        .context("could not report saved verification result")?;
    fs::remove_file(&outbox)?;
    Ok(result)
}

/// What `rustgrid-agent verify` runs.
pub struct LocalVerification {
    pub repository: String,
    pub head_sha: String,
    /// Fetch this pull request's head instead of the commit itself.
    pub pull_request: Option<u64>,
    pub postgres: bool,
    /// Git URL or path to fetch from instead of GitHub.
    pub remote: Option<String>,
    pub commands: Vec<String>,
}

/// Runs the verification flow on this computer, with the configured executor
/// and limits and without RustGrid, and returns the result a job would report.
pub fn verify_locally(
    context: &AppContext,
    request: LocalVerification,
) -> Result<VerificationResult> {
    let job = VerificationJob {
        repository: request.repository,
        pull_request: request.pull_request.unwrap_or(0),
        head_sha: request.head_sha.to_ascii_lowercase(),
        commands: request.commands,
        environment: VerificationEnvironment {
            postgres: request.postgres,
        },
    };
    job.validate()?;
    let remote_url = request
        .remote
        .unwrap_or_else(|| format!("{GITHUB_WEB_BASE_URL}/{}.git", job.repository));
    let workspace_id = format!("verify-{}", uuid::Uuid::new_v4());
    let worker_id = context
        .worker_id
        .clone()
        .unwrap_or_else(|| "local".to_owned());
    let running = AtomicBool::new(true);
    Ok(run(
        &VerificationRun {
            app: context,
            executor: &Executor::from_config(&context.config.executor),
            workspace_id: &workspace_id,
            worker_id: &worker_id,
            remote_url: &remote_url,
            git_environment: &[],
            running: &running,
            checkout_credential: None,
        },
        &job,
        &mut Vec::new(),
    ))
}

#[cfg(all(test, unix))]
mod tests {
    use std::path::PathBuf;

    use serde_json::json;

    use super::*;
    use crate::config::Config;

    const WORKER_ID: &str = "00000000-0000-4000-8000-000000000001";

    fn context(workspace_root: &Path) -> AppContext {
        let config: Config = serde_json::from_str("{}").unwrap();
        AppContext {
            config,
            config_path: PathBuf::from("test.json"),
            instance_url: "http://127.0.0.1:9".into(),
            api_url: "http://127.0.0.1:9".into(),
            api_key: None,
            worker_id: Some(WORKER_ID.into()),
            tenant_id: None,
            worker_name: None,
            installation_id: "00000000-0000-4000-8000-000000000099".into(),
            credential_source: crate::credentials::CredentialSource::FallbackFile,
            credential_expires_at_unix: None,
            credential_store: crate::credentials::CredentialStore::new(
                "http://127.0.0.1:9",
                "00000000-0000-4000-8000-000000000099",
            )
            .unwrap(),
            credentials_path: workspace_root.join("test.json.credentials"),
            workspace_root: workspace_root.to_path_buf(),
        }
    }

    fn git(cwd: &Path, args: &[&str]) -> String {
        let output = std::process::Command::new("git")
            .args(args)
            .current_dir(cwd)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    }

    /// An origin with two commits; pull request 7's head is the second.
    fn origin(directory: &Path) -> (PathBuf, String, String) {
        let origin = directory.join("origin");
        fs::create_dir_all(&origin).unwrap();
        git(&origin, &["init", "--quiet"]);
        git(&origin, &["config", "user.name", "Test"]);
        git(&origin, &["config", "user.email", "test@example.com"]);
        fs::write(origin.join("README.md"), "first\n").unwrap();
        git(&origin, &["add", "README.md"]);
        git(&origin, &["commit", "--quiet", "-m", "first"]);
        let first = git(&origin, &["rev-parse", "HEAD"]);
        fs::write(origin.join("README.md"), "second\n").unwrap();
        git(&origin, &["commit", "--quiet", "-am", "second"]);
        let second = git(&origin, &["rev-parse", "HEAD"]);
        git(&origin, &["update-ref", "refs/pull/7/head", &second]);
        (origin, first, second)
    }

    fn job(head_sha: &str, commands: &[&str]) -> VerificationJob {
        VerificationJob {
            repository: "acme/widget".into(),
            pull_request: 7,
            head_sha: head_sha.into(),
            commands: commands
                .iter()
                .map(|command| (*command).to_owned())
                .collect(),
            environment: VerificationEnvironment::default(),
        }
    }

    fn verify(
        workspace_root: &Path,
        remote: &Path,
        job: &VerificationJob,
    ) -> (VerificationResult, Vec<String>) {
        let app = context(workspace_root);
        let running = AtomicBool::new(true);
        let mut git_commands = Vec::new();
        let result = run(
            &VerificationRun {
                app: &app,
                executor: &Executor::Local,
                workspace_id: "verification-job-1",
                worker_id: WORKER_ID,
                remote_url: remote.to_str().unwrap(),
                git_environment: &[],
                running: &running,
                checkout_credential: None,
            },
            job,
            &mut git_commands,
        );
        (result, git_commands)
    }

    #[test]
    fn unavailable_recovery_never_claims_an_additional_job() {
        use crate::github::test_support::{http_response, scripted_github};
        let Some((url, requests)) =
            scripted_github(vec![http_response("503 Service Unavailable", "", "{}")])
        else {
            return;
        };
        let directory = tempfile::tempdir().unwrap();
        let api = RustGridClient::for_tests(&url).with_single_attempts();
        assert!(
            crate::runner::verification_work(
                &context(directory.path()),
                &api,
                WORKER_ID,
                &Default::default(),
                2
            )
            .is_err()
        );
        assert_eq!(
            requests.recv().unwrap(),
            format!("GET /agent-workers/{WORKER_ID}/verifications HTTP/1.1")
        );
        assert!(requests.recv().is_err());
    }

    #[test]
    fn empty_recovery_sweeps_expired_saved_reports_using_server_time() {
        use crate::github::test_support::{http_response, scripted_github};
        let Some((url, _requests)) = scripted_github(vec![
            http_response("200 OK", "", r#"{"items":[],"server_time_unix":1000}"#),
            http_response("204 No Content", "", ""),
        ]) else {
            return;
        };
        let directory = tempfile::tempdir().unwrap();
        let app = context(directory.path());
        let path = outbox_path(&app, "job-1").unwrap();
        save_result(
            &path,
            &SavedResult {
                fingerprint: "old-claim".into(),
                expires_at: 1000,
                result: VerificationResult::failed(
                    "head",
                    &anyhow::anyhow!("prep failed"),
                    WORKER_ID,
                ),
            },
        )
        .unwrap();
        assert!(
            crate::runner::verification_work(
                &app,
                &RustGridClient::for_tests(&url).with_single_attempts(),
                WORKER_ID,
                &Default::default(),
                1
            )
            .unwrap()
            .is_empty()
        );
        assert!(!path.exists());
    }

    #[test]
    fn checkout_token_is_revoked_once_before_gate_execution() {
        use crate::github::test_support::{http_response, scripted_github};
        let Some((url, requests)) = scripted_github(vec![http_response("204 No Content", "", "")])
        else {
            return;
        };
        let credential = CheckoutCredential {
            token: "never-in-gate-environment".into(),
            revoked: AtomicBool::new(false),
        };
        credential.revoke_at(&format!("{url}/installation/token"));
        assert!(credential.revoked.load(Ordering::SeqCst));
        credential.revoke_at(&format!("{url}/installation/token"));
        drop(credential);
        assert_eq!(
            requests.recv().unwrap(),
            "DELETE /installation/token HTTP/1.1"
        );
        assert!(requests.recv().is_err());
    }

    #[test]
    fn report_transport_loss_replays_saved_result_without_checkout_or_gates() {
        use crate::github::test_support::{http_response, scripted_github};
        let Some((url, requests)) = scripted_github(vec![
            http_response("503 Service Unavailable", "", "{}"),
            http_response("200 OK", "", "{}"),
        ]) else {
            return;
        };
        let directory = tempfile::tempdir().unwrap();
        let app = context(directory.path());
        let assignment = VerificationAssignment {
            id: "job-1".into(),
            payload: json!({"head_sha":"a".repeat(40), "invalid":"must never be parsed or executed"}),
            lease_expires_at_unix: 1000,
            server_time_unix: 900,
            deadline: Instant::now() + Duration::from_secs(100),
        };
        let path = outbox_path(&app, &assignment.id).unwrap();
        save_result(
            &path,
            &SavedResult {
                fingerprint: assignment_fingerprint(WORKER_ID, &assignment),
                expires_at: 1000,
                result: VerificationResult::failed(
                    &"a".repeat(40),
                    &anyhow::anyhow!("prep failed"),
                    WORKER_ID,
                ),
            },
        )
        .unwrap();
        let worker: Worker =
            serde_json::from_value(json!({"id":WORKER_ID,"status":"online"})).unwrap();
        let api = RustGridClient::for_tests(&url).with_single_attempts();
        assert!(
            execute_assignment(
                &app,
                &api,
                &worker,
                &assignment,
                Arc::new(AtomicBool::new(true))
            )
            .is_err()
        );
        assert!(path.exists());
        execute_assignment(
            &app,
            &api,
            &worker,
            &assignment,
            Arc::new(AtomicBool::new(true)),
        )
        .unwrap();
        assert!(!path.exists());
        let expected =
            format!("POST /agent-workers/{WORKER_ID}/verifications/job-1/result HTTP/1.1");
        assert_eq!(requests.recv().unwrap(), expected);
        assert_eq!(requests.recv().unwrap(), expected);
    }

    #[test]
    fn fixed_deadline_cancels_independently_of_control_plane() {
        let running = Arc::new(AtomicBool::new(true));
        let timer = FixedDeadline::start(running.clone(), Duration::from_millis(20));
        let started = Instant::now();
        while running.load(Ordering::SeqCst) && started.elapsed() < Duration::from_secs(2) {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(!running.load(Ordering::SeqCst));
        assert!(timer.timed_out.load(Ordering::SeqCst));
    }

    #[test]
    fn saved_reports_are_private_bound_to_claim_and_expire_on_server_time() {
        use std::os::unix::fs::PermissionsExt;
        let directory = tempfile::tempdir().unwrap();
        let app = context(directory.path());
        let assignment = VerificationAssignment {
            id: "job-1".into(),
            payload: json!({"head_sha":"a".repeat(40)}),
            lease_expires_at_unix: 1000,
            server_time_unix: 900,
            deadline: Instant::now() + Duration::from_secs(100),
        };
        let fingerprint = assignment_fingerprint(WORKER_ID, &assignment);
        let mut observed_again = assignment.clone();
        observed_again.server_time_unix = 950;
        assert_eq!(
            fingerprint,
            assignment_fingerprint(WORKER_ID, &observed_again)
        );
        let path = outbox_path(&app, &assignment.id).unwrap();
        let result =
            VerificationResult::failed(&"a".repeat(40), &anyhow::anyhow!("prep failed"), WORKER_ID);
        save_result(
            &path,
            &SavedResult {
                fingerprint: fingerprint.clone(),
                expires_at: 1000,
                result,
            },
        )
        .unwrap();
        assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o077, 0);
        assert_eq!(
            fs::metadata(path.parent().unwrap())
                .unwrap()
                .permissions()
                .mode()
                & 0o077,
            0
        );
        assert!(load_result(&path, "wrong claim", 900).is_err());
        assert!(load_result(&path, &fingerprint, 999).unwrap().is_some());
        assert!(load_result(&path, &fingerprint, 1000).unwrap().is_none());
        assert!(!path.exists());
    }

    #[test]
    fn gate_and_log_bounds_keep_saved_reports_bounded() {
        assert!(job(&"a".repeat(40), &vec!["true"; 101]).validate().is_err());
        assert!(
            job(&"a".repeat(40), &[&"x".repeat(4097)])
                .validate()
                .is_err()
        );
        assert!(log_tail(&"x".repeat(100_000)).len() < 8300);
    }

    #[test]
    fn checks_out_the_exact_commit_and_never_writes_to_git() {
        let directory = tempfile::tempdir().unwrap();
        let (origin, _, head) = origin(directory.path());
        let refs_before = git(&origin, &["for-each-ref"]);
        let workspace_root = directory.path().join("workspaces");
        let (result, git_commands) = verify(
            &workspace_root,
            &origin,
            &job(&head, &["git rev-parse HEAD", "git status --porcelain"]),
        );

        assert_eq!(result.error, None);
        assert!(result.passed);
        assert_eq!(result.head_sha, head);
        assert_eq!(result.commands[0].log_tail, head);
        assert_eq!(result.commands[1].log_tail, "", "the checkout is unchanged");
        assert_eq!(result.worker_id, WORKER_ID);
        assert_eq!(result.agent_version, env!("CARGO_PKG_VERSION"));
        for command in &git_commands {
            let subcommand = command.split_whitespace().next().unwrap();
            assert!(READ_ONLY_GIT.contains(&subcommand), "{command}");
            assert!(
                !["commit", "push", "add", "tag", "merge", "rebase", "reset"].contains(&subcommand),
                "{command}"
            );
        }
        assert!(
            git_commands
                .iter()
                .any(|command| command.contains("refs/pull/7/head"))
        );
        assert_eq!(
            git(&origin, &["for-each-ref"]),
            refs_before,
            "nothing pushed"
        );
        assert!(
            !workspace_root.join("verification-job-1").exists(),
            "verification workspaces are never kept"
        );
    }

    #[test]
    fn refuses_a_fetched_commit_that_is_not_the_requested_one() {
        let directory = tempfile::tempdir().unwrap();
        let (origin, first, _) = origin(directory.path());
        let marker = directory.path().join("ran");
        let command = format!("touch {}", marker.display());
        let workspace_root = directory.path().join("workspaces");
        let (result, git_commands) =
            verify(&workspace_root, &origin, &job(&first, &[command.as_str()]));

        assert!(!result.passed);
        assert!(result.commands.is_empty());
        let error = result.error.unwrap();
        assert!(
            error.contains("refusing to verify a different commit"),
            "{error}"
        );
        assert!(!marker.exists(), "no command runs after a refused checkout");
        assert!(
            !git_commands
                .iter()
                .any(|command| command.starts_with("checkout"))
        );
        assert!(!workspace_root.join("verification-job-1").exists());
    }

    #[test]
    fn a_local_job_without_a_pull_request_fetches_the_commit_itself() {
        let directory = tempfile::tempdir().unwrap();
        let (origin, first, _) = origin(directory.path());
        let mut job = job(&first, &["git rev-parse HEAD"]);
        job.pull_request = 0;
        let (result, _) = verify(&directory.path().join("workspaces"), &origin, &job);
        assert_eq!(result.error, None);
        assert_eq!(result.commands[0].log_tail, first);
    }

    #[test]
    fn runs_commands_in_order_and_stops_at_the_first_failure() {
        let directory = tempfile::tempdir().unwrap();
        let (origin, _, head) = origin(directory.path());
        let (result, _) = verify(
            &directory.path().join("workspaces"),
            &origin,
            &job(
                &head,
                &[
                    // Split so the repository credential scan does not flag the fixture.
                    concat!(
                        "sh -c 'echo first; echo GITHUB_TOKEN=gh",
                        "p_abcdefghijklmnopqrstuvwxyz0123'"
                    ),
                    "sh -c 'echo second >&2; exit 3'",
                    "sh -c 'echo never'",
                ],
            ),
        );

        assert!(!result.passed);
        assert_eq!(result.error, None, "a failed command is a failed check");
        let exit_codes = result
            .commands
            .iter()
            .map(|command| command.exit_code)
            .collect::<Vec<_>>();
        assert_eq!(exit_codes, [Some(0), Some(3)]);
        let first = &result.commands[0];
        assert_eq!(
            first.log_sha256,
            hex::encode(Sha256::digest(
                concat!(
                    "first\nGITHUB_TOKEN=gh",
                    "p_abcdefghijklmnopqrstuvwxyz0123\n"
                )
                .as_bytes()
            ))
        );
        assert!(first.log_tail.contains("first"));
        assert!(first.log_tail.contains("[REDACTED]"));
        assert!(!first.log_tail.contains("ghp_"));
        assert_eq!(result.commands[1].log_tail, "second");
        assert!(
            result
                .commands
                .iter()
                .all(|command| command.log_sha256.len() == 64)
        );
    }

    #[test]
    fn the_log_tail_keeps_the_last_200_redacted_lines() {
        let log = (1..=250)
            .map(|line| format!("line {line}"))
            .chain(["Authorization: Bearer abcdefghijklmnopqrstuvwxyz".to_owned()])
            .collect::<Vec<_>>()
            .join("\n");
        let tail = log_tail(&log);
        let lines = tail.lines().collect::<Vec<_>>();
        assert_eq!(lines.len(), 200);
        assert_eq!(lines[0], "line 52");
        assert!(lines[199].contains("[REDACTED]"));
        assert!(!tail.contains("abcdefghijklmnopqrstuvwxyz"));
    }

    #[test]
    fn a_postgres_requirement_the_executor_cannot_meet_is_an_error() {
        let directory = tempfile::tempdir().unwrap();
        let (origin, _, head) = origin(directory.path());
        let mut job = job(&head, &["true"]);
        job.environment.postgres = true;
        let (result, git_commands) = verify(&directory.path().join("workspaces"), &origin, &job);

        assert!(!result.passed);
        assert_eq!(result.error.as_deref(), Some(POSTGRES_UNAVAILABLE));
        assert!(result.commands.is_empty(), "not a failed check");
        assert!(git_commands.is_empty());
    }

    #[test]
    fn git_write_commands_are_refused() {
        let directory = tempfile::tempdir().unwrap();
        let mut git_commands = Vec::new();
        for subcommand in ["commit", "push", "add"] {
            let error =
                read_only_git(directory.path(), &[subcommand], &[], &mut git_commands).unwrap_err();
            assert!(error.to_string().contains("never runs"));
        }
        assert!(git_commands.is_empty());
    }

    #[test]
    fn parses_and_validates_the_job_contract() {
        let payload = json!({
            "repository": "acme/widget",
            "pull_request": 42,
            "head_sha": "0123456789abcdef0123456789abcdef01234567",
            "commands": ["cargo fmt --check", "cargo test"],
            "environment": {"postgres": true}
        });
        let job = VerificationJob::from_payload(&payload).unwrap();
        assert_eq!(job.pull_request, 42);
        assert!(job.environment.postgres);
        assert_eq!(job.fetch_ref(), "refs/pull/42/head");

        for (field, value) in [
            ("head_sha", json!("abc123")),
            ("repository", json!("acme")),
            ("repository", json!("../widget")),
            ("commands", json!([])),
            ("commands", json!([" "])),
            ("pull_request", json!(0)),
        ] {
            let mut invalid = payload.clone();
            invalid[field] = value;
            assert!(
                VerificationJob::from_payload(&invalid).is_err(),
                "{field}: {}",
                invalid[field]
            );
        }
    }

    #[test]
    fn the_result_has_the_contract_shape() {
        let result = VerificationResult::new(
            "0123456789abcdef0123456789abcdef01234567",
            vec![CommandResult {
                command: "cargo test".into(),
                exit_code: Some(0),
                duration_ms: 12,
                log_sha256: "0".repeat(64),
                log_tail: "ok".into(),
            }],
            None,
            WORKER_ID,
        );
        let value = serde_json::to_value(&result).unwrap();
        let mut keys = value
            .as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect::<Vec<_>>();
        keys.sort();
        assert_eq!(
            keys,
            [
                "agent_version",
                "commands",
                "head_sha",
                "passed",
                "worker_id"
            ]
        );
        let mut command_keys = value["commands"][0]
            .as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect::<Vec<_>>();
        command_keys.sort();
        assert_eq!(
            command_keys,
            [
                "command",
                "duration_ms",
                "exit_code",
                "log_sha256",
                "log_tail"
            ]
        );
        let failed = VerificationResult::failed(
            "0123456789abcdef0123456789abcdef01234567",
            &anyhow::anyhow!(POSTGRES_UNAVAILABLE),
            WORKER_ID,
        );
        assert_eq!(
            serde_json::to_value(&failed).unwrap()["error"],
            POSTGRES_UNAVAILABLE
        );
    }
}
