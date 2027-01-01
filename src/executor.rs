use std::{
    collections::HashSet,
    fs::{self, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use sha2::{Digest, Sha256};

use crate::{
    agent::AgentProvider,
    command::{self, CommandOutput, ProcessOwner, SUDO, StreamingCommand},
    config::ExecutorConfig,
    reporting::console_event,
    run_error::RunFailure,
};

const SANDBOX_NETWORK_ATTEMPTS: u32 = 3;
const SANDBOX_LIST_ATTEMPTS: u32 = 3;
const SANDBOX_LIST_RETRY_DELAY: Duration = Duration::from_secs(2);
const SANDBOX_LIST_EXCERPT_CHARS: usize = 400;
pub(crate) const SANDBOX_PREPARE_TIMEOUT_SECONDS: u64 = 180;
/// Why a Claude run cannot start on this worker, and the command that fixes it.
const CLAUDE_NOT_CONFIGURED: &str = "This worker is not configured for Claude Code runs (executor.claude_template and executor.claude_version are unset). On the worker host, run `rustgrid-agent setup --claude`, restart the worker, then retry";
/// Why a Gemini run cannot start on this worker, and how to fix it.
const GEMINI_NOT_CONFIGURED: &str = "This worker is not configured for Gemini CLI runs (executor.gemini_template and executor.gemini_version are unset). On the worker host, set both to a digest-pinned Docker Sandboxes template that embeds Gemini CLI and the version it embeds, restart the worker, then retry";
const NPM_REGISTRY: &str = "https://registry.npmjs.org";
// Runtime and browser downloads may be separate from npm packages. Include
// official Node.js distributions, Playwright CDNs and redirect targets, and
// the apt repositories used by `playwright install --with-deps`. Keep these
// rules sandbox-scoped, including on recovery, rather than relying on the
// host's evolving default allowlist.
const BROWSER_INSTALL_HOSTS: &[&str] = &[
    "registry.npmjs.org:443",
    "nodejs.org:443",
    "cdn.playwright.dev:443",
    "playwright.download.prss.microsoft.com:443",
    "playwright.azureedge.net:443",
    "playwright-akamai.azureedge.net:443",
    "playwright-verizon.azureedge.net:443",
    "playwright2.blob.core.windows.net:443",
    "storage.googleapis.com:443",
    "archive.ubuntu.com:80",
    "archive.ubuntu.com:443",
    "security.ubuntu.com:80",
    "security.ubuntu.com:443",
    "ports.ubuntu.com:80",
    "ports.ubuntu.com:443",
    "deb.debian.org:80",
    "deb.debian.org:443",
    "security.debian.org:80",
    "security.debian.org:443",
];

#[derive(Clone, Debug)]
pub(crate) enum ExecutionHandle {
    Local,
    DockerSandbox {
        name: String,
        /// The template this handle's sandbox was created from, when this
        /// worker process created it for this handle. `None` for a sandbox
        /// that was reused: what it was created from is then not known.
        created_from: Option<String>,
        /// Shared by every clone of the handle.
        template_browsers: TemplateBrowsers,
    },
}

/// Where the sandbox's template keeps Playwright's browsers, once a launch
/// from there has been checked for this handle. Empty until then, and
/// emptied again whenever the check is repeated and does not pass.
#[derive(Clone, Debug, Default)]
pub(crate) struct TemplateBrowsers(std::sync::Arc<std::sync::Mutex<Option<String>>>);

impl TemplateBrowsers {
    pub(crate) fn set(&self, path: Option<String>) {
        *self
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = path;
    }

    pub(crate) fn get(&self) -> Option<String> {
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }
}

impl ExecutionHandle {
    pub(crate) fn id(&self) -> Option<&str> {
        match self {
            Self::Local => None,
            Self::DockerSandbox { name, .. } => Some(name),
        }
    }

    /// A sandbox that existed before this handle: retained by an earlier
    /// attempt, or otherwise not created for it.
    pub(crate) fn retained_sandbox(name: impl Into<String>) -> Self {
        Self::DockerSandbox {
            name: name.into(),
            created_from: None,
            template_browsers: TemplateBrowsers::default(),
        }
    }

    /// A sandbox just created from `template`.
    pub(crate) fn created_sandbox(name: impl Into<String>, template: &str) -> Self {
        Self::DockerSandbox {
            name: name.into(),
            created_from: Some(template.to_owned()),
            template_browsers: TemplateBrowsers::default(),
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) enum Executor {
    Local,
    DockerSandbox {
        command: String,
        template: String,
        codex_version: String,
        claude_template: Option<String>,
        claude_version: Option<String>,
        gemini_template: Option<String>,
        gemini_version: Option<String>,
        cpus: u16,
        memory: String,
    },
    DisposableVm {
        run_as: String,
    },
}

pub(crate) struct RunCommand<'a> {
    pub args: &'a [String],
    pub cwd: &'a Path,
    pub stdin_text: Option<&'a str>,
    pub running: &'a AtomicBool,
    pub timeout: Duration,
    pub idle_timeout: Option<Duration>,
    pub output_is_activity: Option<fn(&str) -> bool>,
    pub max_output_bytes: usize,
    pub environment_allowlist: &'a [String],
    /// Explicit values for this command only, such as a gateway token.
    pub extra_environment: &'a [(String, String)],
    pub limits: Option<command::ChildLimits>,
    pub max_workspace_bytes: u64,
    /// Streaming: called while the command prints nothing. Captured: called
    /// about four times a second while the command runs.
    pub on_quiet: Option<&'a dyn Fn()>,
}

impl Executor {
    pub(crate) const fn externally_isolated(&self) -> bool {
        matches!(self, Self::DockerSandbox { .. } | Self::DisposableVm { .. })
    }

    /// Commands run as host processes, so the worker applies the environment
    /// allowlist and child limits itself.
    pub(crate) const fn runs_on_host(&self) -> bool {
        matches!(self, Self::Local | Self::DisposableVm { .. })
    }

    /// Whose processes this executor's commands are, for stopping them.
    fn process_owner(&self) -> ProcessOwner<'_> {
        match self {
            Self::DisposableVm { run_as } => ProcessOwner::SudoUser(run_as),
            Self::Local | Self::DockerSandbox { .. } => ProcessOwner::Worker,
        }
    }

    /// Whether this executor can start a disposable Postgres for a
    /// verification job that asks for one. None of the current executors can,
    /// so such jobs report an error instead of a failed check.
    pub(crate) const fn provides_postgres(&self) -> bool {
        false
    }

    /// The Codex to run for a policy that pins a Codex CLI version
    /// (AGENT-108), checked before the agent starts. On the host it is the
    /// first Codex reporting exactly that version (see
    /// [`crate::codex_cli`]); a Docker Sandbox runs the template's Codex,
    /// verified against `codex_version` when the sandbox is prepared, so it
    /// must be that version. None runs the policy's command as it is; an
    /// error is the run's refusal.
    pub(crate) fn pinned_codex_program(
        &self,
        policy: &crate::manifest::ExecutionPolicy,
    ) -> Result<Option<String>> {
        let Some(version) = policy.pinned_codex_version() else {
            return Ok(None);
        };
        match self {
            Self::DockerSandbox { codex_version, .. } if codex_version == version => Ok(None),
            Self::DockerSandbox { codex_version, .. } => Err(RunFailure::HumanIntervention {
                action: format!(
                    "This run's policy pins Codex CLI {version} for its model gateway route, and this worker's Docker Sandbox template has Codex {codex_version} (executor.codex_version). Set executor.template to a digest-pinned template with Codex {version} and executor.codex_version to {version} together, restart the worker, then retry"
                ),
            }
            .into()),
            Self::Local | Self::DisposableVm { .. } => {
                let program = policy.agent.command.first().map_or("codex", String::as_str);
                crate::codex_cli::pinned_codex(version, program)
                    .map(|path| Some(path.display().to_string()))
                    .map_err(|action| RunFailure::HumanIntervention { action }.into())
            }
        }
    }

    pub(crate) fn sandbox_name_for_run(run_id: &str) -> String {
        sandbox_name(run_id)
    }

    pub(crate) fn from_config(config: &ExecutorConfig) -> Self {
        match config {
            ExecutorConfig::Local => Self::Local,
            ExecutorConfig::DisposableVm { run_as } => Self::DisposableVm {
                run_as: run_as.clone(),
            },
            ExecutorConfig::DockerSandbox {
                command,
                template,
                codex_version,
                claude_template,
                claude_version,
                gemini_template,
                gemini_version,
                cpus,
                memory,
                ..
            } => Self::DockerSandbox {
                command: command.clone(),
                template: template.clone(),
                codex_version: codex_version.clone(),
                claude_template: claude_template.clone(),
                claude_version: claude_version.clone(),
                gemini_template: gemini_template.clone(),
                gemini_version: gemini_version.clone(),
                cpus: *cpus,
                memory: memory.clone(),
            },
        }
    }

    pub(crate) fn preflight(&self, cwd: &Path) -> Result<()> {
        if let Self::DockerSandbox { command, .. } = self {
            fs::create_dir_all(cwd).with_context(|| {
                format!("could not create executor workspace root {}", cwd.display())
            })?;
            let output = command::capture_with_env(
                command,
                ["version"],
                cwd,
                std::iter::empty::<(&str, &str)>(),
            )
            .context("could not invoke Docker Sandboxes CLI")?;
            if !output.status.success() {
                bail!(
                    "Docker Sandboxes CLI preflight failed: {}",
                    output.stderr.trim()
                );
            }
            let version = parse_sbx_version(&output.stdout)
                .context("could not parse Docker Sandboxes CLI version")?;
            if version < (0, 34, 0) {
                bail!("Docker Sandboxes CLI 0.34.0 or newer is required");
            }
            let daemon = command::capture_with_env(
                command,
                ["ls", "--json"],
                cwd,
                std::iter::empty::<(&str, &str)>(),
            )
            .context("could not contact the Docker Sandboxes daemon")?;
            if !daemon.status.success() {
                bail!(
                    "Docker Sandboxes daemon preflight failed: {}",
                    daemon.stderr.trim()
                );
            }
            let policies = command::capture_with_env(
                command,
                ["policy", "ls"],
                cwd,
                std::iter::empty::<(&str, &str)>(),
            )
            .context("could not inspect Docker Sandbox network policy")?;
            if !policies.status.success() {
                bail!(
                    "Docker Sandbox network policy is unavailable: {}",
                    policies.stderr.trim()
                );
            }
            let policy_text = policies.stdout.to_ascii_lowercase();
            if !policy_text.contains("network")
                || !(policy_text.contains("allow") || policy_text.contains("deny"))
            {
                bail!("Docker Sandbox has no inspectable effective network policy");
            }
        }
        Ok(())
    }

    pub(crate) fn reconcile_orphans(
        &self,
        protected_sandbox_names: &HashSet<String>,
        cwd: &Path,
    ) -> Result<usize> {
        let Self::DockerSandbox { command, .. } = self else {
            return Ok(0);
        };
        let value = list_sandboxes(
            command,
            cwd,
            "list Docker Sandboxes for orphan reconciliation",
        )?;
        let mut removed = 0;
        for name in orphan_sandbox_names(&value, protected_sandbox_names) {
            let cleanup = command::capture_with_env(
                command,
                ["rm", "--force", &name],
                cwd,
                std::iter::empty::<(&str, &str)>(),
            )?;
            if !cleanup.status.success() {
                bail!(
                    "could not remove orphan Docker Sandbox {name}: {}",
                    cleanup.stderr.trim()
                );
            }
            removed += 1;
        }
        Ok(removed)
    }

    /// Browser installation hosts and `allowed_hosts` (for example the RustGrid
    /// model gateway) are added to the sandbox's own network policy. The rules
    /// are scoped to this sandbox and disappear with it.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn prepare(
        &self,
        provider: AgentProvider,
        allowed_hosts: &[String],
        run_id: &str,
        workspace: &Path,
        probe_npm_registry: bool,
        retained_sandbox_name: Option<&str>,
        running: &AtomicBool,
    ) -> Result<ExecutionHandle> {
        match self {
            Self::Local | Self::DisposableVm { .. } => Ok(ExecutionHandle::Local),
            Self::DockerSandbox {
                command,
                template,
                codex_version,
                claude_template,
                claude_version,
                gemini_template,
                gemini_version,
                cpus,
                memory,
            } => {
                let (template, agent_version) = match provider {
                    AgentProvider::Codex => (template.as_str(), codex_version.as_str()),
                    AgentProvider::Claude => match (claude_template, claude_version) {
                        (Some(template), Some(version)) => (template.as_str(), version.as_str()),
                        _ => {
                            return Err(RunFailure::HumanIntervention {
                                action: CLAUDE_NOT_CONFIGURED.into(),
                            }
                            .into());
                        }
                    },
                    AgentProvider::Gemini => match (gemini_template, gemini_version) {
                        (Some(template), Some(version)) => (template.as_str(), version.as_str()),
                        _ => {
                            return Err(RunFailure::HumanIntervention {
                                action: GEMINI_NOT_CONFIGURED.into(),
                            }
                            .into());
                        }
                    },
                };
                let agent_name = provider.display_name();
                let name = retained_sandbox_name
                    .map(validate_managed_sandbox_name)
                    .transpose()?
                    .map_or_else(|| sandbox_name(run_id), str::to_owned);
                if sandbox_exists(command, &name, workspace)? {
                    console_event(
                        "recovery",
                        &format!("Reusing retained Docker Sandbox {name}"),
                        "36",
                    );
                    if let Err(error) =
                        allow_sandbox_hosts(command, &name, allowed_hosts, workspace, running)
                    {
                        return Err(RunFailure::InfrastructureTransient {
                            detail: format!(
                                "retained Docker Sandbox network policy update failed; sandbox preserved: {error:#}"
                            ),
                        }
                        .into());
                    }
                    if let Err(error) = verify_sandbox_agent_version(
                        command,
                        &name,
                        workspace,
                        provider,
                        agent_version,
                        running,
                    ) {
                        return Err(RunFailure::InfrastructureTransient {
                            detail: format!(
                                "retained Docker Sandbox {agent_name} version mismatch; sandbox preserved: {error:#}"
                            ),
                        }
                        .into());
                    }
                    if probe_npm_registry {
                        let mut last_failure = String::new();
                        for attempt in 1..=SANDBOX_NETWORK_ATTEMPTS {
                            match probe_sandbox_network(command, &name, workspace) {
                                Ok(()) => {
                                    console_event(
                                        "completed",
                                        "Retained Docker Sandbox npm registry network preflight passed",
                                        "32",
                                    );
                                    return Ok(ExecutionHandle::retained_sandbox(name));
                                }
                                Err(error) => last_failure = format!("{error:#}"),
                            }
                            let _ = stop_sandbox(command, &name, workspace);
                            if attempt < SANDBOX_NETWORK_ATTEMPTS {
                                let delay = Duration::from_secs(u64::from(attempt));
                                eprintln!(
                                    "[warning] retained Docker Sandbox network check failed; restarting attempt {} of {} in {}s: {}",
                                    attempt + 1,
                                    SANDBOX_NETWORK_ATTEMPTS,
                                    delay.as_secs(),
                                    last_failure
                                );
                                thread::sleep(delay);
                            }
                        }
                        return Err(RunFailure::InfrastructureTransient {
                            detail: format!(
                                "retained Docker Sandbox network check failed after {SANDBOX_NETWORK_ATTEMPTS} attempts; sandbox preserved: {last_failure}"
                            ),
                        }
                        .into());
                    }
                    return Ok(ExecutionHandle::retained_sandbox(name));
                }
                // No output flag: `--quiet` is gone from sbx 0.55 ("unknown
                // flag") and `--no-progress` is newer than the oldest sbx this
                // supports. The output is captured and only read on failure.
                let args = vec![
                    "create".into(),
                    "--name".into(),
                    name.clone(),
                    "--template".into(),
                    template.to_owned(),
                    "--cpus".into(),
                    cpus.to_string(),
                    "--memory".into(),
                    memory.clone(),
                    provider.sandbox_agent().into(),
                    workspace.display().to_string(),
                ];
                let mut last_failure = String::new();
                let attempts = SANDBOX_NETWORK_ATTEMPTS;
                for attempt in 1..=attempts {
                    let started = Instant::now();
                    // The name is deterministic, so a coordinator restart can remove an
                    // orphan even if it crashed before persisting the create result.
                    let remove_args = ["rm".to_owned(), "--force".to_owned(), name.clone()];
                    let _ =
                        capture_sandbox_prepare_command(command, &remove_args, workspace, running);
                    let output = match capture_sandbox_prepare_command(
                        command, &args, workspace, running,
                    ) {
                        Ok(output) => output,
                        Err(error) if command::is_timeout(&error) => {
                            let _ = capture_sandbox_prepare_command(
                                command,
                                &remove_args,
                                workspace,
                                running,
                            );
                            return Err(RunFailure::InfrastructureTransient {
                                detail: format!(
                                    "Docker Sandbox creation exceeded the {SANDBOX_PREPARE_TIMEOUT_SECONDS}s preparation timeout"
                                ),
                            }
                            .into());
                        }
                        Err(error) => return Err(error),
                    };
                    if output.status.success() {
                        console_event(
                            "sandbox",
                            &format!("created {name} in {}ms", started.elapsed().as_millis()),
                            "36",
                        );
                        let verified =
                            allow_sandbox_hosts(command, &name, allowed_hosts, workspace, running)
                                .and_then(|()| {
                                    verify_sandbox_agent_version(
                                        command,
                                        &name,
                                        workspace,
                                        provider,
                                        agent_version,
                                        running,
                                    )
                                });
                        match verified {
                            Ok(()) if !probe_npm_registry => {
                                return Ok(ExecutionHandle::created_sandbox(name, template));
                            }
                            Ok(()) => match probe_sandbox_network(command, &name, workspace) {
                                Ok(()) => {
                                    console_event(
                                        "completed",
                                        "Docker Sandbox npm registry network preflight passed",
                                        "32",
                                    );
                                    return Ok(ExecutionHandle::created_sandbox(name, template));
                                }
                                Err(error) => last_failure = format!("{error:#}"),
                            },
                            Err(error) if command::is_timeout(&error) => {
                                let _ = capture_sandbox_prepare_command(
                                    command,
                                    &remove_args,
                                    workspace,
                                    running,
                                );
                                return Err(RunFailure::InfrastructureTransient {
                                    detail: format!(
                                        "Docker Sandbox {agent_name} verification exceeded the {SANDBOX_PREPARE_TIMEOUT_SECONDS}s timeout"
                                    ),
                                }
                                .into());
                            }
                            Err(error) => {
                                last_failure = format!("{error:#}");
                            }
                        }
                    } else {
                        last_failure = format!(
                            "could not create Docker Sandbox {name}: {}",
                            output.stderr.trim()
                        );
                    }
                    let _ =
                        capture_sandbox_prepare_command(command, &remove_args, workspace, running);
                    if attempt < attempts {
                        let delay = Duration::from_secs(u64::from(attempt));
                        eprintln!(
                            "[warning] Docker Sandbox network admission failed; recreating attempt {} of {} in {}s: {}",
                            attempt + 1,
                            attempts,
                            delay.as_secs(),
                            last_failure
                        );
                        thread::sleep(delay);
                    }
                }
                Err(RunFailure::InfrastructureTransient {
                    detail: format!(
                        "Docker Sandbox {agent_name}/network admission failed after {SANDBOX_NETWORK_ATTEMPTS} attempts: {last_failure}"
                    ),
                }
                .into())
            }
        }
    }

    pub(crate) fn streaming<F>(
        &self,
        handle: &ExecutionHandle,
        request: RunCommand<'_>,
        on_line: F,
    ) -> Result<command::StreamedExit>
    where
        F: FnMut(&str) -> Result<()>,
    {
        let mut args = request.args.to_vec();
        command::add_codex_json_flag(&mut args);
        let wrapped = self.wrap(
            handle,
            request.cwd,
            &args,
            request.environment_allowlist,
            request.extra_environment,
            request.stdin_text.is_some(),
        )?;
        let monitor = WorkspaceMonitor::start(
            self.clone(),
            handle.clone(),
            request.cwd,
            request.max_workspace_bytes,
        );
        let result = command::streaming_args(
            StreamingCommand {
                args: &wrapped.args,
                cwd: request.cwd,
                stdin_text: request.stdin_text,
                running: request.running,
                timeout: request.timeout,
                idle_timeout: request.idle_timeout,
                output_is_activity: request.output_is_activity,
                max_output_bytes: request.max_output_bytes,
                environment_allowlist: self.runs_on_host().then_some(request.environment_allowlist),
                // Docker Sandboxes receive these through the protected env file.
                extra_environment: if self.runs_on_host() {
                    request.extra_environment
                } else {
                    &[]
                },
                limits: self.runs_on_host().then_some(request.limits).flatten(),
                owner: self.process_owner(),
                on_quiet: request.on_quiet,
            },
            on_line,
        );
        let quota_exceeded = monitor.finish();
        if quota_exceeded {
            return Err(crate::workspace::WorkspaceLimitExceeded {
                limit_bytes: request.max_workspace_bytes,
                used_bytes: None,
            }
            .into());
        }
        if result.is_err() {
            self.stop(handle, request.cwd);
        }
        result
    }

    pub(crate) fn captured(
        &self,
        handle: &ExecutionHandle,
        command_text: &str,
        request: RunCommand<'_>,
    ) -> Result<CommandOutput> {
        self.captured_with_progress(handle, command_text, request, None)
    }

    pub(crate) fn captured_with_progress(
        &self,
        handle: &ExecutionHandle,
        command_text: &str,
        request: RunCommand<'_>,
        progress: Option<crate::gate_progress::Output>,
    ) -> Result<CommandOutput> {
        let args = command::parse(command_text)?;
        let wrapped = self.wrap(
            handle,
            request.cwd,
            &args,
            request.environment_allowlist,
            request.extra_environment,
            false,
        )?;
        let monitor = WorkspaceMonitor::start(
            self.clone(),
            handle.clone(),
            request.cwd,
            request.max_workspace_bytes,
        );
        let result = command::capture_cancellable_observed(
            &shlex::try_join(wrapped.args.iter().map(String::as_str))
                .context("could not encode executor command")?,
            request.cwd,
            request.running,
            request.timeout,
            request.max_output_bytes,
            self.runs_on_host().then_some(request.environment_allowlist),
            // Docker Sandboxes receive these through the protected env file;
            // on a disposable VM, sudo keeps them only if they are set here.
            if self.runs_on_host() {
                request.extra_environment
            } else {
                &[]
            },
            self.runs_on_host().then_some(request.limits).flatten(),
            self.process_owner(),
            None,
            &mut |_| {},
            request.on_quiet,
            progress,
        );
        let quota_exceeded = monitor.finish();
        if quota_exceeded {
            return Err(crate::workspace::WorkspaceLimitExceeded {
                limit_bytes: request.max_workspace_bytes,
                used_bytes: None,
            }
            .into());
        }
        if result.is_err() {
            self.stop(handle, request.cwd);
        }
        result
    }

    /// The address an agent running in this executor uses for a service the
    /// worker listens on at `127.0.0.1:port`. Host processes share the
    /// worker's loopback. A Docker Sandbox reaches the host as
    /// `host.docker.internal` through its proxy, which checks the request as
    /// `localhost:port`, so only that port is allowed, for this sandbox only.
    pub(crate) fn worker_service_address(
        &self,
        handle: &ExecutionHandle,
        cwd: &Path,
        running: &AtomicBool,
        port: u16,
    ) -> Result<String> {
        match (self, handle) {
            (Self::DockerSandbox { command, .. }, ExecutionHandle::DockerSandbox { name, .. }) => {
                allow_sandbox_hosts(command, name, &[format!("localhost:{port}")], cwd, running)?;
                Ok(format!("host.docker.internal:{port}"))
            }
            _ => Ok(format!("127.0.0.1:{port}")),
        }
    }

    /// Allows exactly `hosts` for this handle's sandbox. The rule disappears
    /// with the sandbox. Other executors have no network policy of their own.
    pub(crate) fn allow_hosts(
        &self,
        handle: &ExecutionHandle,
        hosts: &[&str],
        cwd: &Path,
        running: &AtomicBool,
    ) -> Result<()> {
        let (Self::DockerSandbox { command, .. }, ExecutionHandle::DockerSandbox { name, .. }) =
            (self, handle)
        else {
            return Ok(());
        };
        let hosts = hosts
            .iter()
            .map(|host| (*host).to_owned())
            .collect::<Vec<_>>();
        add_sandbox_allow_rule(command, name, &hosts, cwd, running)
    }

    pub(crate) fn destroy(&self, handle: &ExecutionHandle, cwd: &Path) -> Result<()> {
        let (Self::DockerSandbox { command, .. }, ExecutionHandle::DockerSandbox { name, .. }) =
            (self, handle)
        else {
            return Ok(());
        };
        let started = Instant::now();
        let output = command::capture_with_env(
            command,
            ["rm", "--force", name],
            cwd,
            std::iter::empty::<(&str, &str)>(),
        )?;
        if !output.status.success() {
            bail!(
                "could not destroy Docker Sandbox {name}: {}",
                output.stderr.trim()
            );
        }
        console_event(
            "sandbox",
            &format!("destroyed {name} in {}ms", started.elapsed().as_millis()),
            "36",
        );
        Ok(())
    }

    pub(crate) fn retain(&self, handle: &ExecutionHandle, cwd: &Path) -> Result<()> {
        let (Self::DockerSandbox { command, .. }, ExecutionHandle::DockerSandbox { name, .. }) =
            (self, handle)
        else {
            return Ok(());
        };
        stop_sandbox(command, name, cwd)?;
        console_event(
            "retained",
            &format!("Stopped and retained Docker Sandbox {name} for recovery"),
            "33",
        );
        Ok(())
    }

    fn stop(&self, handle: &ExecutionHandle, cwd: &Path) {
        let (Self::DockerSandbox { command, .. }, ExecutionHandle::DockerSandbox { name, .. }) =
            (self, handle)
        else {
            return;
        };
        let _ = stop_sandbox(command, name, cwd);
    }

    fn wrap(
        &self,
        handle: &ExecutionHandle,
        cwd: &Path,
        args: &[String],
        allowlist: &[String],
        extra_environment: &[(String, String)],
        interactive: bool,
    ) -> Result<PreparedCommand> {
        match (self, handle) {
            (Self::Local, ExecutionHandle::Local) => Ok(PreparedCommand {
                args: args.to_vec(),
                _env_file: None,
            }),
            (Self::DisposableVm { run_as }, ExecutionHandle::Local) => Ok(PreparedCommand {
                args: run_as_user(run_as, args, allowlist, extra_environment),
                _env_file: None,
            }),
            (Self::DockerSandbox { command, .. }, ExecutionHandle::DockerSandbox { name, .. }) => {
                let mut wrapped = vec![command.clone(), "exec".into()];
                if interactive {
                    wrapped.push("-i".into());
                }
                wrapped.extend(["-w".into(), cwd.display().to_string()]);
                wrapped.push(name.clone());
                let env_file = TemporaryEnvFile::create(cwd, allowlist, extra_environment)?;
                wrapped.extend(["sh".into(), "-c".into()]);
                if let Some(file) = &env_file {
                    wrapped.extend([
                        SANDBOX_RUN_WITH_ENV.into(),
                        "rustgrid-env".into(),
                        file.path.display().to_string(),
                    ]);
                } else {
                    wrapped.extend([SANDBOX_RUN.into(), "rustgrid-run".into()]);
                }
                wrapped.extend_from_slice(args);
                Ok(PreparedCommand {
                    args: wrapped,
                    _env_file: env_file,
                })
            }
            _ => bail!("executor handle does not match configured executor"),
        }
    }
}

/// For tests that drive a whole disposable-VM run on a machine without a
/// run user or passwordless sudo.
#[cfg(test)]
pub(crate) mod test_support {
    thread_local! {
        /// The run user is the account the test runs as: its commands get
        /// the run user's shell wrapper without the `sudo` in front of it.
        pub(crate) static RUN_USER_IS_THIS_ACCOUNT: std::cell::Cell<bool> =
            const { std::cell::Cell::new(false) };
    }
}

/// Runs `args` as `user` through sudo. sudo resets the environment, so only
/// the allowlisted and run-scoped variables the worker set are carried over.
/// `umask 002` keeps files the agent writes editable by the worker's group.
/// A `PATH` the worker sets for this command (the gate's tool directory
/// first) is applied inside the run user's shell: sudo's `secure_path`
/// replaces a preserved `PATH`, which would hide the gate's tools.
fn run_as_user(
    user: &str,
    args: &[String],
    allowlist: &[String],
    extra_environment: &[(String, String)],
) -> Vec<String> {
    let mut preserved = allowlist
        .iter()
        .filter(|name| std::env::var_os(name.as_str()).is_some())
        .cloned()
        .chain(extra_environment.iter().map(|(name, _)| name.clone()))
        .filter(|name| !is_run_user_identity(name))
        .collect::<Vec<_>>();
    preserved.sort();
    preserved.dedup();
    let mut wrapped = vec![
        SUDO.to_owned(),
        "-n".into(),
        "-H".into(),
        "-u".into(),
        user.to_owned(),
    ];
    if !preserved.is_empty() {
        wrapped.push(format!("--preserve-env={}", preserved.join(",")));
    }
    wrapped.push("--".into());
    #[cfg(test)]
    if test_support::RUN_USER_IS_THIS_ACCOUNT.with(std::cell::Cell::get) {
        // Everything after `sudo ... --` is kept as it is.
        wrapped.clear();
    }
    let path = extra_environment
        .iter()
        .find(|(name, _)| name == "PATH")
        .map(|(_, value)| value.clone());
    wrapped.extend([
        "/bin/sh".into(),
        "-c".into(),
        if path.is_some() {
            RUN_AS_USER_WITH_PATH.into()
        } else {
            RUN_AS_USER.into()
        },
        "rustgrid-run".into(),
    ]);
    wrapped.extend(path);
    wrapped.extend_from_slice(args);
    wrapped
}

/// In a Docker Sandbox, as on a disposable VM, the sandbox user's own Cargo
/// `bin` directory goes first on `PATH`: the worker installs Rust there, and
/// a template's `PATH` need not contain it. `sbx exec` runs commands with the
/// template's `PATH`, which the run's environment file never overrides. The
/// directory is moved to the front if the template already lists it later,
/// so a template's own `cargo` or `rustc` never shadows the installed
/// toolchain; empty entries, which would mean the current directory, are
/// dropped.
const SANDBOX_RUN: &str = "cargo=\"${CARGO_HOME:-$HOME/.cargo}/bin\"; rest=; set -f; IFS=:; for entry in ${PATH:-}; do [ -n \"$entry\" ] && [ \"$entry\" != \"$cargo\" ] || continue; rest=\"${rest:+$rest:}$entry\"; done; unset IFS; set +f; PATH=\"$cargo${rest:+:$rest}\"; export PATH; exec \"$@\"";
/// As `SANDBOX_RUN`, after exporting the run's environment file `$1`, so a
/// `CARGO_HOME` it sets is the one used.
const SANDBOX_RUN_WITH_ENV: &str = "set -a; . \"$1\"; set +a; shift; cargo=\"${CARGO_HOME:-$HOME/.cargo}/bin\"; rest=; set -f; IFS=:; for entry in ${PATH:-}; do [ -n \"$entry\" ] && [ \"$entry\" != \"$cargo\" ] || continue; rest=\"${rest:+$rest:}$entry\"; done; unset IFS; set +f; PATH=\"$cargo${rest:+:$rest}\"; export PATH; exec \"$@\"";

/// The run user's own Cargo `bin` directory goes first on `PATH`: the worker
/// installs Rust there, and sudo's `secure_path` does not contain it.
const RUN_AS_USER: &str = "umask 002; cargo=\"${CARGO_HOME:-$HOME/.cargo}/bin\"; PATH=\"$cargo${PATH:+:$PATH}\"; export PATH; exec \"$@\"";
/// As `RUN_AS_USER`, with `$1` as `PATH`. Its first entry, the gate's own tool
/// directory, stays ahead of the Cargo `bin` directory. Empty entries, which
/// would mean the current directory, are dropped, and the Cargo `bin`
/// directory appears once.
const RUN_AS_USER_WITH_PATH: &str = "umask 002; cargo=\"${CARGO_HOME:-$HOME/.cargo}/bin\"; path=; set -f; IFS=:; for entry in $1; do [ -n \"$entry\" ] && [ \"$entry\" != \"$cargo\" ] || continue; if [ -z \"$path\" ]; then path=\"$entry:$cargo\"; else path=\"$path:$entry\"; fi; done; unset IFS; set +f; PATH=\"${path:-$cargo}\"; export PATH; shift; exec \"$@\"";

/// Variables that describe the worker's own account. `sudo -H` gives the run
/// user its own; carrying the worker's across would point npm, git and the
/// coding agent at the worker's private home, which the run user cannot read.
fn is_run_user_identity(name: &str) -> bool {
    let normalized = name.trim().to_ascii_uppercase();
    matches!(
        normalized.as_str(),
        "HOME" | "USER" | "LOGNAME" | "SHELL" | "MAIL" | "TMPDIR"
    ) || normalized.starts_with("XDG_")
}

fn capture_sandbox_prepare_command(
    program: &str,
    args: &[String],
    cwd: &Path,
    running: &AtomicBool,
) -> Result<CommandOutput> {
    let command_line =
        shlex::try_join(std::iter::once(program).chain(args.iter().map(String::as_str)))
            .context("could not encode Docker Sandbox preparation command")?;
    command::capture_cancellable(
        &command_line,
        cwd,
        running,
        Duration::from_secs(SANDBOX_PREPARE_TIMEOUT_SECONDS),
        1024 * 1024,
    )
}

fn sandbox_exists(command: &str, name: &str, cwd: &Path) -> Result<bool> {
    let value = list_sandboxes(command, cwd, "inspect retained Docker Sandboxes")?;
    Ok(sandbox_names(&value)
        .iter()
        .any(|candidate| candidate == name))
}

/// Runs `sbx ls --json`, retrying briefly. After the worker has been idle for
/// hours the first CLI call can exit non-zero or print a notice around (or
/// instead of) the JSON document; a retry moments later succeeds. Persistent
/// failure is transient infrastructure, so RustGrid retries the run instead of
/// blocking the ticket on a human.
fn list_sandboxes(command: &str, cwd: &Path, purpose: &str) -> Result<serde_json::Value> {
    list_sandboxes_with(purpose, SANDBOX_LIST_RETRY_DELAY, || {
        command::capture_with_env(
            command,
            ["ls", "--json"],
            cwd,
            std::iter::empty::<(&str, &str)>(),
        )
    })
}

fn list_sandboxes_with(
    purpose: &str,
    retry_delay: Duration,
    mut run: impl FnMut() -> Result<CommandOutput>,
) -> Result<serde_json::Value> {
    let mut last_failure = String::new();
    for attempt in 1..=SANDBOX_LIST_ATTEMPTS {
        if attempt > 1 {
            thread::sleep(retry_delay);
        }
        let output = run()?;
        if !output.status.success() {
            last_failure = format!(
                "sbx ls --json exited with {} (stderr: {})",
                output.status,
                output_excerpt(&output.stderr)
            );
            continue;
        }
        match parse_sandbox_list(&output.stdout) {
            Some(value) => return Ok(value),
            None => {
                last_failure = format!(
                    "sbx ls --json returned invalid JSON (stdout: {}; stderr: {})",
                    output_excerpt(&output.stdout),
                    output_excerpt(&output.stderr)
                );
            }
        }
    }
    Err(RunFailure::InfrastructureTransient {
        detail: format!(
            "could not {purpose} after {SANDBOX_LIST_ATTEMPTS} attempts: {last_failure}"
        ),
    }
    .into())
}

/// Accepts the whole output as JSON, or else the first JSON object or array
/// that starts a line, so a CLI notice before or after the document is ignored.
fn parse_sandbox_list(stdout: &str) -> Option<serde_json::Value> {
    let is_document = |value: &serde_json::Value| value.is_object() || value.is_array();
    if let Ok(value) = serde_json::from_str::<serde_json::Value>(stdout) {
        return is_document(&value).then_some(value);
    }
    let mut line_start = 0;
    for line in stdout.split_inclusive('\n') {
        let indent = line.len() - line.trim_start().len();
        let start = line_start + indent;
        line_start += line.len();
        if !matches!(stdout.as_bytes().get(start), Some(b'{' | b'[')) {
            continue;
        }
        let mut values =
            serde_json::Deserializer::from_str(&stdout[start..]).into_iter::<serde_json::Value>();
        if let Some(Ok(value)) = values.next()
            && is_document(&value)
        {
            return Some(value);
        }
    }
    None
}

/// A short, redacted view of CLI output for diagnostics.
fn output_excerpt(output: &str) -> String {
    let trimmed = output.trim();
    if trimmed.is_empty() {
        return "<empty>".to_owned();
    }
    let mut excerpt: String = trimmed.chars().take(SANDBOX_LIST_EXCERPT_CHARS).collect();
    if trimmed.chars().count() > SANDBOX_LIST_EXCERPT_CHARS {
        excerpt.push('…');
    }
    crate::error::redact_diagnostic(excerpt)
}

fn verify_sandbox_agent_version(
    command: &str,
    name: &str,
    workspace: &Path,
    provider: AgentProvider,
    expected: &str,
    running: &AtomicBool,
) -> Result<()> {
    let agent_name = provider.display_name();
    let args = [
        "exec".to_owned(),
        name.to_owned(),
        provider.executable().to_owned(),
        "--version".to_owned(),
    ];
    let output = capture_sandbox_prepare_command(command, &args, workspace, running)?;
    if !output.status.success() {
        bail!(
            "could not verify {agent_name} in Docker Sandbox {name}: {}",
            output.stderr.trim()
        );
    }
    let actual = output.stdout.trim();
    let required = required_agent_version(provider, expected);
    if actual != required {
        let setting = match provider {
            AgentProvider::Codex => "codex_version",
            AgentProvider::Claude => "claude_version",
            AgentProvider::Gemini => "gemini_version",
        };
        bail!(
            "Docker Sandbox {name} has {actual}, required {required}; configure {setting} to match the pinned template or select a template digest that already contains {required}"
        );
    }
    console_event(
        "completed",
        &format!("Verified Docker Sandbox {agent_name} {expected}"),
        "32",
    );
    Ok(())
}

/// Starts a throwaway sandbox from `template` and checks that it reports
/// Claude Code `version`, so `setup` only writes pins a run can use. The
/// sandbox and its empty workspace are removed afterwards.
pub(crate) fn check_claude_template(
    command: &str,
    template: &str,
    version: &str,
    cpus: u16,
    memory: &str,
) -> Result<()> {
    let id = uuid::Uuid::new_v4().simple().to_string();
    // Not `rustgrid-`: a running worker reconciles those as orphans.
    let name = format!("rgsetup-claude-{}", &id[..16]);
    let workspace = std::env::temp_dir()
        .join("rustgrid-agent")
        .join(format!("setup-{name}"));
    fs::create_dir_all(&workspace)
        .with_context(|| format!("could not create {}", workspace.display()))?;
    let running = AtomicBool::new(true);
    let args = [
        "create".to_owned(),
        "--name".to_owned(),
        name.clone(),
        "--template".to_owned(),
        template.to_owned(),
        "--cpus".to_owned(),
        cpus.to_string(),
        "--memory".to_owned(),
        memory.to_owned(),
        AgentProvider::Claude.sandbox_agent().to_owned(),
        workspace.display().to_string(),
    ];
    let created = capture_sandbox_prepare_command(command, &args, &workspace, &running);
    let result = match created {
        Ok(output) if output.status.success() => verify_sandbox_agent_version(
            command,
            &name,
            &workspace,
            AgentProvider::Claude,
            version,
            &running,
        ),
        Ok(output) => Err(anyhow::anyhow!(
            "could not start a Docker Sandbox from {template}: {}",
            output.stderr.trim()
        )),
        Err(error) => Err(error),
    };
    let remove = ["rm".to_owned(), "--force".to_owned(), name];
    let _ = capture_sandbox_prepare_command(command, &remove, &workspace, &running);
    let _ = fs::remove_dir_all(&workspace);
    result
}

/// Allows `hosts` and the browser installation hosts for one sandbox.
fn allow_sandbox_hosts(
    command: &str,
    name: &str,
    hosts: &[String],
    workspace: &Path,
    running: &AtomicBool,
) -> Result<()> {
    let mut hosts = hosts.to_vec();
    for host in BROWSER_INSTALL_HOSTS {
        if !hosts.iter().any(|existing| existing == host) {
            hosts.push((*host).to_owned());
        }
    }
    add_sandbox_allow_rule(command, name, &hosts, workspace, running)
}

/// Adds sandbox-scoped allow rules. Re-adding an existing rule is a no-op.
fn add_sandbox_allow_rule(
    command: &str,
    name: &str,
    hosts: &[String],
    workspace: &Path,
    running: &AtomicBool,
) -> Result<()> {
    let args = [
        "policy".to_owned(),
        "allow".to_owned(),
        "network".to_owned(),
        "--sandbox".to_owned(),
        name.to_owned(),
        hosts.join(","),
    ];
    let output = capture_sandbox_prepare_command(command, &args, workspace, running)?;
    if !output.status.success() {
        bail!(
            "could not allow {} for Docker Sandbox {name}: {}",
            hosts.join(", "),
            output.stderr.trim()
        );
    }
    console_event(
        "completed",
        &format!("Allowed {} for Docker Sandbox {name}", hosts.join(", ")),
        "32",
    );
    Ok(())
}

/// The exact `--version` output each pinned agent CLI prints.
fn required_agent_version(provider: AgentProvider, version: &str) -> String {
    match provider {
        AgentProvider::Codex => format!("codex-cli {version}"),
        AgentProvider::Claude => format!("{version} (Claude Code)"),
        AgentProvider::Gemini => version.to_owned(),
    }
}

fn stop_sandbox(command: &str, name: &str, cwd: &Path) -> Result<()> {
    let output = command::capture_with_env(
        command,
        ["stop", name],
        cwd,
        std::iter::empty::<(&str, &str)>(),
    )?;
    if !output.status.success() {
        bail!(
            "could not stop Docker Sandbox {name}: {}",
            output.stderr.trim()
        );
    }
    Ok(())
}

fn sandbox_network_probe_args(name: &str, workspace: &Path) -> Vec<String> {
    vec![
        "exec".into(),
        "-w".into(),
        workspace.display().to_string(),
        name.into(),
        "npm".into(),
        "ping".into(),
        format!("--registry={NPM_REGISTRY}"),
        "--fetch-retries=0".into(),
        "--fetch-timeout=10000".into(),
    ]
}

fn probe_sandbox_network(command: &str, name: &str, workspace: &Path) -> Result<()> {
    let args = sandbox_network_probe_args(name, workspace);
    let output = command::capture_with_env(
        command,
        &args,
        workspace,
        std::iter::empty::<(&str, &str)>(),
    )?;
    if !output.status.success() {
        let detail = if output.stderr.trim().is_empty() {
            output.stdout.trim()
        } else {
            output.stderr.trim()
        };
        bail!("npm registry network probe failed in Docker Sandbox {name}: {detail}");
    }
    Ok(())
}

struct PreparedCommand {
    args: Vec<String>,
    // Kept alive until the sbx client has finished reading it.
    _env_file: Option<TemporaryEnvFile>,
}

struct TemporaryEnvFile {
    path: PathBuf,
}

impl TemporaryEnvFile {
    fn create(
        cwd: &Path,
        allowlist: &[String],
        extra_environment: &[(String, String)],
    ) -> Result<Option<Self>> {
        let values = allowlist
            .iter()
            .filter(|key| !is_sandbox_environment_control(key))
            .filter_map(|key| std::env::var(key).ok().map(|value| (key.clone(), value)))
            .chain(
                extra_environment
                    .iter()
                    .filter(|(key, _)| !is_sandbox_environment_control(key))
                    .cloned(),
            )
            .collect::<Vec<_>>();
        if values.is_empty() {
            return Ok(None);
        }
        let git_directory = cwd.join(".git");
        if !git_directory.is_dir() {
            bail!(
                "run workspace has no Git metadata directory for protected sandbox environment transport"
            );
        }
        let path = git_directory.join(format!("rustgrid-sandbox-env-{}", uuid::Uuid::new_v4()));
        let mut options = OpenOptions::new();
        options.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options
            .open(&path)
            .with_context(|| format!("could not create {}", path.display()))?;
        for (key, value) in values {
            if value.contains('\n') || value.contains('\r') {
                bail!("environment variable {key} contains a newline");
            }
            if !key.chars().enumerate().all(|(index, character)| {
                character == '_'
                    || character.is_ascii_alphanumeric()
                        && (index > 0 || !character.is_ascii_digit())
            }) {
                bail!("environment variable name {key} is not shell-safe");
            }
            writeln!(file, "{key}={}", shell_single_quote(&value))?;
        }
        file.sync_all()?;
        Ok(Some(Self { path }))
    }
}

fn is_sandbox_environment_control(name: &str) -> bool {
    let normalized = name.trim().to_ascii_uppercase();
    matches!(
        normalized.as_str(),
        "PATH"
            | "HOME"
            | "SHELL"
            | "ENV"
            | "BASH_ENV"
            | "ZDOTDIR"
            | "CDPATH"
            | "IFS"
            | "TMPDIR"
            | "PYTHONPATH"
            | "NODE_OPTIONS"
            | "RUBYOPT"
            | "PERL5OPT"
            | "RUSTC_WRAPPER"
            | "RUSTDOC_WRAPPER"
            | "CARGO_HOME"
            | "RUSTUP_HOME"
    ) || normalized.starts_with("LD_")
        || normalized.starts_with("DYLD_")
        || normalized.starts_with("GIT_CONFIG")
}

fn shell_single_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\"'\"'"))
}

