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
        atomic::{AtomicBool, AtomicI64},
    },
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
    supervisor::{RunDeadline, RunSupervisor, RunSupervisorConfig},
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
    checkout(
        &repo_root,
        remote_url,
        &job.fetch_ref(),
        &job.head_sha,
        git_environment,
        git_commands,
    )?;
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
    let stale = ExecutionHandle::DockerSandbox {
        name: Executor::sandbox_name_for_run(workspace_id),
    };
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

    let mut environment = playwright_environment(app, executor, &repo_root);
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
    lines[lines.len().saturating_sub(LOG_TAIL_LINES)..]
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
        .join("\n")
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
) -> Result<()> {
    let mut git = |args: &[&str]| read_only_git(repo_root, args, environment, git_commands);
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

fn read_only_git(
    cwd: &Path,
    args: &[&str],
    environment: &[(&'static str, String)],
    git_commands: &mut Vec<String>,
) -> Result<String> {
    let subcommand = args.first().copied().unwrap_or_default();
    if !READ_ONLY_GIT.contains(&subcommand) {
        bail!("a verification job never runs `git {subcommand}`");
    }
    git_commands.push(args.join(" "));
    let output = command::capture_with_env(
        "git",
        ["-c", git_hooks_disabled()].iter().chain(args),
        cwd,
        environment
            .iter()
            .map(|(name, value)| (*name, value.as_str())),
    )?;
    if !output.status.success() {
        bail!(
            "git {subcommand} exited with {}: {}",
            output.status,
            redact(output.stderr.trim())
        );
    }
    Ok(output.stdout.trim().to_owned())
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

/// Runs a verification job RustGrid assigned to this worker under its lease,
/// then reports the result. A job whose lease was lost, or that a shutdown
/// interrupted, is not reported, so RustGrid assigns it again.
pub(crate) fn execute_assignment(
    context: &AppContext,
    api: &RustGridClient,
    worker: &Worker,
    assignment: &VerificationAssignment,
    running: Arc<AtomicBool>,
) -> Result<VerificationResult> {
    let supervisor = RunSupervisor::start(
        api.clone(),
        worker.id.clone(),
        assignment.id.clone(),
        Arc::new(AtomicI64::new(assignment.row_version)),
        Arc::clone(&running),
        RunSupervisorConfig {
            heartbeat_interval: Duration::from_secs(context.config.heartbeat_interval_seconds),
            lease_seconds: context.config.lease_seconds,
            deadline: RunDeadline::fixed(Duration::from_secs(JOB_TIMEOUT_SECONDS)),
        },
    );
    let head_sha = assignment
        .payload
        .get("head_sha")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let job_and_token = VerificationJob::from_payload(&assignment.payload).and_then(|job| {
        let token = api.issue_github_token(&assignment.id)?;
        if !token.repository.eq_ignore_ascii_case(&job.repository) {
            bail!(
                "RustGrid GitHub token repository {} does not match verification repository {}",
                token.repository,
                job.repository
            );
        }
        Ok((job, token.token))
    });
    let mut result = match job_and_token {
        Ok((job, token)) => {
            let remote_url = format!("{GITHUB_WEB_BASE_URL}/{}.git", job.repository);
            let git_environment = github_environment(&token, GITHUB_WEB_BASE_URL);
            run(
                &VerificationRun {
                    app: context,
                    executor: &Executor::from_config(&context.config.executor),
                    workspace_id: &assignment.id,
                    worker_id: &worker.id,
                    remote_url: &remote_url,
                    git_environment: &git_environment,
                    running: &running,
                },
                &job,
                &mut Vec::new(),
            )
        }
        Err(error) => VerificationResult::failed(head_sha, &error, &worker.id),
    };
    let lease_lost = supervisor.lease_lost();
    if supervisor.timed_out() {
        result.passed = false;
        result.error = Some(format!(
            "the verification job exceeded its {JOB_TIMEOUT_SECONDS}s time limit"
        ));
    }
    drop(supervisor);
    if lease_lost {
        bail!(
            "lost the lease on verification job {}; RustGrid will assign it again",
            assignment.id
        );
    }
    if shutdown::requested() {
        bail!(
            "verification job {} was interrupted by shutdown and is left for RustGrid to reassign",
            assignment.id
        );
    }
    api.report_verification_result(&assignment.id, &result)
        .with_context(|| format!("could not report verification job {}", assignment.id))?;
    console_event(
        if result.passed { "verified" } else { "failed" },
        &format!(
            "Verification job {} {}",
            assignment.id,
            if result.passed {
                "passed"
            } else {
                "did not pass"
            }
        ),
        if result.passed { "32" } else { "31" },
    );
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
            },
            job,
            &mut git_commands,
        );
        (result, git_commands)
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