impl Drop for TemporaryEnvFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

struct WorkspaceMonitor {
    stop: Arc<AtomicBool>,
    exceeded: Arc<AtomicBool>,
    thread: Option<thread::JoinHandle<()>>,
}

impl WorkspaceMonitor {
    fn start(executor: Executor, handle: ExecutionHandle, cwd: &Path, max_bytes: u64) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let exceeded = Arc::new(AtomicBool::new(false));
        if !matches!(executor, Executor::DockerSandbox { .. }) {
            return Self {
                stop,
                exceeded,
                thread: None,
            };
        }
        let thread_stop = Arc::clone(&stop);
        let thread_exceeded = Arc::clone(&exceeded);
        let path = cwd.to_path_buf();
        let thread = thread::spawn(move || {
            while !thread_stop.load(Ordering::SeqCst) {
                if crate::workspace::directory_size(&path).is_ok_and(|size| size > max_bytes) {
                    thread_exceeded.store(true, Ordering::SeqCst);
                    console_event(
                        "quota",
                        &format!(
                            "sandbox workspace exceeded {max_bytes} bytes; stopping execution"
                        ),
                        "31",
                    );
                    executor.stop(&handle, &path);
                    break;
                }
                thread::sleep(Duration::from_millis(500));
            }
        });
        Self {
            stop,
            exceeded,
            thread: Some(thread),
        }
    }

    fn finish(mut self) -> bool {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        self.exceeded.load(Ordering::SeqCst)
    }
}

impl Drop for WorkspaceMonitor {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn sandbox_name(run_id: &str) -> String {
    let digest = hex::encode(Sha256::digest(run_id.as_bytes()));
    format!("rustgrid-{}", &digest[..32])
}

fn validate_managed_sandbox_name(name: &str) -> Result<&str> {
    let digest = name
        .strip_prefix("rustgrid-")
        .filter(|digest| digest.len() == 32 && digest.chars().all(|c| c.is_ascii_hexdigit()))
        .context("recovery journal contains an invalid managed sandbox name")?;
    let _ = digest;
    Ok(name)
}

fn sandbox_names(value: &serde_json::Value) -> Vec<String> {
    fn collect(value: &serde_json::Value, names: &mut Vec<String>) {
        match value {
            serde_json::Value::Array(entries) => {
                entries.iter().for_each(|entry| collect(entry, names))
            }
            serde_json::Value::Object(object) => {
                if let Some(name) = object
                    .get("name")
                    .or_else(|| object.get("Name"))
                    .and_then(serde_json::Value::as_str)
                {
                    names.push(name.to_owned());
                }
                object.values().for_each(|entry| collect(entry, names));
            }
            _ => {}
        }
    }
    let mut names = Vec::new();
    collect(value, &mut names);
    names.sort();
    names.dedup();
    names
}

fn orphan_sandbox_names(value: &serde_json::Value, active: &HashSet<String>) -> Vec<String> {
    sandbox_names(value)
        .into_iter()
        .filter(|name| name.starts_with("rustgrid-") && !active.contains(name))
        .collect()
}

fn parse_sbx_version(output: &str) -> Option<(u64, u64, u64)> {
    output.split_whitespace().find_map(|word| {
        let candidate = word
            .trim_start_matches('v')
            .trim_matches(|c: char| !c.is_ascii_digit() && c != '.');
        let mut parts = candidate.split('.');
        Some((
            parts.next()?.parse().ok()?,
            parts.next()?.parse().ok()?,
            parts.next()?.parse().ok()?,
        ))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::process::ExitStatusExt;
    use std::process::ExitStatus;

    fn sbx_output(code: i32, stdout: &str, stderr: &str) -> CommandOutput {
        CommandOutput {
            status: ExitStatus::from_raw(code << 8),
            stdout: stdout.into(),
            stderr: stderr.into(),
        }
    }

    const SANDBOX_LIST: &str = "{\n  \"sandboxes\": [\n    {\n      \"name\": \"rustgrid-af8bb5ef604d9c8615c86922f2a045a2\",\n      \"status\": \"stopped\"\n    }\n  ]\n}\n";

    #[test]
    fn parses_sandbox_lists_wrapped_in_cli_notices() {
        let expected = serde_json::from_str::<serde_json::Value>(SANDBOX_LIST).unwrap();
        assert_eq!(parse_sandbox_list(SANDBOX_LIST), Some(expected.clone()));
        let noisy = format!(
            "A new version of sbx is available [v0.38.0]\n{SANDBOX_LIST}Run `sbx login` to refresh\n"
        );
        assert_eq!(parse_sandbox_list(&noisy), Some(expected));
        assert_eq!(parse_sandbox_list(""), None);
        assert_eq!(parse_sandbox_list("daemon is starting\n"), None);
        assert_eq!(parse_sandbox_list("\"just a string\""), None);
        assert_eq!(
            parse_sandbox_list("{\"sandboxes\": [ truncated"),
            None,
            "a truncated document must not be mistaken for an empty list"
        );
    }

    #[test]
    fn retries_sandbox_listing_after_an_idle_daemon_hiccup() {
        let mut responses = vec![
            sbx_output(0, SANDBOX_LIST, ""),
            sbx_output(0, "", ""),
            sbx_output(1, "", "daemon not ready"),
        ];
        let value =
            list_sandboxes_with("list", Duration::ZERO, || Ok(responses.pop().unwrap())).unwrap();
        assert!(responses.is_empty());
        assert_eq!(
            sandbox_names(&value),
            ["rustgrid-af8bb5ef604d9c8615c86922f2a045a2"]
        );
    }

    #[test]
    fn persistent_invalid_sandbox_listing_is_transient_and_diagnosable() {
        let mut calls = 0;
        let error =
            list_sandboxes_with("inspect retained Docker Sandboxes", Duration::ZERO, || {
                calls += 1;
                Ok(sbx_output(0, "garbage token=abc123", "warning"))
            })
            .unwrap_err();
        assert_eq!(calls, SANDBOX_LIST_ATTEMPTS);
        assert_eq!(
            crate::run_error::classify(&error),
            crate::run_error::RunErrorKind::Transient
        );
        let message = error.to_string();
        assert!(message.contains("inspect retained Docker Sandboxes after 3 attempts"));
        assert!(
            message.contains("stdout: garbage token=<redacted>"),
            "{message}"
        );
        assert!(message.contains("stderr: warning"), "{message}");
        assert!(!message.contains("abc123"));
    }

    #[test]
    fn host_executors_reach_worker_services_on_loopback() {
        let running = AtomicBool::new(true);
        let cwd = Path::new(".");
        for executor in [
            Executor::Local,
            Executor::DisposableVm {
                run_as: "rustgrid-run".into(),
            },
        ] {
            assert_eq!(
                executor
                    .worker_service_address(&ExecutionHandle::Local, cwd, &running, 4318)
                    .unwrap(),
                "127.0.0.1:4318"
            );
        }
    }

    fn codex_policy(
        program: &str,
        codex_version: Option<&str>,
    ) -> crate::manifest::ExecutionPolicy {
        let mut agent = serde_json::json!({
            "provider": "codex",
            "command": [program, "exec", "--json"],
            "environment_allowlist": ["PATH"]
        });
        if let Some(version) = codex_version {
            agent["codex_version"] = version.into();
        }
        serde_json::from_value(serde_json::json!({
            "policy_version": 2,
            "agent": agent,
            "quality_gates": [],
            "timeout_seconds": 3600,
            "sandbox": {"mode":"workspace_write","network_access":true,"writable_roots":["."],"approval_policy":"never"}
        }))
        .unwrap()
    }

    fn sandbox_executor(codex_version: &str) -> Executor {
        Executor::DockerSandbox {
            command: "sbx".into(),
            template: "default".into(),
            codex_version: codex_version.into(),
            claude_template: None,
            claude_version: None,
            gemini_template: None,
            gemini_version: None,
            cpus: 4,
            memory: "8g".into(),
        }
    }

    /// A script named `codex` that reports `line`, in its own directory.
    #[cfg(unix)]
    fn fake_codex(dir: &Path, line: &str) -> String {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::create_dir_all(dir).unwrap();
        let path = dir.join("codex");
        std::fs::write(&path, format!("#!/bin/sh\necho '{line}'\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path.display().to_string()
    }

    /// AGENT-108: a run pinned to a Codex CLI runs exactly that one on the
    /// host, or is refused before the agent starts; a run from a RustGrid
    /// release without pins runs its command as before.
    #[cfg(unix)]
    #[test]
    fn a_pinned_codex_runs_only_if_this_host_has_it() {
        let dir = tempfile::tempdir().unwrap();
        let openai = fake_codex(&dir.path().join("openai"), "codex-cli 0.180.0");
        for executor in [
            Executor::Local,
            Executor::DisposableVm {
                run_as: "rustgrid-run".into(),
            },
        ] {
            assert_eq!(
                executor
                    .pinned_codex_program(&codex_policy(&openai, Some("0.180.0")))
                    .unwrap(),
                Some(openai.clone())
            );
            let refused = executor
                .pinned_codex_program(&codex_policy(&openai, Some("0.144.4")))
                .unwrap_err();
            let failure = refused
                .downcast_ref::<RunFailure>()
                .expect("a typed refusal");
            assert!(
                matches!(failure, RunFailure::HumanIntervention { action }
                    if action.contains("pins Codex CLI 0.144.4")
                        && action.contains("reports \"codex-cli 0.180.0\"")),
                "{failure}"
            );
            let missing = dir.path().join("missing/codex").display().to_string();
            let refused = executor
                .pinned_codex_program(&codex_policy(&missing, Some("0.180.0")))
                .unwrap_err();
            assert!(refused.to_string().contains("not found"), "{refused:#}");
            // No pin: the command runs as signed, whatever is installed.
            assert_eq!(
                executor
                    .pinned_codex_program(&codex_policy(&missing, None))
                    .unwrap(),
                None
            );
        }
    }

    /// A Docker Sandbox runs its template's Codex, which preparation
    /// verifies against `codex_version`; a run pinned to another is
    /// refused, and the defaults are not changed for it.
    #[test]
    fn a_docker_sandbox_takes_only_a_run_pinned_to_its_template_codex() {
        let executor = sandbox_executor("0.144.4");
        assert_eq!(
            executor
                .pinned_codex_program(&codex_policy("codex", Some("0.144.4")))
                .unwrap(),
            None
        );
        assert_eq!(
            executor
                .pinned_codex_program(&codex_policy("codex", None))
                .unwrap(),
            None
        );
        let refused = executor
            .pinned_codex_program(&codex_policy("codex", Some("0.180.0")))
            .unwrap_err();
        assert!(
            matches!(refused.downcast_ref::<RunFailure>(),
                Some(RunFailure::HumanIntervention { action })
                    if action.contains("0.180.0") && action.contains("executor.codex_version")),
            "{refused:#}"
        );
    }

    #[test]
    fn sandbox_names_are_stable_and_safe() {
        assert_eq!(sandbox_name("run/123?").len(), 41);
        assert_eq!(sandbox_name("run/123?"), sandbox_name("run/123?"));
        assert_ne!(sandbox_name("run/123?"), sandbox_name("run-123"));
    }

    #[test]
    fn identifies_only_docker_sandbox_as_external_isolation() {
        assert!(!Executor::Local.externally_isolated());
        assert!(
            Executor::DockerSandbox {
                command: "sbx".into(),
                template: "default".into(),
                codex_version: "0.144.4".into(),
                claude_template: None,
                claude_version: None,
                gemini_template: None,
                gemini_version: None,
                cpus: 1,
                memory: "1g".into(),
            }
            .externally_isolated()
        );
    }

    #[test]
    fn verifies_each_agent_cli_by_its_exact_version_banner() {
        assert_eq!(
            required_agent_version(AgentProvider::Codex, "0.144.4"),
            "codex-cli 0.144.4"
        );
        assert_eq!(
            required_agent_version(AgentProvider::Claude, "2.1.246"),
            "2.1.246 (Claude Code)"
        );
        assert_eq!(
            required_agent_version(AgentProvider::Gemini, "0.73.0"),
            "0.73.0"
        );
    }

    #[test]
    fn refuses_gemini_runs_on_workers_without_a_gemini_sandbox() {
        let executor = Executor::DockerSandbox {
            command: "sbx-not-installed".into(),
            template: "unused".into(),
            codex_version: "0.144.4".into(),
            claude_template: Some("pinned-claude-template".into()),
            claude_version: Some("2.1.306".into()),
            gemini_template: None,
            gemini_version: None,
            cpus: 1,
            memory: "1g".into(),
        };
        let directory = tempfile::tempdir().unwrap();
        let error = executor
            .prepare(
                AgentProvider::Gemini,
                &[],
                "run-1",
                directory.path(),
                false,
                None,
                &AtomicBool::new(true),
            )
            .unwrap_err();
        let failure = error.downcast_ref::<RunFailure>().unwrap();
        assert!(
            matches!(failure, RunFailure::HumanIntervention { action } if action.contains("executor.gemini_template") && action.contains("executor.gemini_version"))
        );
    }

    #[test]
    fn refuses_claude_runs_on_workers_without_a_claude_sandbox() {
        let executor = Executor::DockerSandbox {
            command: "sbx-not-installed".into(),
            template: "unused".into(),
            codex_version: "0.144.4".into(),
            claude_template: None,
            claude_version: None,
            gemini_template: None,
            gemini_version: None,
            cpus: 1,
            memory: "1g".into(),
        };
        let directory = tempfile::tempdir().unwrap();
        let error = executor
            .prepare(
                AgentProvider::Claude,
                &[],
                "run-1",
                directory.path(),
                false,
                None,
                &AtomicBool::new(true),
            )
            .unwrap_err();
        let failure = error.downcast_ref::<RunFailure>().unwrap();
        assert!(
            matches!(failure, RunFailure::HumanIntervention { action } if action.contains("executor.claude_template") && action.contains("rustgrid-agent setup --claude"))
        );
    }

    #[test]
    fn validates_recovery_sandbox_names_before_reuse() {
        assert!(validate_managed_sandbox_name("rustgrid-0123456789abcdef0123456789abcdef").is_ok());
        assert!(validate_managed_sandbox_name("developer-box").is_err());
        assert!(validate_managed_sandbox_name("rustgrid-../../escape").is_err());
    }

    #[test]
    fn parses_supported_sbx_list_shapes() {
        assert_eq!(
            sandbox_names(&serde_json::json!([{"name":"rustgrid-a"}])),
            ["rustgrid-a"]
        );
        assert_eq!(
            sandbox_names(&serde_json::json!({"sandboxes":[{"Name":"rustgrid-b"}]})),
            ["rustgrid-b"]
        );
    }

    #[test]
    fn selects_only_unassigned_managed_sandboxes() {
        let active = HashSet::from(["rustgrid-active".to_owned()]);
        let listed = serde_json::json!({"items": [
            {"name":"rustgrid-active"}, {"name":"rustgrid-orphan"}, {"name":"developer-box"}
        ]});
        assert_eq!(orphan_sandbox_names(&listed, &active), ["rustgrid-orphan"]);
    }

    #[test]
    fn builds_non_shell_sbx_exec_invocation() {
        let executor = Executor::DockerSandbox {
            command: "sbx".into(),
            template: "unused".into(),
            codex_version: "0.144.4".into(),
            claude_template: None,
            claude_version: None,
            gemini_template: None,
            gemini_version: None,
            cpus: 1,
            memory: "1g".into(),
        };
        let directory = tempfile::tempdir().unwrap();
        let workspace = directory.path().join("repo");
        fs::create_dir(&workspace).unwrap();
        fs::create_dir(workspace.join(".git")).unwrap();
        let command = executor
            .wrap(
                &ExecutionHandle::retained_sandbox("rustgrid-test"),
                &workspace,
                &["cargo".into(), "test".into()],
                &[],
                &[],
                false,
            )
            .unwrap();
        assert_eq!(
            command.args[0..4],
            ["sbx", "exec", "-w", workspace.to_str().unwrap()]
        );
        assert_eq!(
            command.args[4..],
            [
                "rustgrid-test",
                "sh",
                "-c",
                SANDBOX_RUN,
                "rustgrid-run",
                "cargo",
                "test"
            ]
        );

        let interactive = executor
            .wrap(
                &ExecutionHandle::retained_sandbox("rustgrid-test"),
                &workspace,
                &["codex".into()],
                &[],
                &[],
                true,
            )
            .unwrap();
        assert_eq!(
            interactive.args[0..5],
            ["sbx", "exec", "-i", "-w", workspace.to_str().unwrap()]
        );
    }

    #[cfg(unix)]
    fn write_sandbox_fixture(workspace: &Path, script: &str) {
        // Read fixtures through the installed shell instead of executing freshly
        // written files, which Linux can refuse with ETXTBSY in concurrent tests.
        for subcommand in ["rm", "create", "ls", "policy", "exec"] {
            fs::write(workspace.join(subcommand), script).unwrap();
        }
    }

    #[cfg(unix)]
    #[test]
    fn new_and_retained_sandboxes_allow_browser_installation_for_every_provider() {
        for provider in [
            AgentProvider::Codex,
            AgentProvider::Claude,
            AgentProvider::Gemini,
        ] {
            for retained in [false, true] {
                let directory = tempfile::tempdir().unwrap();
                let workspace = directory.path();
                let name = sandbox_name("browser-install-test");
                let agent_version = required_agent_version(provider, "1.2.3");
                let listed = if retained {
                    serde_json::json!({"sandboxes": [{"name": name}]}).to_string()
                } else {
                    "{\"sandboxes\":[]}".into()
                };
                let script = format!(
                    r#"#!/bin/sh
printf '%s\n' "$0 $*" >> calls
case "$0" in
    create)
        # sbx 0.55 dropped `--quiet`; refuse it as it does.
        case " $* " in
            *" --quiet "*) echo "error: unknown flag: --quiet" >&2; exit 1 ;;
        esac ;;
    ls) printf '%s\n' '{listed}' ;;
    exec) printf '%s\n' '{agent_version}' ;;
esac
"#
                );
                write_sandbox_fixture(workspace, &script);
                let executor = Executor::DockerSandbox {
                    command: "/bin/sh".into(),
                    template: "pinned-template".into(),
                    codex_version: "1.2.3".into(),
                    claude_template: Some("pinned-claude-template".into()),
                    claude_version: Some("1.2.3".into()),
                    gemini_template: Some("pinned-gemini-template".into()),
                    gemini_version: Some("1.2.3".into()),
                    cpus: 1,
                    memory: "1g".into(),
                };
                let extra_hosts = match provider {
                    AgentProvider::Codex => vec![],
                    AgentProvider::Claude | AgentProvider::Gemini => {
                        vec!["gateway.example.com:443".into()]
                    }
                };
                let handle = executor
                    .prepare(
                        provider,
                        &extra_hosts,
                        "browser-install-test",
                        workspace,
                        false, // Also works without a JS manifest or npm quality gate.
                        retained.then_some(name.as_str()),
                        &AtomicBool::new(true),
                    )
                    .unwrap();
                assert_eq!(handle.id(), Some(name.as_str()));
                let calls = fs::read_to_string(workspace.join("calls")).unwrap();
                let lines = calls.lines().collect::<Vec<_>>();
                let policy_index = lines
                    .iter()
                    .position(|line| line.starts_with("policy allow network "))
                    .unwrap();
                let policy = lines[policy_index];
                assert!(policy.starts_with(&format!("policy allow network --sandbox {name} ")));
                if provider != AgentProvider::Codex {
                    assert!(policy.contains("gateway.example.com:443,"));
                }
                let hosts = policy
                    .split_whitespace()
                    .last()
                    .unwrap()
                    .split(',')
                    .collect::<Vec<_>>();
                for host in BROWSER_INSTALL_HOSTS {
                    assert!(hosts.contains(host), "missing browser install host {host}");
                }
                assert!(hosts.contains(&"nodejs.org:443"));
                assert!(!hosts.contains(&"*"));
                assert!(
                    policy_index
                        < lines
                            .iter()
                            .position(|line| line.starts_with("exec "))
                            .unwrap()
                );
                assert_eq!(calls.contains("create --name "), !retained);
                assert!(!calls.contains("--quiet"));
                if retained {
                    assert!(!calls.contains("rm --force"));
                }
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn extra_hosts_are_allowed_exactly_and_only_for_the_runs_sandbox() {
        let directory = tempfile::tempdir().unwrap();
        let workspace = directory.path();
        write_sandbox_fixture(workspace, "printf '%s\\n' \"$0 $*\" >> calls\n");
        let executor = Executor::DockerSandbox {
            command: "/bin/sh".into(),
            template: "pinned-template".into(),
            codex_version: "1.2.3".into(),
            claude_template: None,
            claude_version: None,
            gemini_template: None,
            gemini_version: None,
            cpus: 1,
            memory: "1g".into(),
        };
        let handle = ExecutionHandle::retained_sandbox("rustgrid-one");
        let running = AtomicBool::new(true);
        let hosts = crate::rust_toolchain::DOWNLOAD_HOSTS;
        executor
            .allow_hosts(&handle, hosts, workspace, &running)
            .unwrap();
        assert_eq!(
            fs::read_to_string(workspace.join("calls")).unwrap(),
            "policy allow network --sandbox rustgrid-one static.rust-lang.org:443,index.crates.io:443,static.crates.io:443\n"
        );
        assert!(
            !BROWSER_INSTALL_HOSTS
                .iter()
                .any(|host| hosts.contains(host))
        );
    }

    #[cfg(unix)]
    #[test]
    fn browser_policy_failure_preserves_retained_sandbox_and_prevents_execution() {
        let directory = tempfile::tempdir().unwrap();
        let workspace = directory.path();
        let name = sandbox_name("browser-install-test");
        let script = format!(
            r#"#!/bin/sh
printf '%s\n' "$0 $*" >> calls
case "$0" in
    ls) printf '%s\n' '{{"sandboxes":[{{"name":"{name}"}}]}}' ;;
    policy) echo 'policy unavailable' >&2; exit 1 ;;
    *) exit 99 ;;
esac
"#
        );
        write_sandbox_fixture(workspace, &script);
        let executor = Executor::DockerSandbox {
            command: "/bin/sh".into(),
            template: "pinned-template".into(),
            codex_version: "1.2.3".into(),
            claude_template: None,
            claude_version: None,
            gemini_template: None,
            gemini_version: None,
            cpus: 1,
            memory: "1g".into(),
        };
        let error = executor
            .prepare(
                AgentProvider::Codex,
                &[],
                "browser-install-test",
                workspace,
                false,
                Some(&name),
                &AtomicBool::new(true),
            )
            .unwrap_err();
        assert!(matches!(
            error.downcast_ref::<RunFailure>(),
            Some(RunFailure::InfrastructureTransient { detail })
                if detail.contains("sandbox preserved") && detail.contains("policy unavailable")
        ));
        let calls = fs::read_to_string(workspace.join("calls")).unwrap();
        assert!(!calls.contains("exec "));
        assert!(!calls.contains("rm --force"));
    }

    #[test]
    fn npm_network_probe_uses_bounded_retries_and_the_public_registry() {
        let workspace = Path::new("/tmp/repo");
        assert_eq!(
            sandbox_network_probe_args("rustgrid-test", workspace),
            [
                "exec",
                "-w",
                "/tmp/repo",
                "rustgrid-test",
                "npm",
                "ping",
                "--registry=https://registry.npmjs.org",
                "--fetch-retries=0",
                "--fetch-timeout=10000",
            ]
        );
        assert_eq!(SANDBOX_NETWORK_ATTEMPTS, 3);
    }

    #[test]
    fn disposable_vm_runs_commands_as_the_run_user_with_only_named_variables() {
        let executor = Executor::DisposableVm {
            run_as: "rustgrid-run".into(),
        };
        assert!(executor.externally_isolated());
        let workspace = std::env::temp_dir();
        let prepared = executor
            .wrap(
                &ExecutionHandle::Local,
                &workspace,
                &["claude".into(), "--print".into()],
                &["RUSTGRID_TEST_UNSET_VARIABLE".into()],
                &[("ANTHROPIC_AUTH_TOKEN".into(), "rgmg_secret".into())],
                true,
            )
            .unwrap();
        assert_eq!(
            prepared.args,
            [
                "/usr/bin/sudo",
                "-n",
                "-H",
                "-u",
                "rustgrid-run",
                "--preserve-env=ANTHROPIC_AUTH_TOKEN",
                "--",
                "/bin/sh",
                "-c",
                RUN_AS_USER,
                "rustgrid-run",
                "claude",
                "--print",
            ]
        );
        assert!(!prepared.args.iter().any(|arg| arg.contains("rgmg_secret")));
    }

    #[test]
    fn disposable_vm_gives_the_run_user_its_own_home() {
        assert!(std::env::var_os("HOME").is_some());
        let args = run_as_user(
            "rustgrid-run",
            &["npm".into(), "ci".into()],
            &["PATH".into(), "HOME".into()],
            &[(
                "XDG_CACHE_HOME".into(),
                "/var/lib/rustgrid-agent/.cache".into(),
            )],
        );
        assert!(args.contains(&"--preserve-env=PATH".to_owned()), "{args:?}");
        // The shell script itself reads the run user's own HOME.
        assert!(
            !args
                .iter()
                .any(|arg| arg != RUN_AS_USER && arg.contains("HOME")),
            "{args:?}"
        );
    }

    #[test]
    fn disposable_vm_applies_the_worker_path_inside_the_run_user_shell() {
        let args = run_as_user(
            "rustgrid-run",
            &["printenv".into(), "PATH".into()],
            &[],
            &[("PATH".into(), "/run/gate-tools/bin:/usr/bin:/bin".into())],
        );
        let script = args.iter().position(|arg| arg == "-c").unwrap() + 1;
        assert_eq!(args[script], RUN_AS_USER_WITH_PATH);
        assert_eq!(
            &args[script + 1..],
            [
                "rustgrid-run",
                "/run/gate-tools/bin:/usr/bin:/bin",
                "printenv",
                "PATH"
            ]
        );
        // What sudo runs after `secure_path` reset PATH: the shell restores
        // the worker's.
        let output = std::process::Command::new("/bin/sh")
            .args(&args[script - 1..])
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", "/home/run")
            .env_remove("CARGO_HOME")
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        assert_eq!(
            String::from_utf8(output.stdout).unwrap().trim(),
            "/run/gate-tools/bin:/home/run/.cargo/bin:/usr/bin:/bin"
        );
    }

    #[test]
    fn disposable_vm_never_puts_an_empty_entry_on_path() {
        let path_for = |path: &str| {
            let args = run_as_user(
                "rustgrid-run",
                &[
                    "/bin/sh".into(),
                    "-c".into(),
                    "printf '%s' \"$PATH\"".into(),
                ],
                &[],
                &[("PATH".into(), path.into())],
            );
            let script = args.iter().position(|arg| arg == "-c").unwrap();
            let output = std::process::Command::new("/bin/sh")
                .args(&args[script..])
                .env("PATH", "/usr/bin:/bin")
                .env("HOME", "/home/run")
                .env_remove("CARGO_HOME")
                .output()
                .unwrap();
            assert!(output.status.success(), "{path:?}: {output:?}");
            String::from_utf8(output.stdout).unwrap()
        };
        let cargo = "/home/run/.cargo/bin";
        for (given, expected) in [
            ("", cargo.to_owned()),
            (":", cargo.to_owned()),
            ("/tools", format!("/tools:{cargo}")),
            ("/tools:", format!("/tools:{cargo}")),
            (":/tools", format!("/tools:{cargo}")),
            ("/tools::/usr/bin:", format!("/tools:{cargo}:/usr/bin")),
            (cargo, cargo.to_owned()),
            (
                &format!("/tools:{cargo}:/usr/bin"),
                format!("/tools:{cargo}:/usr/bin"),
            ),
            ("/a*:/usr/bin", format!("/a*:{cargo}:/usr/bin")),
        ] {
            let path = path_for(given);
            assert_eq!(path, expected, "{given:?}");
            assert!(path.split(':').all(|entry| !entry.is_empty()), "{path}");
        }
    }

    #[test]
    fn disposable_vm_puts_the_run_users_cargo_on_path() {
        let args = run_as_user(
            "rustgrid-run",
            &["printenv".into(), "PATH".into()],
            &[],
            &[],
        );
        let script = args.iter().position(|arg| arg == "-c").unwrap();
        let output = std::process::Command::new("/bin/sh")
            .args(&args[script..])
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", "/home/run")
            .env_remove("CARGO_HOME")
            .output()
            .unwrap();
        assert_eq!(
            String::from_utf8(output.stdout).unwrap().trim(),
            "/home/run/.cargo/bin:/usr/bin:/bin"
        );
    }

    #[test]
    fn sandbox_commands_put_the_sandbox_users_cargo_on_path() {
        // AGENT-106: Docker's Claude template has no Cargo `bin` on `PATH`,
        // so the toolchain the worker installed was not found.
        let run = |script: &str, extra: &[&str], path: &str, cargo_home: Option<&str>| {
            let mut command = std::process::Command::new("/bin/sh");
            command
                .args(["-c", script])
                .args(extra)
                .args(["/bin/sh", "-c", "printf '%s' \"$PATH\""])
                .env("PATH", path)
                .env("HOME", "/home/agent")
                .env_remove("CARGO_HOME");
            if let Some(cargo_home) = cargo_home {
                command.env("CARGO_HOME", cargo_home);
            }
            String::from_utf8(command.output().unwrap().stdout)
                .unwrap()
                .trim()
                .to_owned()
        };
        assert_eq!(
            run(
                SANDBOX_RUN,
                &["rustgrid-run"],
                "/usr/local/bin:/usr/bin:/bin",
                None
            ),
            "/home/agent/.cargo/bin:/usr/local/bin:/usr/bin:/bin"
        );
        // Moved ahead of a template's own Rust, listed once, and never with
        // an empty entry (the current directory).
        assert_eq!(
            run(
                SANDBOX_RUN,
                &["rustgrid-run"],
                "/usr/local/bin:/usr/bin:/home/agent/.cargo/bin",
                None
            ),
            "/home/agent/.cargo/bin:/usr/local/bin:/usr/bin"
        );
        assert_eq!(
            run(
                SANDBOX_RUN,
                &["rustgrid-run"],
                "::/home/agent/.cargo/bin:/usr/bin::/home/agent/.cargo/bin:",
                None
            ),
            "/home/agent/.cargo/bin:/usr/bin"
        );
        assert_eq!(
            run(SANDBOX_RUN, &["rustgrid-run"], "", None),
            "/home/agent/.cargo/bin"
        );
        assert_eq!(
            run(
                SANDBOX_RUN,
                &["rustgrid-run"],
                "/usr/bin",
                Some("/opt/cargo")
            ),
            "/opt/cargo/bin:/usr/bin"
        );
        // A CARGO_HOME from the run's environment file is the one used.
        let directory = tempfile::tempdir().unwrap();
        let env_file = directory.path().join("env");
        fs::write(&env_file, "CARGO_HOME='/run/cargo'\n").unwrap();
        assert_eq!(
            run(
                SANDBOX_RUN_WITH_ENV,
                &["rustgrid-env", env_file.to_str().unwrap()],
                "/usr/bin",
                None
            ),
            "/run/cargo/bin:/usr/bin"
        );
    }

    #[test]
    fn disposable_vm_without_variables_preserves_none() {
        let args = run_as_user("rustgrid-run", &["true".into()], &[], &[]);
        assert!(!args.iter().any(|arg| arg.starts_with("--preserve-env")));
    }

    #[test]
    fn parses_and_compares_sbx_versions() {
        assert_eq!(
            parse_sbx_version("Client Version: v0.35.0 abc"),
            Some((0, 35, 0))
        );
        assert_eq!(parse_sbx_version("sbx 0.34.1"), Some((0, 34, 1)));
    }

    #[test]
    fn environment_file_is_private_and_removed() {
        let directory = tempfile::tempdir().unwrap();
        let workspace = directory.path().join("repo");
        fs::create_dir(&workspace).unwrap();
        fs::create_dir(workspace.join(".git")).unwrap();
        let key = format!("RUSTGRID_TEST_SECRET_{}", uuid::Uuid::new_v4().simple());
        // SAFETY: the unique name is not read by other tests or production code.
        unsafe { std::env::set_var(&key, "top-secret") };
        let temporary = TemporaryEnvFile::create(&workspace, std::slice::from_ref(&key), &[])
            .unwrap()
            .unwrap();
        let path = temporary.path.clone();
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            format!("{key}='top-secret'\n")
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        drop(temporary);
        assert!(!path.exists());
        // SAFETY: this removes the same test-unique environment name.
        unsafe { std::env::remove_var(key) };
    }

    #[test]
    fn shell_quotes_environment_values_without_interpolation() {
        assert_eq!(shell_single_quote("a'b;$HOME"), "'a'\"'\"'b;$HOME'");
    }

    #[test]
    fn sandbox_environment_keeps_template_execution_paths() {
        for name in [
            "PATH",
            "HOME",
            "BASH_ENV",
            "LD_PRELOAD",
            "DYLD_INSERT_LIBRARIES",
            "GIT_CONFIG_SYSTEM",
            "PYTHONPATH",
            "NODE_OPTIONS",
        ] {
            assert!(is_sandbox_environment_control(name), "accepted {name}");
        }
        assert!(!is_sandbox_environment_control("CI"));
    }

    /// A disposable VM's sudo keeps only the variables set on sudo itself, so
    /// a captured command (the gate's migrations, the gate) must receive the
    /// worker's extra environment, as a streamed one does.
    #[test]
    fn a_captured_host_command_receives_the_extra_environment() {
        let directory = tempfile::tempdir().unwrap();
        let running = AtomicBool::new(true);
        let allowlist = vec!["PATH".to_owned()];
        let extra = vec![(
            "RUSTGRID_TEST_DATABASE_URL".to_owned(),
            "postgres://gate@127.0.0.1:5432/gate".to_owned(),
        )];
        let output = Executor::Local
            .captured(
                &ExecutionHandle::Local,
                "sh -c 'printf %s \"$RUSTGRID_TEST_DATABASE_URL\"'",
                RunCommand {
                    args: &[],
                    cwd: directory.path(),
                    stdin_text: None,
                    running: &running,
                    timeout: Duration::from_secs(10),
                    idle_timeout: None,
                    output_is_activity: None,
                    max_output_bytes: 64 * 1024,
                    environment_allowlist: &allowlist,
                    extra_environment: &extra,
                    limits: None,
                    max_workspace_bytes: u64::MAX,
                    on_quiet: None,
                },
            )
            .unwrap();
        assert!(output.status.success(), "{}", output.stderr);
        assert_eq!(output.stdout, "postgres://gate@127.0.0.1:5432/gate");
    }
}
