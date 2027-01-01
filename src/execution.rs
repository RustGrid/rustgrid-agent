use std::{
    cell::{Cell, RefCell},
    collections::{BTreeSet, HashMap, HashSet},
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use serde_json::json;
use sha2::{Digest, Sha256};

use crate::{
    agent::{AgentProvider, AgentStream},
    agent_exit::{AgentProcessExit, provider_error_from_line},
    api::{self, AgentRun, ModelGatewayToken, RustGridClient, Ticket},
    architecture::{EscalationRequest, PlanVerdict, escalation_from_feedback},
    codex_usage::CodexUsageReceiver,
    command,
    config::AppContext,
    executor::{ExecutionHandle, Executor, RunCommand},
    gate_environment, gate_memory,
    gate_tools::{self, GatePlan},
    git::Repo,
    lifecycle::{RunPhase, StepStatus},
    manifest::{CODEX_GATEWAY_TOKEN_ENV, ExecutionManifest, codex_gateway_args},
    mission::{BudgetStage, BudgetUsage, MissionBudget, MissionClass, MissionProfile},
    optimization::{DependencyState, process_command_output},
    playwright, playwright_template,
    reporting::Reporter,
    repository_gate,
    run_error::RunFailure,
    rust_toolchain::{self, RustReadiness},
    telemetry::SessionOutcome,
    time_budget::RunPhase as BudgetPhase,
};

const AGENT_IDLE_ATTEMPTS: u32 = 3;
/// A completion handoff that stays silent is not retried with the same prompt.
const COMPLETION_HANDOFF_IDLE_ATTEMPTS: u32 = 1;
const DEPENDENCY_INSTALL_ATTEMPTS: u32 = 3;
const RUST_TOOLCHAIN_TIMEOUT: Duration = Duration::from_secs(1_800);
/// Each of the backend gate's prebuilt tools, and its migrations.
const GATE_TOOL_TIMEOUT: Duration = Duration::from_secs(900);
/// sqlx-cli builds from source, which can take 15 minutes by itself.
const SQLX_BUILD_TIMEOUT: Duration = Duration::from_secs(1_800);
const POSTGRES_START_TIMEOUT: Duration = Duration::from_secs(300);
pub(crate) const VALIDATION_REPAIR_ATTEMPTS: u32 = 3;

pub(crate) struct ImplementationContext<'a> {
    pub app: &'a AppContext,
    pub api: &'a RustGridClient,
    pub run: &'a AgentRun,
    pub ticket: &'a Ticket,
    pub reporter: &'a Reporter<'a>,
    pub repo: &'a Repo,
    pub baseline: &'a BTreeSet<String>,
    pub prompt: &'a str,
    pub image_paths: &'a [PathBuf],
    pub running: &'a AtomicBool,
    pub manifest: &'a ExecutionManifest,
    pub executor: &'a Executor,
    pub executor_handle: &'a ExecutionHandle,
}

#[derive(Clone, Copy)]
pub(crate) struct QualityGateContext<'a> {
    pub app: &'a AppContext,
    pub api: &'a RustGridClient,
    pub run: &'a AgentRun,
    pub ticket: &'a Ticket,
    pub reporter: &'a Reporter<'a>,
    pub repo: &'a Repo,
    pub running: &'a AtomicBool,
    pub manifest: &'a ExecutionManifest,
    pub executor: &'a Executor,
    pub executor_handle: &'a ExecutionHandle,
}

#[derive(Clone, Copy)]
pub(crate) struct AgentContext<'a> {
    pub app: &'a AppContext,
    pub api: &'a RustGridClient,
    pub reporter: &'a Reporter<'a>,
    pub repo: &'a Repo,
    pub running: &'a AtomicBool,
    pub manifest: &'a ExecutionManifest,
    pub executor: &'a Executor,
    pub executor_handle: &'a ExecutionHandle,
    pub mission_class: MissionClass,
    pub budget: MissionBudget,
    pub baseline: &'a BTreeSet<String>,
    pub ticket: &'a Ticket,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct FocusedValidationEvidence {
    command: String,
    source_tree_hash: String,
    /// The tree without documentation-only paths; see [`code_tree_hash`].
    code_tree_hash: String,
}

#[derive(Debug)]
pub(crate) struct QualityGateFailure {
    pub gate_id: String,
    pub command: String,
    pub status: String,
    pub output: String,
}

#[derive(Debug, Default)]
pub(crate) struct QualityGateOutcome {
    pub failures: Vec<QualityGateFailure>,
}

impl QualityGateOutcome {
    pub fn passed(&self) -> bool {
        self.failures.is_empty()
    }

    pub fn diagnostics(&self) -> String {
        self.failures
            .iter()
            .map(|failure| {
                format!(
                    "Gate {} (`{}`) failed with {}:\n{}",
                    failure.gate_id, failure.command, failure.status, failure.output
                )
            })
            .collect::<Vec<_>>()
            .join("\n\n")
    }
}

pub(crate) enum ImplementationResult {
    Committed(String, Option<UnvalidatedChange>),
    VerifiedUnchanged,
}

pub(crate) fn implement_and_commit(
    implementation: ImplementationContext<'_>,
) -> Result<ImplementationResult> {
    let ImplementationContext {
        app: context,
        api,
        run,
        ticket,
        reporter,
        repo,
        baseline,
        prompt: generated_prompt,
        image_paths,
        running,
        manifest,
        executor,
        executor_handle,
    } = implementation;
    let mission_profile = MissionProfile::classify_after_checkout(ticket, manifest, &repo.root);
    let provider = manifest.policy()?.agent.provider;
    let agent_name = provider.display_name();
    reporter.step(
        "prompt_built",
        StepStatus::Completed,
        &format!("Built {agent_name} prompt from ticket and repository context"),
        Some(json!({"characters": generated_prompt.len()})),
    )?;
    let codex_context = AgentContext {
        app: context,
        api,
        reporter,
        repo,
        running,
        manifest,
        executor,
        executor_handle,
        mission_class: mission_profile.class,
        budget: mission_profile.budget,
        baseline,
        ticket,
    };
    let gates = QualityGateContext {
        app: context,
        api,
        run,
        ticket,
        reporter,
        repo,
        running,
        manifest,
        executor,
        executor_handle,
    };
    let initial_tree = source_tree_hash(&repo.root)?;
    let delivery = run_agent_session(
        &codex_context,
        generated_prompt,
        image_paths,
        provider.as_str(),
        &format!("Running {agent_name}"),
        AgentSessionKind::Implementation,
    )?;
    let worker_gates_must_validate = matches!(delivery, AgentSession::DeliveredForWorkerGates);
    let unvalidated = match delivery {
        AgentSession::Delivered(change) => change,
        AgentSession::DeliveredForWorkerGates => None,
        AgentSession::NoChangeNeeded { summary } => {
            verify_unchanged(gates, &initial_tree, &summary)?;
            return Ok(ImplementationResult::VerifiedUnchanged);
        }
    };
    let validated = run_gates_with_repairs(&codex_context, gates, "local quality gates")?;
    if worker_gates_must_validate {
        require_worker_gate_validation(
            reporter,
            agent_name,
            &repo.new_agent_paths(baseline)?,
            &validated
                .commands
                .iter()
                .map(|command| expanded_gate_command(&repo.root, command))
                .collect::<Vec<_>>(),
        )?;
    }
    if let Some(unvalidated) = &unvalidated {
        report_gate_not_run(
            api,
            &ticket.id,
            &run.id,
            UnvalidatedChange::GATE_ID,
            "Focused validation",
            &unvalidated.note(),
            manifest.policy()?.quality_gate_policy.as_ref(),
        )?;
    }

    reporter.set_phase(RunPhase::Publishing);
    let paths = repo.new_agent_paths(baseline)?;
    if paths.is_empty() {
        bail!("{agent_name} produced no committable changes");
    }
    reporter.step(
        "changes_detected",
        StepStatus::Completed,
        &format!("Found {} agent-created changed path(s)", paths.len()),
        Some(json!({"paths": paths})),
    )?;
    reporter.step(
        "commit",
        StepStatus::Running,
        "Committing agent changes",
        None,
    )?;
    let commit = repo.commit_paths(&paths, &format!("{}: {}", ticket.key, ticket.title))?;
    if let Some(tree) = validated.local_tested_tree.as_deref() {
        require_local_tested_commit(repo, &commit, tree)?;
    }
    reporter.record_commit(&commit)?;
    reporter.step(
        "commit",
        StepStatus::Completed,
        &format!("Created commit {}", short_sha(&commit)),
        Some(json!({"commit": commit})),
    )?;
    Ok(ImplementationResult::Committed(commit, unvalidated))
}

/// Where workspace preparation records its progress: a run's reporter, or the
/// console for a verification job.
pub(crate) trait PreparationLog {
    fn step(
        &self,
        name: &str,
        status: StepStatus,
        message: &str,
        metadata: Option<serde_json::Value>,
    ) -> Result<()>;

    /// Dependencies a previous attempt installed, if they can be reused.
    fn dependency_state(&self) -> Option<DependencyState> {
        None
    }

    fn record_dependency_state(&self, _state: DependencyState) -> Result<()> {
        Ok(())
    }
}

impl PreparationLog for Reporter<'_> {
    fn step(
        &self,
        name: &str,
        status: StepStatus,
        message: &str,
        metadata: Option<serde_json::Value>,
    ) -> Result<()> {
        Reporter::step(self, name, status, message, metadata)
    }

    fn dependency_state(&self) -> Option<DependencyState> {
        Reporter::dependency_state(self)
    }

    fn record_dependency_state(&self, state: DependencyState) -> Result<()> {
        Reporter::record_dependency_state(self, state)
    }
}

/// The limits and environment workspace preparation runs with.
#[derive(Clone, Copy)]
pub(crate) struct PreparationPolicy<'a> {
    pub timeout_seconds: u64,
    pub environment_allowlist: &'a [String],
}

impl<'a> PreparationPolicy<'a> {
    pub(crate) fn of(policy: &'a crate::manifest::ExecutionPolicy) -> Self {
        Self {
            timeout_seconds: policy.timeout_seconds,
            environment_allowlist: &policy.agent.environment_allowlist,
        }
    }
}

pub(crate) fn bootstrap_dependencies(
    app: &AppContext,
    reporter: &dyn PreparationLog,
    repo: &Repo,
    running: &AtomicBool,
    policy: PreparationPolicy<'_>,
    executor: &Executor,
    executor_handle: &ExecutionHandle,
) -> Result<()> {
    let Some((manager, command_text)) = dependency_bootstrap_command(&repo.root) else {
        return Ok(());
    };
    let current_state = DependencyState::inspect(&repo.root, manager, command_text)?;
    if reporter
        .dependency_state()
        .is_some_and(|installed| installed.reusable_against(&current_state))
    {
        reporter.step(
            "dependency_bootstrap",
            StepStatus::Completed,
            &format!("Reused previously installed locked {manager} dependencies"),
            Some(json!({
                "manager": manager,
                "command": command_text,
                "reused": true,
                "dependency_state": current_state
            })),
        )?;
        return Ok(());
    }
    reporter.step(
        "dependency_bootstrap",
        StepStatus::Running,
        &format!("Installing locked {manager} dependencies before agent execution"),
        Some(json!({"manager": manager, "command": command_text})),
    )?;
    let bootstrap_started = Instant::now();
    for attempt in 1..=DEPENDENCY_INSTALL_ATTEMPTS {
        let started = Instant::now();
        let install = executor.captured(
            executor_handle,
            command_text,
            RunCommand {
                args: &[],
                cwd: &repo.root,
                stdin_text: None,
                running,
                timeout: Duration::from_secs(policy.timeout_seconds.min(1_800)),
                idle_timeout: None,
                output_is_activity: None,
                max_output_bytes: app.config.max_command_output_bytes as usize,
                environment_allowlist: policy.environment_allowlist,
                extra_environment: &[],
                limits: Some(child_limits(
                    app,
                    Duration::from_secs(policy.timeout_seconds.min(1_800)),
                )),
                max_workspace_bytes: app.config.max_workspace_bytes,
                on_quiet: None,
            },
        )?;
        let output = combine_output(&install.stdout, &install.stderr);
        if install.status.success() {
            let processed = process_command_output(
                &repo.root,
                command_text,
                &output,
                true,
                install.status.code(),
                started.elapsed(),
            )?;
            let completed_state =
                DependencyState::inspect(&repo.root, manager, command_text)?.completed();
            reporter.record_dependency_state(completed_state.clone())?;
            reporter.step(
                "dependency_bootstrap",
                StepStatus::Completed,
                &format!("Installed locked {manager} dependencies"),
                Some(json!({
                    "manager": manager,
                    "attempt": attempt,
                    "dependency_state": completed_state,
                    "output": processed.model_summary,
                    "raw_output_location": processed.raw_output_location,
                    "original_characters": processed.original_characters,
                    "model_characters": processed.model_characters,
                    "duration_ms": bootstrap_started.elapsed().as_millis()
                })),
            )?;
            return Ok(());
        }
        if !is_transient_gate_failure(&output) {
            reporter.step(
                "dependency_bootstrap",
                StepStatus::Failed,
                "Dependency bootstrap failed for a repository-specific reason; the coding agent will inspect and repair it",
                Some(json!({
                    "manager": manager,
                    "attempt": attempt,
                    "output": truncate_text(&output, 8_000)
                })),
            )?;
            return Ok(());
        }
        if attempt < DEPENDENCY_INSTALL_ATTEMPTS {
            let delay = Duration::from_secs(u64::from(attempt) * 2);
            reporter.step(
                "dependency_bootstrap_retry",
                StepStatus::Running,
                &format!(
                    "Dependency registry request failed transiently; retrying attempt {} of {} in {}s",
                    attempt + 1,
                    DEPENDENCY_INSTALL_ATTEMPTS,
                    delay.as_secs()
                ),
                Some(json!({"manager": manager, "attempt": attempt + 1})),
            )?;
            thread::sleep(delay);
            continue;
        }
        return Err(RunFailure::InfrastructureTransient {
            detail: format!(
                "locked {manager} dependency installation remained unavailable after {DEPENDENCY_INSTALL_ATTEMPTS} attempts: {}",
                truncate_text(&output, 8_000)
            ),
        }
        .into());
    }
    unreachable!("bounded dependency bootstrap loop always returns")
}

/// `PLAYWRIGHT_BROWSERS_PATH` for the agent and quality gates when the
/// repository locks Playwright. Docker Sandboxes keep their own default cache,
/// because only the run clone crosses into the sandbox.
///
/// The one exception is a sandbox whose template keeps the browsers
/// somewhere else, and only after a launch from there was checked for this
/// handle. A template whose check did not pass leaves nothing here: the
/// agent and the gates then get the ordinary environment, the same one the
/// sandbox's own install used.
pub(crate) fn playwright_environment(
    app: &AppContext,
    executor: &Executor,
    executor_handle: &ExecutionHandle,
    root: &std::path::Path,
) -> Vec<(String, String)> {
    if let ExecutionHandle::DockerSandbox {
        template_browsers, ..
    } = executor_handle
        && let Some(path) = template_browsers.get()
    {
        return vec![(playwright::BROWSERS_PATH_ENV.to_owned(), path)];
    }
    playwright::environment(&app.workspace_root, executor.runs_on_host(), root)
}

/// Makes the repository's Playwright Chromium available after the
/// dependency bootstrap: a Docker Sandbox that already has a Chromium that
/// launches keeps it, otherwise it is installed within its own time budget.
/// Returns a note for the agent, summary, and pull request when the install
/// failed and the run continues without a browser. A budget that ran out
/// ends the run as an infrastructure failure instead.
pub(crate) fn bootstrap_playwright(
    app: &AppContext,
    reporter: &dyn PreparationLog,
    repo: &Repo,
    running: &AtomicBool,
    policy: PreparationPolicy<'_>,
    executor: &Executor,
    executor_handle: &ExecutionHandle,
) -> Result<Option<&'static str>> {
    let budget = playwright::install_budget(app.config.playwright_install_timeout_seconds);
    provision_playwright(
        app,
        reporter,
        repo,
        running,
        policy,
        executor,
        executor_handle,
        PlaywrightTiming {
            budget,
            still_installing_every: Duration::from_secs(60),
            launch_check: BROWSER_PROBE_TIMEOUT,
        },
    )
}

#[derive(Clone, Copy)]
struct PlaywrightTiming {
    /// For the install, over all its attempts.
    budget: Duration,
    still_installing_every: Duration,
    /// For one launch check.
    launch_check: Duration,
}

#[allow(clippy::too_many_arguments)]
fn provision_playwright(
    app: &AppContext,
    reporter: &dyn PreparationLog,
    repo: &Repo,
    running: &AtomicBool,
    policy: PreparationPolicy<'_>,
    executor: &Executor,
    executor_handle: &ExecutionHandle,
    timing: PlaywrightTiming,
) -> Result<Option<&'static str>> {
    let PlaywrightTiming {
        budget,
        still_installing_every,
        launch_check,
    } = timing;
    let Some(version) = playwright::locked_version(&repo.root) else {
        return Ok(None);
    };
    // Whatever an earlier check on this handle found is void until this one
    // has passed.
    if let ExecutionHandle::DockerSandbox {
        template_browsers, ..
    } = executor_handle
    {
        template_browsers.set(None);
    }
    let template = match template_browsers(
        app,
        &version,
        &ExecutorBrowserHost {
            app,
            repo,
            running,
            policy,
            executor,
            handle: executor_handle,
            environment: &[],
            launch_check,
        },
    ) {
        Ok(template) => template,
        Err(error) => {
            report_unusable_executor(reporter, &version, &error);
            return Err(error);
        }
    };
    let template_fallback = match template {
        TemplateBrowsersUse::Verified {
            entry,
            guest_platform,
        } => {
            // What this receipt establishes, and no more: the template
            // matched a listed entry, the guest did not contradict the
            // platform, a launch through the repository's own Playwright
            // passed, and the worker skipped its own Chromium install. It
            // does not establish which executable the launch used, nor that
            // nothing was downloaded earlier (the dependency bootstrap runs
            // before this check). Hence `template_matched`, not a word that
            // names where the browser came from. Image origin and the
            // absence of downloads are for release validation with a real
            // sandbox.
            let mut metadata = json!({
                "version": version,
                "source": "template_matched",
                "launch_check": "passed",
                "worker_install": "skipped",
                "template": {
                    "install_skipped": true,
                    "digest": playwright_template::digest(&entry.template),
                    "platform": entry.platform,
                    "guest_platform": guest_platform,
                },
            });
            if let Some(path) = &entry.browsers_path {
                metadata["browsers_path"] = json!(path);
            }
            reporter.step(
                "playwright_browser",
                StepStatus::Completed,
                &format!(
                    "Playwright {version}: the sandbox template matches a listed entry and Chromium launched; the worker-managed Chromium install was skipped"
                ),
                Some(metadata),
            )?;
            // Only now, with the step recorded, do the agent and the gates
            // get the template's browser directory.
            if let ExecutionHandle::DockerSandbox {
                template_browsers, ..
            } = executor_handle
            {
                template_browsers.set(entry.browsers_path.clone());
            }
            return Ok(None);
        }
        TemplateBrowsersUse::Fallback(reason) => Some(reason),
        TemplateBrowsersUse::NotASandbox => None,
    };
    // From here on this is the ordinary path, with the ordinary
    // environment: nothing of a template that was not used is in it.
    let environment = playwright_environment(app, executor, executor_handle, &repo.root);
    if let Some((_, path)) = environment.first() {
        let created = std::fs::create_dir_all(path);
        #[cfg(unix)]
        let created = created.and_then(|()| {
            use std::os::unix::fs::PermissionsExt;
            // A disposable-VM run user installs into this worker-owned cache.
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o2775))
        });
        if let Err(error) = created {
            reporter.step(
                "playwright_browser",
                StepStatus::Failed,
                playwright::UNAVAILABLE_NOTE,
                Some(json!({"version": version, "error": error.to_string()})),
            )?;
            return Ok(Some(playwright::UNAVAILABLE_NOTE));
        }
    }
    let host = ExecutorBrowserHost {
        app,
        repo,
        running,
        policy,
        executor,
        handle: executor_handle,
        environment: &environment,
        launch_check,
    };
    let reported = std::cell::RefCell::new(Ok(()));
    let last_progress = std::cell::Cell::new(None::<Instant>);
    let progress = |event: playwright::Progress| {
        let step = match event {
            playwright::Progress::Attempt { attempt, remaining } => {
                last_progress.set(Some(Instant::now()));
                // Whole seconds, rounded up: a fresh 60 s budget reads 60.
                let remaining = Duration::from_secs(remaining.as_millis().div_ceil(1000) as u64);
                Some((
                    format!(
                        "Installing Playwright {version} Chromium before agent execution (attempt {attempt} of {}, at most {}s)",
                        playwright::INSTALL_ATTEMPTS,
                        remaining.as_secs()
                    ),
                    json!({
                        "version": version,
                        "command": playwright::INSTALL_COMMAND,
                        "attempt": attempt,
                        "budget_seconds": budget.as_secs(),
                        "remaining_seconds": remaining.as_secs(),
                    }),
                ))
            }
            playwright::Progress::StillInstalling {
                attempt,
                elapsed,
                budget,
            } => {
                // The install is polled several times a second; a line is
                // reported at most once per interval.
                let due = last_progress
                    .get()
                    .is_none_or(|at| at.elapsed() >= still_installing_every);
                due.then(|| {
                    last_progress.set(Some(Instant::now()));
                    (
                        format!(
                            "Still installing Playwright {version} Chromium: {}s of its {}s budget used",
                            elapsed.as_secs(),
                            budget.as_secs()
                        ),
                        json!({
                            "version": version,
                            "attempt": attempt,
                            "elapsed_seconds": elapsed.as_secs(),
                            "budget_seconds": budget.as_secs(),
                        }),
                    )
                })
            }
            playwright::Progress::Retrying {
                next_attempt,
                pause,
            } => Some((
                format!(
                    "The Chromium download failed transiently; retrying attempt {next_attempt} of {} in {}s",
                    playwright::INSTALL_ATTEMPTS,
                    pause.as_secs()
                ),
                json!({"version": version, "attempt": next_attempt}),
            )),
        };
        if let Some((message, metadata)) = step {
            let result = reporter.step(
                "playwright_browser",
                StepStatus::Running,
                &message,
                Some(metadata),
            );
            let mut first = reported.borrow_mut();
            if first.is_ok() {
                *first = result;
            }
        }
    };
    let provisioned = match playwright::provision(
        &host,
        budget,
        &playwright::SystemClock::start(running),
        &progress,
    ) {
        Ok(provisioned) => provisioned,
        Err(error) => {
            report_unusable_executor(reporter, &version, &error);
            return Err(error);
        }
    };
    let reporting = reported.into_inner();
    let (status, message, mut metadata, outcome) = playwright_step(&version, budget, &provisioned);
    if let Some((_, path)) = environment.first() {
        metadata["browsers_path"] = json!(path);
    }
    if let Some(reason) = template_fallback {
        metadata["template"] = json!({"install_skipped": false, "reason": reason.as_str()});
    }
    let step = reporter.step("playwright_browser", status, &message, Some(metadata));
    if matches!(outcome, PlaywrightOutcome::BudgetExhausted) {
        // The run ends with this failure. A step or journal write that was
        // refused on the way does not replace it; it is logged beside it.
        for error in [reporting.err(), step.err()].into_iter().flatten() {
            eprintln!("[warning] could not report the Chromium install: {error:#}");
        }
        return Err(RunFailure::InfrastructureTransient { detail: message }.into());
    }
    reporting?;
    step?;
    match outcome {
        PlaywrightOutcome::Available => Ok(None),
        PlaywrightOutcome::Unavailable(note) => Ok(Some(note)),
        PlaywrightOutcome::BudgetExhausted => unreachable!("returned above"),
    }
}

/// An executor that a timed-out check left unusable: say so in the
/// `playwright_browser` step as well. Any other error is reported by the
/// caller. The step is best effort; the error itself ends the run.
fn report_unusable_executor(reporter: &dyn PreparationLog, version: &str, error: &anyhow::Error) {
    if let Some(RunFailure::InfrastructureTransient { detail }) = error.downcast_ref::<RunFailure>()
        && let Err(unreported) = reporter.step(
            "playwright_browser",
            StepStatus::Failed,
            detail,
            Some(json!({
                "version": version,
                "classification": "infrastructure",
                "cause": "playwright_launch_check_timeout",
            })),
        )
    {
        eprintln!("[warning] could not report the unusable executor: {unreported:#}");
    }
}

/// Whether the worker skips its own Chromium install because the sandbox's
/// template matched and a launch passed.
enum TemplateBrowsersUse<'a> {
    /// The executor is not a Docker Sandbox; templates do not apply.
    NotASandbox,
    /// The sandbox installs for itself, for this reason.
    Fallback(playwright_template::Fallback),
    /// A fresh sandbox from a listed template, whose guest reported the
    /// configured platform and in which Chromium launched.
    Verified {
        entry: &'a playwright_template::PlaywrightTemplate,
        guest_platform: String,
    },
}

/// Decides whether the worker may skip its Chromium install for the
/// sandbox's template.
///
/// Only a sandbox this handle created from a listed, digest-pinned template
/// qualifies. A sandbox retained from an earlier attempt has its own reuse
/// path (a Chromium that is already installed in it and launches) and is
/// never reported as template reuse: what it was created from is not known
/// here.
///
/// The digest pin is the only statement about where the browsers come
/// from. The guest's own `uname` answer can only withdraw a match, and the
/// launch is a compatibility check: neither is evidence of provenance.
fn template_browsers<'a>(
    app: &'a AppContext,
    version: &str,
    host: &ExecutorBrowserHost<'_>,
) -> Result<TemplateBrowsersUse<'a>> {
    use playwright_template::Fallback;
    let ExecutionHandle::DockerSandbox { created_from, .. } = host.handle else {
        return Ok(TemplateBrowsersUse::NotASandbox);
    };
    let entries = &app.config.playwright_templates;
    if entries.is_empty() {
        return Ok(TemplateBrowsersUse::Fallback(Fallback::FeatureOff));
    }
    let Some(template) = created_from else {
        return Ok(TemplateBrowsersUse::Fallback(Fallback::RetainedSandbox));
    };
    let entry = match playwright_template::select(
        entries,
        template,
        app.config.sandbox_guest_platform.as_deref(),
        version,
    ) {
        Ok(entry) => entry,
        Err(reason) => return Ok(TemplateBrowsersUse::Fallback(reason)),
    };
    // The guest speaks for itself only to contradict the configuration.
    let Some(answer) = host.answered(&["uname", "-sm"], &[], "sandbox platform check")? else {
        return Ok(TemplateBrowsersUse::Fallback(
            Fallback::GuestPlatformUnverified,
        ));
    };
    if !answer.status.success() {
        return Ok(TemplateBrowsersUse::Fallback(
            Fallback::GuestPlatformUnverified,
        ));
    }
    let Some(guest_platform) = playwright_template::platform_of_uname(&answer.stdout) else {
        return Ok(TemplateBrowsersUse::Fallback(
            Fallback::GuestPlatformUnverified,
        ));
    };
    if guest_platform != entry.platform {
        return Ok(TemplateBrowsersUse::Fallback(
            Fallback::GuestPlatformMismatch,
        ));
    }
    let environment = entry
        .browsers_path
        .iter()
        .map(|path| (playwright::BROWSERS_PATH_ENV.to_owned(), path.clone()))
        .collect::<Vec<_>>();
    if host.check(&["node", "-e", LAUNCH_PROBE], &environment)? {
        Ok(TemplateBrowsersUse::Verified {
            entry,
            guest_platform,
        })
    } else {
        Ok(TemplateBrowsersUse::Fallback(
            Fallback::TemplateBrowserNotLaunchable,
        ))
    }
}

enum PlaywrightOutcome {
    Available,
    /// The run continues and the agent, the summary and the pull request
    /// are told with this note that browser tests cannot run.
    Unavailable(&'static str),
    /// The run ends as an infrastructure failure.
    BudgetExhausted,
}

/// The final `playwright_browser` step for a provisioning result: what is
/// known, and nothing that was not established.
fn playwright_step(
    version: &str,
    budget: Duration,
    provisioned: &playwright::Provisioned,
) -> (StepStatus, String, serde_json::Value, PlaywrightOutcome) {
    let mut metadata = json!({
        "version": version,
        "install_seconds": provisioned.install_time.as_secs(),
        "budget_seconds": budget.as_secs(),
    });
    match &provisioned.result {
        Ok(playwright::Source::AlreadyInstalled) => {
            metadata["source"] = json!("already_installed");
            (
                StepStatus::Completed,
                format!(
                    "Playwright {version} Chromium is already installed and launches; nothing was downloaded"
                ),
                metadata,
                PlaywrightOutcome::Available,
            )
        }
        Ok(playwright::Source::Installed { attempts }) => {
            metadata["source"] = json!("installed");
            metadata["attempt"] = json!(attempts);
            (
                StepStatus::Completed,
                format!("Installed Playwright {version} Chromium and launched it"),
                metadata,
                PlaywrightOutcome::Available,
            )
        }
        Err(playwright::Unavailable::Failed {
            attempts,
            transient,
            output,
        }) => {
            metadata["attempts"] = json!(attempts);
            metadata["transient"] = json!(transient);
            metadata["output"] = json!(truncate_text(output, 8_000));
            (
                StepStatus::Failed,
                playwright::UNAVAILABLE_NOTE.to_owned(),
                metadata,
                PlaywrightOutcome::Unavailable(playwright::UNAVAILABLE_NOTE),
            )
        }
        Err(playwright::Unavailable::LaunchFailed { attempts }) => {
            metadata["attempts"] = json!(attempts);
            metadata["cause"] = json!("playwright_launch_unverified");
            (
                StepStatus::Failed,
                playwright::UNVERIFIED_NOTE.to_owned(),
                metadata,
                PlaywrightOutcome::Unavailable(playwright::UNVERIFIED_NOTE),
            )
        }
        Err(playwright::Unavailable::BudgetExhausted { attempts }) => {
            metadata["attempts"] = json!(attempts);
            metadata["classification"] = json!("infrastructure");
            metadata["cause"] = json!("playwright_install_budget_exhausted");
            (
                StepStatus::Failed,
                format!(
                    "Installing Playwright {version} Chromium did not finish within its {}s budget (playwright_install_timeout_seconds) after {attempts} attempt(s). This is an infrastructure failure, not a code failure. Whether a partial download remains is not known",
                    budget.as_secs()
                ),
                metadata,
                PlaywrightOutcome::BudgetExhausted,
            )
        }
    }
}

/// How long one launch check may take.
const BROWSER_PROBE_TIMEOUT: Duration = Duration::from_secs(120);

/// Launches Chromium with the repository's own Playwright and closes it.
const LAUNCH_PROBE: &str = "const m=(()=>{for(const n of['@playwright/test','playwright']){try{return require(n)}catch(e){}}})();if(!m||!m.chromium){process.exit(3)}m.chromium.launch().then(b=>b.close()).then(()=>process.exit(0),e=>{console.error(String(e).slice(0,2000));process.exit(4)})";

/// Runs the browser checks and the install through the run's executor.
struct ExecutorBrowserHost<'a> {
    app: &'a AppContext,
    repo: &'a Repo,
    running: &'a AtomicBool,
    policy: PreparationPolicy<'a>,
    executor: &'a Executor,
    handle: &'a ExecutionHandle,
    environment: &'a [(String, String)],
    launch_check: Duration,
}

/// How long the executor has to answer after a launch check timed out.
const EXECUTOR_USABLE_TIMEOUT: Duration = Duration::from_secs(60);

impl ExecutorBrowserHost<'_> {
    fn run(
        &self,
        args: &[&str],
        environment: &[(String, String)],
        timeout: Duration,
        on_quiet: Option<&dyn Fn()>,
    ) -> Result<command::CommandOutput> {
        let command_text =
            shlex::try_join(args.iter().copied()).context("could not encode a browser command")?;
        self.executor.captured(
            self.handle,
            &command_text,
            RunCommand {
                args: &[],
                cwd: &self.repo.root,
                stdin_text: None,
                running: self.running,
                timeout,
                idle_timeout: None,
                output_is_activity: None,
                max_output_bytes: self.app.config.max_command_output_bytes as usize,
                environment_allowlist: self.policy.environment_allowlist,
                extra_environment: environment,
                limits: Some(child_limits(self.app, timeout)),
                max_workspace_bytes: self.app.config.max_workspace_bytes,
                on_quiet,
            },
        )
    }

    /// The launch check. A failing exit is "no". A timeout stops a Docker
    /// Sandbox executor, so it is "no" only once the executor has answered
    /// a command again; otherwise the run ends as an infrastructure failure
    /// and nothing more is run on the handle.
    fn check(&self, args: &[&str], environment: &[(String, String)]) -> Result<bool> {
        Ok(self
            .answered(args, environment, "Chromium launch check")?
            .is_some_and(|output| output.status.success()))
    }

    /// One bounded command and its output. `None` when it timed out and the
    /// executor answered a command afterwards; when it did not answer, the
    /// error of [`after_launch_check_timeout`].
    fn answered(
        &self,
        args: &[&str],
        environment: &[(String, String)],
        what: &str,
    ) -> Result<Option<command::CommandOutput>> {
        match self.run(args, environment, self.launch_check, None) {
            Ok(output) => Ok(Some(output)),
            Err(error) if command::is_timeout(&error) => {
                after_launch_check_timeout(
                    self.run(&["true"], &[], EXECUTOR_USABLE_TIMEOUT, None),
                    self.launch_check,
                    what,
                )?;
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }
}

/// What a timed-out launch check becomes, given how the executor answered
/// one command afterwards. An answer means the check counts as "does not
/// launch". A workspace over its limit and a cancelled run keep their own
/// errors, because they decide how the run ends. Anything else means the
/// executor is not usable: a retryable infrastructure failure.
fn after_launch_check_timeout(
    answer: Result<command::CommandOutput>,
    launch_check: Duration,
    what: &str,
) -> Result<bool> {
    let unusable = |how: String| {
        RunFailure::InfrastructureTransient {
            detail: format!(
                "The {what} did not finish within {}s, and the executor did not answer a command afterwards ({how}). This is an infrastructure failure, not a code failure. Nothing more was run in the executor; whether Chromium is installed in it is not known",
                launch_check.as_secs()
            ),
        }
        .into()
    };
    match answer {
        Ok(output) if output.status.success() => Ok(false),
        Ok(output) => Err(unusable(format!("it exited with {}", output.status))),
        Err(error)
            if error
                .downcast_ref::<crate::workspace::WorkspaceLimitExceeded>()
                .is_some()
                || matches!(
                    error.downcast_ref::<command::CommandFailure>(),
                    Some(command::CommandFailure::Cancelled)
                ) =>
        {
            Err(error)
        }
        Err(error) => Err(unusable(format!("{error:#}"))),
    }
}

impl playwright::BrowserHost for ExecutorBrowserHost<'_> {
    fn launches(&self) -> Result<bool> {
        self.check(&["node", "-e", LAUNCH_PROBE], self.environment)
    }

    fn install(
        &self,
        timeout: Duration,
        progress: &dyn Fn(),
    ) -> Result<playwright::InstallAttempt> {
        let args = command::parse(playwright::INSTALL_COMMAND)?;
        let args = args.iter().map(String::as_str).collect::<Vec<_>>();
        match self.run(&args, self.environment, timeout, Some(progress)) {
            Ok(output) if output.status.success() => Ok(playwright::InstallAttempt::Installed),
            Ok(output) => Ok(playwright::InstallAttempt::Failed {
                output: combine_output(&output.stdout, &output.stderr),
            }),
            Err(error) if command::is_timeout(&error) => Ok(playwright::InstallAttempt::TimedOut),
            Err(error) => Err(error),
        }
    }
}

/// What [`prepare_ci_gate`] set up for one run of `cargo xtask ci-gate`.
#[derive(Default)]
pub(crate) struct CiGatePreparation<'a> {
    /// `TEST_DATABASE_URL`, `DATABASE_URL` and `TEST_DB_PER_PROCESS` once
    /// Postgres is up and migrated, plus CI's own gate settings.
    pub environment: Vec<(String, String)>,
    /// Each part that could not be prepared, and why, for the pull request.
    pub unprepared: Vec<String>,
    /// The running Postgres, removed when this preparation is dropped.
    pub postgres: Option<CiGatePostgres<'a>>,
    /// Tools that installed, so their absence is not blamed on the sandbox.
    pub installed: Vec<&'static str>,
    /// Tools that could not be prepared, and why, so a gate that fails only
    /// on their checks is not sent to repair.
    pub unprepared_tools: Vec<(&'static str, String)>,
    /// The output of migrations that failed on a fresh database: the change's
    /// failure, reported as the gate's.
    pub migration_failure: Option<String>,
}

/// The gate's disposable Postgres, removed however the gate ends: passed,
/// failed, errored or cancelled.
pub(crate) struct CiGatePostgres<'a> {
    app: &'a AppContext,
    repo: &'a Repo,
    environment_allowlist: &'a [String],
    executor: &'a Executor,
    executor_handle: &'a ExecutionHandle,
    /// [`gate_tools::PostgresPlan::stop_command`] for this run's Postgres.
    stop: String,
}

impl Drop for CiGatePostgres<'_> {
    fn drop(&mut self) {
        stop_ci_gate_postgres(
            self.app,
            self.repo,
            self.environment_allowlist,
            self.executor,
            self.executor_handle,
            &self.stop,
        );
    }
}

/// Room left at the run's deadline for reporting the gate and cleaning up.
const GATE_DEADLINE_MARGIN: Duration = Duration::from_secs(120);
/// Shortest time worth starting a preparation step or a gate attempt with.
const MIN_GATE_STEP: Duration = Duration::from_secs(30);
/// Shortest time a preparation step starts with when its own limit is longer,
/// so it is not started with only minutes left and then timed out.
const MIN_PREPARATION_STEP: Duration = Duration::from_secs(600);

/// The timeout for a step whose own limit is `limit`, capped at the time left
/// before the run's `deadline` less [`GATE_DEADLINE_MARGIN`]. `None` when the
/// step no longer fits, so the supervisor never kills the run mid-gate.
pub(crate) fn step_timeout(limit: Duration, deadline: Instant, now: Instant) -> Option<Duration> {
    let left = deadline
        .saturating_duration_since(now)
        .saturating_sub(GATE_DEADLINE_MARGIN);
    (left >= MIN_GATE_STEP).then(|| limit.min(left))
}

/// Approved gates must start with their complete approved timeout, not a
/// shortened attempt due to the hard run deadline or reporting reserve.
fn approved_gate_budget_fits(limit: Duration, deadline: Instant, now: Instant) -> bool {
    step_timeout(limit, deadline, now).is_some_and(|available| available >= limit)
}

/// [`step_timeout`] for a preparation step: `None` unless the time left
/// covers its whole `limit`, or [`MIN_PREPARATION_STEP`] when that is longer.
pub(crate) fn preparation_timeout(
    limit: Duration,
    deadline: Instant,
    now: Instant,
) -> Option<Duration> {
    step_timeout(limit, deadline, now).filter(|timeout| *timeout >= limit.min(MIN_PREPARATION_STEP))
}

/// Gives the run user ownership of every regular file in the checkout outside
/// `.git` and `target` that it does not own yet, by copying it (mode and
/// times kept) and renaming the copy over it. On a disposable VM the worker
/// clones and writes the repository as its own user while the gate runs as
/// the run user. Group write lets that user edit those files, but setting a
/// file's mtime to a given time needs its owner: `cargo sqlx prepare`'s
/// minimal recompile then fails ("Failed to update mtime"), cleans the whole
/// target directory and rebuilds the workspace from scratch. The run user
/// gains nothing it could not already do: it can rewrite those files, and
/// the worker keeps reading and writing them through the shared group.
/// Each copy goes to a temporary sibling that `mktemp` creates exclusively
/// (`O_EXCL`), so no existing file is overwritten, and only that file is
/// removed when a step fails. In the shared setgid workspace the copy gets
/// the workspace group, and `cp -p` keeps the original's mode and times.
/// A file it cannot take over is named on stderr and left as it is.
pub(crate) const TAKE_OVER_WORKTREE_FILES: &str = "find . \\( -path ./.git -o -path ./target \\) -prune -o -type f ! -user \"$(id -u)\" -exec sh -c 'for f do if t=$(mktemp \"${f%/*}/.rustgrid-take-over.XXXXXXXXXX\"); then if cp -p -- \"$f\" \"$t\" && mv -f -- \"$t\" \"$f\"; then :; else rm -f -- \"$t\"; echo \"could not take over $f\" >&2; fi; else echo \"could not take over $f: no temporary file\" >&2; fi; done' sh {} +";

/// Runs [`TAKE_OVER_WORKTREE_FILES`] as the run user before a gate. A file
/// it cannot take over is a problem of the VM's setup, not of the change:
/// it is reported as an infrastructure failure, and the run ends without
/// running the gate or spending a repair attempt on it.
#[allow(clippy::too_many_arguments)]
fn take_over_worktree_files(
    app: &AppContext,
    reporter: &dyn PreparationLog,
    repo: &Repo,
    running: &AtomicBool,
    environment_allowlist: &[String],
    executor: &Executor,
    executor_handle: &ExecutionHandle,
    script: &str,
) -> Result<()> {
    let timeout = Duration::from_secs(300);
    let output = executor.captured(
        executor_handle,
        &gate_tools::shell(script),
        RunCommand {
            args: &[],
            cwd: &repo.root,
            stdin_text: None,
            running,
            timeout,
            idle_timeout: None,
            output_is_activity: None,
            max_output_bytes: app.config.max_command_output_bytes as usize,
            environment_allowlist,
            extra_environment: &[],
            limits: Some(child_limits(app, timeout)),
            max_workspace_bytes: app.config.max_workspace_bytes,
            on_quiet: None,
        },
    );
    let problem = match output {
        Ok(output) if output.status.success() && output.stderr.trim().is_empty() => None,
        Ok(output) => Some(combine_output(&output.stdout, &output.stderr)),
        Err(error)
            if preparation_error_is_fatal(
                executor.runs_on_host(),
                !running.load(Ordering::SeqCst),
                &error,
            ) =>
        {
            return Err(error.context("could not give the run user its checkout's files"));
        }
        Err(error) => Some(format!("{error:#}")),
    };
    let Some(problem) = problem else {
        return Ok(());
    };
    let detail = format!(
        "The run user could not take over every checkout file before the quality gate: {}. This is an infrastructure failure, not a code failure; the gate was not run",
        truncate_text(problem.trim(), 2_000)
    );
    reporter.step(
        "worktree_ownership",
        StepStatus::Failed,
        &detail,
        Some(json!({
            "classification": "infrastructure",
            "cause": "worktree_ownership",
        })),
    )?;
    Err(RunFailure::InfrastructureTransient { detail }.into())
}

/// The CPU limit of a preparation step that leaves a server running for the
/// gate: the processes it starts inherit the step's limit, so the limit
/// covers the rest of the run (to its `deadline`), never less than the
/// step's own `cpu_seconds`. A single-threaded process cannot use more CPU
/// time than the wall time it lives.
fn outliving_cpu_seconds(cpu_seconds: u64, deadline: Instant, now: Instant) -> u64 {
    cpu_seconds.max(
        deadline
            .saturating_duration_since(now)
            .as_secs()
            .saturating_add(1),
    )
}

/// An agent session's timeout: the run's `limit`, capped at the time left
/// before the run started at `run_started` reaches it, and at least a second.
fn agent_session_timeout(limit: Duration, run_started: Instant, now: Instant) -> Duration {
    limit
        .min((run_started + limit).saturating_duration_since(now))
        .max(Duration::from_secs(1))
}

/// A compact completion-only handoff does not need the longer coding idle
/// default. Explicit signed idle limits remain authoritative. The active
/// one-prompt session must drain its own terminal usage; it cannot start a
/// separate handoff and remains subject to run-level cancellation/ceilings.
fn idle_duration_from_limits(
    explicit_idle_seconds: Option<u64>,
    hard_timeout_seconds: u64,
    long_coding_grace: bool,
    completion_only: bool,
    remaining: Duration,
) -> Duration {
    crate::manifest::effective_agent_idle_timeout(
        explicit_idle_seconds,
        hard_timeout_seconds,
        long_coding_grace && !completion_only,
        remaining,
    )
}

/// Whether a preparation command's error must stop the run rather than
/// leave one part unprepared. A sandbox executor stops the sandbox on any
/// command error, and cancellation leaves nothing to carry on in. On a
/// host-run executor an ordinary error or a timeout only leaves that part
/// unprepared.
fn preparation_error_is_fatal(runs_on_host: bool, cancelled: bool, error: &anyhow::Error) -> bool {
    !runs_on_host
        || cancelled
        || error.is::<crate::workspace::WorkspaceLimitExceeded>()
        || error
            .downcast_ref::<command::CommandFailure>()
            .is_some_and(|failure| matches!(failure, command::CommandFailure::Cancelled))
}

/// Installs the pinned tools of `base_workflow`, the CI workflow of the base
/// commit (`base_commit`) copied before the agent ran, and starts a migrated, disposable
/// Postgres before `cargo xtask ci-gate` runs. `repository` (`owner/name`)
/// keys the host-run tool cache. A part
/// that cannot be prepared, or no longer fits before the run's `deadline`, is
/// reported and the gate still runs without it. Migrations that fail on the
/// fresh database are the change's failure and returned as such.
#[allow(clippy::too_many_arguments)]
pub(crate) fn prepare_ci_gate<'a>(
    app: &'a AppContext,
    reporter: &dyn PreparationLog,
    repo: &'a Repo,
    running: &AtomicBool,
    environment_allowlist: &'a [String],
    executor: &'a Executor,
    executor_handle: &'a ExecutionHandle,
    repository: &str,
    base: &str,
    base_commit: Option<&str>,
    base_workflow: Option<&str>,
    deadline: Instant,
) -> Result<CiGatePreparation<'a>> {
    const STEP: &str = "ci_gate_tools";
    const NO_TIME: &str = "the run has no time left for it";
    // CI's gate settings apply whatever else is prepared.
    let mut preparation = CiGatePreparation {
        environment: gate_tools::CI_ENVIRONMENT
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
            .collect(),
        ..CiGatePreparation::default()
    };
    if !app.config.provision_gate_tools {
        reporter.step(
            STEP,
            StepStatus::Completed,
            "Skipped the backend gate's tools and Postgres because provision_gate_tools is off",
            Some(json!({"provision_gate_tools": false})),
        )?;
        return Ok(preparation);
    }
    let unprepared = |preparation: &mut CiGatePreparation<'_>, part: &str, reason: &str| {
        preparation
            .unprepared
            .push(gate_tools::unprepared_part(part, reason));
    };
    if app.config.max_workspace_bytes < gate_tools::MIN_WORKSPACE_BYTES {
        unprepared(
            &mut preparation,
            "The backend gate's tools and Postgres",
            &format!(
                "max_workspace_bytes is below the {} bytes the gate's test and coverage builds need",
                gate_tools::MIN_WORKSPACE_BYTES
            ),
        );
    }
    let plan = base_commit
        .and(base_workflow)
        .map(|workflow| GatePlan::read(&repo.root, workflow));
    // The gate gets the workflow's top-level environment as CI's jobs do,
    // whatever else gets prepared: its build settings keep links within
    // memory, and the tests rely on its configuration (body limits, rate
    // limits). The worker's own Postgres URLs are added after it.
    if let Some(plan) = &plan {
        preparation
            .environment
            .extend(plan.workflow_environment.iter().cloned());
    }
    if plan.is_none() {
        unprepared(
            &mut preparation,
            "The backend gate's tools and Postgres",
            &match base_commit {
                Some(_) => format!("{} was not found on {base}", gate_tools::WORKFLOW),
                None => "the run did not record its base commit before the agent ran".to_owned(),
            },
        );
    }
    let (Some(plan), true) = (
        plan,
        app.config.max_workspace_bytes >= gate_tools::MIN_WORKSPACE_BYTES,
    ) else {
        reporter.step(
            STEP,
            StepStatus::Failed,
            "Could not prepare the backend gate's tools and Postgres",
            Some(json!({"unprepared": preparation.unprepared})),
        )?;
        return Ok(preparation);
    };

    // Preparation scripts get the cache; the gate itself never sees it. On
    // the host, tools go into the run's own bin directory, which the
    // migrations and the gate get on PATH; a sandbox's own Cargo bin
    // directory is already on it.
    let mut tool_environment = Vec::new();
    if executor.runs_on_host() {
        let cache = gate_tools::cache_path(&app.workspace_root, repository);
        let bin = gate_tools::bin_path(&repo.root);
        // Only a disposable-VM run user, in the worker's group, needs to
        // write these; on `local` a group-writable directory first on the
        // gate's PATH would let any user in that group plant a `cargo`.
        let shared = matches!(executor, Executor::DisposableVm { .. });
        if let Err(error) =
            tool_directory(&cache, shared).and_then(|()| tool_directory(&bin, shared))
        {
            unprepared(
                &mut preparation,
                "The backend gate's tools and Postgres",
                &format!("the worker could not create its tool directories: {error}"),
            );
            reporter.step(
                STEP,
                StepStatus::Failed,
                "Could not prepare the backend gate's tools and Postgres",
                Some(json!({"unprepared": preparation.unprepared})),
            )?;
            return Ok(preparation);
        }
        let path = host_gate_path(&bin, policy_allows_path(environment_allowlist));
        tool_environment.extend([
            (
                gate_tools::CACHE_ENV.to_owned(),
                cache.display().to_string(),
            ),
            (gate_tools::BIN_ENV.to_owned(), bin.display().to_string()),
            ("PATH".to_owned(), path.clone()),
        ]);
        preparation.environment.push(("PATH".to_owned(), path));
    }
    // `None` when the step no longer fits before the run's deadline.
    // `outlives` is for a step that leaves a server running for the gate (a
    // native Postgres): its processes inherit the step's CPU limit, so that
    // limit covers the rest of the run instead of the step's own timeout.
    let run_step =
        |script: &str, environment: &[(String, String)], limit: Duration, outlives: bool| {
            let now = Instant::now();
            let Some(timeout) = preparation_timeout(limit, deadline, now) else {
                return Ok(None);
            };
            let mut limits = child_limits(app, timeout);
            if outlives {
                limits.cpu_seconds = outliving_cpu_seconds(limits.cpu_seconds, deadline, now);
            }
            let output = executor.captured(
                executor_handle,
                &gate_tools::shell(script),
                RunCommand {
                    args: &[],
                    cwd: &repo.root,
                    stdin_text: None,
                    running,
                    timeout,
                    idle_timeout: None,
                    output_is_activity: None,
                    max_output_bytes: app.config.max_command_output_bytes as usize,
                    environment_allowlist,
                    extra_environment: environment,
                    limits: Some(limits),
                    max_workspace_bytes: app.config.max_workspace_bytes,
                    on_quiet: None,
                },
            );
            Ok(Some(match output {
                Ok(output) => (
                    output.status.success(),
                    output.status.code(),
                    combine_output(&output.stdout, &output.stderr),
                ),
                Err(error)
                    if preparation_error_is_fatal(
                        executor.runs_on_host(),
                        !running.load(Ordering::SeqCst),
                        &error,
                    ) =>
                {
                    return Err(error.context("could not prepare the backend gate's tools"));
                }
                Err(error) => (false, None, format!("{error:#}")),
            }))
        };
    let run = |script: &str, environment: &[(String, String)], limit: Duration| {
        run_step(script, environment, limit, false)
    };
    let last_line = |output: &str| {
        crate::optimization::strip_ansi(output)
            .lines()
            .rev()
            .map(str::trim)
            .find(|line| !line.is_empty())
            .map(|line| truncate_text(line, 200))
            .unwrap_or_else(|| "no output".to_owned())
    };

    let started = Instant::now();
    reporter.step(
        STEP,
        StepStatus::Running,
        &format!(
            "Installing the backend gate's pinned tools from {} on {base}",
            gate_tools::WORKFLOW
        ),
        Some(json!({
            "tools": plan
                .tools
                .iter()
                .map(|tool| json!({"name": tool.name, "version": tool.version}))
                .collect::<Vec<_>>(),
            "postgres": plan
                .postgres
                .as_ref()
                .and_then(|postgres| postgres.as_ref().ok())
                .map(|postgres| postgres.image.clone())
        })),
    )?;
    // Before the tools: `cargo llvm-cov` asks to install a missing
    // `llvm-tools-preview` instead of failing.
    if let Some(script) = plan.rust_components_script() {
        let reason = match run(&script, &tool_environment, GATE_TOOL_TIMEOUT)? {
            Some((true, _, _)) => None,
            None => Some(NO_TIME.to_owned()),
            Some((false, _, output)) => Some(format!("rustup failed: {}", last_line(&output))),
        };
        if let Some(reason) = reason {
            unprepared(
                &mut preparation,
                &format!("Rust components {}", plan.rust_components.join(", ")),
                &reason,
            );
        }
    }
    for tool in &plan.tools {
        let limit = if tool.builds_from_source {
            SQLX_BUILD_TIMEOUT
        } else {
            GATE_TOOL_TIMEOUT
        };
        let reason = match &tool.script {
            Err(reason) => reason.clone(),
            Ok(script) => match run(script, &tool_environment, limit)? {
                None => NO_TIME.to_owned(),
                Some((true, _, _)) => {
                    preparation.installed.push(tool.name);
                    continue;
                }
                Some((false, Some(gate_tools::CHECKSUM_MISMATCH_EXIT), _)) => format!(
                    "its download did not match the SHA-256 in {}, so it was refused",
                    gate_tools::WORKFLOW
                ),
                // The script's last line names the architecture and tool.
                Some((false, Some(gate_tools::NO_ARCH_PIN_EXIT), output)) => last_line(&output),
                Some((false, _, output)) => {
                    format!("installation failed: {}", last_line(&output))
                }
            },
        };
        // A version the worker refused is not repeated in the note.
        let version = match (&tool.script, tool.version.as_deref()) {
            (Ok(_), Some(version)) => version,
            _ => "unpinned",
        };
        unprepared(
            &mut preparation,
            &format!("{} {version}", tool.name),
            &reason,
        );
        preparation.unprepared_tools.push((tool.name, reason));
    }

    let mut environment = std::mem::take(&mut preparation.environment);
    // The Docker image or native server version that ran, for the step.
    let mut postgres_server = None;
    match &plan.postgres {
        None => {}
        Some(Err(reason)) => unprepared(&mut preparation, "Postgres", reason),
        Some(Ok(postgres)) => {
            let container = gate_tools::postgres_container();
            // Removes the container even if it only partly started.
            let guard = CiGatePostgres {
                app,
                repo,
                environment_allowlist,
                executor,
                executor_handle,
                stop: postgres.stop_command(&container),
            };
            let started = run_step(
                &postgres.start_command(&container),
                &tool_environment,
                POSTGRES_START_TIMEOUT,
                true,
            )?;
            let port = match started {
                None => Err(NO_TIME.to_owned()),
                Some((true, _, output)) => {
                    postgres_server = gate_tools::started_server(&output);
                    gate_tools::published_port(&output).ok_or_else(|| {
                        format!(
                            "{} did not report its port: {}",
                            postgres.image,
                            last_line(&output)
                        )
                    })
                }
                Some((false, _, output)) => Err(format!(
                    "{} could not start: {}",
                    postgres.image,
                    last_line(&output)
                )),
            };
            match port {
                Err(reason) => unprepared(&mut preparation, "Postgres", &reason),
                Ok(port) => {
                    let database = postgres.environment(port);
                    let mut migrate_environment = tool_environment.clone();
                    migrate_environment.extend(database.iter().cloned());
                    let migrated = match &plan.migrations {
                        None => Ok(()),
                        Some(_) if !preparation.installed.contains(&"sqlx-cli") => {
                            Err("its migrations need sqlx-cli, which was not installed".to_owned())
                        }
                        Some(source) => match run(
                            &format!("cargo sqlx migrate run --source {source}"),
                            &migrate_environment,
                            GATE_TOOL_TIMEOUT,
                        )? {
                            None => Err(NO_TIME.to_owned()),
                            Some((true, _, _)) => Ok(()),
                            // A fresh database that the change's migrations
                            // cannot migrate is the change's failure.
                            Some((false, _, output)) => {
                                preparation.migration_failure = Some(output);
                                Ok(())
                            }
                        },
                    };
                    match migrated {
                        Ok(()) => {
                            environment.extend(database);
                            preparation.postgres = Some(guard);
                        }
                        Err(reason) => unprepared(&mut preparation, "Postgres", &reason),
                    }
                }
            }
        }
    }
    preparation.environment = environment;
    let postgres = preparation.postgres.is_some();
    reporter.step(
        STEP,
        if preparation.unprepared.is_empty() && preparation.migration_failure.is_none() {
            StepStatus::Completed
        } else {
            StepStatus::Failed
        },
        if preparation.migration_failure.is_some() {
            "The repository's migrations failed on a fresh Postgres"
        } else if preparation.unprepared.is_empty() {
            "Prepared the backend gate's pinned tools and Postgres"
        } else {
            "Prepared the backend gate only in part; the gate runs without the missing parts"
        },
        Some(json!({
            "unprepared": preparation.unprepared,
            "postgres": postgres,
            "postgres_server": postgres_server,
            "migrations_failed": preparation.migration_failure.is_some(),
            "duration_ms": started.elapsed().as_millis()
        })),
    )?;
    Ok(preparation)
}

/// Creates a worker-owned tool directory. `shared` makes it writable by the
/// worker's group, for a disposable-VM run user; otherwise only the worker
/// can write it, whatever mode an earlier version left on it.
fn tool_directory(path: &std::path::Path, shared: bool) -> std::io::Result<()> {
    std::fs::create_dir_all(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = if shared { 0o2775 } else { 0o700 };
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))?;
    }
    #[cfg(not(unix))]
    let _ = shared;
    Ok(())
}

fn policy_allows_path(environment_allowlist: &[String]) -> bool {
    environment_allowlist
        .iter()
        .any(|name| name.eq_ignore_ascii_case("PATH"))
}

/// `PATH` for host-run preparation steps and the gate: the run's tool `bin`
/// directory first, then the `PATH` the child would otherwise get.
fn host_gate_path(bin: &std::path::Path, inherit: bool) -> String {
    let rest = inherit
        .then(|| std::env::var("PATH").ok())
        .flatten()
        .filter(|path| !path.is_empty())
        .unwrap_or_else(|| "/usr/local/bin:/usr/bin:/bin".to_owned());
    format!("{}:{rest}", bin.display())
}

/// Removes the gate's disposable Postgres. Best effort, and run even after
/// the run was cancelled: the sandbox goes with the run anyway.
fn stop_ci_gate_postgres(
    app: &AppContext,
    repo: &Repo,
    environment_allowlist: &[String],
    executor: &Executor,
    executor_handle: &ExecutionHandle,
    stop: &str,
) {
    let running = AtomicBool::new(true);
    let _ = executor.captured(
        executor_handle,
        &gate_tools::shell(stop),
        RunCommand {
            args: &[],
            cwd: &repo.root,
            stdin_text: None,
            running: &running,
            timeout: Duration::from_secs(60),
            idle_timeout: None,
            output_is_activity: None,
            max_output_bytes: app.config.max_command_output_bytes as usize,
            environment_allowlist,
            extra_environment: &[],
            limits: Some(child_limits(app, Duration::from_secs(60))),
            max_workspace_bytes: app.config.max_workspace_bytes,
            on_quiet: None,
        },
    );
}

pub(crate) fn dependency_bootstrap_command(
    root: &std::path::Path,
) -> Option<(&'static str, &'static str)> {
    if !root.join("package.json").is_file() {
        return None;
    }
    if root.join("pnpm-lock.yaml").is_file() {
        Some((
            "pnpm",
            "pnpm install --frozen-lockfile --prefer-offline --ignore-scripts",
        ))
    } else if root.join("yarn.lock").is_file() {
        Some((
            "yarn",
            "yarn install --frozen-lockfile --prefer-offline --ignore-scripts",
        ))
    } else if root.join("bun.lock").is_file() || root.join("bun.lockb").is_file() {
        Some(("bun", "bun install --frozen-lockfile --ignore-scripts"))
    } else if root.join("package-lock.json").is_file() || root.join("npm-shrinkwrap.json").is_file()
    {
        Some((
            "npm",
            "npm ci --ignore-scripts --no-audit --no-fund --prefer-offline",
        ))
    } else {
        None
    }
}

/// Makes the repository's Rust toolchain ready before coding, the same way
/// on cloud VMs and in local Docker Sandboxes. See [`rust_toolchain`].
pub(crate) fn prepare_rust_toolchain(
    app: &AppContext,
    reporter: &dyn PreparationLog,
    repo: &Repo,
    running: &AtomicBool,
    policy: PreparationPolicy<'_>,
    executor: &Executor,
    executor_handle: &ExecutionHandle,
) -> Result<RustReadiness> {
    let environment = rust_toolchain::build_environment(&repo.root);
    rust_toolchain::prepare(
        reporter,
        &repo.root,
        executor.externally_isolated(),
        Duration::from_secs(2),
        || {
            executor
                .allow_hosts(
                    executor_handle,
                    rust_toolchain::DOWNLOAD_HOSTS,
                    &repo.root,
                    running,
                )
                .map_err(|error| {
                    RunFailure::InfrastructureTransient {
                        detail: format!("could not allow the Rust download hosts: {error:#}"),
                    }
                    .into()
                })
        },
        |command_text| {
            let output = executor.captured(
                executor_handle,
                command_text,
                RunCommand {
                    args: &[],
                    cwd: &repo.root,
                    stdin_text: None,
                    running,
                    timeout: RUST_TOOLCHAIN_TIMEOUT,
                    idle_timeout: None,
                    output_is_activity: None,
                    max_output_bytes: app.config.max_command_output_bytes as usize,
                    environment_allowlist: policy.environment_allowlist,
                    extra_environment: &environment,
                    limits: Some(child_limits(app, RUST_TOOLCHAIN_TIMEOUT)),
                    max_workspace_bytes: app.config.max_workspace_bytes,
                    on_quiet: None,
                },
            );
            match output {
                Ok(output) => Ok((
                    output.status.success(),
                    combine_output(&output.stdout, &output.stderr),
                )),
                // Neither is the toolchain's failure, and neither is retried.
                Err(error)
                    if error.is::<crate::workspace::WorkspaceLimitExceeded>()
                        || !running.load(Ordering::SeqCst) =>
                {
                    Err(error)
                }
                Err(error) => Ok((false, format!("{error:#}"))),
            }
        },
    )
}

/// Check approved language prerequisites before the first model prompt. These
/// are fixed worker-owned probes, not commands supplied by the manifest.
/// Postgres uses the existing pinned base workflow and isolated preparation;
/// keep the actual DB disposable per gate, not a production connection.
pub(crate) fn check_approved_gate_tooling(ctx: QualityGateContext<'_>) -> Result<()> {
    let policy = ctx.manifest.policy()?;
    let Some(approved) = &policy.quality_gate_policy else {
        return Ok(());
    };
    let mut missing = Vec::new();
    let environment = rust_toolchain::build_environment(&ctx.repo.root);
    for tool in &approved.tooling {
        let probe = match tool.as_str() {
            "rust" => "cargo --version",
            "node" => "node --version",
            "python" => "python --version",
            "go" => "go version",
            "postgres" => {
                // No generic service version or image is in this contract.
                // Refuse rather than infer one or use ambient DATABASE_URL.
                let usable = ctx.app.config.provision_gate_tools
                    && crate::workspace::RunWorkspace::base_commit(&ctx.repo.root).is_some()
                    && crate::workspace::RunWorkspace::base_workflow(&ctx.repo.root).is_some_and(
                        |workflow| {
                            matches!(
                                GatePlan::read(&ctx.repo.root, &workflow).postgres,
                                Some(Ok(_))
                            )
                        },
                    );
                if !usable {
                    missing.push("postgres (no usable pinned disposable database plan)".to_owned());
                }
                continue;
            }
            // Manifest validation refuses unknown names before this point.
            _ => bail!("approved quality gate policy requests unsupported worker tooling"),
        };
        let timeout = Duration::from_secs(policy.timeout_seconds.min(30));
        // Propagate transport, cancellation and timeout from the executor;
        // an unsuccessful exit means the tool is not usable in the sandbox.
        let output = ctx.executor.captured(
            ctx.executor_handle,
            probe,
            RunCommand {
                args: &[],
                cwd: &ctx.repo.root,
                stdin_text: None,
                running: ctx.running,
                timeout,
                idle_timeout: None,
                output_is_activity: None,
                max_output_bytes: ctx.app.config.max_command_output_bytes as usize,
                environment_allowlist: &policy.agent.environment_allowlist,
                extra_environment: &environment,
                limits: Some(child_limits(ctx.app, timeout)),
                max_workspace_bytes: ctx.app.config.max_workspace_bytes,
                on_quiet: None,
            },
        )?;
        if !output.status.success() {
            missing.push(tool.clone());
        }
    }
    let passed = missing.is_empty();
    ctx.reporter.step(
        "approved_gate_tooling",
        if passed {
            StepStatus::Completed
        } else {
            StepStatus::Failed
        },
        if passed {
            "Approved quality gate tooling is available"
        } else {
            "Approved quality gate tooling is unavailable"
        },
        Some(json!({"quality_gate_policy": approved, "missing": missing})),
    )?;
    if !passed {
        let reason = format!("Approved gate tooling unavailable: {}", missing.join(", "));
        report_unstarted_approved_gates(
            ctx.api,
            &ctx.ticket.id,
            &ctx.run.id,
            ctx.reporter,
            &policy,
            &reason,
        );
        return Err(approved_gate_environment_failure("approved_gate_tooling", &reason).into());
    }
    Ok(())
}

#[derive(Clone, Debug)]
enum AgentControl {
    WorkerOwnedCommand(String),
}

impl std::fmt::Display for AgentControl {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::WorkerOwnedCommand(command) => {
                write!(formatter, "agent attempted worker-owned command: {command}")
            }
        }
    }
}

impl std::error::Error for AgentControl {}

/// What an agent session is for.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum AgentSessionKind {
    Implementation,
    Coding,
    /// Repairs a failed required CI check on an already published change.
    CiRepair,
    /// Repairs a failed required local quality gate.
    ValidationRepair,
}

/// How a CI repair session ended.
#[derive(Debug)]
pub(crate) enum CiRepairOutcome {
    /// The agent delivered with the usual evidence; the worker gates and commits it.
    Delivered,
    /// The agent found nothing to fix and changed nothing.
    NoChangeNeeded { summary: String },
}

pub(crate) fn run_agent_prompt(
    context: &AgentContext<'_>,
    prompt: &str,
    image_paths: &[PathBuf],
    step_id: &str,
    message: &str,
) -> Result<Option<UnvalidatedChange>> {
    match run_agent_session(
        context,
        prompt,
        image_paths,
        step_id,
        message,
        AgentSessionKind::Coding,
    )? {
        AgentSession::Delivered(unvalidated) => Ok(unvalidated),
        AgentSession::DeliveredForWorkerGates => Ok(None),
        AgentSession::NoChangeNeeded { .. } => bail!("A repair prompt requires a diff"),
    }
}

/// Runs the session of a Standard site step (AGENT-114): the implementation
/// session of a run, with `context.repo` the site's folder. No gate follows
/// it, since RustGrid builds the site. Whether the agent changed the folder;
/// `false` is the session's own verified no-change outcome.
pub(crate) fn run_site_session(context: &AgentContext<'_>, prompt: &str) -> Result<bool> {
    let provider = context.manifest.policy()?.agent.provider;
    match run_agent_session(
        context,
        prompt,
        &[],
        provider.as_str(),
        &format!("Running {}", provider.display_name()),
        AgentSessionKind::Implementation,
    )? {
        AgentSession::Delivered(_) | AgentSession::DeliveredForWorkerGates => Ok(true),
        AgentSession::NoChangeNeeded { .. } => Ok(false),
    }
}

/// Runs a validation repair session. It may end with no change, and the
/// agent's reason, when the agent finds the gate failure needs none.
fn run_validation_repair_prompt(
    context: &AgentContext<'_>,
    prompt: &str,
    step_id: &str,
    message: &str,
) -> Result<Option<String>> {
    Ok(
        match run_agent_session(
            context,
            prompt,
            &[],
            step_id,
            message,
            AgentSessionKind::ValidationRepair,
        )? {
            AgentSession::Delivered(_) | AgentSession::DeliveredForWorkerGates => None,
            AgentSession::NoChangeNeeded { summary } => Some(summary),
        },
    )
}

/// Runs a CI repair session. Unlike a coding session, it may end with no
/// change when the agent finds the failure needs none.
pub(crate) fn run_ci_repair_prompt(
    context: &AgentContext<'_>,
    prompt: &str,
    step_id: &str,
    message: &str,
) -> Result<CiRepairOutcome> {
    Ok(
        match run_agent_session(
            context,
            prompt,
            &[],
            step_id,
            message,
            AgentSessionKind::CiRepair,
        )? {
            AgentSession::Delivered(_) | AgentSession::DeliveredForWorkerGates => {
                CiRepairOutcome::Delivered
            }
            AgentSession::NoChangeNeeded { summary } => CiRepairOutcome::NoChangeNeeded { summary },
        },
    )
}

enum AgentSession {
    Delivered(Option<UnvalidatedChange>),
    /// The agent declared the implementation complete without current
    /// focused validation, on a route that cannot ask it again: the change
    /// may be committed only if worker gates that ran in full on the final
    /// tree cover it ([`worker_gates_validated`]).
    DeliveredForWorkerGates,
    NoChangeNeeded {
        summary: String,
    },
}

fn run_agent_session(
    context: &AgentContext<'_>,
    prompt: &str,
    image_paths: &[PathBuf],
    step_id: &str,
    message: &str,
    kind: AgentSessionKind,
) -> Result<AgentSession> {
    let policy = context.manifest.policy()?;
    let provider = policy.agent.provider;
    let agent_name = provider.display_name();
    let long_coding_grace = context.mission_class.long_coding_grace(
        policy.quality_gate_policy.is_some(),
        &policy.quality_gates,
        &context.repo.root,
    );
    // Only typed duration fields and the gate-applicability decision enter
    // timeout reporting; agent command/environment fields stay out.
    let explicit_idle_seconds = policy.agent.idle_timeout_seconds;
    let hard_timeout_seconds = policy.timeout_seconds;
    let idle_timeout = idle_duration_from_limits(
        explicit_idle_seconds,
        hard_timeout_seconds,
        long_coding_grace,
        false,
        agent_session_timeout(
            context
                .reporter
                .run_limit(Duration::from_secs(hard_timeout_seconds)),
            context.reporter.run_started(),
            Instant::now(),
        ),
    );
    let externally_isolated = context.executor.externally_isolated();
    let codex_sandbox_mode = if externally_isolated {
        "danger-full-access"
    } else {
        "workspace-write"
    };
    context.reporter.set_phase(RunPhase::Executing);
    if let Some(budget) = context.reporter.time_budget()
        && (kind == AgentSessionKind::CiRepair || step_id.contains("repair"))
    {
        budget.set_phase(BudgetPhase::Repair);
    }
    context.reporter.step(
        step_id,
        StepStatus::Running,
        message,
        Some(json!({
            "idle_timeout_seconds": idle_timeout.as_secs(),
            "max_idle_attempts": AGENT_IDLE_ATTEMPTS,
            "agent_provider": provider.as_str(),
            "codex_sandbox_mode": codex_sandbox_mode,
            "external_isolation": externally_isolated
        })),
    )?;
    let blocked_action = RefCell::new(None);
    let escalation_signal = RefCell::new(None);
    let session_tree = session_start_tree(kind, &context.repo.root)?;
    let mut agent_args = policy.agent_args(externally_isolated, image_paths);
    // The Codex CLI the policy pins for this run's route (AGENT-108); a run
    // without one runs its command as it is.
    if let Some(program) = context.executor.pinned_codex_program(&policy)? {
        agent_args[0] = program;
    }
    let agents_api = provider == AgentProvider::Codex && policy.uses_agents_api();
    if agents_api {
        agents_api_session_allowed(kind, 1, prompt, prompt)?;
    }
    let mut agent_sessions = 0u32;
    // Idle attempts are counted per phase: the completion handoff gets its own.
    let mut idle_attempt = 1u32;
    let mut idle_attempt_limit = AGENT_IDLE_ATTEMPTS;
    let mut in_completion_handoff = false;
    let mut completion_restarts = 0u32;
    // How the last agent process ended when it exited non-zero, for the error.
    let mut agent_exit = None::<AgentProcessExit>;
    // The last error the agent reported in its event stream, to classify a
    // non-zero exit.
    let last_provider_error = RefCell::new(None::<String>);
    let mut retry_of_call_id = None;
    let initial_prompt_tokens = prompt.len().div_ceil(4) as u64;
    let mut accumulated_usage = BudgetUsage {
        initial_prompt_tokens,
        ..BudgetUsage::default()
    };
    let highest_intervention = Cell::new(BudgetStage::Normal);
    let published_feedback = Cell::new(0u32);
    let derived_progress = RefCell::new(HashSet::<String>::new());
    let ownership_interrupts = Cell::new(0u32);
    let ownership_override_reason = RefCell::new(None::<String>);
    let focused_validation = RefCell::new(Vec::<FocusedValidationEvidence>::new());
    let completion_ready = Cell::new(false);
    // The agent's latest completion message that declared the work complete on
    // a committable diff; a silent handoff re-checks it against the tree.
    let last_completion_message = RefCell::new(None::<String>);
    // Reported once per session, so a later session's rejection is visible too.
    let completion_rejection_reported = Cell::new(false);
    // What the latest rejected completion lacked, for the failure a person reads.
    let last_missing_evidence = RefCell::new(Vec::<&'static str>::new());
    // The agent's latest completion message, eligible or not: a later
    // incomplete one replaces an earlier complete one.
    let latest_completion_message = RefCell::new(None::<String>);
    let worker_gates_validate = std::cell::Cell::new(false);
    // Explicit unchanged outcome, provisional until the worker verifies the tree.
    let no_change_declared = RefCell::new(None::<String>);
    let deferred_validation_reason = RefCell::new(None::<String>);
    let started = Instant::now();
    let mut session_prompt = prompt.to_owned();
    match accumulated_usage.stage(context.budget) {
        BudgetStage::Normal => {}
        BudgetStage::Constrained => {
            highest_intervention.set(BudgetStage::Constrained);
            session_prompt.push_str("\n\n");
            session_prompt.push_str(&constrained_prompt(false));
            context.reporter.step(
                &format!("{step_id}_initial_prompt_constrained"),
                StepStatus::Running,
                &format!("Initial prompt reached 70% of its advisory budget; asking {agent_name} to stay focused"),
                Some(json!({"threshold_percent": 70, "usage": accumulated_usage, "action": "advise_initial_session"})),
            )?;
        }
        BudgetStage::FinalizationRequired => {
            highest_intervention.set(BudgetStage::FinalizationRequired);
            session_prompt.push_str("\n\n");
            session_prompt.push_str(&constrained_prompt(true));
            context.reporter.step(
                &format!("{step_id}_initial_prompt_finalization"),
                StepStatus::Running,
                &format!("Initial prompt reached 90% of its advisory budget; asking {agent_name} to minimize additional discovery"),
                Some(json!({"threshold_percent": 90, "usage": accumulated_usage, "action": "advise_initial_session"})),
            )?;
        }
        BudgetStage::HardLimit => {
            highest_intervention.set(BudgetStage::HardLimit);
            session_prompt.push_str("\n\n");
            session_prompt.push_str(&constrained_prompt(true));
            context.reporter.step(
                &format!("{step_id}_initial_prompt_budget_exceeded"),
                StepStatus::Running,
                "Initial prompt exceeded its advisory budget; continuing because task completion takes priority",
                Some(json!({"threshold_percent": 100, "usage": accumulated_usage, "action": "continue_for_correctness"})),
            )?;
        }
    }
    let agents_api = policy.uses_agents_api();
    if agents_api && !context.executor.runs_on_host() {
        bail!(
            "the Agents API runtime runs its exec-server in the run's workspace on this host; this worker's executor isolates runs in a sandbox it cannot reach, so it cannot take this run"
        );
    }
    // The Agents API reports usage per turn; there is no Codex process to
    // export per-call usage.
    let codex_usage = if provider == AgentProvider::Codex && !agents_api {
        match codex_usage_receiver(context) {
            Ok(receiver) => Some(receiver),
            Err(error) => {
                // Without the receiver, Codex reports usage only when its turn
                // ends, which for `codex exec` is the end of the session.
                eprintln!("[warning] Codex per-call usage is unavailable: {error:#}");
                context.reporter.step(
                    &format!("{step_id}_codex_per_call_usage_unavailable"),
                    StepStatus::Running,
                    "Codex per-call usage is unavailable; its consumption will be reported when the session ends",
                    Some(json!({"error": format!("{error:#}"), "fallback": "turn_aggregate"})),
                )?;
                None
            }
        }
    } else {
        None
    };
    // The Agents API route's one prompt: what the first attempt sends.
    let first_session_prompt = session_prompt.clone();
    let agent_succeeded = loop {
        agent_sessions = agent_sessions.saturating_add(1);
        let agent_attempt = agent_sessions;
        if agents_api {
            // Before anything reaches the gateway: the session's one input
            // is this run's first prompt.
            agents_api_session_allowed(
                kind,
                agent_attempt,
                &session_prompt,
                &first_session_prompt,
            )?;
        }
        completion_rejection_reported.set(false);
        let mut stream = AgentStream::new(provider);
        // Each session gets a fresh run-scoped token; the tenant key stays in RustGrid.
        let GatewaySession {
            args: session_args,
            environment: mut gateway_environment,
            agents_api_token,
        } = if policy.uses_model_gateway() {
            model_gateway_session(context, provider, &agent_args, step_id, agent_attempt)?
        } else {
            GatewaySession {
                args: agent_args.clone(),
                environment: Vec::new(),
                agents_api_token: None,
            }
        };
        gateway_environment.extend(playwright_environment(
            context.app,
            context.executor,
            context.executor_handle,
            &context.repo.root,
        ));
        // Exporting usage is not part of the agent's context, so telemetry
        // sizes the session from the arguments without it.
        let command_args = match &codex_usage {
            Some((receiver, address)) => {
                // Usage a previous session exported late belongs to that session.
                receiver.take_calls();
                with_codex_args(session_args.clone(), receiver.codex_args(address))
            }
            None => session_args.clone(),
        };
        let session_started = Instant::now();
        let telemetry = RefCell::new(context.reporter.start_agent_telemetry(
            provider,
            &session_args,
            &session_prompt,
            context.mission_class,
            context.budget,
            step_id,
            agent_attempt,
            retry_of_call_id,
            agents_api_token.as_ref().map(|token| token.model.as_str()),
        ));
        // Codex exports each response's usage about a second after it ends,
        // often while it runs a tool and prints nothing. Reporting it then,
        // instead of at Codex's next line, keeps consumption current over the
        // session as Claude Code's per-message usage is.
        let report_codex_calls = || {
            if let Some((receiver, _)) = &codex_usage {
                for call in receiver.take_calls() {
                    telemetry.borrow_mut().observe_line(&call);
                }
            }
        };
        let mut agent_environment = gateway_environment;
        agent_environment.extend(rust_toolchain::build_environment(&context.repo.root));
        // A repair session never outlasts the run: it gets the time left.
        let agent_timeout = agent_session_timeout(
            context
                .reporter
                .run_limit(Duration::from_secs(hard_timeout_seconds)),
            context.reporter.run_started(),
            Instant::now(),
        );
        let idle_timeout = idle_duration_from_limits(
            explicit_idle_seconds,
            hard_timeout_seconds,
            long_coding_grace,
            in_completion_handoff,
            agent_timeout,
        );
        last_provider_error.replace(None);
        let result = context.executor.streaming(
            context.executor_handle,
            RunCommand {
                args: &command_args,
                cwd: &context.repo.root,
                stdin_text: Some(&session_prompt),
                running: context.running,
                timeout: agent_timeout,
                idle_timeout: Some(idle_timeout),
                output_is_activity: Some(provider.output_is_activity()),
                max_output_bytes: context.app.config.max_command_output_bytes as usize,
                environment_allowlist: &policy.agent.environment_allowlist,
                extra_environment: &agent_environment,
                limits: Some(child_limits(context.app, agent_timeout)),
                max_workspace_bytes: context.app.config.max_workspace_bytes,
                on_quiet: codex_usage.as_ref().map(|_| &report_codex_calls as &dyn Fn()),
            },
            |raw_line| {
                // Only an error the stream ends on explains the exit: an agent
                // that keeps producing events after a transient error (a
                // retried 429, a reconnect) recovered from it.
                if let Some(message) = provider_error_from_line(raw_line) {
                    last_provider_error.replace(Some(message));
                } else if raw_line.trim_start().starts_with('{') {
                    last_provider_error.replace(None);
                }
                for line in stream.translate(raw_line) {
                let line = line.as_str();
                if let Some((receiver, _)) = &codex_usage {
                    // A turn's last response is exported shortly after it ends.
                    let calls = if is_turn_completion(line) {
                        receiver.settle(Instant::now())
                    } else {
                        receiver.take_calls()
                    };
                    for call in calls {
                        telemetry.borrow_mut().observe_line(&call);
                    }
                }
                telemetry.borrow_mut().observe_line(line);
                context.reporter.publish_time_budget_decisions();
                if let Some(command) = attempted_worker_owned_command(line, &policy.quality_gates) {
                    if let Some(reason) = ownership_override_reason.borrow_mut().take()
                        && accumulated_usage
                            .combined_with(telemetry.borrow().budget_usage(
                                initial_prompt_tokens,
                                session_started.elapsed().as_millis().try_into().unwrap_or(u64::MAX),
                            ))
                            .stage(context.budget)
                            == BudgetStage::Normal
                    {
                        context.reporter.step(
                            &format!("{step_id}_ownership_exception"),
                            StepStatus::Running,
                            &format!("{agent_name} used an explicitly justified exceptional validation override"),
                            Some(json!({"command": command, "reason": reason, "override_allowed": true})),
                        )?;
                    } else {
                        return Err(AgentControl::WorkerOwnedCommand(command).into());
                    }
                }
                if let Some((progress_id, progress_message)) = derived_progress_from_line(line)
                    && derived_progress.borrow_mut().insert(progress_id.clone())
                {
                    context.reporter.step(
                        &format!("{step_id}_{progress_id}"),
                        StepStatus::Running,
                        progress_message,
                        Some(json!({"source": "worker_derived"})),
                    )?;
                }
                if let Some(command) = successful_focused_validation_command(
                    line,
                    &policy.quality_gates,
                ) {
                    let source_tree_hash = source_tree_hash(&context.repo.root)?;
                    let evidence = FocusedValidationEvidence {
                        command: command.clone(),
                        source_tree_hash: source_tree_hash.clone(),
                        code_tree_hash: code_tree_hash(&context.repo.root)?,
                    };
                    if !focused_validation.borrow().contains(&evidence) {
                        focused_validation.borrow_mut().push(evidence);
                        context.reporter.step(
                            &format!("{step_id}_focused_validation_passed"),
                            StepStatus::Completed,
                            "Recorded successful focused validation against the current source tree",
                            Some(json!({
                                "command": command,
                                "source_tree_hash": source_tree_hash,
                                "reusable": true
                            })),
                        )?;
                    }
                }
                if let Some(message) = feedback_from_output_line(line) {
                    if let Some(budget) = context.reporter.time_budget() {
                        budget.record_agent_text(&message);
                    }
                    let normalized = message.to_ascii_lowercase();
                    if normalized.contains("focused alternative cannot")
                        || normalized.contains("exceptional override")
                    {
                        ownership_override_reason.replace(Some(message.clone()));
                    }
                    if let Some(action) = blocked_action_from_feedback(&message) {
                        blocked_action.replace(Some(action));
                    }
                    if let Some(signal) = escalation_from_feedback(&message) {
                        escalation_signal.replace(Some(signal));
                    }
                    if should_publish_feedback(&message, published_feedback.get()) {
                        context.reporter.feedback(&message)?;
                        published_feedback.set(published_feedback.get().saturating_add(1));
                    }
                    if is_completion_feedback(&message) {
                        // Every completion message, a no-change one included,
                        // replaces the latest one.
                        latest_completion_message.replace(Some(message.clone()));
                        let changed_paths = context.repo.new_agent_paths(context.baseline)?;
                        let unchanged = match kind {
                            AgentSessionKind::CiRepair => declares_no_change_needed(&message, &changed_paths),
                            AgentSessionKind::ValidationRepair => validation_repair_declines(
                                &message,
                                session_tree.as_deref(),
                                &context.repo.root,
                            )?,
                            AgentSessionKind::Implementation if changed_paths.is_empty() => {
                                verified_declaration(
                                    &message,
                                    &source_tree_hash(&context.repo.root)?,
                                    &focused_validation.borrow(),
                                )
                            }
                            _ => false,
                        };
                        if unchanged {
                            if no_change_declared.replace(Some(message.clone())).is_none() {
                                completion_ready.set(true);
                                context.reporter.step(
                                    &format!("{step_id}_no_change_needed"),
                                    StepStatus::Completed,
                                    &format!("{agent_name} found nothing to fix and changed nothing"),
                                    Some(json!({"outcome": "no_change_needed"})),
                                )?;
                            }
                            continue;
                        }
                        // A later completion with a diff replaces an earlier
                        // no-change one and needs the usual evidence.
                        if no_change_declared.take().is_some() {
                            completion_ready.set(false);
                        }
                        let tree_hash = source_tree_hash(&context.repo.root)?;
                        let readiness = completion_readiness(
                            &message,
                            &changed_paths,
                            &tree_hash,
                            &code_tree_hash(&context.repo.root)?,
                            &focused_validation.borrow(),
                        );
                        last_missing_evidence.replace(readiness.missing.clone());
                        if !readiness.missing.contains(&"committable_diff")
                            && !readiness.missing.contains(&"implementation_complete_declaration")
                        {
                            last_completion_message.replace(Some(message.clone()));
                        }
                        match completion_notice(
                            readiness.ready,
                            &completion_ready,
                            &completion_rejection_reported,
                        ) {
                            CompletionNotice::Ready => {
                                if readiness.validation_mode == "deferred_to_worker" {
                                    deferred_validation_reason
                                        .replace(validation_reason(&message));
                                }
                                context.reporter.step(
                                    &format!("{step_id}_completion_ready"),
                                    StepStatus::Completed,
                                    &format!("{agent_name} supplied complete delivery and validation evidence"),
                                    Some(json!({
                                        "validation_mode": readiness.validation_mode,
                                        "changed_paths": changed_paths,
                                        "source_tree_hash": tree_hash
                                    })),
                                )?;
                            }
                            CompletionNotice::NotReady => {
                                context.reporter.step(
                                    &session_step_id(step_id, "completion_not_ready", agent_attempt),
                                    StepStatus::Running,
                                    &format!("{agent_name} requested completion without the required implementation and validation evidence"),
                                    Some(json!({
                                        "missing": readiness.missing,
                                        "changed_paths": changed_paths,
                                        "source_tree_hash": tree_hash
                                    })),
                                )?;
                            }
                            CompletionNotice::None => {}
                        }
                    }
                }
                // A terminal usage event follows the final agent message. Once completion is
                // accepted, keep draining the stream instead of interrupting it for a budget
                // transition and losing the provider-reported token counts.
                if completion_ready.get() {
                    continue;
                }
                let current = accumulated_usage.combined_with(
                    telemetry.borrow().budget_usage(
                        initial_prompt_tokens,
                        session_started
                            .elapsed()
                            .as_millis()
                            .try_into()
                            .unwrap_or(u64::MAX),
                    ),
                );
                let stage = current.stage(context.budget);
                if stage > highest_intervention.get() {
                    highest_intervention.set(stage);
                    let (stage_name, threshold_percent, message) =
                        budget_advisory(stage).expect("non-normal budget stage has an advisory");
                    context.reporter.step(
                        &format!("{step_id}_budget_{stage_name}"),
                        StepStatus::Running,
                        &format!("{agent_name} {message}"),
                        Some(json!({
                            "threshold_percent": threshold_percent,
                            "usage": current,
                            "action": "continue_active_session"
                        })),
                    )?;
                }
                }
                Ok(())
            },
        );
        // An attempt that did not end on its own (killed at a timeout, a
        // stop, or a worker-owned command) leaves OpenAI's turn running:
        // cancel it, so it spends nothing more. A turn that already ended
        // makes this a no-op.
        if let Some(token) = &agents_api_token
            && !matches!(&result, Ok(exit) if exit.status.success())
        {
            let (observe, binding) = {
                let session = telemetry.borrow();
                (
                    session.permits_interrupted_agents_api_usage(),
                    session.agents_api_root_binding().map(str::to_owned),
                )
            };
            if let Some(line) = cancel_agents_api_turn(
                context,
                token,
                &crate::agents_api::input_key(&context.manifest.run.id),
                observe,
                binding.as_deref(),
            ) {
                telemetry.borrow_mut().observe_line(&line);
            }
        }
        let outcome = match &result {
            Ok(exit) if exit.status.success() => SessionOutcome::Succeeded,
            Ok(_) => SessionOutcome::Failed,
            Err(error) if command::is_timeout(error) || command::is_idle_timeout(error) => {
                SessionOutcome::Timeout
            }
            Err(_) => SessionOutcome::Failed,
        };
        let mut telemetry = telemetry.into_inner();
        telemetry.finish(outcome);
        retry_of_call_id = telemetry.last_model_call_id();
        let session_usage = telemetry.budget_usage(
            initial_prompt_tokens,
            session_started
                .elapsed()
                .as_millis()
                .try_into()
                .unwrap_or(u64::MAX),
        );
        accumulated_usage = accumulated_usage.combined_with(session_usage);
        if agents_api {
            context
                .reporter
                .record_agents_api_token_consumption(telemetry.agents_api_legacy_snapshot());
        } else {
            let delta = telemetry.take_legacy_delta();
            context.reporter.record_token_consumption_delta(delta)?;
        }
        context.reporter.flush_telemetry();
        // A process that exited non-zero after declaring completion may have
        // kept editing, or been killed mid-write, so its earlier completion
        // counts only if the last completion message still passes the same
        // readiness check against the tree as it is now.
        let completion_holds = |exit_succeeded: bool| -> Result<bool> {
            if !completion_ready.get() {
                return Ok(false);
            }
            if kind == AgentSessionKind::Implementation
                && let Some(message) = no_change_declared.borrow().as_ref()
            {
                return Ok(exit_succeeded
                    && context.repo.dirty_paths()?.is_empty()
                    && verified_declaration(
                        message,
                        &source_tree_hash(&context.repo.root)?,
                        &focused_validation.borrow(),
                    ));
            }
            if exit_succeeded {
                return Ok(true);
            }
            if no_change_declared.borrow().is_some() {
                return Ok(context.repo.new_agent_paths(context.baseline)?.is_empty());
            }
            let Some(message) = last_completion_message.borrow().clone() else {
                return Ok(false);
            };
            let changed_paths = context.repo.new_agent_paths(context.baseline)?;
            Ok(completion_readiness(
                &message,
                &changed_paths,
                &source_tree_hash(&context.repo.root)?,
                &code_tree_hash(&context.repo.root)?,
                &focused_validation.borrow(),
            )
            .ready)
        };
        // The Agents API takes one prompt per run, so there a clean exit
        // without complete evidence cannot get a compact restart.
        // An idle timeout there cannot be retried either: the worker cancels
        // the session's one turn when it kills the attempt.
        let one_prompt = one_prompt_route(agents_api);
        let missing_now = if one_prompt
            && result
                .as_ref()
                .map_or_else(command::is_idle_timeout, |_| true)
        {
            missing_completion_evidence(
                latest_completion_message.borrow().as_deref(),
                &context.repo.new_agent_paths(context.baseline)?,
                &source_tree_hash(&context.repo.root)?,
                &code_tree_hash(&context.repo.root)?,
                &focused_validation.borrow(),
            )
        } else {
            None
        };
        match result {
            Ok(exit) => match exited_session_action(
                exit.status.success(),
                completion_holds(exit.status.success())?,
                escalation_signal.borrow().is_some(),
                completion_restarts,
                !one_prompt,
                only_validation_missing(missing_now.as_deref()),
            ) {
                ExitedSessionAction::ProceedToGates => break true,
                ExitedSessionAction::ProceedDespiteFailedExit => {
                    let exit = AgentProcessExit::new(
                        agent_name,
                        exit.status,
                        &exit.stderr,
                        last_provider_error.borrow().as_deref(),
                    );
                    eprintln!("[warning] {}", exit.log_message());
                    context.reporter.step(
                        &format!("{step_id}_exit_after_completion"),
                        StepStatus::Completed,
                        &format!(
                            "{agent_name} exited with {} after completing; continuing with runner-owned quality gates",
                            exit.exit_code.map_or_else(
                                || exit.exit_description(),
                                |code| format!("code {code}")
                            )
                        ),
                        Some(json!({
                            "severity": "warning",
                            "action": "worker_gates",
                            "exit": exit.details()
                        })),
                    )?;
                    break true;
                }
                ExitedSessionAction::DeferValidationToGates => {
                    worker_gates_validate.set(true);
                    context.reporter.step(
                        &format!("{step_id}_validation_deferred_to_gates"),
                        StepStatus::Completed,
                        &format!("{agent_name} declared the implementation complete without current focused validation; this route takes one prompt per run, so the worker's quality gates validate the change"),
                        Some(json!({
                            "validation_mode": "deferred_to_worker",
                            "deferred_by": "worker",
                            "missing": missing_now,
                            "changed_paths": context.repo.new_agent_paths(context.baseline)?,
                            "action": "worker_gates"
                        })),
                    )?;
                    break true;
                }
                ExitedSessionAction::EndWithoutFollowUp => {
                    let missing = missing_now
                        .as_deref()
                        .map(|missing| missing.join(", "))
                        .unwrap_or_else(|| "a completion message with committable_diff and implementation_complete_declaration".to_owned());
                    return Err(RunFailure::HumanIntervention {
                        action: format!(
                            "{agent_name} ended its session without complete delivery evidence (missing: {missing}). This route (the OpenAI Agents API) takes one prompt per run, so the worker cannot ask it again. Nothing was committed or published. Only a worker that keeps its workspace (a local or retained sandbox) still has the work; a disposable hosted VM is destroyed with it when the run ends. Review it there if it exists, or run the ticket again"
                        ),
                    }
                    .into());
                }
                ExitedSessionAction::RestartForEvidence => {
                    completion_restarts = completion_restarts.saturating_add(1);
                    session_prompt = compact_handoff_prompt(
                        context,
                        "The previous session exited without complete delivery evidence. Inspect the existing implementation, resolve anything incomplete, perform one focused validation when applicable, and return the required structured completion lines.",
                        &focused_validation.borrow(),
                        accumulated_usage,
                    )?;
                    idle_attempt = 1;
                    idle_attempt_limit = COMPLETION_HANDOFF_IDLE_ATTEMPTS;
                    in_completion_handoff = true;
                    context.reporter.step(
                        &session_step_id(step_id, "completion_retry", agent_sessions),
                        StepStatus::Running,
                        "Restarting with a compact handoff to obtain complete delivery evidence",
                        Some(json!({"agent_sessions_completed": agent_sessions})),
                    )?;
                    continue;
                }
                ExitedSessionAction::Fail => {
                    if !exit.status.success() {
                        let exit = AgentProcessExit::new(
                            agent_name,
                            exit.status,
                            &exit.stderr,
                            last_provider_error.borrow().as_deref(),
                        );
                        eprintln!("[warning] {}", exit.log_message());
                        agent_exit = Some(exit);
                    }
                    break false;
                }
            },
            Err(error) => {
                if let Some(control) = error.downcast_ref::<AgentControl>().cloned() {
                    match control {
                        AgentControl::WorkerOwnedCommand(command) => {
                            let attempts = ownership_interrupts.get().saturating_add(1);
                            ownership_interrupts.set(attempts);
                            context.reporter.step(
                            &format!("{step_id}_ownership_override_{attempts}"),
                            StepStatus::Running,
                            &format!("Stopped a {agent_name} attempt before a worker-owned full command could duplicate deterministic validation"),
                            Some(json!({"command": command, "override_allowed": false, "action": "compact_restart"})),
                        )?;
                            if attempts >= 2 {
                                return Err(RunFailure::HumanIntervention {
                                    action: format!(
                                        "{agent_name} repeatedly attempted worker-owned full validation command `{command}` after being told the worker runs it. Review the run's last agent message, then run the ticket again"
                                    ),
                                }
                                .into());
                            }
                            completion_restarts = restarts_after_ownership_interrupt(
                                completion_restarts,
                                in_completion_handoff,
                            );
                            session_prompt = compact_handoff_prompt(
                                context,
                                &format!(
                                    "Do not run `{command}` or any full repository gate; the worker owns it. Complete the implementation and use one focused validation that targets the changed code."
                                ),
                                &focused_validation.borrow(),
                                accumulated_usage,
                            )?;
                        }
                    }
                    continue;
                }
                if !command::is_idle_timeout(&error) {
                    return Err(error);
                }
                if one_prompt {
                    let idle_seconds = idle_timeout.as_secs();
                    match one_prompt_silent_action(missing_now.as_deref()) {
                        OnePromptSilentAction::Deliver => {
                            // The latest completion decides whether the agent
                            // itself deferred validation to the worker.
                            let latest = latest_completion_message
                                .borrow()
                                .clone()
                                .unwrap_or_default();
                            let readiness = completion_readiness(
                                &latest,
                                &context.repo.new_agent_paths(context.baseline)?,
                                &source_tree_hash(&context.repo.root)?,
                                &code_tree_hash(&context.repo.root)?,
                                &focused_validation.borrow(),
                            );
                            deferred_validation_reason.replace(
                                (readiness.validation_mode == "deferred_to_worker")
                                    .then(|| validation_reason(&latest))
                                    .flatten(),
                            );
                            context.reporter.step(
                                &format!("{step_id}_silent_after_completion"),
                                StepStatus::Completed,
                                &format!("{agent_name} supplied complete delivery evidence, then produced no output; continuing with runner-owned quality gates"),
                                Some(json!({
                                    "idle_timeout_seconds": idle_seconds,
                                    "action": "worker_gates"
                                })),
                            )?;
                            break true;
                        }
                        OnePromptSilentAction::WorkerGates => {
                            worker_gates_validate.set(true);
                            context.reporter.step(
                                &format!("{step_id}_validation_deferred_to_gates"),
                                StepStatus::Completed,
                                &format!("{agent_name} declared the implementation complete without current focused validation, then produced no output; this route takes one prompt per run, so the worker's quality gates validate the change"),
                                Some(json!({
                                    "validation_mode": "deferred_to_worker",
                                    "deferred_by": "worker",
                                    "missing": missing_now,
                                    "idle_timeout_seconds": idle_seconds,
                                    "changed_paths": context.repo.new_agent_paths(context.baseline)?,
                                    "action": "worker_gates"
                                })),
                            )?;
                            break true;
                        }
                        OnePromptSilentAction::EndForPerson(missing) => {
                            return Err(RunFailure::HumanIntervention {
                                action: format!(
                                    "{agent_name} produced no output for {idle_seconds} seconds, and its latest completion message lacked {}. This route (the OpenAI Agents API) takes one prompt per run and its turn was cancelled, so the worker cannot restart it. Nothing was committed or published. Only a worker that keeps its workspace (a local or retained sandbox) still has the work; a disposable hosted VM is destroyed with it when the run ends. Review it there if it exists, or run the ticket again",
                                    missing.join(", ")
                                ),
                            }
                            .into());
                        }
                        OnePromptSilentAction::Fail => {
                            context.reporter.step(
                                &format!("{step_id}_idle_not_retried"),
                                StepStatus::Failed,
                                &format!("{agent_name} produced no output for {idle_seconds} seconds before any completion message; this route takes one prompt per run and its turn was cancelled, so it is not retried"),
                                Some(json!({"idle_timeout_seconds": idle_seconds})),
                            )?;
                            return Err(error);
                        }
                    }
                }
                // A silent handoff may go no further than a handoff that exits
                // cleanly: the agent's last completion message must pass the same
                // readiness check against the tree as it is now. Ordinary coding
                // sessions skip the fingerprinting and just retry.
                let handoff_completion = if in_completion_handoff {
                    last_completion_message.borrow().clone()
                } else {
                    None
                };
                let (changed_paths, completion_still_ready, deferred_reason) =
                    match handoff_completion.as_deref() {
                        Some(message) => {
                            let changed_paths = context.repo.new_agent_paths(context.baseline)?;
                            let readiness = completion_readiness(
                                message,
                                &changed_paths,
                                &source_tree_hash(&context.repo.root)?,
                                &code_tree_hash(&context.repo.root)?,
                                &focused_validation.borrow(),
                            );
                            let deferred_reason = (readiness.validation_mode
                                == "deferred_to_worker")
                                .then(|| validation_reason(message))
                                .flatten();
                            (changed_paths, readiness.ready, deferred_reason)
                        }
                        None => (Vec::new(), false, None),
                    };
                match silent_session_action(
                    idle_attempt,
                    idle_attempt_limit,
                    handoff_completion.is_some(),
                    completion_still_ready,
                ) {
                    SilentSessionAction::Retry { attempt } => {
                        idle_attempt = attempt;
                        let delay = Duration::from_secs(u64::from(attempt - 1) * 2);
                        context.reporter.step(
                            &format!("{step_id}_idle_retry"),
                            StepStatus::Running,
                            &format!(
                                "{agent_name} stopped producing output; restarting ephemeral attempt {attempt} of {idle_attempt_limit} in {}s",
                                delay.as_secs()
                            ),
                            Some(json!({
                                "attempt": attempt,
                                "max_attempts": idle_attempt_limit,
                                "idle_timeout_seconds": idle_timeout.as_secs()
                            })),
                        )?;
                        thread::sleep(delay);
                        session_prompt = compact_handoff_prompt(
                            context,
                            &constrained_prompt(false),
                            &focused_validation.borrow(),
                            accumulated_usage,
                        )?;
                        continue;
                    }
                    SilentSessionAction::ProceedToGates => {
                        if deferred_reason.is_some() {
                            deferred_validation_reason.replace(deferred_reason);
                        }
                        context.reporter.step(
                            &format!("{step_id}_completion_handoff_silent"),
                            StepStatus::Completed,
                            &format!("{agent_name} declared the work complete and its completion handoff produced no output; continuing with runner-owned quality gates"),
                            Some(json!({
                                "idle_timeout_seconds": idle_timeout.as_secs(),
                                "changed_paths": changed_paths,
                                "action": "worker_gates"
                            })),
                        )?;
                        break true;
                    }
                    SilentSessionAction::RetainCompletedWork => {
                        return Err(RunFailure::HumanIntervention {
                            action: format!(
                                "{agent_name} declared the implementation complete, but its completion handoff produced no output for {} seconds and no current focused validation covers the change. Nothing was committed or published. Only a worker that keeps its workspace (a local or retained sandbox) still has the completed work; a disposable hosted VM is destroyed with it when the run ends. Review and recover it there if it exists, or run the ticket again with metadata.resume_from_run_id",
                                idle_timeout.as_secs()
                            ),
                        }
                        .into());
                    }
                    SilentSessionAction::Fail => return Err(error),
                }
            }
        }
    };
    if let Some(signal) = escalation_signal.into_inner() {
        let verdict = match context.manifest.architecture.as_ref() {
            Some(architecture) => architecture.agent_escalation(signal)?,
            None => bail!(
                "{agent_name} requested an architecture escalation but the project has no architecture contract"
            ),
        };
        enforce_architecture(
            context,
            step_id,
            &format!("{agent_name} plan check"),
            verdict,
        )?;
    }
    if let Some(action) = blocked_action.into_inner() {
        if is_validation_only_blocker(&action)
            && policy.quality_gates.iter().any(|gate| gate.required)
        {
            context.reporter.step(
                &format!("{step_id}_validation_handoff"),
                StepStatus::Completed,
                &format!("{agent_name} could not complete local validation; continuing with runner-owned quality gates"),
                Some(json!({"reported_action": action})),
            )?;
        } else {
            return Err(RunFailure::HumanIntervention { action }.into());
        }
    }
    if !agent_succeeded {
        match agent_exit {
            Some(exit) => return Err(exit.into()),
            None => {
                return Err(RunFailure::HumanIntervention {
                    action: missing_evidence_action(
                        agent_name,
                        agent_sessions,
                        &last_missing_evidence.borrow(),
                    ),
                }
                .into());
            }
        }
    }
    if let Some(message) = no_change_declared.into_inner() {
        if checkout_changed_since(session_tree.as_deref(), &context.repo.root, || {
            context.repo.new_agent_paths(context.baseline)
        })? {
            bail!("The checkout changed after the no-change declaration");
        }
        context.reporter.step(
            step_id,
            StepStatus::Completed,
            &format!("{agent_name} finished without changes"),
            Some(json!({
                "outcome": "no_change_needed",
                "usage": accumulated_usage,
                "agent_sessions": agent_sessions,
                "duration_ms": started.elapsed().as_millis()
            })),
        )?;
        return Ok(AgentSession::NoChangeNeeded {
            summary: no_change_summary(&message),
        });
    }
    if let Some(architecture) = context.manifest.architecture.as_ref() {
        let paths = context.repo.new_agent_paths(context.baseline)?;
        let verdict = architecture.check_paths(paths.iter().map(String::as_str));
        enforce_architecture(context, step_id, "worker diff check", verdict)?;
        context.reporter.step(
            &format!("{step_id}_architecture_check"),
            StepStatus::Completed,
            "Changed paths stay inside the ticket's architecture boundaries",
            Some(json!({
                "architecture_version": architecture.version,
                "ticket_boundary_ids": architecture.ticket_boundary_ids,
                "changed_paths": paths.len()
            })),
        )?;
    }
    context.reporter.step(
        step_id,
        StepStatus::Completed,
        &format!("{agent_name} iteration finished successfully"),
        Some(json!({
            "usage": accumulated_usage,
            "budget": context.budget,
            "agent_sessions": agent_sessions,
            "model_inference_turns": accumulated_usage.inference_turns,
            "duration_ms": started.elapsed().as_millis()
        })),
    )?;
    if worker_gates_validate.get() {
        return Ok(AgentSession::DeliveredForWorkerGates);
    }
    let Some(reason) = deferred_validation_reason.into_inner() else {
        return Ok(AgentSession::Delivered(None));
    };
    let changed_paths = context.repo.new_agent_paths(context.baseline)?;
    let gates = policy
        .quality_gates
        .iter()
        .map(|gate| expanded_gate_command(&context.repo.root, &gate.command))
        .collect::<Vec<_>>();
    let uncovered_paths = uncovered_by_gates(&changed_paths, &gates);
    if uncovered_paths.is_empty() {
        return Ok(AgentSession::Delivered(None));
    }
    let unvalidated = UnvalidatedChange {
        reason,
        uncovered_paths,
    };
    context.reporter.step(
        &format!("{step_id}_validation_not_covered"),
        StepStatus::Completed,
        &unvalidated.note(),
        Some(json!({
            "validation_mode": "deferred_to_worker",
            "reason": unvalidated.reason,
            "uncovered_paths": unvalidated.uncovered_paths,
            "quality_gates": policy.quality_gates.iter().map(|gate| &gate.command).collect::<Vec<_>>()
        })),
    )?;
    Ok(AgentSession::Delivered(Some(unvalidated)))
}

/// Obtains a run-scoped RustGrid model gateway token for one agent session and
/// returns the session's command line and gateway environment. RustGrid holds
/// the tenant's provider key and attaches it server-side, so the worker and
/// sandbox only ever see the short-lived token.
fn model_gateway_session(
    context: &AgentContext<'_>,
    provider: AgentProvider,
    agent_args: &[String],
    step_id: &str,
    agent_attempt: u32,
) -> Result<GatewaySession> {
    let agent_name = provider.display_name();
    let token = match context
        .api
        .issue_model_gateway_token(&context.manifest.run.id)
    {
        Ok(token) => token,
        Err(error) if api::is_missing_provider_connection(&error) => {
            return Err(RunFailure::HumanIntervention {
                action: format!(
                    "Connect a valid {} API key in RustGrid (AI provider connections) before running {agent_name} on this model, then retry",
                    provider_key_name(provider)
                ),
            }
            .into());
        }
        Err(error) => return Err(error.context("could not obtain a RustGrid model gateway token")),
    };
    if !provider
        .gateway_vendors()
        .contains(&token.provider.as_str())
    {
        bail!(
            "RustGrid issued a {} model gateway token for a {agent_name} run",
            token.provider
        );
    }
    // The session's settings and reported vendor follow the gateway path, so
    // it must route to the token's vendor.
    if crate::agent::gateway_vendor_of_base_url(&token.base_path) != Some(token.provider.as_str()) {
        bail!(
            "RustGrid issued a {} model gateway token for the gateway path {}",
            token.provider,
            token.base_path
        );
    }
    if agent_attempt == 1 {
        context.reporter.step(
            &format!("{step_id}_model_gateway"),
            StepStatus::Completed,
            &format!(
                "{agent_name} reaches {} through the RustGrid model gateway",
                crate::agent::vendor_display_name(&token.provider)
            ),
            Some(json!({
                "provider": token.provider,
                "model": token.model,
                "expires_at": token.expires_at
            })),
        )?;
    }
    let base_url = context.api.model_gateway_base_url(&token);
    let policy = context.manifest.policy()?;
    if provider == AgentProvider::Codex && policy.uses_agents_api() {
        if token.provider != "openai" {
            bail!(
                "RustGrid issued a {} model gateway token for an OpenAI Agents API run",
                token.provider
            );
        }
        let exec_server = policy
            .agent
            .exec_server_command
            .as_deref()
            .context("the Agents API runtime requires an exec-server command")?;
        return Ok(GatewaySession {
            args: crate::agents_api::session_args()?,
            environment: crate::agents_api::session_environment(
                &context.api.agents_api_gateway_url(),
                &token,
                &crate::agents_api::input_key(&context.manifest.run.id),
                exec_server,
            ),
            agents_api_token: Some(token),
        });
    }
    Ok(match provider {
        AgentProvider::Claude => GatewaySession {
            args: agent_args.to_vec(),
            environment: gateway_environment(&base_url, &token),
            agents_api_token: None,
        },
        AgentProvider::Codex => GatewaySession {
            args: codex_gateway_args(agent_args, &base_url, &token.model),
            environment: codex_gateway_environment(&token),
            agents_api_token: None,
        },
        AgentProvider::Gemini => GatewaySession {
            args: gemini_gateway_args(agent_args, &token.model),
            environment: gemini_gateway_environment(&base_url, &token),
            agents_api_token: None,
        },
    })
}

/// On the OpenAI Agents API route a run sends one prompt: its
/// implementation session's first, or that same prompt again (a restarted
/// worker; an idle timeout is never retried there). A repair session, or a later attempt with another
/// prompt, ends the run for a person before anything reaches the gateway.
fn agents_api_session_allowed(
    kind: AgentSessionKind,
    agent_attempt: u32,
    prompt: &str,
    first_prompt: &str,
) -> Result<()> {
    let reason = match kind {
        AgentSessionKind::Implementation if agent_attempt <= 1 || prompt == first_prompt => {
            return Ok(());
        }
        AgentSessionKind::Implementation => "a follow-up prompt after the run's first",
        AgentSessionKind::Coding => "a repair prompt",
        AgentSessionKind::CiRepair => "a CI repair prompt",
        AgentSessionKind::ValidationRepair => "a validation repair prompt",
    };
    Err(crate::agents_api::repair_unsupported(reason))
}

/// Cancels the run's active Agents API turn after an interrupted attempt.
/// Best effort: RustGrid also cancels and deletes the session when the run
/// ends.
fn cancel_agents_api_turn(
    context: &AgentContext<'_>,
    token: &ModelGatewayToken,
    input_key: &str,
    observe: bool,
    expected_root_binding: Option<&str>,
) -> Option<String> {
    let gateway = match crate::agents_api::Gateway::new(
        &context.api.agents_api_gateway_url(),
        &token.token,
    ) {
        Ok(gateway) => gateway,
        Err(error) => {
            eprintln!("[warning] could not cancel the Agents API turn: {error}");
            return None;
        }
    };
    let (cancelled, observation) = gateway.cancel_and_observe_usage(
        &format!("{input_key}-cancel"),
        observe,
        expected_root_binding,
    );
    if let Err(error) = cancelled {
        eprintln!("[warning] could not cancel the Agents API turn: {error}");
    }
    observation
}

/// Starts the receiver for Codex's per-response usage and resolves how Codex
/// reaches it. Without it Codex still reports each turn's aggregate, so a
/// failure here only costs the per-call detail.
fn codex_usage_receiver(context: &AgentContext<'_>) -> Result<(CodexUsageReceiver, String)> {
    let receiver = CodexUsageReceiver::start()?;
    let address = context.executor.worker_service_address(
        context.executor_handle,
        &context.repo.root,
        context.running,
        receiver.port(),
    )?;
    Ok((receiver, address))
}

/// Inserts Codex configuration overrides before the stdin prompt marker.
fn with_codex_args(mut args: Vec<String>, overrides: Vec<String>) -> Vec<String> {
    let insertion = args
        .iter()
        .position(|part| part == "-")
        .unwrap_or(args.len());
    args.splice(insertion..insertion, overrides);
    args
}

fn is_turn_completion(line: &str) -> bool {
    line.contains("\"turn.completed\"")
        && serde_json::from_str::<serde_json::Value>(line)
            .is_ok_and(|event| event["type"] == "turn.completed")
}

/// One agent session's command line and run-scoped gateway environment.
struct GatewaySession {
    args: Vec<String>,
    environment: Vec<(String, String)>,
    /// The attempt's token on the Agents API runtime, to cancel its turn.
    agents_api_token: Option<ModelGatewayToken>,
}

/// The vendors whose key the tenant connects in RustGrid for the agent; the
/// model catalog decides which one a run needs.
const fn provider_key_name(provider: AgentProvider) -> &'static str {
    match provider {
        AgentProvider::Codex => "OpenAI or xAI",
        AgentProvider::Claude => "Anthropic",
        AgentProvider::Gemini => "Google",
    }
}

/// Gemini CLI runs the token's model when the signed command names none; the
/// gateway rejects every other model.
fn gemini_gateway_args(args: &[String], model: &str) -> Vec<String> {
    let mut command = args.to_vec();
    if !command
        .iter()
        .any(|part| matches!(part.as_str(), "--model" | "-m") || part.starts_with("--model="))
    {
        command.extend(["--model".to_owned(), model.to_owned()]);
    }
    command
}

/// Gemini CLI environment for the gateway. Gemini CLI sends Gemini API
/// requests to `GOOGLE_GEMINI_BASE_URL` with the run-scoped token as its
/// `x-goog-api-key`. The auth override pins API-key auth, so it never falls
/// back to a Google account login and writes no key to its settings, and the
/// workspace is trusted for this session only (the sandbox is the boundary).
fn gemini_gateway_environment(base_url: &str, token: &ModelGatewayToken) -> Vec<(String, String)> {
    vec![
        ("GOOGLE_GEMINI_BASE_URL".to_owned(), base_url.to_owned()),
        ("GEMINI_API_KEY".to_owned(), token.token.clone()),
        (
            "GEMINI_CLI_AUTH_OVERRIDE".to_owned(),
            "gemini-api-key".to_owned(),
        ),
        ("GEMINI_CLI_TRUST_WORKSPACE".to_owned(), "true".to_owned()),
    ]
}

/// Codex environment for the gateway: only the run-scoped token, read by the
/// worker-owned `rustgrid_gateway` model provider.
fn codex_gateway_environment(token: &ModelGatewayToken) -> Vec<(String, String)> {
    vec![(CODEX_GATEWAY_TOKEN_ENV.to_owned(), token.token.clone())]
}

/// Claude Code environment for the gateway. Every model alias resolves to the
/// run's signed model, because the gateway rejects any other model.
fn gateway_environment(base_url: &str, token: &ModelGatewayToken) -> Vec<(String, String)> {
    let mut environment = vec![
        ("ANTHROPIC_BASE_URL".to_owned(), base_url.to_owned()),
        ("ANTHROPIC_AUTH_TOKEN".to_owned(), token.token.clone()),
        (
            "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC".to_owned(),
            "1".to_owned(),
        ),
    ];
    for alias in [
        "ANTHROPIC_DEFAULT_OPUS_MODEL",
        "ANTHROPIC_DEFAULT_SONNET_MODEL",
        "ANTHROPIC_DEFAULT_HAIKU_MODEL",
        "ANTHROPIC_SMALL_FAST_MODEL",
        "CLAUDE_CODE_SUBAGENT_MODEL",
    ] {
        environment.push((alias.to_owned(), token.model.clone()));
    }
    environment
}

/// Raises (or reuses) an architecture escalation and blocks the run until an
/// architect resolves it. Returns `Ok` only when the plan stays in bounds.
fn enforce_architecture(
    context: &AgentContext<'_>,
    step_id: &str,
    source: &str,
    verdict: PlanVerdict,
) -> Result<()> {
    let (escalation_id, subject) = match verdict {
        PlanVerdict::WithinBoundaries => return Ok(()),
        PlanVerdict::Forbidden(action) => {
            context.reporter.step(
                &format!("{step_id}_architecture_check"),
                StepStatus::Failed,
                "Changes touch read-only protected paths",
                Some(json!({"source": source, "action": action})),
            )?;
            return Err(RunFailure::HumanIntervention { action }.into());
        }
        PlanVerdict::AwaitingEscalation(id) => (id, None),
        PlanVerdict::Escalate(request) => {
            context.reporter.step(
                &format!("{step_id}_architecture_escalation"),
                StepStatus::Running,
                if request.guardrail_ids.is_empty() {
                    "Raising an architecture escalation instead of crossing a boundary"
                } else {
                    "Raising an architecture escalation instead of doing work an ask guardrail covers"
                },
                Some(json!({"source": source, "request": request})),
            )?;
            match raise_escalation(context.api, &context.manifest.run.id, &request)? {
                Raised::Escalation(id) => (id, Some(request.subject())),
                Raised::Refused { action, error } => {
                    context.reporter.step(
                        &format!("{step_id}_architecture_escalation"),
                        StepStatus::Failed,
                        "RustGrid did not take the guardrail escalation",
                        Some(json!({
                            "source": source,
                            "request": request,
                            "action": action,
                            "error": error,
                        })),
                    )?;
                    return Err(RunFailure::HumanIntervention { action }.into());
                }
            }
        }
    };
    context.reporter.step(
        &format!("{step_id}_architecture_escalation"),
        StepStatus::Completed,
        &format!("Architecture escalation {escalation_id} awaits an architect"),
        Some(json!({"source": source, "escalation_id": escalation_id})),
    )?;
    Err(RunFailure::HumanIntervention {
        action: escalation_wait_action(&escalation_id, subject.as_deref()),
    }
    .into())
}

/// What became of raising an architecture escalation.
#[derive(Debug, Eq, PartialEq)]
enum Raised {
    /// RustGrid raised it (or replayed it) under this id.
    Escalation(String),
    /// RustGrid refused a guardrail escalation for a reason a person must act
    /// on, such as a server that predates guardrail escalations.
    Refused { action: String, error: String },
}

/// Raises the escalation. A refusal of its guardrails becomes
/// [`Raised::Refused`] with a plain explanation, so the run says it could not
/// escalate instead of failing with a bare 4xx; any other failure is returned
/// as it is.
fn raise_escalation(
    api: &RustGridClient,
    run_id: &str,
    request: &EscalationRequest,
) -> Result<Raised> {
    match api.raise_architecture_escalation(run_id, request) {
        Ok(escalation) => Ok(Raised::Escalation(escalation.id)),
        Err(error) => match api::guardrail_escalation_refusal(&error, request) {
            Some(action) => Ok(Raised::Refused {
                action,
                error: format!("{error:#}"),
            }),
            None => Err(error),
        },
    }
}

/// What a run blocked on an architecture escalation waits for. The run ends
/// failed with the escalation open, which RustGrid shows as waiting for an
/// architect; approving with `rerun` starts the ticket again, and the rerun's
/// manifest carries the decision.
fn escalation_wait_action(escalation_id: &str, subject: Option<&str>) -> String {
    match subject {
        Some(subject) => format!(
            "An architect must resolve architecture escalation {escalation_id} ({subject}) before this ticket can go ahead; the run waits for an architect, and a rerun receives the decision"
        ),
        None => format!(
            "An architect must resolve architecture escalation {escalation_id} before this ticket can cross the requested boundaries or do the work its guardrails cover; the run waits for an architect, and a rerun receives the decision"
        ),
    }
}

fn constrained_prompt(finalization: bool) -> String {
    if finalization {
        "The mission budget is nearly exhausted. Continue from the existing workspace. Do not perform additional discovery unless required to avoid an incorrect change. Finalize the smallest correct implementation, run at most one focused validation command, inspect the changed files, and return a concise summary ending with RUSTGRID_AGENT_STATUS: COMPLETED. Do not run full repository gates; the RustGrid worker owns them.".into()
    } else {
        "You are approaching the mission execution budget. Continue from the existing workspace. Stop broad exploration. Use the files already identified, complete the smallest correct implementation, run one focused validation, inspect the diff, and finish. Do not run full repository gates; the RustGrid worker owns them.".into()
    }
}

fn budget_advisory(stage: BudgetStage) -> Option<(&'static str, u8, &'static str)> {
    match stage {
        BudgetStage::Normal => None,
        BudgetStage::Constrained => Some((
            "constrained",
            70,
            "reached 70% of an advisory execution budget; continuing the active session",
        )),
        BudgetStage::FinalizationRequired => Some((
            "finalization",
            90,
            "reached 90% of an advisory execution budget; continuing toward a validated result",
        )),
        BudgetStage::HardLimit => Some((
            "exceeded",
            100,
            "exceeded an advisory execution budget; continuing because task completion takes priority",
        )),
    }
}

#[derive(Debug, Eq, PartialEq)]
struct CompletionReadiness {
    ready: bool,
    missing: Vec<&'static str>,
    validation_mode: &'static str,
}

#[derive(Debug, Eq, PartialEq)]
enum CompletionNotice {
    Ready,
    NotReady,
    None,
}

/// Whether passing evidence covers the current tree. Evidence stays current when
/// every path changed since it was recorded is documentation-only.
fn has_current_validation(
    focused_validation: &[FocusedValidationEvidence],
    source_tree_hash: &str,
    code_tree_hash: &str,
) -> bool {
    focused_validation.iter().any(|evidence| {
        evidence.source_tree_hash == source_tree_hash || evidence.code_tree_hash == code_tree_hash
    })
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ExitedSessionAction {
    /// The session exited cleanly with complete evidence or an escalation.
    ProceedToGates,
    /// The agent supplied complete delivery and validation evidence before
    /// its process exited non-zero: keep the work, warn, and let the gates
    /// decide whether it is published.
    ProceedDespiteFailedExit,
    /// A clean exit without complete evidence gets one compact restart.
    RestartForEvidence,
    /// On a route that takes one prompt per run (the Agents API), a clean
    /// exit with a committable diff and a completion declaration, missing
    /// only its focused validation: the worker's quality gates validate it,
    /// as when the agent defers validation to the worker itself.
    DeferValidationToGates,
    /// On a route that takes one prompt per run, a clean exit missing other
    /// evidence: no follow-up prompt can be sent, so a person decides.
    EndWithoutFollowUp,
    Fail,
}

/// What to do after an agent session's process exited. `follow_up_allowed`
/// is false on a route that takes one prompt per run (the Agents API);
/// `only_validation_missing` is whether the last completion message, checked
/// against the tree as it is now, lacks nothing but focused validation.
fn exited_session_action(
    exit_succeeded: bool,
    completion_ready: bool,
    escalation_requested: bool,
    completion_restarts: u32,
    follow_up_allowed: bool,
    only_validation_missing: bool,
) -> ExitedSessionAction {
    match (exit_succeeded, completion_ready) {
        (true, true) => ExitedSessionAction::ProceedToGates,
        (false, true) => ExitedSessionAction::ProceedDespiteFailedExit,
        (true, false) if escalation_requested => ExitedSessionAction::ProceedToGates,
        (true, false) if !follow_up_allowed && only_validation_missing => {
            ExitedSessionAction::DeferValidationToGates
        }
        (true, false) if !follow_up_allowed => ExitedSessionAction::EndWithoutFollowUp,
        (true, false) if completion_restarts < 1 => ExitedSessionAction::RestartForEvidence,
        _ => ExitedSessionAction::Fail,
    }
}

/// The evidence missing from `message`, the agent's last completion message,
/// checked against the tree as it is now; `None` without such a message.
fn missing_completion_evidence(
    message: Option<&str>,
    changed_paths: &[String],
    source_tree_hash: &str,
    code_tree_hash: &str,
    focused_validation: &[FocusedValidationEvidence],
) -> Option<Vec<&'static str>> {
    message.map(|message| {
        completion_readiness(
            message,
            changed_paths,
            source_tree_hash,
            code_tree_hash,
            focused_validation,
        )
        .missing
    })
}

/// Whether the run's route takes one prompt per run, so a session cannot be
/// restarted with a compact handoff: the Agents API.
#[cfg(not(test))]
fn one_prompt_route(agents_api: bool) -> bool {
    agents_api
}

#[cfg(test)]
thread_local! {
    /// Lets a session-loop test treat its stub route as one prompt per run,
    /// without the Agents API's gateway and exec-server.
    pub(crate) static TEST_ONE_PROMPT_ROUTE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(test)]
fn one_prompt_route(agents_api: bool) -> bool {
    agents_api || TEST_ONE_PROMPT_ROUTE.with(std::cell::Cell::get)
}

/// Whether the run's route can take a repair prompt after its first one:
/// not the Agents API, which takes one prompt per run.
pub(crate) fn takes_repair_prompts(manifest: &ExecutionManifest) -> Result<bool> {
    let policy = manifest.policy()?;
    let agents_api = policy.agent.provider == AgentProvider::Codex && policy.uses_agents_api();
    Ok(!one_prompt_route(agents_api))
}

/// Whether `missing` names focused validation and nothing else.
fn only_validation_missing(missing: Option<&[&str]>) -> bool {
    missing == Some(&["current_focused_validation_or_not_applicable_reason"][..])
}

/// Whether worker gates validated a change whose agent left no current
/// focused validation: at least one gate ran in full and passed on the final
/// tree (`validated`, configured commands), and those gates cover every
/// changed path that needs a particular kind of gate. Returns the changed
/// paths left uncovered, or `None` when no gate validated the tree at all.
fn worker_gates_validated(
    changed_paths: &[String],
    validated: &[String],
) -> Result<(), Option<Vec<String>>> {
    if validated.is_empty() {
        return Err(None);
    }
    let uncovered = uncovered_by_gates(changed_paths, validated);
    if uncovered.is_empty() {
        Ok(())
    } else {
        Err(Some(uncovered))
    }
}

/// Stops before the commit, for a person, when worker gates did not
/// validate a change that only they could validate ([`worker_gates_validated`]).
/// Nothing is committed or published.
fn require_worker_gate_validation(
    reporter: &Reporter<'_>,
    agent_name: &str,
    changed_paths: &[String],
    validated: &[String],
) -> Result<()> {
    let problem = match worker_gates_validated(changed_paths, validated) {
        Ok(()) => {
            reporter.step(
                "worker_gate_validation",
                StepStatus::Completed,
                "Worker quality gates that ran in full on the final tree validated the change",
                Some(json!({"validated_by": validated, "changed_paths": changed_paths})),
            )?;
            return Ok(());
        }
        Err(None) => "no worker quality gate ran in full and passed on the final tree".to_owned(),
        Err(Some(uncovered)) => format!(
            "no worker quality gate that ran in full on the final tree covers {}",
            uncovered
                .iter()
                .map(|path| format!("`{path}`"))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    };
    reporter.step(
        "worker_gate_validation",
        StepStatus::Failed,
        &format!("Not committed: {problem}"),
        Some(json!({"validated_by": validated, "changed_paths": changed_paths})),
    )?;
    Err(RunFailure::HumanIntervention {
        action: format!(
            "{agent_name} declared the implementation complete without current focused validation, and this route (the OpenAI Agents API) takes one prompt per run, so only the worker's quality gates could validate it; but {problem}. Nothing was committed or published. Only a worker that keeps its workspace (a local or retained sandbox) still has the work; a disposable hosted VM is destroyed with it when the run ends. Review and validate it there if it exists, or run the ticket again"
        ),
    }
    .into())
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SilentSessionAction {
    /// Start another session with this attempt number.
    Retry {
        attempt: u32,
    },
    /// The agent's last completion message still passes the readiness check a
    /// clean exit needs: the worker-owned gates decide.
    ProceedToGates,
    /// The agent declared completion but no current evidence covers the code:
    /// stop for a person and keep the workspace.
    RetainCompletedWork,
    Fail,
}

/// What to do when a session on a one-prompt route produced no output for the
/// idle timeout. Its turn was cancelled, and the route takes no other prompt,
/// so it is never retried: the worker decides from the agent's latest
/// completion message (`missing`, as [`missing_completion_evidence`] gives it).
#[derive(Debug, PartialEq, Eq)]
enum OnePromptSilentAction {
    /// The evidence is complete: on to the gates, as after a clean exit.
    Deliver,
    /// Only focused validation is missing: the worker's gates must validate
    /// the change ([`worker_gates_validated`]).
    WorkerGates,
    /// Something else is missing: a person decides.
    EndForPerson(Vec<&'static str>),
    /// No completion message: the idle timeout ends the run.
    Fail,
}

fn one_prompt_silent_action(missing: Option<&[&'static str]>) -> OnePromptSilentAction {
    match missing {
        None => OnePromptSilentAction::Fail,
        Some([]) => OnePromptSilentAction::Deliver,
        Some(missing) if only_validation_missing(Some(missing)) => {
            OnePromptSilentAction::WorkerGates
        }
        Some(missing) => OnePromptSilentAction::EndForPerson(missing.to_vec()),
    }
}

/// What to do after a session produced no output for the idle timeout.
fn silent_session_action(
    attempt: u32,
    max_attempts: u32,
    completion_asserted_before_handoff: bool,
    evidence_current: bool,
) -> SilentSessionAction {
    if let Some(attempt) = next_idle_attempt(attempt, max_attempts) {
        SilentSessionAction::Retry { attempt }
    } else if !completion_asserted_before_handoff {
        SilentSessionAction::Fail
    } else if evidence_current {
        SilentSessionAction::ProceedToGates
    } else {
        SilentSessionAction::RetainCompletedWork
    }
}

/// The attempt number of the session to start after an idle timeout, or `None`
/// when the phase has used all of its `max_attempts`. The result never
/// exceeds `max_attempts`.
fn next_idle_attempt(current_attempt: u32, max_attempts: u32) -> Option<u32> {
    (current_attempt < max_attempts).then(|| current_attempt.saturating_add(1))
}

/// The evidence restarts used after the worker stopped a session for running a
/// worker-owned full command. A completion handoff stopped that way never got
/// to hand in its evidence, so it gives its restart back; the cap of two
/// ownership interrupts bounds how often that can happen.
fn restarts_after_ownership_interrupt(
    completion_restarts: u32,
    in_completion_handoff: bool,
) -> u32 {
    if in_completion_handoff {
        completion_restarts.saturating_sub(1)
    } else {
        completion_restarts
    }
}

/// A step id for something that can happen once per agent session: the first
/// session keeps the plain id, later sessions get their number, so a later
/// report adds a step instead of overwriting the first one.
fn session_step_id(step_id: &str, name: &str, session: u32) -> String {
    if session <= 1 {
        format!("{step_id}_{name}")
    } else {
        format!("{step_id}_{name}_{session}")
    }
}

/// What a person reads when the agent ended its sessions without the
/// structured completion evidence the worker needs to deliver the change.
fn missing_evidence_action(agent_name: &str, sessions: u32, missing: &[&str]) -> String {
    let lacked = if missing.is_empty() {
        "it never declared the implementation complete with the required `RUSTGRID_` lines"
            .to_owned()
    } else {
        format!("its last completion lacked {}", missing.join(", "))
    };
    format!(
        "{agent_name} exited without complete delivery and validation evidence after {sessions} session(s): {lacked}. Nothing was delivered. Review the run's last agent message, then run the ticket again"
    )
}

fn completion_notice(
    readiness: bool,
    completion_ready: &Cell<bool>,
    completion_rejection_reported: &Cell<bool>,
) -> CompletionNotice {
    if readiness {
        if completion_ready.replace(true) {
            CompletionNotice::None
        } else {
            CompletionNotice::Ready
        }
    } else if completion_rejection_reported.replace(true) {
        CompletionNotice::None
    } else {
        CompletionNotice::NotReady
    }
}

fn verified_declaration(message: &str, tree: &str, evidence: &[FocusedValidationEvidence]) -> bool {
    let lines: Vec<_> = message.lines().map(str::trim).collect();
    let exactly = |prefix: &str, expected: &str| {
        lines
            .iter()
            .copied()
            .filter(|l| l.starts_with(prefix))
            .eq([expected])
    };
    exactly(
        "RUSTGRID_NO_CHANGE:",
        "RUSTGRID_NO_CHANGE: ALREADY_SATISFIED",
    ) && exactly("RUSTGRID_AGENT_STATUS:", "RUSTGRID_AGENT_STATUS: COMPLETED")
        && exactly(
            "RUSTGRID_FOCUSED_VALIDATION:",
            "RUSTGRID_FOCUSED_VALIDATION: PASSED",
        )
        && lines
            .iter()
            .any(|line| !line.is_empty() && !line.starts_with("RUSTGRID_"))
        && evidence.iter().any(|e| e.source_tree_hash == tree)
}

fn required_gates_passed(
    gates: &[crate::manifest::QualityGatePolicy],
    history: &GateHistory,
    tree: &str,
) -> bool {
    let mut required = gates.iter().filter(|g| g.required).peekable();
    required.peek().is_some()
        && required.all(|gate| {
            history
                .executed
                .contains(&(gate.command.clone(), tree.to_owned()))
        })
}

fn require_original_checkout(repo: &Repo, tree: &str) -> Result<()> {
    if !repo.dirty_paths()?.is_empty() || source_tree_hash(&repo.root)? != tree {
        bail!("Verification without changes requires the original clean source tree");
    }
    Ok(())
}

/// A recovered journal commit does not itself prove the local gates passed.
/// Local-only completion may publish it only after a fresh full approved gate
/// pass, with no second model prompt or source-tree mutation.
pub(crate) fn verify_recovered_local_only(ctx: QualityGateContext<'_>, commit: &str) -> Result<()> {
    let actual_head = command::capture("git", ["rev-parse", "HEAD"], &ctx.repo.root)?.stdout;
    if actual_head.trim() != commit {
        bail!("Local-only recovery requires the exact recorded commit checked out");
    }
    let tree = source_tree_hash(&ctx.repo.root)?;
    require_original_checkout(ctx.repo, &tree)?;
    let policy = ctx.manifest.policy()?;
    let mut history = GateHistory::default();
    let result = run_quality_gates(ctx, &mut history)?;
    require_original_checkout(ctx.repo, &tree)?;
    let actual_head = command::capture("git", ["rev-parse", "HEAD"], &ctx.repo.root)?.stdout;
    if actual_head.trim() != commit
        || !result.passed()
        || !approved_required_gates_validated(&policy, &history, &tree)
    {
        return Err(RunFailure::PolicyViolation {
            detail: "Recovered commit did not pass every approved required local gate on the exact source tree".into(),
        }.into());
    }
    let tested = require_local_tested_tree(&policy, &history, ctx.repo, &tree)?;
    require_local_tested_commit(ctx.repo, commit, &tested)
}

fn verify_unchanged(ctx: QualityGateContext<'_>, tree: &str, summary: &str) -> Result<()> {
    require_original_checkout(ctx.repo, tree)?;
    let policy = ctx.manifest.policy()?;
    let mut history = GateHistory::default();
    let result = run_quality_gates(ctx, &mut history)?;
    require_original_checkout(ctx.repo, tree)?;
    if !result.passed()
        || !required_gates_passed(&policy.quality_gates, &history, tree)
        || (policy.completion_mode() == crate::manifest::CompletionMode::LocalGatesOnly
            && !approved_required_gates_validated(&policy, &history, tree))
        || !ctx.reporter.repository_gate_skips().is_empty()
    {
        bail!(
            "Cannot verify an unchanged implementation without passing every required gate: {}",
            result.diagnostics()
        );
    }
    if policy.completion_mode() == crate::manifest::CompletionMode::LocalGatesOnly {
        let tested = require_local_tested_tree(&policy, &history, ctx.repo, tree)?;
        require_local_tested_commit(ctx.repo, "HEAD", &tested)?;
    }
    ctx.reporter.step(
        "verified_unchanged",
        StepStatus::Completed,
        "Focused validation and required gates passed on the unchanged checkout",
        Some(json!({"source_tree_hash":tree,"reason":summary,"outcome":"verified_unchanged"})),
    )?;
    Ok(())
}

/// Whether a CI repair's completion says the failure needed no change: the
/// tree has no new diff and the agent wrote the explicit
/// `RUSTGRID_CI_REPAIR: NO_CHANGE_NEEDED` line. A plain completion with an empty
/// diff is not enough; it goes through the usual evidence check, so an agent
/// that gives up on a real failure does not end the repair loop.
fn declares_no_change_needed(message: &str, changed_paths: &[String]) -> bool {
    changed_paths.is_empty()
        && message.lines().any(|line| {
            line.trim()
                .eq_ignore_ascii_case("RUSTGRID_CI_REPAIR: NO_CHANGE_NEEDED")
        })
}

/// The tree a validation repair session starts from. It starts from the
/// implementation's diff, so "changed nothing" means the tree is still this
/// one. Other sessions compare against the baseline instead.
fn session_start_tree(kind: AgentSessionKind, root: &std::path::Path) -> Result<Option<String>> {
    (kind == AgentSessionKind::ValidationRepair)
        .then(|| source_tree_hash(root))
        .transpose()
}

/// Whether a validation repair's completion `message` declines the repair:
/// it declares no change needed and the tree is still `session_tree`.
fn validation_repair_declines(
    message: &str,
    session_tree: Option<&str>,
    root: &std::path::Path,
) -> Result<bool> {
    let unchanged = session_tree == Some(source_tree_hash(root)?.as_str());
    Ok(declares_validation_no_change(message, unchanged))
}

/// Whether the checkout changed after a no-change declaration: against the
/// tree the validation repair session started from, or else any new agent
/// path at all.
fn checkout_changed_since(
    session_tree: Option<&str>,
    root: &std::path::Path,
    new_agent_paths: impl FnOnce() -> Result<Vec<String>>,
) -> Result<bool> {
    Ok(match session_tree {
        Some(tree) => source_tree_hash(root)? != tree,
        None => !new_agent_paths()?.is_empty(),
    })
}

/// How a validation repair session ended: on, or stopped for a person when
/// the agent changed nothing and declared no change needed.
fn validation_repair_outcome(declined: Option<String>, diagnostics: &str) -> Result<()> {
    match declined {
        Some(summary) => Err(RunFailure::ValidationRepairDeclinedChange {
            summary,
            diagnostics: truncate_text(diagnostics, 20_000),
        }
        .into()),
        None => Ok(()),
    }
}

/// Whether a validation repair's completion says the gate failure needed no
/// change: the session left the tree as it found it and the agent wrote the
/// explicit `RUSTGRID_VALIDATION_REPAIR: NO_CHANGE_NEEDED` line. Anything else
/// goes through the usual evidence check.
fn declares_validation_no_change(message: &str, unchanged: bool) -> bool {
    unchanged
        && message.lines().any(|line| {
            line.trim()
                .eq_ignore_ascii_case("RUSTGRID_VALIDATION_REPAIR: NO_CHANGE_NEEDED")
        })
}

/// The agent's own words from a no-change completion, without the protocol lines.
fn no_change_summary(message: &str) -> String {
    let summary = message
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.to_ascii_uppercase().starts_with("RUSTGRID_"))
        .collect::<Vec<_>>()
        .join(" ");
    if summary.is_empty() {
        return "The coding agent found nothing to fix.".to_owned();
    }
    let mut end = summary.len().min(1_000);
    while !summary.is_char_boundary(end) {
        end -= 1;
    }
    summary[..end].to_owned()
}

fn completion_readiness(
    message: &str,
    changed_paths: &[String],
    source_tree_hash: &str,
    code_tree_hash: &str,
    focused_validation: &[FocusedValidationEvidence],
) -> CompletionReadiness {
    let normalized = message.to_ascii_uppercase();
    let implementation_complete = normalized
        .lines()
        .any(|line| line.trim() == "RUSTGRID_IMPLEMENTATION_COMPLETE: YES");
    let validation_passed = normalized
        .lines()
        .any(|line| line.trim() == "RUSTGRID_FOCUSED_VALIDATION: PASSED");
    let validation_not_applicable = normalized
        .lines()
        .any(|line| line.trim() == "RUSTGRID_FOCUSED_VALIDATION: NOT_APPLICABLE");
    let validation_deferred = normalized
        .lines()
        .any(|line| line.trim() == "RUSTGRID_FOCUSED_VALIDATION: DEFERRED_TO_WORKER");
    let validation_reason = message.lines().any(|line| {
        line.trim()
            .strip_prefix("RUSTGRID_VALIDATION_REASON:")
            .is_some_and(|reason| !reason.trim().is_empty())
    });
    let current_validation =
        has_current_validation(focused_validation, source_tree_hash, code_tree_hash);
    let not_applicable_allowed =
        !changed_paths.is_empty() && changed_paths.iter().all(|path| is_documentation_path(path));
    let validation_ready = (validation_passed && current_validation)
        || (validation_not_applicable && validation_reason && not_applicable_allowed)
        || (validation_deferred && validation_reason);
    let mut missing = Vec::new();
    if changed_paths.is_empty() {
        missing.push("committable_diff");
    }
    if !implementation_complete {
        missing.push("implementation_complete_declaration");
    }
    if !validation_ready {
        missing.push("current_focused_validation_or_not_applicable_reason");
    }
    CompletionReadiness {
        ready: missing.is_empty(),
        missing,
        validation_mode: if validation_passed && current_validation {
            "focused_passed"
        } else if validation_not_applicable && validation_reason && not_applicable_allowed {
            "not_applicable"
        } else if validation_deferred && validation_reason {
            "deferred_to_worker"
        } else {
            "missing"
        },
    }
}

/// A change whose agent deferred focused validation to the worker although no
/// worker quality gate exercises some of the changed paths.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct UnvalidatedChange {
    pub reason: String,
    pub uncovered_paths: Vec<String>,
}

impl UnvalidatedChange {
    pub(crate) const GATE_ID: &'static str = "focused_validation";

    pub(crate) fn note(&self) -> String {
        format!(
            "Not validated: {}. No worker quality gate exercises {}.",
            self.reason.trim_end_matches('.'),
            self.uncovered_paths
                .iter()
                .map(|path| format!("`{path}`"))
                .collect::<Vec<_>>()
                .join(", ")
        )
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum GateRequirement {
    Playwright,
    Cargo,
}

fn validation_reason(message: &str) -> Option<String> {
    message.lines().find_map(|line| {
        line.trim()
            .strip_prefix("RUSTGRID_VALIDATION_REASON:")
            .map(str::trim)
            .filter(|reason| !reason.is_empty())
            .map(str::to_owned)
    })
}

/// The kind of gate a changed path needs before deferred validation counts as
/// covered. Paths without a known requirement are assumed covered.
fn gate_requirement(path: &str) -> Option<GateRequirement> {
    let lower = path.to_ascii_lowercase();
    let file_name = lower.rsplit('/').next().unwrap_or(&lower);
    let script = [".ts", ".tsx", ".js", ".jsx", ".mjs", ".cjs", ".mts", ".cts"]
        .iter()
        .any(|extension| file_name.ends_with(extension));
    if file_name.starts_with("playwright.config.")
        || file_name.contains(".pw.")
        || (script && lower.split('/').any(|segment| segment == "e2e"))
    {
        Some(GateRequirement::Playwright)
    } else if file_name.ends_with(".rs") || file_name == "cargo.toml" {
        Some(GateRequirement::Cargo)
    } else {
        None
    }
}

fn gate_satisfies(requirement: GateRequirement, gate: &str) -> bool {
    let gate = gate.to_ascii_lowercase();
    match requirement {
        GateRequirement::Playwright => gate.contains("playwright"),
        GateRequirement::Cargo => gate
            .split(|character: char| !character.is_ascii_alphanumeric() && character != '-')
            .any(|word| word == "cargo"),
    }
}

/// Expands `npm test`, `npm run <script>`, `yarn <script>` and `pnpm <script>`
/// gates with the script body from the repository's `package.json`, so a gate
/// that runs Playwright through a package script counts as covering specs.
fn expanded_gate_command(repo_root: &std::path::Path, command: &str) -> String {
    let words = command.split_whitespace().collect::<Vec<_>>();
    let script = match words.as_slice() {
        ["npm" | "pnpm" | "yarn", "run" | "run-script", script, ..] => Some(*script),
        ["npm" | "pnpm" | "yarn", script @ ("test" | "t"), ..] => {
            Some(if *script == "t" { "test" } else { script })
        }
        ["pnpm" | "yarn", script, ..] if !script.starts_with('-') => Some(*script),
        _ => None,
    };
    let body = script.and_then(|script| {
        let manifest = std::fs::read_to_string(repo_root.join("package.json")).ok()?;
        let manifest: serde_json::Value = serde_json::from_str(&manifest).ok()?;
        manifest["scripts"][script].as_str().map(str::to_owned)
    });
    match body {
        Some(body) => format!("{command}\n{body}"),
        None => command.to_owned(),
    }
}

/// Changed paths that need a specific kind of gate none of `gates` provides.
fn uncovered_by_gates(changed_paths: &[String], gates: &[String]) -> Vec<String> {
    changed_paths
        .iter()
        .filter(|path| {
            gate_requirement(path).is_some_and(|requirement| {
                !gates.iter().any(|gate| gate_satisfies(requirement, gate))
            })
        })
        .cloned()
        .collect()
}

fn compact_handoff_prompt(
    context: &AgentContext<'_>,
    directive: &str,
    focused_validation: &[FocusedValidationEvidence],
    usage: BudgetUsage,
) -> Result<String> {
    let changed_paths = context.repo.new_agent_paths(context.baseline)?;
    let diff = command::capture(
        "git",
        ["diff", "--no-ext-diff", "--unified=3", "HEAD", "--"],
        &context.repo.root,
    )?
    .stdout;
    let validation = if focused_validation.is_empty() {
        "none recorded".into()
    } else {
        focused_validation
            .iter()
            .map(|evidence| {
                format!(
                    "- `{}` at source tree {}",
                    evidence.command, evidence.source_tree_hash
                )
            })
            .collect::<Vec<_>>()
            .join("\n")
    };
    render_compact_handoff(
        context.ticket,
        context.mission_class,
        &context.manifest.run.input_prompt,
        directive,
        &changed_paths,
        &validation,
        usage,
        &diff,
    )
}

#[allow(clippy::too_many_arguments)]
fn render_compact_handoff(
    ticket: &Ticket,
    mission_class: MissionClass,
    run_prompt: &str,
    directive: &str,
    changed_paths: &[String],
    validation: &str,
    usage: BudgetUsage,
    diff: &str,
) -> Result<String> {
    Ok(format!(
        "This is a compact continuation in the existing workspace. Preserve the current implementation and do not restart broad discovery.\n\nTicket: {} - {}\nTicket requirements:\n{}\nRun-specific requirements:\n{}\nMission class: {}\n\nRequired next action:\n{}\n\nChanged paths: {}\n\nFocused-validation evidence:\n{}\n\nBudget used so far:\n{}\n\nCurrent bounded diff:\n{}\n\n{}\n\nDo not reinstall dependencies, commit, push, open a pull request, or run full repository gates. Finish only when the implementation is complete. End with `RUSTGRID_IMPLEMENTATION_COMPLETE: YES`, then `RUSTGRID_FOCUSED_VALIDATION: PASSED` after a successful focused command, `NOT_APPLICABLE` for documentation-only changes, or `DEFERRED_TO_WORKER` when a code change has no viable focused command. The latter two require `RUSTGRID_VALIDATION_REASON: <reason>`. Finish with `RUSTGRID_AGENT_STATUS: COMPLETED`.",
        ticket.key,
        ticket.title,
        truncate_text(
            ticket.description.as_deref().unwrap_or("(none provided)"),
            8_000
        ),
        truncate_text(run_prompt, 8_000),
        mission_class.as_str(),
        directive,
        if changed_paths.is_empty() {
            "(none)".into()
        } else {
            changed_paths.join(", ")
        },
        validation,
        serde_json::to_string(&usage)?,
        truncate_text(diff, 20_000),
        crate::prompt::FOCUSED_VALIDATION_GUIDANCE,
    ))
}

fn successful_focused_validation_command(
    line: &str,
    gates: &[crate::manifest::QualityGatePolicy],
) -> Option<String> {
    let event = serde_json::from_str::<serde_json::Value>(line).ok()?;
    if event.get("type").and_then(serde_json::Value::as_str) != Some("item.completed") {
        return None;
    }
    let item = event.get("item")?;
    if item.get("type").and_then(serde_json::Value::as_str) != Some("command_execution") {
        return None;
    }
    let command = item
        .get("command")
        .and_then(serde_json::Value::as_str)?
        .trim();
    let failed = matches!(
        item.get("status").and_then(serde_json::Value::as_str),
        Some("failed" | "error" | "cancelled" | "canceled" | "timeout" | "timed_out")
    ) || item
        .get("exit_code")
        .and_then(serde_json::Value::as_i64)
        .is_some_and(|code| code != 0)
        || item.get("error").is_some_and(|error| !error.is_null());
    // Only a reported zero exit is evidence: Gemini CLI does not report the
    // exit code, so its shell commands never count.
    let exited_zero = item.get("exit_code").and_then(serde_json::Value::as_i64) == Some(0);
    if failed
        || !exited_zero
        || attempted_worker_owned_command_for(command, gates).is_some()
        || !is_validation_command(command)
    {
        return None;
    }
    Some(command.to_owned())
}

fn is_validation_command(command: &str) -> bool {
    let command = command.to_ascii_lowercase();
    [
        " test",
        "test ",
        "npm test",
        "vitest",
        "jest",
        "pytest",
        "rspec",
        "cargo check",
        "clippy",
        " lint",
        "lint ",
        "typecheck",
        "type-check",
        "tsc ",
    ]
    .iter()
    .any(|needle| command.contains(needle))
}

pub(crate) struct GateValidation {
    pub(crate) commands: Vec<String>,
    /// Actual Git tree named by every required gate in local-only mode.
    pub(crate) local_tested_tree: Option<String>,
}

/// Runs the gates, with validation repairs, until the required ones pass.
/// Returns the configured commands of the gates that ran in full and passed
/// on the final source tree (see [`GateHistory::validated`]).
pub(crate) fn run_gates_with_repairs(
    codex: &AgentContext<'_>,
    gates: QualityGateContext<'_>,
    source: &str,
) -> Result<GateValidation> {
    let mut history = GateHistory::default();
    let mut failure_repetitions = HashMap::<(String, String), u32>::new();
    for attempt in 1..=VALIDATION_REPAIR_ATTEMPTS {
        let outcome = run_quality_gates(gates, &mut history)?;
        let time_budget = codex.reporter.time_budget();
        if outcome.passed() {
            if let Some(budget) = time_budget {
                budget.clear_error();
            }
            let tree = source_tree_hash(&gates.repo.root)?;
            let policy = gates.manifest.policy()?;
            if policy.quality_gate_policy.is_some()
                && !approved_required_gates_validated(&policy, &history, &tree)
            {
                return Err(RunFailure::PolicyViolation {
                    detail: "Approved quality gates did not validate the final source tree"
                        .to_owned(),
                }
                .into());
            }
            let local_tested_tree =
                if policy.completion_mode() == crate::manifest::CompletionMode::LocalGatesOnly {
                    Some(require_local_tested_tree(
                        &policy, &history, gates.repo, &tree,
                    )?)
                } else {
                    None
                };
            return Ok(GateValidation {
                commands: history.validated_on(&tree),
                local_tested_tree,
            });
        }
        let diagnostics = outcome.diagnostics();
        let failure_fingerprint = hex::encode(Sha256::digest(diagnostics.as_bytes()));
        // One failed attempt for the time budget's loop rule.
        if let Some(budget) = time_budget {
            budget.record_error(&failure_fingerprint[..16]);
        }
        let tree_hash = source_tree_hash(&gates.repo.root)?;
        let repetitions = failure_repetitions
            .entry((failure_fingerprint.clone(), tree_hash.clone()))
            .or_default();
        *repetitions = repetitions.saturating_add(1);
        codex.reporter.step(
            &format!("validation_failure_signature_{attempt}"),
            StepStatus::Running,
            "Recorded worker-gate failure signature and source-tree state",
            Some(json!({
                "failure_fingerprint": failure_fingerprint,
                "source_tree_hash": tree_hash,
                "unchanged_repetitions": repetitions,
                "max_repetitions": VALIDATION_REPAIR_ATTEMPTS
            })),
        )?;
        if attempt == VALIDATION_REPAIR_ATTEMPTS {
            return Err(RunFailure::ValidationRepairsExhausted {
                attempts: VALIDATION_REPAIR_ATTEMPTS,
                diagnostics: truncate_text(&diagnostics, 20_000),
            }
            .into());
        }
        // A repair is a second prompt, which a one-prompt route refuses: the
        // gate's own failure is the run's result.
        if !takes_repair_prompts(codex.manifest)? {
            return Err(RunFailure::RepairNeedsAnotherPrompt {
                source: source.to_owned(),
                diagnostics: truncate_text(&diagnostics, 20_000),
            }
            .into());
        }
        let repair_attempt = attempt + 1;
        let provider = codex.manifest.policy()?.agent.provider;
        let agent_name = provider.display_name();
        codex.reporter.step(
            &format!("validation_repair_{repair_attempt}"),
            StepStatus::Running,
            &format!(
                "{source} failed; asking {agent_name} to repair attempt {repair_attempt} of {VALIDATION_REPAIR_ATTEMPTS}"
            ),
            Some(json!({"attempt": repair_attempt, "source": source})),
        )?;
        let diff = command::capture(
            "git",
            ["diff", "--no-ext-diff", "--unified=3", "HEAD", "--"],
            &codex.repo.root,
        )?
        .stdout;
        let changed = codex.repo.new_agent_paths(codex.baseline)?;
        let prompt = validation_repair_prompt(&ValidationRepairPrompt {
            ticket_key: &gates.ticket.key,
            ticket_title: &gates.ticket.title,
            source,
            remaining_cycles: VALIDATION_REPAIR_ATTEMPTS - attempt,
            repeated: *repetitions > 1,
            failure_fingerprint: &failure_fingerprint,
            changed: &changed,
            diagnostics: &diagnostics,
            diff: &diff,
        });
        let declined = run_validation_repair_prompt(
            codex,
            &prompt,
            &format!("validation_repair_{repair_attempt}_{}", provider.as_str()),
            &format!("Running {agent_name} validation repair"),
        )?;
        validation_repair_outcome(declined, &diagnostics)?;
    }
    unreachable!("bounded validation repair loop always returns")
}

fn approved_required_gates_validated(
    policy: &crate::manifest::ExecutionPolicy,
    history: &GateHistory,
    tree: &str,
) -> bool {
    let mut required = policy
        .quality_gates
        .iter()
        .filter(|gate| gate.required)
        .peekable();
    policy.quality_gate_policy.is_some()
        && required.peek().is_some()
        && required.all(|gate| {
            history
                .validated
                .contains(&(gate.command.clone(), tree.to_owned()))
        })
}

fn require_local_tested_tree(
    policy: &crate::manifest::ExecutionPolicy,
    history: &GateHistory,
    repo: &Repo,
    source: &str,
) -> Result<String> {
    let common = policy
        .quality_gates
        .iter()
        .filter(|gate| gate.required)
        .map(|gate| {
            history
                .validated_git_trees
                .get(&(gate.command.clone(), source.to_owned()))
        })
        .collect::<Option<Vec<_>>>();
    if approved_required_gates_validated(policy, history, source)
        && let Some(common) = common
        && let Some(first) = common.first().copied()
        && common.iter().all(|tree| *tree == first)
        && tested_worktree_sha(&repo.root)?.as_str() == first.as_str()
    {
        return Ok(first.clone());
    }
    Err(RunFailure::PolicyViolation {
        detail: "Local-only completion requires every approved required gate to name the same exact Git tree; the worktree must still match".into(),
    }.into())
}

/// Read the tree from the immutable commit, not whatever happens to be
/// in the checkout when evidence is reported.
pub(crate) fn local_commit_tree(repo: &Repo, commit: &str) -> Result<String> {
    Ok(command::checked(
        "git",
        ["rev-parse", &format!("{commit}^{{tree}}")],
        &repo.root,
    )?
    .trim()
    .to_owned())
}

pub(crate) fn require_local_tested_commit(repo: &Repo, commit: &str, tested: &str) -> Result<()> {
    if local_commit_tree(repo, commit)? != tested {
        return Err(RunFailure::PolicyViolation {
            detail: "Local-only completion refuses a commit that does not contain the exact tested Git tree".into(),
        }.into());
    }
    Ok(())
}

/// What a validation repair session is told about the failure.
struct ValidationRepairPrompt<'a> {
    ticket_key: &'a str,
    ticket_title: &'a str,
    source: &'a str,
    remaining_cycles: u32,
    /// The same failure repeated on an unchanged source tree.
    repeated: bool,
    failure_fingerprint: &'a str,
    changed: &'a [String],
    diagnostics: &'a str,
    diff: &'a str,
}

fn validation_repair_prompt(prompt: &ValidationRepairPrompt<'_>) -> String {
    // A missing command or toolchain may be the agent's own doing, so it
    // is repaired, but the session is told what the gate could not find.
    let hint = gate_environment::repair_hint(prompt.diagnostics)
        .map(|hint| format!(" {hint}"))
        .unwrap_or_default();
    format!(
        "This is a new compact repair session. Fix only the worker-gate failure below in the existing workspace. Do not replay broad discovery, reinstall dependencies, run full repository gates, commit, push, or open a pull request. Run at most one focused diagnostic or test, inspect the diff, and finish. If the failure needs no code change (for example the machine lacks a tool or browser the gate needs), change nothing and end with `RUSTGRID_VALIDATION_REPAIR: NO_CHANGE_NEEDED`, a one-sentence diagnosis, and `RUSTGRID_AGENT_STATUS: COMPLETED`. {}{hint}\n\nTicket: {} - {}\nValidation source: {}\nRemaining repair cycles: {}\nFailure fingerprint: {}\nChanged files: {}\n\nFailure summary:\n{}\n\nCurrent bounded diff:\n{}",
        if prompt.repeated {
            "The same failure repeated without a meaningful source-tree change; inspect the relevant test setup or one neighboring test instead of retrying the same command blindly."
        } else {
            ""
        },
        prompt.ticket_key,
        prompt.ticket_title,
        prompt.source,
        prompt.remaining_cycles,
        prompt.failure_fingerprint,
        prompt.changed.join(", "),
        truncate_text(prompt.diagnostics, 20_000),
        truncate_text(prompt.diff, 20_000),
    )
}

/// What earlier rounds of the quality gates in this run established.
#[derive(Default)]
struct GateHistory {
    /// Gate commands that passed, with the source tree they passed on.
    executed: HashSet<(String, String)>,
    /// Of those, the ones that ran their command in full: not satisfied by a
    /// reused dependency bootstrap, not unavailable, and with no part
    /// skipped. Only these validate a change nobody else validated.
    validated: HashSet<(String, String)>,
    /// Actual Git tree each approved full gate tested, keyed by its command
    /// and validated working-tree fingerprint.
    validated_git_trees: HashMap<(String, String), String>,
    /// The repository gate ran and failed in an earlier round, for a reason
    /// other than being unavailable.
    repository_gate_failed: bool,
}

impl GateHistory {
    /// Records a gate that ran its command on `source_tree_hash`: it
    /// validates only if it passed, was available and skipped nothing.
    fn record_validation(
        &mut self,
        command: &str,
        source_tree_hash: &str,
        passed: bool,
        unavailable: bool,
        skipped_parts: bool,
    ) {
        if passed && !unavailable && !skipped_parts {
            self.validated
                .insert((command.to_owned(), source_tree_hash.to_owned()));
        }
    }

    /// The configured commands that validated `source_tree_hash`, sorted.
    fn validated_on(&self, source_tree_hash: &str) -> Vec<String> {
        let mut commands = self
            .validated
            .iter()
            .filter(|(_, tree)| tree == source_tree_hash)
            .map(|(command, _)| command.clone())
            .collect::<Vec<_>>();
        commands.sort();
        commands
    }

    /// Records a repository gate round. Only a real failure counts: a round
    /// that was unavailable (or out of time) blocked nothing.
    fn record_repository_gate(
        &mut self,
        is_repository_gate: bool,
        passed: bool,
        unavailable: bool,
    ) {
        if is_repository_gate && !passed && !unavailable {
            self.repository_gate_failed = true;
        }
    }

    /// Whether a failed gate may still be reported as unavailable rather than
    /// blocking: only the repository gate, and only before it really failed.
    fn may_report_unavailable(&self, is_repository_gate: bool, passed: bool) -> bool {
        !passed && is_repository_gate && !self.repository_gate_failed
    }

    /// Why a gate the run has no time left for stops the run, or `None` when
    /// it is only reported. Only a repository gate that never failed in this
    /// run is reported: after a failure, running out of time (for example
    /// because the repair agent stalled) must not let the change publish.
    fn out_of_time_error(&self, gate_id: &str, is_repository_gate: bool) -> Option<String> {
        if !is_repository_gate {
            Some(format!(
                "the run has no time left for quality gate `{gate_id}`"
            ))
        } else if self.repository_gate_failed {
            Some(format!(
                "the run has no time left to run quality gate `{gate_id}` again after it failed"
            ))
        } else {
            None
        }
    }
}

/// Called on a known fresh run that stops before worker gate execution.
/// Preserve the original failure even if reporting itself is unavailable.
/// No tested tree exists. A recovery cannot safely infer that no gate ran.
pub(crate) fn report_unstarted_approved_gates(
    api: &RustGridClient,
    ticket: &str,
    run: &str,
    reporter: &Reporter<'_>,
    policy: &crate::manifest::ExecutionPolicy,
    reason: &str,
) {
    let Some(approved) = &policy.quality_gate_policy else {
        return;
    };
    if reporter.approved_gate_evidence_started() {
        return;
    }
    reporter.mark_approved_gate_evidence_started();
    for gate in &policy.quality_gates {
        if let Err(error) = api.report_approved_gate_not_run(
            ticket,
            run,
            &gate.id,
            &gate.command,
            reason,
            (approved, None),
        ) {
            eprintln!(
                "[warning] could not report unstarted approved gate {}: {error:#}",
                gate.id
            );
        }
    }
}

fn run_quality_gates(
    context: QualityGateContext<'_>,
    history: &mut GateHistory,
) -> Result<QualityGateOutcome> {
    context.reporter.mark_approved_gate_evidence_started();
    let mut attempted = HashSet::new();
    let mut reported = HashSet::new();
    let result = run_quality_gates_inner(context, history, &mut attempted, &mut reported);
    // Do not turn an interrupted or failed report of an attempted command
    // into "not_run". Gates the loop never reached (or prepared but did not
    // launch) genuinely did not run. Keep the original error if posting
    // that evidence also fails, rather than asking the model for a repair.
    if result.is_err()
        && let Ok(policy) = context.manifest.policy()
        && let Some(approved) = &policy.quality_gate_policy
    {
        for gate in &policy.quality_gates {
            if !attempted.contains(&gate.id)
                && !reported.contains(&gate.id)
                && let Err(error) = context.api.report_approved_gate_not_run(
                    &context.ticket.id,
                    &context.run.id,
                    &gate.id,
                    &gate.command,
                    "The run stopped before this approved quality gate could start",
                    (approved, None),
                )
            {
                eprintln!(
                    "[warning] could not report unstarted approved gate {}: {error:#}",
                    gate.id
                );
            }
        }
    }
    result
}

fn run_quality_gates_inner(
    context: QualityGateContext<'_>,
    history: &mut GateHistory,
    attempted: &mut HashSet<String>,
    reported: &mut HashSet<String>,
) -> Result<QualityGateOutcome> {
    let QualityGateContext {
        app,
        api,
        run,
        ticket,
        reporter,
        repo,
        running,
        manifest,
        executor,
        executor_handle,
    } = context;
    let policy = manifest.policy()?;
    let approved = policy.quality_gate_policy.as_ref();
    reporter.set_phase(RunPhase::Verifying);
    let mut outcome = QualityGateOutcome::default();
    // Every gate attempt and preparation step ends before the run's hard
    // ceiling. The time budget extends a run whose gate is healthy past its
    // moving deadline, or winds it down with a checkpoint.
    let deadline =
        reporter.run_started() + reporter.run_limit(Duration::from_secs(policy.timeout_seconds));
    // The branch the run's clone checked out, whose tip was recorded then.
    let base_branch = manifest.default_branch.as_deref().unwrap_or("main");
    let base_commit = crate::workspace::RunWorkspace::base_commit(&repo.root);
    let base_workflow = crate::workspace::RunWorkspace::base_workflow(&repo.root);
    // The repository's own full gate runs last, after every configured gate.
    let repository_gate = repository_gate::for_policy(&repo.root, &policy);
    for gate_policy in policy.quality_gates.iter().chain(repository_gate.as_ref()) {
        if approved.is_none() && !gate_policy.applies_to(&repo.root) {
            reporter.step(
                &gate_policy.id,
                StepStatus::Completed,
                "Skipped a JavaScript quality gate because the repository has no package.json",
                Some(json!({
                    "gate_id": gate_policy.id,
                    "command": gate_policy.command,
                    "applicable": false
                })),
            )?;
            continue;
        }
        let source_tree_hash = source_tree_hash(&repo.root)?;
        if approved.is_none()
            && history
                .executed
                .contains(&(gate_policy.command.clone(), source_tree_hash.clone()))
        {
            reporter.step(
                &format!("{}_duplicate_avoided", gate_policy.id),
                StepStatus::Completed,
                "Skipped a duplicate full quality gate against an unchanged source tree",
                Some(json!({
                    "gate_id": gate_policy.id,
                    "command": gate_policy.command,
                    "source_tree_hash": source_tree_hash,
                    "duplicate_avoided": true
                })),
            )?;
            continue;
        }
        let (effective_command, dependency_bootstrap_reused) = if approved.is_some() {
            // An approved command is not interchangeable with a previously
            // installed dependency set or a worker-rewritten command.
            (gate_policy.command.clone(), false)
        } else {
            gate_command_without_redundant_bootstrap(
                &repo.root,
                &gate_policy.command,
                reporter.dependency_state().as_ref(),
            )?
        };
        // Ties live progress to this run of the gate and to its result.
        let invocation = uuid::Uuid::new_v4().to_string();
        reporter.step(
            &gate_policy.id,
            StepStatus::Running,
            &format!("Running quality gate: {effective_command}"),
            Some(json!({
                "gate_id": gate_policy.id,
                "gate_invocation": invocation,
                "required": gate_policy.required,
                "configured_command": gate_policy.command,
                "effective_command": effective_command,
                "dependency_bootstrap_reused": dependency_bootstrap_reused,
                "source_tree_hash": source_tree_hash,
                "base_commit": base_commit,
                "quality_gate_policy": approved
            })),
        )?;
        if effective_command.is_empty() {
            // A matching successful bootstrap satisfies this gate for this tree.
            history
                .executed
                .insert((gate_policy.command.clone(), source_tree_hash.clone()));
            reporter.step(
                &gate_policy.id,
                StepStatus::Completed,
                "Quality gate satisfied by reusable dependency bootstrap state",
                Some(json!({
                    "gate_id": gate_policy.id, "gate_invocation": invocation,
                    "source_tree_hash": source_tree_hash,
                })),
            )?;
            continue;
        }
        if matches!(executor, Executor::DisposableVm { .. }) {
            take_over_worktree_files(
                app,
                reporter,
                repo,
                running,
                &policy.agent.environment_allowlist,
                executor,
                executor_handle,
                TAKE_OVER_WORKTREE_FILES,
            )?;
        }
        // Playwright's browser cache and, for Rust repositories, SQLX_OFFLINE.
        let mut gate_environment =
            playwright_environment(app, executor, executor_handle, &repo.root);
        gate_environment.extend(rust_toolchain::build_environment(&repo.root));
        // The backend gate gets its CI's pinned tools and a fresh Postgres.
        let is_repository_gate = gate_policy.id == repository_gate::REPOSITORY_GATE_ID
            || (approved.is_some()
                && gate_policy
                    .command
                    .contains(repository_gate::CI_GATE_COMMAND));
        let needs_postgres = approved.is_some_and(|policy| policy.needs_postgres());
        let ci_gate = ((is_repository_gate
            && gate_policy
                .command
                .contains(repository_gate::CI_GATE_COMMAND))
            || needs_postgres)
            .then(|| {
                prepare_ci_gate(
                    app,
                    reporter,
                    repo,
                    running,
                    &policy.agent.environment_allowlist,
                    executor,
                    executor_handle,
                    &manifest.repository,
                    base_branch,
                    base_commit.as_deref(),
                    base_workflow.as_deref(),
                    deadline,
                )
            })
            .transpose()?;
        // Build jobs whose links fit in the sandbox's memory. The workflow's
        // own environment, added next, may set them instead.
        let sandbox = app.config.executor.sandbox_resources();
        if let Some(resources) = sandbox {
            gate_environment.push((
                gate_memory::BUILD_JOBS_VARIABLE.to_owned(),
                gate_memory::build_jobs(resources).to_string(),
            ));
        }
        if let Some(preparation) = &ci_gate {
            gate_environment.extend(preparation.environment.iter().cloned());
        }
        // Approved run gates retain the person's exact per-gate bound. The
        // existing legacy gate is elastic from duration history.
        let configured_limit = Duration::from_secs(gate_policy.timeout_seconds);
        let gate_limit = if approved.is_some() {
            configured_limit
        } else {
            reporter.time_budget().map_or(configured_limit, |budget| {
                budget.elastic_gate_limit(&gate_policy.id, configured_limit)
            })
        };
        // A missing explicitly approved prerequisite is not a coding failure.
        // Report it before the command could accidentally pass without its
        // requested service. Never turn absence into a green required gate.
        if approved.is_some()
            && let Some(reason) =
                approved_gate_preparation_problem(needs_postgres, ci_gate.as_ref())
        {
            report_gate_not_run(
                api,
                &ticket.id,
                &run.id,
                &gate_policy.id,
                &gate_policy.command,
                &reason,
                approved,
            )?;
            reporter.step(
                &gate_policy.id,
                StepStatus::Failed,
                &reason,
                Some(json!({
                    "gate_id": gate_policy.id, "gate_invocation": invocation,
                    "required": gate_policy.required,
                    "quality_gate_policy": approved, "source_tree_hash": source_tree_hash,
                    "base_commit": base_commit, "not_run": true,
                })),
            )?;
            reported.insert(gate_policy.id.clone());
            if gate_policy.required {
                return Err(approved_gate_environment_failure(&gate_policy.id, &reason).into());
            }
            continue;
        }
        let tested_tree = approved
            .map(|_| tested_worktree_sha(&repo.root))
            .transpose()?;
        let evidence = approved.zip(tested_tree.as_deref());
        let gate_total_started = Instant::now();
        // The gate's whole budget: transient and out-of-memory retries share
        // its timeout rather than each starting a fresh one.
        let budget_end = gate_total_started + gate_limit;
        let progress =
            crate::gate_progress::Progress::new(&effective_command, gate_total_started, gate_limit);
        let first_gate_attempt = Cell::new(true);
        let run_gate = |extra_environment: &[(String, String)]| -> Result<GateRun> {
            let mut gate_attempt = 1u32;
            loop {
                let first = first_gate_attempt.replace(false);
                let timeout = if approved.is_some() && first {
                    gate_limit
                } else {
                    gate_attempt_timeout(budget_end, deadline, Instant::now())
                        .unwrap_or(MIN_GATE_STEP)
                };
                // Snapshot per command attempt, not per logical gate: an
                // earlier transient/OOM retry's report must not accompany the
                // final attempt's status or source evidence.
                let test_reports = crate::test_ids::ReportSnapshot::take(&repo.root);
                let command_started = std::time::SystemTime::now();
                let gate_started = Instant::now();
                let gate = executor.captured_with_progress(
                    executor_handle,
                    &effective_command,
                    RunCommand {
                        args: &[],
                        cwd: &repo.root,
                        stdin_text: None,
                        running,
                        timeout,
                        idle_timeout: None,
                        output_is_activity: None,
                        max_output_bytes: app.config.max_command_output_bytes as usize,
                        environment_allowlist: &policy.agent.environment_allowlist,
                        extra_environment,
                        limits: Some(child_limits(app, timeout)),
                        max_workspace_bytes: app.config.max_workspace_bytes,
                        // A gate can run for hours: what the time budget
                        // decides meanwhile shows in the run's activity then.
                        on_quiet: Some(&|| reporter.publish_time_budget_decisions()),
                    },
                    Some(progress.output()),
                )?;
                let output = combine_output(&gate.stdout, &gate.stderr);
                let delay = Duration::from_secs(u64::from(gate_attempt) * 2);
                if gate.status.success()
                    || gate_attempt >= 3
                    || !is_transient_gate_failure(&output)
                    || !retry_fits(budget_end, deadline, Instant::now() + delay, MIN_GATE_STEP)
                {
                    let duration = gate_started.elapsed();
                    let command_finished = std::time::SystemTime::now();
                    let mut result = GateRun::from_output(gate, duration);
                    // A signalled process did not complete its attempt. A
                    // report from such an attempt may describe only a prefix.
                    if result.code.is_some() && result.signal.is_none() {
                        result.tests =
                            test_reports.tests_since(&repo.root, command_started, command_finished);
                    }
                    return Ok(result);
                }
                let message = format!(
                    "Quality gate hit a transient network failure; retrying attempt {} of 3 in {}s",
                    gate_attempt + 1,
                    delay.as_secs()
                );
                eprintln!("[warning] {message}");
                reporter.log(&format!("{message}\n{output}"))?;
                thread::sleep(delay);
                gate_attempt += 1;
            }
        };
        // Set when a required gate was killed for lack of memory and no retry
        // with fewer build jobs passed: the run stops once it is reported.
        let mut out_of_memory = None;
        let gate = if let Some(failure) = ci_gate
            .as_ref()
            .and_then(|preparation| preparation.migration_failure.as_ref())
        {
            GateRun::failed(format!(
                "cargo sqlx migrate run failed on a fresh database before the gate ran:\n{failure}"
            ))
        } else if (approved.is_some()
            && !approved_gate_budget_fits(gate_limit, deadline, Instant::now()))
            || step_timeout(gate_limit, deadline, Instant::now()).is_none()
        {
            if approved.is_none()
                && let Some(error) = history.out_of_time_error(&gate_policy.id, is_repository_gate)
            {
                bail!(error);
            }
            GateRun::out_of_time()
        } else {
            if let Some(budget) = reporter.time_budget() {
                budget.gate_started(&gate_policy.id, gate_limit);
            }
            attempted.insert(gate_policy.id.clone());
            let live = progress.start(api, &run.id, &gate_policy.id, &invocation);
            let checked = run_gate_with_memory_retry(
                reporter,
                &gate_policy.id,
                &gate_environment,
                sandbox,
                GateBudget {
                    end: budget_end,
                    deadline,
                },
                run_gate,
            );
            drop(live);
            if let Some(budget) = reporter.time_budget() {
                match &checked {
                    Ok(checked) => budget.gate_finished(
                        &gate_policy.id,
                        gate_total_started.elapsed(),
                        &combine_output(&checked.gate.stdout, &checked.gate.stderr),
                        checked.gate.success,
                    ),
                    Err(_) => budget.gate_abandoned(&gate_policy.id),
                }
            }
            let checked =
                match checked {
                    Err(error) if approved.is_some() && command::is_timeout(&error) => {
                        let summary = progress.message();
                        let reason = format!("Approved gate timed out: {error:#}");
                        api.report_quality_gate(
                            &ticket.id,
                            &crate::api::QualityGateReport {
                                run_id: &run.id,
                                gate_id: &gate_policy.id,
                                command: &gate_policy.command,
                                passed: false,
                                output: &reason,
                                policy_evidence: evidence,
                                tests: None,
                            },
                        )?;
                        let reason = format!("{reason} · {summary}");
                        reporter.step(&gate_policy.id, StepStatus::Failed, &reason, Some(json!({
                        "gate_id": gate_policy.id, "gate_invocation": invocation,
                        "required": gate_policy.required,
                        "quality_gate_policy": approved, "source_tree_hash": source_tree_hash,
                        "base_commit": base_commit, "timed_out": true,
                    })))?;
                        reported.insert(gate_policy.id.clone());
                        if gate_policy.required {
                            return Err(error.context(crate::failed_gate::GateTimedOut {
                                gate_id: gate_policy.id.clone(),
                                message: reason,
                            }));
                        }
                        continue;
                    }
                    Err(error) if command::is_timeout(&error) => {
                        let message = format!("Gate timed out · {}", progress.message());
                        // The run fails either way; this only ends the gate
                        // in its activity.
                        if let Err(error) = reporter.step(
                            &gate_policy.id,
                            StepStatus::Failed,
                            &message,
                            Some(json!({
                                "gate_id": gate_policy.id, "gate_invocation": invocation,
                                "required": gate_policy.required, "timed_out": true,
                            })),
                        ) {
                            eprintln!("[warning] could not report the timed-out gate: {error:#}");
                        }
                        return Err(error.context(crate::failed_gate::GateTimedOut {
                            gate_id: gate_policy.id.clone(),
                            message,
                        }));
                    }
                    result => result?,
                };
            out_of_memory = checked.out_of_memory;
            checked.gate
        };
        let gate_duration = gate.duration;
        let database_provisioned = ci_gate
            .as_ref()
            .is_some_and(|preparation| preparation.postgres.is_some());
        // Removes the gate's Postgres now; it also goes if the gate errored.
        let ci_gate = ci_gate.map(|mut preparation| {
            preparation.postgres = None;
            preparation
        });
        print_output(&gate.stdout, &gate.stderr);
        let gate_output = combine_output(&gate.stdout, &gate.stderr);
        let passed = gate.success;
        // A repository gate that the sandbox cannot run (a missing tool or
        // service the worker did not provide, or no time left) is reported,
        // not blocking: the agent cannot fix that. Not after it failed in an
        // earlier round, though: a later round that has lost its tools or
        // Postgres (say, to the time the repair took) proves nothing.
        let mut tool_only_failure = None;
        let unavailable = if gate.out_of_time {
            Some("the run has no time left for it".to_owned())
        } else if out_of_memory.is_none()
            && ((approved.is_some() && !passed)
                || history.may_report_unavailable(is_repository_gate, passed))
            && ci_gate
                .as_ref()
                .is_none_or(|preparation| preparation.migration_failure.is_none())
        {
            let installed = ci_gate
                .as_ref()
                .map(|preparation| preparation.installed.clone())
                .unwrap_or_default();
            repository_gate::unavailable_reason(
                &gate_output,
                &repository_gate::Provisioned {
                    database: database_provisioned,
                    tools: &installed,
                },
            )
            .or_else(|| {
                // Failed only on a check whose tool was not prepared: not the
                // change's fault, so it is skipped rather than repaired.
                tool_only_failure = ci_gate.as_ref().and_then(|preparation| {
                    repository_gate::unprepared_tool_failure(
                        &gate_output,
                        &preparation.unprepared_tools,
                    )
                });
                tool_only_failure.clone()
            })
        } else {
            None
        };
        let mut infrastructure = gate_infrastructure_failure(
            &gate_policy.id,
            &gate_output,
            &repo.root,
            passed,
            unavailable.is_some(),
            out_of_memory,
        );
        let mut skips = Vec::new();
        if is_repository_gate {
            skips = repository_gate::skipped_parts(&gate_output);
            if let Some(reason) = &tool_only_failure {
                skips.insert(0, reason.clone());
            } else if let Some(reason) = &unavailable {
                skips.insert(0, format!("the whole gate did not run: {reason}"));
            }
            if let Some(preparation) = ci_gate {
                skips.extend(preparation.unprepared);
            }
            reporter.set_repository_gate_skips(skips.clone());
        }
        let after_tree = if approved.is_some() {
            Some(self::source_tree_hash(&repo.root)?)
        } else {
            None
        };
        let changed_tree = after_tree
            .as_ref()
            .is_some_and(|after| after != &source_tree_hash);
        let approved_incomplete =
            approved.is_some() && (unavailable.is_some() || !skips.is_empty() || changed_tree);
        let approved_problem = approved_incomplete.then(|| {
            if changed_tree {
                "Approved gate changed the source tree; no verification claim is possible"
                    .to_owned()
            } else if let Some(reason) = &unavailable {
                format!("Approved gate did not run in full: {reason}")
            } else {
                format!(
                    "Approved gate skipped required preparation or checks: {}",
                    skips.join("; ")
                )
            }
        });
        if let Some(reason) = &approved_problem
            && infrastructure.is_none()
        {
            infrastructure = Some(if changed_tree {
                RunFailure::PolicyViolation {
                    detail: reason.clone(),
                }
            } else if gate.out_of_time {
                RunFailure::HumanIntervention {
                    action: format!(
                        "Approved gate {} did not have its full approved timeout remaining; review the run budget",
                        gate_policy.id
                    ),
                }
            } else {
                approved_gate_environment_failure(&gate_policy.id, reason)
            });
        }
        let passed = passed && !approved_incomplete;
        history.record_repository_gate(is_repository_gate, passed, unavailable.is_some());
        history.record_validation(
            &gate_policy.command,
            &source_tree_hash,
            passed,
            unavailable.is_some(),
            !skips.is_empty(),
        );
        if passed {
            if let Some(tested) = tested_tree.as_ref()
                && unavailable.is_none()
                && skips.is_empty()
            {
                history.validated_git_trees.insert(
                    (gate_policy.command.clone(), source_tree_hash.clone()),
                    tested.clone(),
                );
            }
            history
                .executed
                .insert((gate_policy.command.clone(), source_tree_hash.clone()));
            if !dependency_bootstrap_reused
                && let Some((manager, canonical_command)) = dependency_bootstrap_command(&repo.root)
                && command_starts_with_dependency_bootstrap(&gate_policy.command, manager)
            {
                reporter.record_dependency_state(
                    DependencyState::inspect(&repo.root, manager, canonical_command)?.completed(),
                )?;
            }
        }
        let processed = process_command_output(
            &repo.root,
            &effective_command,
            &gate_output,
            passed,
            gate.code,
            gate_duration,
        )?;
        reporter.log(&processed.model_summary)?;
        // A git tree names the committable snapshot, not an observed commit.
        // Never attach a tested tree when the command did not run.
        let report_output = approved_problem
            .as_ref()
            .map(|reason| format!("{reason}\n{gate_output}"));
        let never_executed = gate.out_of_time || gate.status == "failed before the gate ran";
        let partial_execution = approved.is_some()
            && !never_executed
            && !changed_tree
            && !skips.is_empty()
            && (gate.success || unavailable.is_some());
        if partial_execution {
            // Some checks ran, but the approved gate did not execute in full.
            // Retain the actual tested tree and report the incomplete result.
            api.report_approved_gate_not_run(
                &ticket.id,
                &run.id,
                &gate_policy.id,
                &effective_command,
                report_output.as_deref().unwrap_or(&gate_output),
                (
                    approved.expect("approved partial gate"),
                    tested_tree.as_deref(),
                ),
            )?;
        } else if approved.is_some() && never_executed {
            report_gate_not_run(
                api,
                &ticket.id,
                &run.id,
                &gate_policy.id,
                &effective_command,
                report_output.as_deref().unwrap_or(&gate_output),
                approved,
            )?;
        } else {
            api.report_quality_gate(
                &ticket.id,
                &crate::api::QualityGateReport {
                    run_id: &run.id,
                    gate_id: &gate_policy.id,
                    command: &effective_command,
                    passed,
                    output: report_output.as_deref().unwrap_or(&gate_output),
                    policy_evidence: evidence,
                    tests: if never_executed
                        || changed_tree
                        || unavailable.is_some()
                        || !skips.is_empty()
                        || infrastructure.is_some()
                    {
                        None
                    } else {
                        gate.tests.as_ref()
                    },
                },
            )?;
        }
        reported.insert(gate_policy.id.clone());
        // Keep explicit partial checks non-green, even if the command exited
        // successfully. A failed gate result above is not a report of passes.
        if approved.is_none()
            && let Some(note) = repository_gate::skipped_note(&effective_command, &skips)
        {
            report_gate_not_run(
                api,
                &ticket.id,
                &run.id,
                repository_gate::PARTIAL_GATE_ID,
                "Repository gate (parts not run)",
                &note,
                approved,
            )?;
        }
        reporter.step(
            &gate_policy.id,
            if passed {
                StepStatus::Completed
            } else {
                StepStatus::Failed
            },
            if passed {
                "Quality gate passed"
            } else if approved_problem.is_some() {
                "Approved quality gate did not verify the source tree"
            } else if let Some(RunFailure::GateOutOfMemory { retry, .. }) = &infrastructure {
                match retry {
                    gate_memory::OutOfMemoryRetry::KilledAgain { .. } => "Quality gate was killed for lack of memory again on the retry with fewer build jobs; the sandbox needs more memory",
                    gate_memory::OutOfMemoryRetry::TimedOut { .. } => "Quality gate was killed for lack of memory, and the retry with fewer build jobs ran out of the gate's time",
                    gate_memory::OutOfMemoryRetry::NotRun => "Quality gate was killed for lack of memory; no time left to retry with fewer build jobs",
                }
            } else if matches!(infrastructure, Some(RunFailure::GateEnvironmentMissing { .. })) {
                "Quality gate failed because the machine lacks something it needs; no repair attempt is spent on it"
            } else if tool_only_failure.is_some() {
                "Repository gate passed except for a check skipped because its tool could not be prepared"
            } else if unavailable.is_some() {
                "Repository gate could not run in this sandbox"
            } else {
                "Quality gate failed"
            },
            Some(json!({
                "gate_id": gate_policy.id,
                "gate_invocation": invocation,
                "exit_code": gate.code,
                // The signal that ended it, when one did: SIGTERM from a
                // stopping service is not SIGKILL from the OOM killer.
                "signal": gate.signal,
                "source_tree_hash": source_tree_hash,
                "source_tree_hash_after": after_tree,
                "tested_tree_sha": tested_tree,
                "base_commit": base_commit,
                "quality_gate_policy": approved,
                "incomplete": approved_incomplete,
                "not_run": never_executed || partial_execution,
                "raw_output_location": processed.raw_output_location,
                "original_characters": processed.original_characters,
                "model_characters": processed.model_characters,
                "duration_ms": gate_total_started.elapsed().as_millis(),
                "output_mode": processed.mode,
                "truncated": processed.truncated,
                "out_of_memory": matches!(infrastructure, Some(RunFailure::GateOutOfMemory { .. })),
                "missing_environment": matches!(infrastructure, Some(RunFailure::GateEnvironmentMissing { .. }))
            })),
        )?;
        record_gate_result(
            &mut outcome,
            gate_policy.required,
            passed,
            unavailable.is_some(),
            infrastructure,
            || QualityGateFailure {
                gate_id: gate_policy.id.clone(),
                command: effective_command,
                status: gate.status.clone(),
                output: processed.model_summary,
            },
        )?;
    }

    reporter.set_phase(RunPhase::Publishing);
    Ok(outcome)
}

/// Approved prerequisites may not silently degrade to a partial gate. The
/// legacy CI preparation path already uses a pinned base workflow and a
/// disposable Postgres guard rather than external database credentials.
fn approved_gate_preparation_problem(
    needs_postgres: bool,
    preparation: Option<&CiGatePreparation<'_>>,
) -> Option<String> {
    if let Some(preparation) = preparation {
        if preparation.migration_failure.is_some() {
            return None;
        }
        if !preparation.unprepared.is_empty() {
            return Some(format!(
                "Approved gate preparation is incomplete: {}",
                preparation.unprepared.join("; ")
            ));
        }
    }
    if needs_postgres && preparation.is_none_or(|p| p.postgres.is_none()) {
        return Some("Approved policy needs a disposable Postgres, but the worker could not provision one from the base workflow".to_owned());
    }
    None
}

fn approved_gate_environment_failure(gate_id: &str, reason: &str) -> RunFailure {
    RunFailure::GateEnvironmentMissing {
        gate_id: gate_id.to_owned(),
        missing: gate_environment::MissingEnvironment {
            signature: "approved repository quality gate".to_owned(),
            missing: reason.to_owned(),
            remedy: "Review the approved policy and prepare its required worker tools/services before retrying".to_owned(),
        },
    }
}

/// Records how a gate ended. A required gate killed for lack of memory, or
/// failed because the machine lacks a browser or library, stops the run, never a repair
/// session: the agent cannot give the sandbox memory or install it. Any
/// other failure of a required gate that ran is left for repair.
fn record_gate_result(
    outcome: &mut QualityGateOutcome,
    required: bool,
    passed: bool,
    unavailable: bool,
    infrastructure_failure: Option<RunFailure>,
    failure: impl FnOnce() -> QualityGateFailure,
) -> Result<()> {
    if let Some(stop) = infrastructure_failure
        && required
    {
        return Err(stop.into());
    }
    if required && !passed && !unavailable {
        outcome.failures.push(failure());
    }
    Ok(())
}

/// Why a failed gate stops the run without a repair, if it does: killed
/// for lack of memory, which wins, or failed because the machine lacks a
/// Playwright browser or a shared library. No repair attempt fixes either.
fn gate_infrastructure_failure(
    gate_id: &str,
    output: &str,
    repo_root: &Path,
    passed: bool,
    unavailable: bool,
    out_of_memory: Option<RunFailure>,
) -> Option<RunFailure> {
    let explained = unavailable || out_of_memory.is_some();
    out_of_memory
        .or_else(|| gate_missing_environment(gate_id, output, repo_root, passed, explained))
}

/// The missing-environment failure for a gate that failed and was not
/// already explained as unavailable or out of memory.
fn gate_missing_environment(
    gate_id: &str,
    output: &str,
    repo_root: &Path,
    passed: bool,
    already_explained: bool,
) -> Option<RunFailure> {
    (!passed && !already_explained)
        .then(|| missing_environment_failure(gate_id, output, repo_root))
        .flatten()
}

/// The run's failure when a failed gate's output says the machine lacks a
/// Playwright browser or a shared library.
fn missing_environment_failure(
    gate_id: &str,
    output: &str,
    repo_root: &Path,
) -> Option<RunFailure> {
    gate_environment::classify(output, repo_root).map(|missing| {
        RunFailure::GateEnvironmentMissing {
            gate_id: gate_id.to_owned(),
            missing,
        }
    })
}

/// Where a quality gate's progress goes: the run's reporter, or a recorder
/// in tests.
trait GateProgress {
    fn log(&self, message: &str) -> Result<()>;
    fn step(
        &self,
        name: &str,
        status: StepStatus,
        message: &str,
        metadata: Option<serde_json::Value>,
    ) -> Result<()>;
}

impl GateProgress for Reporter<'_> {
    fn log(&self, message: &str) -> Result<()> {
        Reporter::log(self, message)
    }

    fn step(
        &self,
        name: &str,
        status: StepStatus,
        message: &str,
        metadata: Option<serde_json::Value>,
    ) -> Result<()> {
        Reporter::step(self, name, status, message, metadata)
    }
}

/// The time one gate may take: its own timeout, which ends at `end`, and
/// the run's `deadline`.
#[derive(Clone, Copy)]
struct GateBudget {
    end: Instant,
    deadline: Instant,
}

/// The timeout for a gate attempt starting at `now`: what is left of the
/// gate's own timeout, which ends at `budget_end`, capped by the run's
/// `deadline` as [`step_timeout`] does. `None` when either has no time left.
fn gate_attempt_timeout(budget_end: Instant, deadline: Instant, now: Instant) -> Option<Duration> {
    let left = budget_end.saturating_duration_since(now);
    if left.is_zero() {
        return None;
    }
    step_timeout(left, deadline, now)
}

/// Whether a retry starting at `now` gets at least `floor` of the gate's
/// remaining budget (and the run's time), so it is not started only to time
/// out.
fn retry_fits(budget_end: Instant, deadline: Instant, now: Instant, floor: Duration) -> bool {
    gate_attempt_timeout(budget_end, deadline, now).is_some_and(|timeout| timeout >= floor)
}

/// A gate's last run, and why the run must stop for an operator, if it must.
struct MemoryCheckedGate {
    gate: GateRun,
    /// The gate was killed for lack of memory, and either the retry with
    /// fewer build jobs was too, or no time was left for it.
    out_of_memory: Option<RunFailure>,
}

/// Runs a gate, and once more with fewer build jobs if the sandbox killed it
/// for lack of memory: no code change fixes that, so it is not left for a
/// repair session. The retry gets what is left of the gate's own timeout,
/// never a fresh one. `run_gate` runs the gate with an environment;
/// `environment` is the first run's, whose `CARGO_BUILD_JOBS` (from the
/// sandbox or the workflow) the retry replaces.
fn run_gate_with_memory_retry(
    progress: &dyn GateProgress,
    gate_id: &str,
    environment: &[(String, String)],
    sandbox: Option<gate_memory::SandboxResources>,
    budget: GateBudget,
    mut run_gate: impl FnMut(&[(String, String)]) -> Result<GateRun>,
) -> Result<MemoryCheckedGate> {
    let gate = run_gate(environment)?;
    if !gate.killed_for_memory() {
        return Ok(MemoryCheckedGate {
            gate,
            out_of_memory: None,
        });
    }
    let cpus = sandbox.map_or_else(
        || {
            thread::available_parallelism()
                .map_or(2, |cpus| u16::try_from(cpus.get()).unwrap_or(u16::MAX))
        },
        |resources| resources.cpus,
    );
    let jobs = gate_memory::reduced_build_jobs(cpus, build_jobs_setting(environment));
    let retry_step = format!("{gate_id}_out_of_memory_retry");
    let details = |retried: bool| {
        json!({
            "gate_id": gate_id,
            "classification": "infrastructure",
            "cause": "out_of_memory",
            "retried": retried,
            "build_jobs": retried.then_some(jobs),
            "sandbox_memory_bytes": sandbox.map(|resources| resources.memory_bytes),
            "sandbox_cpus": sandbox.map(|resources| resources.cpus),
        })
    };
    let output = combine_output(&gate.stdout, &gate.stderr);
    let out_of_memory = |retry| {
        Some(RunFailure::GateOutOfMemory {
            gate_id: gate_id.to_owned(),
            retry,
            sandbox,
        })
    };
    // With fewer jobs the retry is no faster than the run that was killed:
    // starting it with less time left than that run took would only time out.
    let floor = MIN_GATE_STEP.max(gate.duration);
    if !retry_fits(budget.end, budget.deadline, Instant::now(), floor) {
        let message = "Quality gate was killed for lack of memory (infrastructure, not a code failure); no time left to retry with fewer build jobs";
        eprintln!("[warning] {message}");
        progress.log(&format!("{message}\n{output}"))?;
        progress.step(
            &retry_step,
            StepStatus::Failed,
            message,
            Some(details(false)),
        )?;
        return Ok(MemoryCheckedGate {
            gate,
            out_of_memory: out_of_memory(gate_memory::OutOfMemoryRetry::NotRun),
        });
    }
    let setting = format!("{}={jobs}", gate_memory::BUILD_JOBS_VARIABLE);
    let message = format!(
        "Quality gate was killed for lack of memory (infrastructure, not a code failure); retrying once with {setting}"
    );
    eprintln!("[warning] {message}");
    progress.log(&format!("{message}\n{output}"))?;
    progress.step(
        &retry_step,
        StepStatus::Running,
        &message,
        Some(details(true)),
    )?;
    let mut retry_environment = environment.to_vec();
    retry_environment.retain(|(name, _)| name != gate_memory::BUILD_JOBS_VARIABLE);
    retry_environment.push((
        gate_memory::BUILD_JOBS_VARIABLE.to_owned(),
        jobs.to_string(),
    ));
    let retry = match run_gate(&retry_environment) {
        Ok(retry) => retry,
        // Still the sandbox's memory, not the code: keep that classification
        // rather than ending the run as a generic timeout.
        Err(error) if command::is_timeout(&error) => {
            let message =
                format!("Quality gate retry with {setting} ran out of the gate's time: {error:#}");
            eprintln!("[warning] {message}");
            progress.log(&message)?;
            progress.step(
                &retry_step,
                StepStatus::Failed,
                &message,
                Some(details(true)),
            )?;
            return Ok(MemoryCheckedGate {
                gate,
                out_of_memory: out_of_memory(gate_memory::OutOfMemoryRetry::TimedOut {
                    build_jobs: jobs,
                }),
            });
        }
        Err(error) => return Err(error),
    };
    let killed_again = retry.killed_for_memory();
    let (status, message) = if retry.success {
        (
            StepStatus::Completed,
            format!("Quality gate passed on the retry with {setting}"),
        )
    } else if killed_again {
        (
            StepStatus::Failed,
            format!("Quality gate was killed for lack of memory again with {setting}"),
        )
    } else {
        (
            StepStatus::Failed,
            format!("Quality gate ran with {setting} and failed on its code"),
        )
    };
    progress.step(&retry_step, status, &message, Some(details(true)))?;
    Ok(MemoryCheckedGate {
        out_of_memory: if killed_again {
            out_of_memory(gate_memory::OutOfMemoryRetry::KilledAgain { build_jobs: jobs })
        } else {
            None
        },
        gate: retry,
    })
}

/// How one quality gate ended.
struct GateRun {
    stdout: String,
    stderr: String,
    success: bool,
    code: Option<i32>,
    status: String,
    /// The signal that ended the gate's process, if one did.
    signal: Option<i32>,
    duration: Duration,
    /// The repository gate did not run: the run had no time left for it.
    out_of_time: bool,
    tests: Option<crate::test_ids::ReportedTests>,
}

impl GateRun {
    fn from_output(output: command::CommandOutput, duration: Duration) -> Self {
        Self {
            success: output.status.success(),
            code: output.status.code(),
            signal: exit_signal(&output.status),
            status: output.status.to_string(),
            stdout: output.stdout,
            stderr: output.stderr,
            duration,
            out_of_time: false,
            tests: None,
        }
    }

    /// A gate that failed before its command ran, with `output` as the reason.
    fn failed(output: String) -> Self {
        Self {
            stdout: String::new(),
            stderr: output,
            success: false,
            code: None,
            signal: None,
            status: "failed before the gate ran".to_owned(),
            duration: Duration::ZERO,
            out_of_time: false,
            tests: None,
        }
    }

    /// Whether the gate failed because it, or a process it ran, was killed
    /// for lack of memory.
    fn killed_for_memory(&self) -> bool {
        !self.success
            && gate_memory::killed_for_memory(
                self.signal,
                self.code,
                &combine_output(&self.stdout, &self.stderr),
            )
    }

    fn out_of_time() -> Self {
        Self {
            out_of_time: true,
            status: "not run: the run has no time left for it".to_owned(),
            ..Self::failed(String::new())
        }
    }
}

#[cfg(unix)]
fn exit_signal(status: &std::process::ExitStatus) -> Option<i32> {
    std::os::unix::process::ExitStatusExt::signal(status)
}

#[cfg(not(unix))]
fn exit_signal(_status: &std::process::ExitStatus) -> Option<i32> {
    None
}

/// The `CARGO_BUILD_JOBS` a gate ran with: the last value its environment sets.
fn build_jobs_setting(environment: &[(String, String)]) -> Option<u64> {
    environment
        .iter()
        .rev()
        .find(|(name, _)| name == gate_memory::BUILD_JOBS_VARIABLE)
        .and_then(|(_, value)| value.trim().parse().ok())
}

/// Extensions of files that hold only documentation: changing them cannot
/// affect what a focused test exercised. `.txt` is left out on purpose, since
/// files such as `requirements.txt`, `CMakeLists.txt` and test fixtures are
/// build or test inputs.
const DOCUMENTATION_EXTENSIONS: [&str; 3] = ["md", "mdx", "adoc"];

/// Exact file names (compared without case) that hold only documentation.
const DOCUMENTATION_FILE_NAMES: [&str; 4] = ["license", "license.txt", "copying", "copying.txt"];

fn is_documentation_path(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path).to_ascii_lowercase();
    DOCUMENTATION_FILE_NAMES.contains(&name.as_str())
        || name
            .rsplit_once('.')
            .is_some_and(|(_, extension)| DOCUMENTATION_EXTENSIONS.contains(&extension))
}

/// Git pathspecs that leave out exactly the paths `is_documentation_path`
/// accepts.
fn documentation_exclude_pathspecs() -> impl Iterator<Item = String> {
    DOCUMENTATION_EXTENSIONS
        .iter()
        .map(|extension| format!(":(exclude,icase,glob)**/*.{extension}"))
        .chain(
            DOCUMENTATION_FILE_NAMES
                .iter()
                .map(|name| format!(":(exclude,icase,glob)**/{name}")),
        )
}

/// Git tree of committable source contents, including unstaged and untracked
/// non-ignored changes. A private temporary index preserves the real index;
/// HEAD alone is not the tree of the model's edited checkout.
fn tested_worktree_sha(root: &std::path::Path) -> Result<String> {
    let scratch = tempfile::tempdir()?;
    let index = scratch.path().join("index");
    let capture = |args: &[&str]| -> Result<String> {
        let output =
            command::capture_with_env("git", args, root, [("GIT_INDEX_FILE", index.as_os_str())])?;
        if !output.status.success() {
            bail!("could not snapshot the gate worktree: {}", output.stderr);
        }
        Ok(output.stdout)
    };
    capture(&["read-tree", "HEAD"])?;
    capture(&["add", "-A", "--", "."])?;
    let tree = capture(&["write-tree"])?;
    let tree = tree.trim();
    if !matches!(tree.len(), 40 | 64)
        || !tree
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        bail!("git did not produce a valid worktree tree id");
    }
    Ok(tree.to_owned())
}

fn report_gate_not_run(
    api: &RustGridClient,
    ticket: &str,
    run: &str,
    id: &str,
    command: &str,
    summary: &str,
    approved: Option<&crate::manifest::QualityGatePolicyProvenance>,
) -> Result<()> {
    match approved {
        Some(policy) => {
            api.report_approved_gate_not_run(ticket, run, id, command, summary, (policy, None))
        }
        None => api.report_quality_gate_not_run(ticket, run, id, command, summary),
    }
}

fn source_tree_hash(root: &std::path::Path) -> Result<String> {
    tree_fingerprint(root, false)
}

/// The source-tree fingerprint with documentation-only paths left out, so
/// focused-validation evidence survives later README or CHANGELOG edits.
fn code_tree_hash(root: &std::path::Path) -> Result<String> {
    tree_fingerprint(root, true)
}

fn tree_fingerprint(root: &std::path::Path, without_documentation: bool) -> Result<String> {
    fn append_field(digest: &mut Sha256, name: &str, value: &[u8]) {
        digest.update((name.len() as u64).to_be_bytes());
        digest.update(name.as_bytes());
        digest.update((value.len() as u64).to_be_bytes());
        digest.update(value);
    }

    let head = command::checked("git", ["rev-parse", "HEAD"], root)?;
    let origin = command::capture("git", ["remote", "get-url", "origin"], root)?;
    let identity = if origin.status.success() {
        origin.stdout.trim().to_owned()
    } else {
        root.canonicalize()
            .unwrap_or_else(|_| root.to_path_buf())
            .to_string_lossy()
            .into_owned()
    };
    let mut diff_args = vec![
        "diff".to_owned(),
        "--binary".into(),
        "HEAD".into(),
        "--".into(),
    ];
    if without_documentation {
        diff_args.push(".".into());
        diff_args.extend(documentation_exclude_pathspecs());
    }
    let diff = command::capture("git", &diff_args, root)?;
    let untracked = command::capture(
        "git",
        ["ls-files", "--others", "--exclude-standard", "-z"],
        root,
    )?;
    if !diff.status.success() || !untracked.status.success() {
        bail!("could not fingerprint the repository working tree");
    }
    let mut digest = Sha256::new();
    append_field(&mut digest, "repository", identity.as_bytes());
    append_field(&mut digest, "head", head.trim().as_bytes());
    append_field(&mut digest, "tracked_diff", diff.stdout.as_bytes());
    let mut untracked_paths = untracked
        .stdout
        .split('\0')
        .filter(|value| !value.is_empty())
        .filter(|value| !(without_documentation && is_documentation_path(value)))
        .collect::<Vec<_>>();
    untracked_paths.sort_unstable();
    for relative in untracked_paths {
        append_field(&mut digest, "untracked_path", relative.as_bytes());
        let path = root.join(relative);
        if path.is_file() {
            let content = std::fs::read(&path)
                .with_context(|| format!("could not fingerprint {}", path.display()))?;
            append_field(
                &mut digest,
                "untracked_sha256",
                hex::encode(Sha256::digest(content)).as_bytes(),
            );
        }
    }
    for lockfile in [
        "Cargo.lock",
        "package-lock.json",
        "pnpm-lock.yaml",
        "yarn.lock",
        "bun.lockb",
    ] {
        let path = root.join(lockfile);
        if path.is_file() {
            append_field(&mut digest, "lockfile_name", lockfile.as_bytes());
            append_field(
                &mut digest,
                "lockfile_content",
                &std::fs::read(&path)
                    .with_context(|| format!("could not fingerprint {}", path.display()))?,
            );
        }
    }
    Ok(hex::encode(digest.finalize()))
}

fn gate_command_without_redundant_bootstrap(
    root: &std::path::Path,
    command: &str,
    installed: Option<&DependencyState>,
) -> Result<(String, bool)> {
    let Some(installed) = installed else {
        return Ok((command.into(), false));
    };
    let current = DependencyState::inspect(root, &installed.manager, &installed.command)?;
    if !installed.reusable_against(&current) {
        return Ok((command.into(), false));
    }
    let mut segments = command.split("&&").map(str::trim).collect::<Vec<_>>();
    let Some(first) = segments.first() else {
        return Ok((command.into(), false));
    };
    let is_bootstrap = command_starts_with_dependency_bootstrap(first, &installed.manager);
    if !is_bootstrap {
        return Ok((command.into(), false));
    }
    segments.remove(0);
    Ok((segments.join(" && "), true))
}

fn command_starts_with_dependency_bootstrap(command: &str, manager: &str) -> bool {
    let first = command.split("&&").next().unwrap_or_default().trim();
    match manager {
        "npm" => first.starts_with("npm ci"),
        "pnpm" => first.starts_with("pnpm install"),
        "yarn" => first.starts_with("yarn install"),
        "bun" => first.starts_with("bun install"),
        _ => false,
    }
}

pub(crate) fn truncate_text(value: &str, max: usize) -> String {
    if value.len() <= max {
        return value.to_owned();
    }
    let mut end = max;
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}\n...[truncated]", &value[..end])
}

pub(crate) fn child_limits(context: &AppContext, timeout: Duration) -> command::ChildLimits {
    command::ChildLimits {
        address_space_bytes: context.config.max_child_memory_bytes,
        file_bytes: context.config.max_child_file_bytes,
        open_files: context.config.max_child_open_files,
        cpu_seconds: timeout.as_secs().saturating_add(1),
    }
}

pub(crate) fn combine_output(stdout: &str, stderr: &str) -> String {
    match (stdout.is_empty(), stderr.is_empty()) {
        (true, true) => String::new(),
        (false, true) => stdout.to_owned(),
        (true, false) => stderr.to_owned(),
        (false, false) => format!("{stdout}\n{stderr}"),
    }
}

fn print_output(stdout: &str, stderr: &str) {
    if !stdout.is_empty() {
        println!("{stdout}");
    }
    if !stderr.is_empty() {
        eprintln!("{stderr}");
    }
}

fn attempted_worker_owned_command(
    line: &str,
    gates: &[crate::manifest::QualityGatePolicy],
) -> Option<String> {
    let event = serde_json::from_str::<serde_json::Value>(line).ok()?;
    if event.get("type").and_then(serde_json::Value::as_str) != Some("item.started") {
        return None;
    }
    let item = event.get("item")?;
    if item.get("type").and_then(serde_json::Value::as_str) != Some("command_execution") {
        return None;
    }
    let command = item
        .get("command")
        .and_then(serde_json::Value::as_str)?
        .trim();
    attempted_worker_owned_command_for(command, gates)
}

fn attempted_worker_owned_command_for(
    command: &str,
    gates: &[crate::manifest::QualityGatePolicy],
) -> Option<String> {
    command
        .split("&&")
        .flat_map(|segment| segment.split(';'))
        .map(str::trim)
        .any(|candidate| {
            gates
                .iter()
                .flat_map(|gate| gate.command.split("&&"))
                .any(|worker_command| command_matches_full_gate(candidate, worker_command))
        })
        .then(|| command.to_owned())
}

fn normalize_command(command: &str) -> String {
    command.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn command_matches_full_gate(candidate: &str, configured: &str) -> bool {
    let candidate = normalize_command(candidate);
    let configured = normalize_command(configured);
    if candidate == configured {
        return true;
    }
    let Some(suffix) = candidate.strip_prefix(&format!("{configured} ")) else {
        return false;
    };
    if configured.contains(" build") || configured.ends_with("build") {
        return true;
    }
    let broad_flags = [
        "--",
        "--run",
        "--all",
        "--all-targets",
        "--all-features",
        "--workspace",
        "--coverage",
        "--runinband",
        "--watch=false",
        "--no-watch",
        "--ci",
    ];
    let normalized_suffix = suffix.to_ascii_lowercase();
    let tokens = normalized_suffix.split_whitespace().collect::<Vec<_>>();
    !tokens.is_empty()
        && tokens
            .iter()
            .all(|token| broad_flags.contains(token) || token.starts_with("--color"))
}

pub(crate) fn derived_progress_from_line(line: &str) -> Option<(String, &'static str)> {
    let event = serde_json::from_str::<serde_json::Value>(line).ok()?;
    if event.get("type").and_then(serde_json::Value::as_str) != Some("item.started") {
        return None;
    }
    let item = event.get("item")?;
    match item.get("type").and_then(serde_json::Value::as_str)? {
        "file_change" => Some(("updating_implementation".into(), "Updating implementation")),
        "command_execution" => {
            let command = item
                .get("command")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default()
                .to_ascii_lowercase();
            if command.contains("test") || command.contains("check") || command.contains("lint") {
                Some(("focused_validation".into(), "Running focused validation"))
            } else if command.contains("rg ")
                || command.contains("grep ")
                || command.contains("find ")
            {
                Some(("searching_source".into(), "Searching relevant source files"))
            } else {
                Some((
                    "inspecting_repository".into(),
                    "Inspecting relevant repository state",
                ))
            }
        }
        // Claude Code searches and reads through dedicated tools instead of a shell.
        "mcp_tool_call" => match item.get("tool").and_then(serde_json::Value::as_str)? {
            "Grep" | "Glob" => Some(("searching_source".into(), "Searching relevant source files")),
            "Read" | "LS" => Some((
                "inspecting_repository".into(),
                "Inspecting relevant repository state",
            )),
            _ => None,
        },
        _ => None,
    }
}

fn should_publish_feedback(message: &str, published: u32) -> bool {
    let normalized = message.to_ascii_lowercase();
    published == 0
        || normalized.contains("rustgrid_agent_status:")
        || normalized.contains("human_action_required:")
        || normalized.contains("scope decision")
        || normalized.contains("preserving")
        || normalized.contains("cannot safely")
}

fn is_completion_feedback(message: &str) -> bool {
    message
        .to_ascii_uppercase()
        .contains("RUSTGRID_AGENT_STATUS: COMPLETED")
}

fn feedback_from_output_line(line: &str) -> Option<String> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return None;
    }
    let Ok(event) = serde_json::from_str::<serde_json::Value>(trimmed) else {
        return Some(trimmed.to_owned());
    };
    match event.get("type").and_then(serde_json::Value::as_str) {
        Some("item.completed") => {
            let item = event.get("item")?;
            (item.get("type")?.as_str()? == "agent_message")
                .then(|| item.get("text")?.as_str().map(str::to_owned))?
        }
        Some("error") => event
            .get("message")
            .and_then(serde_json::Value::as_str)
            .map(|message| format!("Agent error: {message}")),
        _ => None,
    }
}

fn blocked_action_from_feedback(message: &str) -> Option<String> {
    if !message
        .to_ascii_uppercase()
        .contains("RUSTGRID_AGENT_STATUS: BLOCKED")
    {
        return None;
    }
    message
        .lines()
        .find_map(|line| {
            let (label, value) = line.split_once(':')?;
            label
                .trim()
                .eq_ignore_ascii_case("HUMAN_ACTION_REQUIRED")
                .then(|| value.trim().to_owned())
        })
        .filter(|value| !value.is_empty())
        .or_else(|| {
            Some("The coding agent reported that human intervention is required".to_owned())
        })
}

fn is_validation_only_blocker(action: &str) -> bool {
    let action = action.to_ascii_lowercase();
    let mentions_validation = [
        "test",
        "build",
        "lint",
        "typecheck",
        "type check",
        "visual inspection",
        "screenshot",
        "dependencies",
        "dependency install",
    ]
    .iter()
    .any(|term| action.contains(term));
    let mentions_validation_infrastructure = [
        "network",
        "registry",
        "dependencies",
        "dependency",
        "browser",
        "dev server",
        "dev-server",
        "tool",
    ]
    .iter()
    .any(|term| action.contains(term));
    let mentions_implementation_blocker = [
        "credential",
        "secret",
        "permission",
        "approval",
        "decision",
        "requirement",
        "production access",
    ]
    .iter()
    .any(|term| action.contains(term));

    mentions_validation && mentions_validation_infrastructure && !mentions_implementation_blocker
}

fn is_transient_gate_failure(output: &str) -> bool {
    let output = output.to_ascii_lowercase();
    [
        "eai_again",
        "econnreset",
        "etimedout",
        "temporary failure in name resolution",
        "could not resolve host",
        "network is unreachable",
        "request or response body error: operation timed out",
    ]
    .iter()
    .any(|signature| output.contains(signature))
}

pub(crate) fn short_sha(sha: &str) -> &str {
    sha.get(..sha.len().min(12)).unwrap_or(sha)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn guardrail_request() -> EscalationRequest {
        EscalationRequest {
            boundary_ids: Vec::new(),
            guardrail_ids: vec!["scope.dependencies".into()],
            reason: "The importer needs the csv crate.".into(),
            proposed_change: None,
        }
    }

    #[test]
    fn a_cloud_run_that_hits_an_ask_guardrail_waits_for_an_architect() {
        let (client, requests) = crate::api::test_support::run_server(vec![(
            "201 Created",
            r#"{"id":"esc-7","agent_run_id":"run-1","architecture_version":2,"boundary_ids":[],"guardrail_ids":["scope.dependencies"],"reason":"csv","source":"agent","status":"open"}"#.into(),
        )]);
        let request = guardrail_request();
        assert_eq!(
            raise_escalation(&client, "run-1", &request).unwrap(),
            Raised::Escalation("esc-7".into())
        );
        assert!(
            requests
                .recv()
                .unwrap()
                .contains(r#""guardrail_ids":["scope.dependencies"]"#)
        );
        // The run ends blocked on a person, which RustGrid shows as waiting
        // for an architect while the escalation is open.
        let action = escalation_wait_action("esc-7", Some(&request.subject()));
        assert!(
            action.contains("esc-7 (guardrails scope.dependencies)"),
            "{action}"
        );
        assert!(action.contains("a rerun receives the decision"), "{action}");
        let failure = crate::error::ExecutionFailure::from_anyhow(
            RunFailure::HumanIntervention { action }.into(),
        );
        assert_eq!(
            failure.failure_kind(),
            crate::error::FailureKind::HumanIntervention
        );
    }

    #[test]
    fn a_cloud_run_says_plainly_when_it_cannot_escalate_a_guardrail() {
        for (status, body, expected) in [
            (
                "422 Unprocessable Entity",
                "Failed to deserialize the JSON body into the target type: unknown field `guardrail_ids`",
                "does not accept guardrail escalations yet",
            ),
            (
                "400 Bad Request",
                r#"{"code":"architecture_guardrail_unknown","details":{"guardrail_id":"scope.dependencies"}}"#,
                "not a guardrail it knows",
            ),
            (
                "400 Bad Request",
                r#"{"code":"architecture_guardrail_not_ask","details":{"guardrail_id":"scope.dependencies","level":"block"}}"#,
                "is at level block",
            ),
        ] {
            let (client, _) = crate::api::test_support::run_server(vec![(status, body.into())]);
            let Raised::Refused { action, error } =
                raise_escalation(&client, "run-1", &guardrail_request()).unwrap()
            else {
                panic!("expected a refusal for {body}");
            };
            assert!(action.contains(expected), "{action}");
            assert!(error.contains(status.split(' ').next().unwrap()), "{error}");
        }
        // Anything else is not dressed up as a refusal.
        let (client, _) = crate::api::test_support::run_server(vec![(
            "409 Conflict",
            r#"{"code":"lease_lost"}"#.into(),
        )]);
        assert!(raise_escalation(&client, "run-1", &guardrail_request()).is_err());
    }

    #[test]
    fn the_gate_and_its_preparation_stop_at_the_run_deadline() {
        let now = Instant::now();
        let limit = Duration::from_secs(2_700);
        // A 1-hour run 25 minutes in leaves 35 minutes, less the margin.
        let deadline = now + Duration::from_secs(35 * 60);
        assert_eq!(
            step_timeout(limit, deadline, now),
            Some(Duration::from_secs(35 * 60) - GATE_DEADLINE_MARGIN)
        );
        // A step shorter than the time left keeps its own limit.
        assert_eq!(
            step_timeout(GATE_TOOL_TIMEOUT, deadline, now),
            Some(GATE_TOOL_TIMEOUT)
        );
        // When it no longer fits, nothing starts.
        assert_eq!(
            step_timeout(
                limit,
                now + GATE_DEADLINE_MARGIN + Duration::from_secs(5),
                now
            ),
            None
        );
        assert_eq!(step_timeout(limit, now, now + Duration::from_secs(1)), None);
        let reported = GateRun::out_of_time();
        assert!(reported.out_of_time && !reported.success);
    }

    #[cfg(unix)]
    #[test]
    fn a_gate_killed_by_sigkill_or_a_linker_kill_is_out_of_memory() {
        let run = |script: &str| {
            let output = std::process::Command::new("sh")
                .args(["-c", script])
                .output()
                .unwrap();
            GateRun::from_output(
                command::CommandOutput {
                    status: output.status,
                    stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
                    stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
                },
                Duration::ZERO,
            )
        };
        let killed = run("kill -9 $$");
        assert_eq!(killed.signal, Some(9));
        assert!(killed.killed_for_memory());
        let linker =
            run("echo 'collect2: fatal error: ld terminated with signal 9 [Killed]' >&2; exit 101");
        assert!(linker.killed_for_memory());
        let failing_test = run("echo 'test result: FAILED. 1 passed; 1 failed' >&2; exit 101");
        assert!(!failing_test.killed_for_memory());
        assert!(!run("true").killed_for_memory());
    }

    /// Records a gate's progress instead of reporting it.
    #[derive(Default)]
    struct RecordedProgress {
        steps: RefCell<Vec<(String, &'static str, String, serde_json::Value)>>,
    }

    impl GateProgress for RecordedProgress {
        fn log(&self, _message: &str) -> Result<()> {
            Ok(())
        }

        fn step(
            &self,
            name: &str,
            status: StepStatus,
            message: &str,
            metadata: Option<serde_json::Value>,
        ) -> Result<()> {
            self.steps.borrow_mut().push((
                name.to_owned(),
                status.as_str(),
                message.to_owned(),
                metadata.unwrap_or_default(),
            ));
            Ok(())
        }
    }

    fn finished_gate(code: i32, output: &str) -> GateRun {
        GateRun {
            stdout: output.to_owned(),
            stderr: String::new(),
            success: code == 0,
            code: Some(code),
            status: format!("exit status: {code}"),
            signal: None,
            duration: Duration::from_secs(1),
            out_of_time: false,
            tests: None,
        }
    }

    const OOM_LINKER: &str = "collect2: fatal error: ld terminated with signal 9 [Killed]\n";

    fn budget(gate_left: Duration) -> GateBudget {
        let now = Instant::now();
        GateBudget {
            end: now + gate_left,
            deadline: now + Duration::from_secs(3600),
        }
    }

    /// Runs the memory-checked gate, answering each run with the next of
    /// `results`, and returns it with each run's environment.
    fn memory_checked(
        progress: &RecordedProgress,
        budget: GateBudget,
        results: Vec<GateRun>,
    ) -> (MemoryCheckedGate, Vec<Vec<(String, String)>>) {
        memory_checked_with(progress, budget, results.into_iter().map(Ok).collect())
    }

    /// [`memory_checked`], where a gate run may also fail, as on a timeout.
    fn memory_checked_with(
        progress: &RecordedProgress,
        budget: GateBudget,
        results: Vec<Result<GateRun>>,
    ) -> (MemoryCheckedGate, Vec<Vec<(String, String)>>) {
        // The sandbox's jobs, then the workflow's, which wins on the first run.
        let environment = [
            ("CARGO_BUILD_JOBS".to_owned(), "3".to_owned()),
            ("SQLX_OFFLINE".to_owned(), "true".to_owned()),
            ("CARGO_BUILD_JOBS".to_owned(), "4".to_owned()),
        ];
        let mut results = results.into_iter();
        let mut environments = Vec::new();
        let checked = run_gate_with_memory_retry(
            progress,
            "repository_gate",
            &environment,
            Some(gate_memory::SandboxResources {
                cpus: 4,
                memory_bytes: 8 * 1024 * 1024 * 1024,
            }),
            budget,
            |environment| {
                environments.push(environment.to_vec());
                results.next().expect("no more gate runs expected")
            },
        )
        .unwrap();
        (checked, environments)
    }

    fn record(checked: MemoryCheckedGate) -> (Result<()>, QualityGateOutcome) {
        let mut outcome = QualityGateOutcome::default();
        let passed = checked.gate.success;
        let result = record_gate_result(
            &mut outcome,
            true,
            passed,
            false,
            checked.out_of_memory,
            || QualityGateFailure {
                gate_id: "repository_gate".into(),
                command: "cargo test".into(),
                status: checked.gate.status.clone(),
                output: checked.gate.stderr.clone(),
            },
        );
        (result, outcome)
    }

    #[test]
    fn a_gate_killed_for_memory_passes_on_a_retry_with_fewer_build_jobs() {
        let progress = RecordedProgress::default();
        let (checked, environments) = memory_checked(
            &progress,
            budget(Duration::from_secs(600)),
            vec![finished_gate(137, ""), finished_gate(0, "test result: ok")],
        );
        assert_eq!(environments.len(), 2);
        // The first run keeps the workflow's setting; the retry replaces
        // every CARGO_BUILD_JOBS with fewer jobs than the workflow's 4.
        assert_eq!(build_jobs_setting(&environments[0]), Some(4));
        let retry_jobs: Vec<_> = environments[1]
            .iter()
            .filter(|(name, _)| name == "CARGO_BUILD_JOBS")
            .map(|(_, value)| value.as_str())
            .collect();
        assert_eq!(retry_jobs, ["2"]);
        assert!(environments[1].contains(&("SQLX_OFFLINE".to_owned(), "true".to_owned())));
        assert!(checked.gate.success && checked.out_of_memory.is_none());
        let steps = progress.steps.borrow();
        let retry_steps: Vec<_> = steps
            .iter()
            .map(|(name, status, _, _)| (name.as_str(), *status))
            .collect();
        assert_eq!(
            retry_steps,
            [
                ("repository_gate_out_of_memory_retry", "running"),
                ("repository_gate_out_of_memory_retry", "completed")
            ]
        );
        assert_eq!(steps[0].3["build_jobs"], 2);
        assert_eq!(steps[0].3["retried"], true);
        drop(steps);
        // The run goes on.
        let (result, outcome) = record(checked);
        assert!(result.is_ok() && outcome.passed());
    }

    #[test]
    fn a_gate_killed_for_memory_twice_stops_the_run_without_a_repair() {
        let progress = RecordedProgress::default();
        let (checked, environments) = memory_checked(
            &progress,
            budget(Duration::from_secs(600)),
            vec![
                finished_gate(101, OOM_LINKER),
                finished_gate(101, OOM_LINKER),
            ],
        );
        assert_eq!(environments.len(), 2);
        assert!(matches!(
            &checked.out_of_memory,
            Some(RunFailure::GateOutOfMemory {
                retry: gate_memory::OutOfMemoryRetry::KilledAgain { build_jobs: 2 },
                ..
            })
        ));
        assert_eq!(progress.steps.borrow()[1].1, "failed");
        let (result, outcome) = record(checked);
        let error = result.unwrap_err();
        assert!(matches!(
            error.downcast_ref::<RunFailure>(),
            Some(RunFailure::GateOutOfMemory { .. })
        ));
        assert!(
            error
                .to_string()
                .contains("again on a retry with CARGO_BUILD_JOBS=2")
        );
        assert!(outcome.failures.is_empty(), "no repair session");
    }

    /// Playwright with Firefox and WebKit missing, as in WEB-11.
    const MISSING_BROWSERS_OUTPUT: &str = "  ✓  1 [chromium] › tests/board.spec.ts:12:3 › shows columns\n  1) [firefox] › tests/board.spec.ts:12:3 › shows columns\n    Error: browserType.launch: Executable doesn't exist at /home/agent/.cache/ms-playwright/firefox-1532/firefox/firefox\n  2) [webkit] › tests/board.spec.ts:12:3 › shows columns\n    Error: browserType.launch: Executable doesn't exist at /home/agent/.cache/ms-playwright/webkit-2248/pw_run.sh\n  96 failed\n  48 passed (41.0s)\n";

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum JunitFixture {
        Fresh,
        Large,
        PriorRetry,
        Invalid,
    }

    thread_local! {
        /// Makes the fixture's gate outlast a one-second limit.
        static SLOW_FIXTURE_GATE: Cell<bool> = const { Cell::new(false) };
        static JUNIT_FIXTURE: Cell<Option<JunitFixture>> = const { Cell::new(None) };
    }

    /// Drive the same repair loop as a real run, but with a local gate, a
    /// scripted Codex event stream and a loopback-only RustGrid reporter.
    fn run_gate_repair_fixture(output: &str) -> (anyhow::Error, usize, usize) {
        let (result, gates, repairs) = run_policy_gate_fixture(output, false, 1, false, false);
        (result.unwrap_err(), gates, repairs)
    }

    fn run_policy_gate_fixture(
        output: &str,
        approved: bool,
        exit_code: i32,
        mutate_tree: bool,
        postgres_required: bool,
    ) -> (Result<Vec<String>>, usize, usize) {
        run_policy_gate_fixture_with_suffix(
            output,
            approved,
            exit_code,
            mutate_tree,
            postgres_required,
            false,
            false,
        )
    }

    fn run_policy_gate_fixture_with_suffix(
        output: &str,
        approved: bool,
        exit_code: i32,
        mutate_tree: bool,
        postgres_required: bool,
        second_gate: bool,
        partial_gate: bool,
    ) -> (Result<Vec<String>>, usize, usize) {
        use crate::{
            api::test_support::run_server,
            credentials::{CredentialSource, CredentialStore},
            journal::RunJournal,
        };
        use std::sync::{Arc, atomic::AtomicI64};

        let checkout = initialized_source_hash_repository();
        let tools = tempfile::tempdir().unwrap();
        let repo = Repo {
            root: checkout.path().to_path_buf(),
        };
        // A pre-existing implementation diff must not count as a repair.
        std::fs::write(repo.root.join("tracked.txt"), "implemented\n").unwrap();
        let gate = tools.path().join("gate.sh");
        let junit = JUNIT_FIXTURE.with(Cell::get);
        // Nextest reports are ignored build output, not changed source.
        if junit.is_some() {
            std::fs::write(repo.root.join(".git/info/exclude"), "target/\n").unwrap();
        }
        let junit_script = match junit {
            None => "",
            Some(JunitFixture::Fresh) => {
                "mkdir -p target/nextest/ci; printf '%s' '<testsuite><testcase name=\"kept\" classname=\"fixture\"/><testcase name=\"omitted\"><skipped/></testcase></testsuite>' > target/nextest/ci/junit.xml"
            }
            Some(JunitFixture::Large) => {
                // 2,001 distinct completed tests: the gate's actual output
                // crosses the backend list cap, not just a serializer mock.
                "mkdir -p target/llvm-cov-target/nextest/ci; { printf '%s' '<testsuite>'; i=1; while [ \"$i\" -le 2001 ]; do printf '<testcase classname=\"fixture\" name=\"test_%04d\"/>' \"$i\"; i=$((i + 1)); done; printf '%s' '</testsuite>'; } > target/llvm-cov-target/nextest/ci/junit.xml"
            }
            Some(JunitFixture::PriorRetry) => {
                "if [ ! -f .git/junit-retry ]; then mkdir -p target/nextest/ci; printf '%s' '<testsuite><testcase name=\"earlier\"/></testsuite>' > target/nextest/ci/junit.xml; touch .git/junit-retry; echo 'temporary failure in name resolution'; exit 1; fi"
            }
            Some(JunitFixture::Invalid) => {
                "mkdir -p target/nextest/ci; printf '%s' '<testsuite><testcase name=\"broken\"></testsuite>' > target/nextest/ci/junit.xml"
            }
        };
        std::fs::write(
            &gate,
            format!(
                "echo gate >> .git/fixture-gates\n{junit_script}\ncat <<'GATE_RESULT'\n{output}\nGATE_RESULT\n{}\nexit {exit_code}\n",
                if mutate_tree {
                    "printf 'changed by gate\\n' > tracked.txt"
                } else if SLOW_FIXTURE_GATE.with(Cell::get) {
                    "exec sleep 60"
                } else {
                    ":"
                }
            ),
        )
        .unwrap();
        let agent = tools.path().join("agent.sh");
        std::fs::write(
            &agent,
            r#"cat >/dev/null
echo repair >> .git/fixture-repairs
cat <<'AGENT_EVENTS'
{"type":"item.completed","item":{"id":"fixture","type":"agent_message","text":"The host lacks a required tool.\nRUSTGRID_VALIDATION_REPAIR: NO_CHANGE_NEEDED\nRUSTGRID_AGENT_STATUS: COMPLETED"}}
AGENT_EVENTS
"#,
        )
        .unwrap();

        let local = "http://127.0.0.1:9".to_owned();
        let app = AppContext {
            config: serde_json::from_value(json!({})).unwrap(),
            config_path: tools.path().join("config.json"),
            instance_url: local.clone(),
            api_url: local.clone(),
            api_key: None,
            worker_id: None,
            tenant_id: None,
            worker_name: None,
            installation_id: "fixture".into(),
            credential_source: CredentialSource::Missing,
            credential_expires_at_unix: None,
            credential_store: CredentialStore::new(&local, "fixture").unwrap(),
            credentials_path: tools.path().join("no-credentials"),
            workspace_root: tools.path().to_path_buf(),
        };
        let (api, requests) = run_server(vec![
            ("200 OK", r#"{"sequence":1,"data":{}}"#.to_owned());
            128
        ]);
        let journal = RunJournal::create(
            &tools.path().join("journal.json"),
            "fixture-run",
            "fixture-ticket",
        )
        .unwrap();
        let reporter = Reporter::new(
            &api,
            "fixture-run",
            Arc::new(AtomicI64::new(1)),
            "fixture-ticket",
            1,
            journal,
            tools.path(),
        );
        reporter.set_phase(RunPhase::Preparing);
        reporter.set_phase(RunPhase::Executing);
        let run = AgentRun {
            id: "fixture-run".into(),
            ticket_id: "fixture-ticket".into(),
            row_version: 1,
        };
        let ticket: Ticket = serde_json::from_value(json!({
            "id": run.ticket_id, "key": "TEST-1", "title": "Synthetic gate fixture"
        }))
        .unwrap();
        let mut manifest: ExecutionManifest = serde_json::from_value(json!({
            "manifest_version": 1,
            "run": {"id": run.id, "ticket_id": ticket.id},
            "project_id": "fixture-project", "project_key": "TEST", "project_name": "Fixture",
            "ticket_id": ticket.id, "ticket_key": ticket.key, "ticket_title": ticket.title,
            "repository_id": 1, "repository": "fixture/example",
            "clone_url": "https://example.invalid/fixture/example.git", "web_base_url": "https://example.invalid",
            "installation_id": 1, "execution_policy_sha256": "",
            "execution_policy": {
                "policy_version": 1,
                "codex": {"command": ["/bin/sh", agent, "-"], "environment_allowlist": []},
                "quality_gates": [{
                    "id": "fixture_gate", "command": format!("/bin/sh '{}'", gate.display()),
                    "required": true,
                    "timeout_seconds": if SLOW_FIXTURE_GATE.with(Cell::get) { 1 } else { 120 }
                }],
                "timeout_seconds": 600,
                "sandbox": {"mode": "workspace-write", "network_access": false, "writable_roots": [], "approval_policy": "never"}
            }
        }))
        .unwrap();
        if approved {
            // Legacy would skip a root-level npm command when no package.json
            // exists. Here npm is merely a harmless fixture script argument;
            // approved execution must not skip the signed command.
            manifest.execution_policy["quality_gates"][0]["command"] =
                json!(format!("/bin/sh '{}' npm", gate.display()));
            manifest.execution_policy["quality_gate_policy"] = json!({
                "source": "approved", "version": 3, "policy_sha256": "a".repeat(64), "repository_id": 1,
                "tooling": if postgres_required { vec!["postgres"] } else { vec![] },
            });
        }
        if partial_gate {
            manifest.execution_policy["quality_gates"][0]["id"] =
                json!(repository_gate::REPOSITORY_GATE_ID);
        }
        if second_gate {
            let mut gate = manifest.execution_policy["quality_gates"][0].clone();
            gate["id"] = json!("suffix_gate");
            gate["command"] = json!("true");
            manifest.execution_policy["quality_gates"]
                .as_array_mut()
                .unwrap()
                .push(gate);
        }
        let running = AtomicBool::new(true);
        let gate_context = QualityGateContext {
            app: &app,
            api: &api,
            run: &run,
            ticket: &ticket,
            reporter: &reporter,
            repo: &repo,
            running: &running,
            manifest: &manifest,
            executor: &Executor::Local,
            executor_handle: &ExecutionHandle::Local,
        };
        let agent_context = AgentContext {
            app: &app,
            api: &api,
            ticket: &ticket,
            reporter: &reporter,
            repo: &repo,
            running: &running,
            manifest: &manifest,
            executor: &Executor::Local,
            executor_handle: &ExecutionHandle::Local,
            mission_class: MissionClass::SingleFile,
            budget: MissionClass::SingleFile.budget(),
            baseline: &BTreeSet::new(),
        };
        let result = if postgres_required {
            check_approved_gate_tooling(gate_context).map(|()| Vec::new())
        } else {
            run_gates_with_repairs(&agent_context, gate_context, "fixture")
                .map(|validation| validation.commands)
        };
        let requests: Vec<String> = requests.try_iter().collect();
        // Every gate that starts also ends, under the same invocation: that
        // is how the console tells late progress from current progress.
        let mut invocations: std::collections::BTreeMap<String, Vec<String>> = Default::default();
        for step in requests
            .iter()
            .filter(|request| request.lines().next().unwrap().contains("/steps"))
            .filter_map(|request| {
                serde_json::from_str::<serde_json::Value>(request.lines().last()?).ok()
            })
        {
            if let Some(invocation) = step["metadata"]["gate_invocation"].as_str() {
                invocations
                    .entry(invocation.to_owned())
                    .or_default()
                    .push(step["status"].as_str().unwrap().to_owned());
            }
        }
        assert_eq!(invocations.is_empty(), postgres_required);
        for statuses in invocations.values() {
            assert_eq!(statuses.len(), 2, "{statuses:?}");
            assert_eq!(statuses[0], "running");
            assert!(matches!(statuses[1].as_str(), "completed" | "failed"));
        }
        if approved {
            let reports: Vec<serde_json::Value> = requests
                .iter()
                .filter(|request| {
                    request
                        .lines()
                        .next()
                        .unwrap()
                        .contains("/quality-gate-results")
                })
                .map(|request| serde_json::from_str(request.lines().last().unwrap()).unwrap())
                .collect();
            assert_eq!(
                reports.len(),
                if second_gate { 2 } else { 1 },
                "one report per approved gate"
            );
            if second_gate {
                assert_eq!(reports[1]["checks"][0]["id"], "suffix_gate");
                assert_eq!(reports[1]["status"], "not_run");
                assert_eq!(reports[1]["policy_version"], 3);
                assert!(reports[1].get("tested_tree_sha").is_none());
            }
            assert_eq!(
                reports[0]["checks"][0]["id"],
                if partial_gate {
                    repository_gate::REPOSITORY_GATE_ID
                } else {
                    "fixture_gate"
                }
            );
            let expected = if postgres_required || partial_gate {
                "not_run"
            } else if result.is_ok() {
                "passed"
            } else {
                "failed"
            };
            assert_eq!(reports[0]["checks"][0]["status"], expected);
            assert_eq!(reports[0]["status"], expected);
            assert_eq!(reports[0]["policy_version"], 3);
            assert_eq!(reports[0]["policy_sha256"], "a".repeat(64));
            if postgres_required {
                assert!(reports[0].get("tested_tree_sha").is_none());
            } else {
                assert!(
                    reports[0]["tested_tree_sha"]
                        .as_str()
                        .is_some_and(|tree| tree.len() == 40 || tree.len() == 64)
                );
            }
            assert!(reports[0].get("reported_commit_sha").is_none());
            let check = &reports[0]["checks"][0];
            #[cfg(unix)]
            if junit == Some(JunitFixture::Fresh) && expected == "passed" {
                assert_eq!(check["test_ids"], json!(["fixture kept"]));
                assert_eq!(check["test_ids_total"], 1);
            } else if junit == Some(JunitFixture::Large) && expected == "passed" {
                assert!(check.get("test_ids").is_none());
                assert_eq!(check["test_ids_total"], 2_001);
            } else {
                assert!(check.get("test_ids").is_none());
                assert!(check.get("test_ids_total").is_none());
            }
            #[cfg(not(unix))]
            {
                assert!(check.get("test_ids").is_none());
                assert!(check.get("test_ids_total").is_none());
            }
        }
        let count = |path| match std::fs::read_to_string(repo.root.join(path)) {
            Ok(log) => log.lines().count(),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => 0,
            Err(err) => panic!("read fixture trace {path}: {err}"),
        };
        (
            result,
            count(".git/fixture-gates"),
            count(".git/fixture-repairs"),
        )
    }

    /// Cross-repository wire fixture: policy objects and their digests come
    /// from the disposable RUSTGRID-203 backend's configured_execution_policy
    /// after actual repository policy approval. Only the enclosing worker
    /// manifest (not a live HTTP manifest), local checkout and reporting
    /// endpoint are synthetic. Never call the model or the real API here.
    #[test]
    fn backend_emitted_gate_policy_survives_worker_decode_and_execution() {
        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../tests/fixtures/rustgrid203-backend-policies.json"
        ))
        .unwrap();
        let repository_id = fixture["approved"]["quality_gate_policy"]["repository_id"]
            .as_u64()
            .unwrap();
        const RUN: &str = "00000000-0000-4000-8000-000000000001";
        const TICKET: &str = "00000000-0000-4000-8000-000000000002";
        let wrap = |policy: &str, hash: &str, pin: serde_json::Value| -> ExecutionManifest {
            serde_json::from_value(json!({
                "manifest_version": 2,
                "run": {"id": RUN, "ticket_id": TICKET, "input_prompt": "Synthetic gate fixture; no model dispatch",
                    "metadata": {"quality_gate_policy_version": pin, "quality_gate_policy_repository_id": if pin.is_null() { serde_json::Value::Null } else { json!(repository_id) }}},
                "project_id": "00000000-0000-4000-8000-000000000003",
                "project_key": "FIXTURE", "project_name": "Synthetic backend wire fixture",
                "ticket_id": TICKET, "ticket_key": "FIXTURE-1", "ticket_title": "Gate fixture",
                "repository_id": repository_id, "repository": "fixture/gates",
                "clone_url": "https://example.invalid/fixture/gates.git",
                "web_base_url": "https://example.invalid", "installation_id": 1,
                "default_branch": "main", "execution_policy": fixture[policy],
                "execution_policy_sha256": fixture[hash],
            }))
            .unwrap()
        };
        let pin = fixture["approved"]["quality_gate_policy"]["version"].clone();
        assert_eq!(pin, json!(2));
        let approved = wrap("approved", "approved_sha", pin);
        let legacy = wrap("legacy", "legacy_sha", serde_json::Value::Null);
        approved.validate(RUN, TICKET).unwrap();
        legacy.validate(RUN, TICKET).unwrap();
        let policy = approved.policy().unwrap();
        let provenance = policy.quality_gate_policy.as_ref().unwrap();
        assert_eq!(
            serde_json::to_value(provenance).unwrap(),
            fixture["approved"]["quality_gate_policy"]
        );
        assert!(legacy.policy().unwrap().quality_gate_policy.is_none());
        exercise_actual_gate_manifest(&approved);
        exercise_unstarted_gate_manifest(&approved);
    }

    /// Opt-in, local-only fixture bridge. The actual manifest must come from
    /// a disposable backend and approve just the fixed harmless `true` gate.
    #[test]
    #[ignore = "requires separately prepared disposable synthetic backend manifest"]
    fn backend_http_fixture_manifest_reports_actual_gate_result() {
        let path = std::env::var_os("RUSTGRID_SYNTHETIC_GATE_MANIFEST").expect("fixture path");
        let output =
            PathBuf::from(std::env::var_os("RUSTGRID_SYNTHETIC_GATE_REPORT").expect("report path"));
        if let Some(path) = std::env::var_os("RUSTGRID_SYNTHETIC_LEGACY_MANIFEST") {
            let legacy: ExecutionManifest =
                serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
            legacy.validate(&legacy.run.id, &legacy.ticket_id).unwrap();
            assert!(legacy.policy().unwrap().quality_gate_policy.is_none());
        }
        let manifest: ExecutionManifest =
            serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        let result = exercise_actual_gate_manifest(&manifest);
        let scratch = tempfile::NamedTempFile::new_in(output.parent().unwrap()).unwrap();
        std::fs::write(scratch.path(), serde_json::to_vec_pretty(&result).unwrap()).unwrap();
        scratch.persist_noclobber(output).unwrap();
        if let Some(path) = std::env::var_os("RUSTGRID_SYNTHETIC_NOT_RUN_MANIFEST") {
            let output = PathBuf::from(
                std::env::var_os("RUSTGRID_SYNTHETIC_NOT_RUN_REPORT").expect("not-run report path"),
            );
            let manifest: ExecutionManifest =
                serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
            let result = exercise_unstarted_gate_manifest(&manifest);
            let scratch = tempfile::NamedTempFile::new_in(output.parent().unwrap()).unwrap();
            std::fs::write(scratch.path(), serde_json::to_vec_pretty(&result).unwrap()).unwrap();
            scratch.persist_noclobber(output).unwrap();
        }
    }

    fn exercise_unstarted_gate_manifest(manifest: &ExecutionManifest) -> serde_json::Value {
        use crate::{api::test_support::run_server, journal::RunJournal};
        use std::sync::{Arc, atomic::AtomicI64};
        let run = manifest.run.id.as_str();
        let ticket = manifest.ticket_id.as_str();
        manifest.validate(run, ticket).unwrap();
        let policy = manifest.policy().unwrap();
        let provenance = policy.quality_gate_policy.as_ref().unwrap();
        assert_eq!(policy.quality_gates.len(), 1);
        assert_eq!(policy.quality_gates[0].command, "true");
        let tools = tempfile::tempdir().unwrap();
        let (api, requests) = run_server(vec![
            ("200 OK", r#"{"sequence":1,"data":{}}"#.to_owned());
            128
        ]);
        let journal = RunJournal::create(&tools.path().join("journal.json"), run, ticket).unwrap();
        let reporter = Reporter::new(
            &api,
            run,
            Arc::new(AtomicI64::new(1)),
            ticket,
            1,
            journal,
            tools.path(),
        );
        // Same early-stop path called by execute_claimed on a failed fresh run.
        // No checkout, gate command or model is created or executed.
        for _ in 0..2 {
            report_unstarted_approved_gates(
                &api,
                ticket,
                run,
                &reporter,
                &policy,
                "The run stopped before any approved quality gate started",
            );
        }
        let reports: Vec<serde_json::Value> = requests
            .try_iter()
            .filter(|request| {
                request
                    .lines()
                    .next()
                    .unwrap()
                    .contains("/quality-gate-results")
            })
            .map(|request| serde_json::from_str(request.lines().last().unwrap()).unwrap())
            .collect();
        assert_eq!(reports.len(), 1, "no duplicate evidence on early stop");
        let result = &reports[0];
        assert_eq!(result["status"], "not_run");
        assert_eq!(result["checks"][0]["status"], "not_run");
        assert_eq!(result["checks"][0]["id"], policy.quality_gates[0].id);
        assert_eq!(result["run_id"], run);
        assert_eq!(result["policy_version"], provenance.version);
        assert_eq!(result["policy_sha256"], provenance.policy_sha256);
        assert!(result.get("tested_tree_sha").is_none());
        assert!(result.get("reported_commit_sha").is_none());
        result.clone()
    }

    fn exercise_actual_gate_manifest(approved: &ExecutionManifest) -> serde_json::Value {
        use crate::{
            api::test_support::run_server,
            credentials::{CredentialSource, CredentialStore},
            journal::RunJournal,
        };
        use std::sync::{Arc, atomic::AtomicI64};

        let run_id = approved.run.id.as_str();
        let ticket_id = approved.ticket_id.as_str();
        approved.validate(run_id, ticket_id).unwrap();
        let policy = approved.policy().unwrap();
        let provenance = policy.quality_gate_policy.as_ref().unwrap();
        assert_eq!(policy.quality_gates.len(), 1);
        let gate = &policy.quality_gates[0];
        // Data read from a fixture is not authorization to execute arbitrary
        // commands. The backend fixture's only approved command is `true`.
        assert_eq!(gate.command, "true");
        assert!(gate.required);
        assert!(provenance.tooling.is_empty());

        let checkout = initialized_source_hash_repository();
        let tools = tempfile::tempdir().unwrap();
        let repo = Repo {
            root: checkout.path().to_path_buf(),
        };
        std::fs::write(repo.root.join("tracked.txt"), "implementation fixture\n").unwrap();
        std::fs::write(
            repo.root.join("package.json"),
            r#"{"scripts":{"verify":"false"}}"#,
        )
        .unwrap();
        assert!(repository_gate::for_policy(&repo.root, &policy).is_none());
        let tree = source_tree_hash(&repo.root).unwrap();
        let local = "http://127.0.0.1:9".to_owned();
        let app = AppContext {
            config: serde_json::from_value(json!({})).unwrap(),
            config_path: tools.path().join("config.json"),
            instance_url: local.clone(),
            api_url: local.clone(),
            api_key: None,
            worker_id: None,
            tenant_id: None,
            worker_name: None,
            installation_id: "fixture".into(),
            credential_source: CredentialSource::Missing,
            credential_expires_at_unix: None,
            credential_store: CredentialStore::new(&local, "fixture").unwrap(),
            credentials_path: tools.path().join("no-credentials"),
            workspace_root: tools.path().to_path_buf(),
        };
        let (api, requests) = run_server(vec![
            ("200 OK", r#"{"sequence":1,"data":{}}"#.to_owned());
            128
        ]);
        let journal =
            RunJournal::create(&tools.path().join("journal.json"), run_id, ticket_id).unwrap();
        let reporter = Reporter::new(
            &api,
            run_id,
            Arc::new(AtomicI64::new(1)),
            ticket_id,
            1,
            journal,
            tools.path(),
        );
        reporter.set_phase(RunPhase::Preparing);
        reporter.set_phase(RunPhase::Executing);
        let run = AgentRun {
            id: run_id.into(),
            ticket_id: ticket_id.into(),
            row_version: 1,
        };
        let ticket: Ticket = serde_json::from_value(
            json!({"id": ticket_id, "key": "FIXTURE-1", "title": "Gate fixture"}),
        )
        .unwrap();
        let running = AtomicBool::new(true);
        let context = QualityGateContext {
            app: &app,
            api: &api,
            run: &run,
            ticket: &ticket,
            reporter: &reporter,
            repo: &repo,
            running: &running,
            manifest: approved,
            executor: &Executor::Local,
            executor_handle: &ExecutionHandle::Local,
        };
        check_approved_gate_tooling(context).unwrap();
        let mut history = GateHistory::default();
        let outcome = run_quality_gates(context, &mut history).unwrap();
        assert!(outcome.passed());
        assert_eq!(history.validated_on(&tree), vec!["true".to_owned()]);
        assert_eq!(source_tree_hash(&repo.root).unwrap(), tree);
        let mut reports = Vec::new();
        let mut gate_steps = Vec::new();
        let running_step = format!("{}-running", gate.id.replace('_', "-"));
        let completed_step = format!("{}-completed", gate.id.replace('_', "-"));
        for request in requests.try_iter() {
            let first = request.lines().next().unwrap();
            let Some(payload) = request
                .lines()
                .last()
                .and_then(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            else {
                continue;
            };
            if first.contains("/quality-gate-results") {
                reports.push(payload);
            } else if first.contains("/steps")
                && payload["step_key"]
                    .as_str()
                    .is_some_and(|key| key == running_step || key == completed_step)
            {
                gate_steps.push(payload);
            }
        }
        assert_eq!(reports.len(), 1, "exactly one actual worker gate report");
        assert_eq!(reports[0]["run_id"], run_id);
        assert_eq!(reports[0]["status"], "passed");
        assert_eq!(reports[0]["checks"][0]["id"], gate.id);
        assert_eq!(reports[0]["checks"][0]["name"], "true");
        assert_eq!(reports[0]["checks"][0]["status"], "passed");
        assert!(reports[0].get("reported_commit_sha").is_none());
        assert_eq!(reports[0]["policy_version"], provenance.version);
        assert_eq!(reports[0]["policy_sha256"], provenance.policy_sha256);
        assert_eq!(
            reports[0]["tested_tree_sha"],
            tested_worktree_sha(&repo.root).unwrap()
        );
        assert_eq!(gate_steps.len(), 2, "running and completed gate step");
        for step in &gate_steps {
            assert_eq!(
                step["metadata"]["quality_gate_policy"],
                serde_json::to_value(provenance).unwrap()
            );
            assert_eq!(step["metadata"]["source_tree_hash"], tree);
        }
        assert_eq!(gate_steps[0]["status"], "running");
        assert_eq!(gate_steps[1]["status"], "completed");
        assert_eq!(gate_steps[1]["metadata"]["source_tree_hash_after"], tree);
        reports.remove(0)
    }

    #[test]
    fn approved_gate_runs_exact_command_even_if_legacy_would_skip_it() {
        let (result, gates, repairs) =
            run_policy_gate_fixture("fixture passed", true, 0, false, false);
        let validated = result.unwrap();
        assert_eq!(validated.len(), 1);
        assert!(validated[0].ends_with(" npm"));
        assert_eq!((gates, repairs), (1, 0));
    }

    #[test]
    fn approved_gate_reports_only_fresh_valid_final_attempt_junit_without_changing_verdict() {
        for (case, expected_runs) in [
            (JunitFixture::Fresh, 1),
            (JunitFixture::Large, 1),
            (JunitFixture::PriorRetry, 2),
            (JunitFixture::Invalid, 1),
        ] {
            JUNIT_FIXTURE.with(|fixture| fixture.set(Some(case)));
            let (result, gates, repairs) =
                run_policy_gate_fixture("fixture passed", true, 0, false, false);
            JUNIT_FIXTURE.with(|fixture| fixture.set(None));
            assert!(result.is_ok(), "JUnit presence is not the gate verdict");
            assert_eq!((gates, repairs), (expected_runs, 0));
        }
    }

    #[test]
    fn approved_gate_missing_tool_fails_without_a_model_repair() {
        let (result, gates, repairs) =
            run_policy_gate_fixture("sh: 1: fixture-tool: not found", true, 1, false, false);
        let error = result.unwrap_err();
        assert!(
            matches!(error.downcast_ref::<RunFailure>(), Some(RunFailure::GateEnvironmentMissing { gate_id, .. }) if gate_id == "fixture_gate"),
            "{error:#}"
        );
        assert_eq!((gates, repairs), (1, 0));
    }

    #[test]
    fn approved_gate_cannot_publish_after_mutating_its_tested_source_tree() {
        let (result, gates, repairs) =
            run_policy_gate_fixture("fixture passed", true, 0, true, false);
        let error = result.unwrap_err();
        assert!(
            matches!(
                error.downcast_ref::<RunFailure>(),
                Some(RunFailure::PolicyViolation { .. })
            ),
            "{error:#}"
        );
        assert_eq!((gates, repairs), (1, 0));
    }

    #[test]
    fn approved_full_gate_never_starts_with_a_shortened_timeout() {
        let now = Instant::now();
        let full = Duration::from_secs(2700);
        assert!(!approved_gate_budget_fits(full, now + full, now));
        assert!(!approved_gate_budget_fits(
            full,
            now + full + GATE_DEADLINE_MARGIN - Duration::from_secs(1),
            now
        ));
        assert!(approved_gate_budget_fits(
            full,
            now + full + GATE_DEADLINE_MARGIN,
            now
        ));
    }

    #[test]
    fn approved_partial_gate_names_tree_and_is_not_green() {
        let (result, gates, repairs) = run_policy_gate_fixture_with_suffix(
            "unit tests passed; skipping database integration tests",
            true,
            0,
            false,
            false,
            false,
            true,
        );
        assert!(result.is_err());
        assert_eq!((gates, repairs), (1, 0));
    }

    #[test]
    fn approved_required_infrastructure_failure_reports_unstarted_suffix() {
        let (result, gates, repairs) = run_policy_gate_fixture_with_suffix(
            "must not publish",
            true,
            0,
            true,
            false,
            true,
            false,
        );
        assert!(result.is_err());
        assert_eq!((gates, repairs), (1, 0));
    }

    #[test]
    fn approved_missing_postgres_reports_not_run_before_any_gate_or_model() {
        let (result, gates, repairs) =
            run_policy_gate_fixture("must not run", true, 0, false, true);
        let error = result.unwrap_err();
        assert!(
            matches!(error.downcast_ref::<RunFailure>(), Some(RunFailure::GateEnvironmentMissing { gate_id, .. }) if gate_id == "approved_gate_tooling"),
            "{error:#}"
        );
        assert_eq!((gates, repairs), (0, 0));
    }

    #[test]
    fn approved_postgres_prerequisite_cannot_be_satisfied_by_no_preparation() {
        assert!(approved_gate_preparation_problem(true, None).is_some());
        assert!(approved_gate_preparation_problem(false, None).is_none());
        let preparation = CiGatePreparation {
            unprepared: vec!["pinned tools absent".into()],
            ..Default::default()
        };
        assert!(approved_gate_preparation_problem(false, Some(&preparation)).is_some());
    }

    #[test]
    fn required_gate_environment_failure_never_launches_the_repair_process() {
        let (error, gates, repairs) = run_gate_repair_fixture(MISSING_BROWSERS_OUTPUT);
        assert!(
            matches!(
                error.downcast_ref::<RunFailure>(),
                Some(RunFailure::GateEnvironmentMissing { gate_id, .. }) if gate_id == "fixture_gate"
            ),
            "{error:#}"
        );
        assert_eq!((gates, repairs), (1, 0));
    }

    #[test]
    fn unchanged_validation_repair_stops_the_loop_after_one_agent_session() {
        let (error, gates, repairs) = run_gate_repair_fixture("sh: 1: fixture-tool: not found");
        assert!(
            matches!(
                error.downcast_ref::<RunFailure>(),
                Some(RunFailure::ValidationRepairDeclinedChange { summary, diagnostics })
                    if summary == "The host lacks a required tool." && diagnostics.contains("fixture-tool: not found")
            ),
            "{error:#}"
        );
        assert_eq!((gates, repairs), (1, 1));
    }

    /// The same failure on a one-prompt route (the Agents API) launches no
    /// repair session, which the route would refuse: the gate's own failure
    /// ends the run, not a refused prompt read as a spend-cap stop.
    #[test]
    fn a_failed_gate_on_a_one_prompt_route_never_asks_for_a_repair() {
        TEST_ONE_PROMPT_ROUTE.with(|route| route.set(true));
        let (error, gates, repairs) = run_gate_repair_fixture("sh: 1: fixture-tool: not found");
        TEST_ONE_PROMPT_ROUTE.with(|route| route.set(false));
        assert!(
            matches!(
                error.downcast_ref::<RunFailure>(),
                Some(RunFailure::RepairNeedsAnotherPrompt { source, diagnostics })
                    if source == "fixture" && diagnostics.contains("fixture-tool: not found")
            ),
            "{error:#}"
        );
        assert!(
            !format!("{error:#}").contains(crate::agents_api::REPAIR_UNSUPPORTED),
            "{error:#}"
        );
        assert_eq!((gates, repairs), (1, 0));
        assert_eq!(
            crate::error::ExecutionFailure::from_anyhow(error).failure_kind(),
            crate::error::FailureKind::Other
        );
    }

    /// A gate stopped at its limit still ends the run as timed out, and names
    /// the gate for the pull request that saves the code (AGENT-112).
    #[test]
    fn a_gate_stopped_at_its_limit_names_itself_and_stays_a_timeout() {
        for approved in [false, true] {
            SLOW_FIXTURE_GATE.with(|slow| slow.set(true));
            let (result, gates, repairs) =
                run_policy_gate_fixture("still compiling", approved, 0, false, false);
            SLOW_FIXTURE_GATE.with(|slow| slow.set(false));
            let error = result.unwrap_err();
            assert!(command::is_timeout(&error), "{error:#}");
            assert!(error.to_string().contains("ate timed out"), "{error:#}");
            assert!(
                crate::failed_gate::report(&error, true)
                    .unwrap()
                    .starts_with("Quality gate fixture_gate: "),
                "{error:#}"
            );
            assert_eq!((gates, repairs), (1, 0));
        }
    }

    fn record_failed_gate(output: &str) -> (Result<()>, QualityGateOutcome) {
        let mut outcome = QualityGateOutcome::default();
        let result = record_gate_result(
            &mut outcome,
            true,
            false,
            false,
            missing_environment_failure("npm_test", output, Path::new("/fixture")),
            || QualityGateFailure {
                gate_id: "npm_test".into(),
                command: "npm test".into(),
                status: "exit status: 1".into(),
                output: output.to_owned(),
            },
        );
        (result, outcome)
    }

    #[test]
    fn a_missing_playwright_browser_stops_the_run_without_a_repair() {
        let (result, outcome) = record_failed_gate(MISSING_BROWSERS_OUTPUT);
        let error = result.unwrap_err();
        assert!(matches!(
            error.downcast_ref::<RunFailure>(),
            Some(RunFailure::GateEnvironmentMissing { gate_id, .. }) if gate_id == "npm_test"
        ));
        let message = error.to_string();
        assert!(
            message.contains("Firefox and WebKit aren't installed"),
            "{message}"
        );
        assert!(
            message.contains("`playwright install firefox webkit`"),
            "{message}"
        );
        assert!(outcome.failures.is_empty(), "no repair session");
    }

    #[test]
    fn an_ordinary_test_failure_is_left_for_repair() {
        let output = "  ✘  1 [chromium] › tests/board.spec.ts:12:3\n    Error: expect(received).toBe(expected)\n";
        let (result, outcome) = record_failed_gate(output);
        assert!(result.is_ok());
        assert_eq!(outcome.failures.len(), 1);
    }

    #[test]
    fn missing_commands_toolchains_and_mixed_failures_are_left_for_repair() {
        let outputs = [
            "sh: 1: vitest: not found\n",
            "scripts/check.sh: line 4: jqq: command not found\n",
            "npm warn: git: command not found\ntest parser::rejects_empty ... FAILED\nassertion `left == right` failed\n",
            "error: toolchain 'nightly-2099-01-01' is not installed\n",
            "    Error: browserType.launch: Executable doesn't exist at /home/agent/.cache/ms-playwright/firefox-1532/firefox/firefox\n    Error: expect(received).toBe(expected)\n",
        ];
        for output in outputs {
            let (result, outcome) = record_failed_gate(output);
            assert!(result.is_ok(), "{output}");
            assert_eq!(outcome.failures.len(), 1, "{output}");
        }
    }

    #[test]
    fn only_a_failed_unexplained_gate_is_checked_for_a_missing_environment() {
        let output = "chrome: error while loading shared libraries: libnss3.so: cannot open shared object file: No such file or directory\n";
        assert!(matches!(
            gate_missing_environment("e2e", output, Path::new("/fixture"), false, false),
            Some(RunFailure::GateEnvironmentMissing { gate_id, .. }) if gate_id == "e2e"
        ));
        assert!(
            gate_missing_environment("e2e", output, Path::new("/fixture"), true, false).is_none()
        );
        assert!(
            gate_missing_environment("e2e", output, Path::new("/fixture"), false, true).is_none()
        );
        assert!(
            gate_missing_environment(
                "e2e",
                "assertion failed\n",
                Path::new("/fixture"),
                false,
                false
            )
            .is_none()
        );
    }

    #[test]
    fn a_declined_validation_repair_stops_the_loop_with_its_reason() {
        assert!(validation_repair_outcome(None, "npm test failed").is_ok());
        let error = validation_repair_outcome(
            Some("Only Chromium is installed.".into()),
            "npm test failed",
        )
        .unwrap_err();
        assert!(matches!(
            error.downcast_ref::<RunFailure>(),
            Some(RunFailure::ValidationRepairDeclinedChange { summary, diagnostics })
                if summary == "Only Chromium is installed." && diagnostics == "npm test failed"
        ));
    }

    #[test]
    fn a_no_change_declaration_is_checked_against_the_session_tree() {
        let directory = initialized_source_hash_repository();
        let tree = source_tree_hash(directory.path()).unwrap();
        let no_paths = || -> Result<Vec<String>> { panic!("session tree is used") };
        assert!(!checkout_changed_since(Some(&tree), directory.path(), no_paths).unwrap());
        std::fs::write(directory.path().join("tracked.txt"), "two\n").unwrap();
        assert!(checkout_changed_since(Some(&tree), directory.path(), no_paths).unwrap());
        assert!(
            checkout_changed_since(None, directory.path(), || Ok(vec!["a.rs".into()])).unwrap()
        );
        assert!(!checkout_changed_since(None, directory.path(), || Ok(Vec::new())).unwrap());
    }

    /// What the quality gates do with a gate that ran as `results` did:
    /// the memory retry, the infrastructure check and the recorded result,
    /// as `run_quality_gates` chains them.
    fn gate_round(results: Vec<GateRun>) -> (Result<()>, QualityGateOutcome) {
        let progress = RecordedProgress::default();
        let (checked, _) = memory_checked(&progress, budget(Duration::from_secs(600)), results);
        let output = combine_output(&checked.gate.stdout, &checked.gate.stderr);
        let passed = checked.gate.success;
        let infrastructure = gate_infrastructure_failure(
            "repository_gate",
            &output,
            Path::new("/fixture"),
            passed,
            false,
            checked.out_of_memory,
        );
        let mut outcome = QualityGateOutcome::default();
        let result = record_gate_result(&mut outcome, true, passed, false, infrastructure, || {
            QualityGateFailure {
                gate_id: "repository_gate".into(),
                command: "npm test".into(),
                status: checked.gate.status.clone(),
                output,
            }
        });
        (result, outcome)
    }

    #[test]
    fn a_gate_round_with_a_missing_browser_stops_for_its_environment() {
        let (result, outcome) = gate_round(vec![finished_gate(1, MISSING_BROWSERS_OUTPUT)]);
        let error = result.unwrap_err();
        assert!(matches!(
            error.downcast_ref::<RunFailure>(),
            Some(RunFailure::GateEnvironmentMissing { gate_id, missing })
                if gate_id == "repository_gate" && missing.missing == "Firefox and WebKit aren't installed"
        ));
        assert!(outcome.failures.is_empty(), "no repair session");
    }

    #[test]
    fn a_gate_round_killed_for_memory_stops_for_memory_before_its_environment() {
        let (result, outcome) = gate_round(vec![
            finished_gate(137, MISSING_BROWSERS_OUTPUT),
            finished_gate(137, MISSING_BROWSERS_OUTPUT),
        ]);
        assert!(matches!(
            result.unwrap_err().downcast_ref::<RunFailure>(),
            Some(RunFailure::GateOutOfMemory { .. })
        ));
        assert!(outcome.failures.is_empty(), "no repair session");
    }

    /// June's review: on the Agents API route a repair or follow-up prompt
    /// ends the run for a person before any gateway call, so no input, old
    /// output, usage, message or evidence is ever reported for it.
    #[test]
    fn the_agents_api_route_sends_one_prompt_per_run() {
        let first = "Implement the ticket.";
        assert!(
            agents_api_session_allowed(AgentSessionKind::Implementation, 1, first, first).is_ok()
        );
        assert!(
            agents_api_session_allowed(AgentSessionKind::Implementation, 2, first, first).is_ok(),
            "the same prompt again (an idle retry) is the same input"
        );
        for (kind, attempt, prompt) in [
            (
                AgentSessionKind::Implementation,
                2,
                "Finish: the completion check failed.",
            ),
            (AgentSessionKind::Coding, 1, "Repair the gate failure."),
            (AgentSessionKind::CiRepair, 1, "Repair the failed CI check."),
            (
                AgentSessionKind::ValidationRepair,
                1,
                "Repair the validation failure.",
            ),
        ] {
            let error = agents_api_session_allowed(kind, attempt, prompt, first).unwrap_err();
            let exit = error
                .downcast_ref::<crate::agent_exit::AgentProcessExit>()
                .expect("a typed agent exit");
            assert_eq!(
                exit.cause,
                crate::agent_exit::AgentExitCause::AgentsApiOnePromptOnly,
                "{kind:?}"
            );
            assert!(
                format!("{error:#}").contains(crate::agents_api::REPAIR_UNSUPPORTED)
                    || exit
                        .provider_error
                        .as_deref()
                        .is_some_and(|text| text.contains(crate::agents_api::REPAIR_UNSUPPORTED))
            );
            // Told as what it is: no spend-cap stop, and not a person's
            // approval such as an architecture escalation.
            assert!(!format!("{error:#}").contains("spend cap"), "{error:#}");
            let failure = crate::error::ExecutionFailure::from_anyhow(error);
            assert_eq!(
                failure.failure_kind(),
                crate::error::FailureKind::Other,
                "{kind:?}"
            );
        }
    }

    #[test]
    fn only_a_validation_repair_session_captures_its_start_tree() {
        let directory = initialized_source_hash_repository();
        assert_eq!(
            session_start_tree(AgentSessionKind::ValidationRepair, directory.path()).unwrap(),
            Some(source_tree_hash(directory.path()).unwrap())
        );
        for kind in [
            AgentSessionKind::Implementation,
            AgentSessionKind::Coding,
            AgentSessionKind::CiRepair,
        ] {
            assert_eq!(session_start_tree(kind, directory.path()).unwrap(), None);
        }
    }

    #[test]
    fn a_validation_repair_that_declines_on_an_unchanged_tree_stops_with_its_reason() {
        let directory = initialized_source_hash_repository();
        // The implementation's diff, which the repair session starts from.
        std::fs::write(directory.path().join("tracked.txt"), "implemented\n").unwrap();
        let tree =
            session_start_tree(AgentSessionKind::ValidationRepair, directory.path()).unwrap();
        let message = "Only Chromium is installed on this machine.\nRUSTGRID_VALIDATION_REPAIR: NO_CHANGE_NEEDED\nRUSTGRID_AGENT_STATUS: COMPLETED";
        assert!(validation_repair_declines(message, tree.as_deref(), directory.path()).unwrap());
        let error = validation_repair_outcome(Some(no_change_summary(message)), "npm test failed")
            .unwrap_err();
        assert!(matches!(
            error.downcast_ref::<RunFailure>(),
            Some(RunFailure::ValidationRepairDeclinedChange { summary, .. })
                if summary == "Only Chromium is installed on this machine."
        ));
        // Without the declaration it is an ordinary completion.
        assert!(
            !validation_repair_declines(
                "RUSTGRID_AGENT_STATUS: COMPLETED",
                tree.as_deref(),
                directory.path()
            )
            .unwrap()
        );
        // Reverting the implementation's diff leaves no new agent path, but
        // it is a change: the declaration is not accepted.
        std::fs::write(directory.path().join("tracked.txt"), "one\n").unwrap();
        assert!(!validation_repair_declines(message, tree.as_deref(), directory.path()).unwrap());
        assert!(
            checkout_changed_since(tree.as_deref(), directory.path(), || Ok(Vec::new())).unwrap()
        );
    }

    #[test]
    fn a_validation_repair_prompt_names_a_missing_command() {
        let changed = vec!["package.json".to_owned()];
        let prompt = |diagnostics| {
            validation_repair_prompt(&ValidationRepairPrompt {
                ticket_key: "WEB-11",
                ticket_title: "Board",
                source: "local quality gates",
                remaining_cycles: 2,
                repeated: false,
                failure_fingerprint: "abc",
                changed: &changed,
                diagnostics,
                diff: "",
            })
        };
        let missing = prompt("sh: 1: vitest: not found\n");
        assert!(
            missing.contains("the command `vitest` isn't installed"),
            "{missing}"
        );
        assert!(missing.contains("RUSTGRID_VALIDATION_REPAIR: NO_CHANGE_NEEDED"));
        let ordinary = prompt("assertion failed\n");
        assert!(!ordinary.contains("isn't installed"), "{ordinary}");
        assert!(ordinary.contains("Ticket: WEB-11 - Board"));
    }

    #[test]
    fn a_retry_that_fails_on_its_code_is_left_for_repair() {
        let progress = RecordedProgress::default();
        let (checked, _) = memory_checked(
            &progress,
            budget(Duration::from_secs(600)),
            vec![
                finished_gate(137, ""),
                finished_gate(101, "test foo ... FAILED\n"),
            ],
        );
        assert!(checked.out_of_memory.is_none());
        assert_eq!(progress.steps.borrow()[1].1, "failed");
        let (result, outcome) = record(checked);
        assert!(result.is_ok());
        assert_eq!(outcome.failures.len(), 1);
    }

    #[test]
    fn a_gate_killed_for_memory_with_no_time_left_says_no_retry_ran() {
        // Neither the gate's own timeout nor the run's deadline leaves room.
        let now = Instant::now();
        for budget in [
            budget(Duration::from_secs(5)),
            GateBudget {
                end: now + Duration::from_secs(600),
                deadline: now + GATE_DEADLINE_MARGIN + Duration::from_secs(5),
            },
        ] {
            let progress = RecordedProgress::default();
            let (checked, environments) =
                memory_checked(&progress, budget, vec![finished_gate(137, "")]);
            assert_eq!(environments.len(), 1, "no retry ran");
            assert!(matches!(
                &checked.out_of_memory,
                Some(RunFailure::GateOutOfMemory {
                    retry: gate_memory::OutOfMemoryRetry::NotRun,
                    ..
                })
            ));
            let steps = progress.steps.borrow();
            assert_eq!(steps.len(), 1);
            assert_eq!(steps[0].1, "failed");
            assert!(
                steps[0].2.contains("no time left to retry"),
                "{}",
                steps[0].2
            );
            assert_eq!(steps[0].3["retried"], false);
            assert!(steps[0].3["build_jobs"].is_null());
            drop(steps);
            let (result, outcome) = record(checked);
            let message = result.unwrap_err().to_string();
            assert!(
                message.contains("no time left to retry with fewer build jobs"),
                "{message}"
            );
            assert!(!message.contains("CARGO_BUILD_JOBS="), "{message}");
            assert!(outcome.failures.is_empty());
        }
    }

    #[test]
    fn a_retry_that_runs_out_of_time_still_stops_for_memory() {
        let progress = RecordedProgress::default();
        let (checked, environments) = memory_checked_with(
            &progress,
            budget(Duration::from_secs(600)),
            vec![
                Ok(finished_gate(137, "")),
                Err(command::CommandFailure::TimedOut { seconds: 599 }.into()),
            ],
        );
        assert_eq!(environments.len(), 2);
        assert!(matches!(
            &checked.out_of_memory,
            Some(RunFailure::GateOutOfMemory {
                retry: gate_memory::OutOfMemoryRetry::TimedOut { build_jobs: 2 },
                ..
            })
        ));
        let steps = progress.steps.borrow();
        assert_eq!(
            steps.iter().map(|step| step.1).collect::<Vec<_>>(),
            ["running", "failed"]
        );
        assert!(
            steps[1].2.contains("ran out of the gate's time"),
            "{}",
            steps[1].2
        );
        drop(steps);
        let (result, outcome) = record(checked);
        let message = result.unwrap_err().to_string();
        assert!(
            message.contains("the retry with CARGO_BUILD_JOBS=2 ran out of the gate's time"),
            "{message}"
        );
        assert!(outcome.failures.is_empty());
    }

    #[test]
    fn no_retry_starts_with_less_time_left_than_the_killed_run_took() {
        let progress = RecordedProgress::default();
        let mut killed = finished_gate(137, "");
        killed.duration = Duration::from_secs(900);
        let (checked, environments) =
            memory_checked(&progress, budget(Duration::from_secs(600)), vec![killed]);
        assert_eq!(environments.len(), 1);
        assert!(matches!(
            &checked.out_of_memory,
            Some(RunFailure::GateOutOfMemory {
                retry: gate_memory::OutOfMemoryRetry::NotRun,
                ..
            })
        ));
    }

    #[test]
    fn no_transient_retry_starts_when_the_gate_budget_is_nearly_spent() {
        let now = Instant::now();
        let deadline = now + Duration::from_secs(3600);
        assert!(retry_fits(
            now + Duration::from_secs(600),
            deadline,
            now,
            MIN_GATE_STEP
        ));
        assert!(!retry_fits(
            now + Duration::from_secs(10),
            deadline,
            now,
            MIN_GATE_STEP
        ));
        assert!(!retry_fits(now, deadline, now, MIN_GATE_STEP));
    }

    #[test]
    fn an_ordinary_gate_failure_runs_once_and_is_left_for_repair() {
        let progress = RecordedProgress::default();
        let output = "test gate_memory::tests::a_gate_process_killed_by_sigkill_is_out_of_memory ... ok\ntest foo ... FAILED\n";
        let (checked, environments) = memory_checked(
            &progress,
            budget(Duration::from_secs(600)),
            vec![finished_gate(101, output)],
        );
        assert_eq!(environments.len(), 1);
        assert!(checked.out_of_memory.is_none());
        assert!(progress.steps.borrow().is_empty());
        let (result, outcome) = record(checked);
        assert!(result.is_ok());
        assert_eq!(outcome.failures.len(), 1);
    }

    #[test]
    fn gate_attempts_share_the_gate_timeout() {
        let now = Instant::now();
        let deadline = now + Duration::from_secs(3600);
        assert_eq!(
            gate_attempt_timeout(now + Duration::from_secs(600), deadline, now),
            Some(Duration::from_secs(600))
        );
        // A later attempt gets only what is left of it.
        assert_eq!(
            gate_attempt_timeout(
                now + Duration::from_secs(600),
                deadline,
                now + Duration::from_secs(400)
            ),
            Some(Duration::from_secs(200))
        );
        assert_eq!(gate_attempt_timeout(now, deadline, now), None);
        // The run's deadline still caps it.
        assert_eq!(
            gate_attempt_timeout(
                now + Duration::from_secs(600),
                now + GATE_DEADLINE_MARGIN + Duration::from_secs(60),
                now
            ),
            Some(Duration::from_secs(60))
        );
    }

    #[test]
    fn the_last_build_jobs_setting_wins() {
        let environment = [
            ("CARGO_BUILD_JOBS".to_owned(), "3".to_owned()),
            ("SQLX_OFFLINE".to_owned(), "true".to_owned()),
            ("CARGO_BUILD_JOBS".to_owned(), "2".to_owned()),
        ];
        assert_eq!(build_jobs_setting(&environment), Some(2));
        assert_eq!(build_jobs_setting(&environment[1..2]), None);
    }

    #[test]
    fn a_failed_migration_is_reported_as_the_gate_failing() {
        let gate = GateRun::failed("error: migration 3 failed".to_owned());
        assert!(!gate.success && !gate.out_of_time);
        assert!(gate.stderr.contains("migration 3 failed"));
    }

    #[cfg(unix)]
    #[test]
    fn the_run_user_takes_over_checkout_files_it_does_not_own_with_their_mode_and_times() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let root = tempfile::tempdir().unwrap();
        let path = |name: &str| root.path().join(name);
        for dir in ["src", ".git", "target/debug"] {
            std::fs::create_dir_all(path(dir)).unwrap();
        }
        for file in [
            "src/lib.rs",
            "src/with space.rs",
            ".git/index",
            "target/debug/out",
            // An unrelated file named as an earlier scheme named its
            // temporary copy of src/lib.rs: it must survive.
            "src/lib.rs.rustgrid-take-over",
        ] {
            std::fs::write(path(file), file).unwrap();
        }
        std::fs::set_permissions(path("src/lib.rs"), std::fs::Permissions::from_mode(0o664))
            .unwrap();
        let old = std::time::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        std::fs::File::options()
            .write(true)
            .open(path("src/lib.rs"))
            .unwrap()
            .set_modified(old)
            .unwrap();
        let inode = |name: &str| std::fs::metadata(path(name)).unwrap().ino();
        let before = [
            "src/lib.rs",
            "src/with space.rs",
            ".git/index",
            "target/debug/out",
        ]
        .map(inode);
        let run = |script: &str| {
            std::process::Command::new("sh")
                .args(["-c", script])
                .current_dir(root.path())
                .output()
                .unwrap()
        };
        // Files this user already owns are left alone.
        let unchanged = run(TAKE_OVER_WORKTREE_FILES);
        assert!(unchanged.status.success());
        assert!(unchanged.stderr.is_empty());
        assert_eq!(
            [
                "src/lib.rs",
                "src/with space.rs",
                ".git/index",
                "target/debug/out"
            ]
            .map(inode),
            before
        );
        // As if another user (the worker) owned them all: each is replaced
        // by a copy this user owns, keeping content, mode and mtime, except
        // under .git and target.
        let as_foreign = TAKE_OVER_WORKTREE_FILES.replace("! -user", "-user");
        assert_ne!(as_foreign, TAKE_OVER_WORKTREE_FILES);
        let taken = run(&as_foreign);
        assert!(taken.status.success(), "{taken:?}");
        assert!(taken.stderr.is_empty(), "{taken:?}");
        let after = [
            "src/lib.rs",
            "src/with space.rs",
            ".git/index",
            "target/debug/out",
        ]
        .map(inode);
        assert_ne!(after[0], before[0]);
        assert_ne!(after[1], before[1]);
        assert_eq!(after[2..], before[2..]);
        let lib = std::fs::metadata(path("src/lib.rs")).unwrap();
        assert_eq!(lib.permissions().mode() & 0o777, 0o664);
        assert_eq!(lib.modified().unwrap(), old);
        assert_eq!(
            std::fs::read_to_string(path("src/lib.rs")).unwrap(),
            "src/lib.rs"
        );
        assert_eq!(
            std::fs::read_to_string(path("src/with space.rs")).unwrap(),
            "src/with space.rs"
        );
        assert_eq!(
            std::fs::read_to_string(path("src/lib.rs.rustgrid-take-over")).unwrap(),
            "src/lib.rs.rustgrid-take-over"
        );
        assert_eq!(temporary_copies(&path("src")), 0);
    }

    /// The temporary copies the takeover left in `dir`.
    #[cfg(unix)]
    pub(super) fn temporary_copies(dir: &Path) -> usize {
        std::fs::read_dir(dir)
            .unwrap()
            .filter(|entry| {
                entry
                    .as_ref()
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".rustgrid-take-over.")
            })
            .count()
    }

    /// The real case on a disposable VM: two users in a shared group, a
    /// setgid workspace and umask 002, set up as the VM's boot script does.
    /// The worker writes the checkout; the run user takes it over and can
    /// then set file times, as `cargo sqlx prepare` does; the worker can
    /// still write the files through the group. It creates system users,
    /// so it needs root on Linux and runs only with
    /// `RUSTGRID_TEST_TWO_USERS=1`, in a throwaway container or VM:
    /// `RUSTGRID_TEST_TWO_USERS=1 cargo test --lib -- --exact
    /// execution::tests::two_real_users_share_a_checkout_the_run_user_takes_over`.
    #[cfg(target_os = "linux")]
    #[test]
    fn two_real_users_share_a_checkout_the_run_user_takes_over() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        if std::env::var_os("RUSTGRID_TEST_TWO_USERS").is_none() {
            eprintln!(
                "skipped: set RUSTGRID_TEST_TWO_USERS=1 and run as root in a throwaway Linux machine"
            );
            return;
        }
        // SAFETY: geteuid has no preconditions.
        assert_eq!(
            unsafe { libc::geteuid() },
            0,
            "RUSTGRID_TEST_TWO_USERS needs root"
        );
        let suffix = std::process::id();
        let group = format!("rgt-work-{suffix}");
        let worker = format!("rgt-agent-{suffix}");
        let runner = format!("rgt-run-{suffix}");
        let root_run = |program: &str, args: &[&str]| {
            let output = std::process::Command::new(program)
                .args(args)
                .output()
                .unwrap();
            assert!(output.status.success(), "{program} {args:?}: {output:?}");
            output
        };
        struct Cleanup(Vec<String>, String);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                for user in &self.0 {
                    let _ = std::process::Command::new("userdel").arg(user).status();
                }
                let _ = std::process::Command::new("groupdel").arg(&self.1).status();
            }
        }
        root_run("groupadd", &["--system", &group]);
        let _cleanup = Cleanup(vec![worker.clone(), runner.clone()], group.clone());
        for user in [&worker, &runner] {
            root_run(
                "useradd",
                &[
                    "--system",
                    "--no-create-home",
                    "--shell",
                    "/bin/sh",
                    "--groups",
                    &group,
                    user,
                ],
            );
        }
        let scratch = tempfile::tempdir_in("/tmp").unwrap();
        std::fs::set_permissions(scratch.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
        let workspace = scratch.path().join("workspace");
        let workspace_text = workspace.to_str().unwrap();
        root_run(
            "install",
            &[
                "-d",
                "-o",
                &worker,
                "-g",
                &group,
                "-m",
                "2770",
                workspace_text,
            ],
        );
        let as_user = |user: &str, script: &str| {
            std::process::Command::new("runuser")
                .args([
                    "-u",
                    user,
                    "--",
                    "sh",
                    "-c",
                    &format!("umask 002; cd \"$0\" && {script}"),
                    workspace_text,
                ])
                .output()
                .unwrap()
        };
        // The worker clones: its files, in the workspace group, mode 0664.
        let cloned = as_user(
            &worker,
            "mkdir -p repo/src repo/.git && cd repo && printf lib > src/lib.rs && printf old > src/lib.rs.rustgrid-take-over && printf head > .git/HEAD && touch -d @1700000000 src/lib.rs",
        );
        assert!(cloned.status.success(), "{cloned:?}");
        let repo = workspace.join("repo");
        let lib = repo.join("src/lib.rs");
        let worker_uid = std::fs::metadata(&lib).unwrap().uid();
        // Before: the run user cannot set the file's time (EPERM), the
        // failure that made sqlx clean the whole target directory.
        let touch = "touch -d @1700000100 src/lib.rs";
        let refused = as_user(&runner, &format!("cd repo && {touch}"));
        assert!(!refused.status.success(), "{refused:?}");

        let taken = as_user(&runner, &format!("cd repo && {TAKE_OVER_WORKTREE_FILES}"));
        assert!(taken.status.success(), "{taken:?}");
        assert!(taken.stderr.is_empty(), "{taken:?}");

        let group_id = std::fs::metadata(&workspace).unwrap().gid();
        let metadata = std::fs::metadata(&lib).unwrap();
        assert_ne!(metadata.uid(), worker_uid);
        assert_eq!(metadata.gid(), group_id);
        assert_eq!(metadata.permissions().mode() & 0o7777, 0o664);
        assert_eq!(metadata.mtime(), 1_700_000_000);
        assert_eq!(std::fs::read_to_string(&lib).unwrap(), "lib");
        // The unrelated file with the old temporary name keeps its content,
        // .git stays the worker's, and no temporary copy is left.
        assert_eq!(
            std::fs::read_to_string(repo.join("src/lib.rs.rustgrid-take-over")).unwrap(),
            "old"
        );
        assert_eq!(
            std::fs::metadata(repo.join(".git/HEAD")).unwrap().uid(),
            worker_uid
        );
        assert_eq!(temporary_copies(&repo.join("src")), 0);
        // After: the run user sets the time, and the worker still writes.
        let touched = as_user(&runner, &format!("cd repo && {touch}"));
        assert!(touched.status.success(), "{touched:?}");
        assert_eq!(std::fs::metadata(&lib).unwrap().mtime(), 1_700_000_100);
        let written = as_user(&worker, "printf ' edited' >> repo/src/lib.rs");
        assert!(written.status.success(), "{written:?}");
        assert_eq!(std::fs::read_to_string(&lib).unwrap(), "lib edited");
    }

    #[test]
    fn a_server_left_running_for_the_gate_may_use_cpu_until_the_deadline() {
        let now = Instant::now();
        let deadline = now + Duration::from_secs(3_600);
        // The native Postgres outlives its 300-second start step.
        assert_eq!(outliving_cpu_seconds(301, deadline, now), 3_601);
        // Never less than the step's own limit, even past the deadline.
        assert_eq!(
            outliving_cpu_seconds(301, now, now + Duration::from_secs(5)),
            301
        );
    }

    #[test]
    fn a_preparation_step_needs_its_time_or_ten_minutes() {
        let now = Instant::now();
        let deadline = now + GATE_DEADLINE_MARGIN + Duration::from_secs(5 * 60);
        // Five minutes left: a 15-minute download does not start, a
        // 5-minute Postgres start does.
        assert_eq!(preparation_timeout(GATE_TOOL_TIMEOUT, deadline, now), None);
        assert_eq!(
            preparation_timeout(POSTGRES_START_TIMEOUT, deadline, now),
            Some(POSTGRES_START_TIMEOUT)
        );
        let deadline = now + GATE_DEADLINE_MARGIN + Duration::from_secs(12 * 60);
        assert_eq!(
            preparation_timeout(SQLX_BUILD_TIMEOUT, deadline, now),
            Some(Duration::from_secs(12 * 60))
        );
    }

    #[test]
    fn local_only_requires_each_approved_required_gate_on_the_delivered_tree() {
        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../tests/fixtures/rustgrid203-backend-policies.json"
        ))
        .unwrap();
        let mut policy: crate::manifest::ExecutionPolicy =
            serde_json::from_value(fixture["approved"].clone()).unwrap();
        policy.quality_gate_policy.as_mut().unwrap().completion_mode =
            crate::manifest::CompletionMode::LocalGatesOnly;
        let gate = policy
            .quality_gates
            .iter()
            .find(|g| g.required)
            .unwrap()
            .command
            .clone();
        let mut history = GateHistory::default();
        assert!(!approved_required_gates_validated(
            &policy,
            &history,
            "delivered"
        ));
        history.record_validation(&gate, "old", true, false, false);
        history.record_validation(&gate, "delivered", false, false, false);
        history.record_validation(&gate, "delivered", true, true, false);
        history.record_validation(&gate, "delivered", true, false, true);
        assert!(!approved_required_gates_validated(
            &policy,
            &history,
            "delivered"
        ));
        history.record_validation(&gate, "delivered", true, false, false);
        for required in policy.quality_gates.iter().filter(|g| g.required) {
            history.record_validation(&required.command, "delivered", true, false, false);
        }
        assert!(approved_required_gates_validated(
            &policy,
            &history,
            "delivered"
        ));
        let checkout = initialized_source_hash_repository();
        let repo = Repo {
            root: checkout.path().to_path_buf(),
        };
        let actual = tested_worktree_sha(&repo.root).unwrap();
        assert!(require_local_tested_tree(&policy, &history, &repo, "delivered").is_err());
        for required in policy.quality_gates.iter().filter(|g| g.required) {
            history.validated_git_trees.insert(
                (required.command.clone(), "delivered".into()),
                actual.clone(),
            );
        }
        assert_eq!(
            require_local_tested_tree(&policy, &history, &repo, "delivered").unwrap(),
            actual
        );
        std::fs::write(repo.root.join("tracked.txt"), "a late change").unwrap();
        assert!(require_local_tested_tree(&policy, &history, &repo, "delivered").is_err());

        policy
            .quality_gates
            .iter_mut()
            .for_each(|g| g.required = false);
        assert!(!approved_required_gates_validated(
            &policy,
            &history,
            "delivered"
        ));
    }

    #[test]
    fn a_gate_that_failed_once_cannot_publish_by_running_out_of_time() {
        let mut history = GateHistory::default();
        assert_eq!(
            history.out_of_time_error(repository_gate::REPOSITORY_GATE_ID, true),
            None
        );
        assert!(history.out_of_time_error("unit", false).is_some());
        // The first round's repository gate failed; the repair agent then
        // used up the run's time.
        history.repository_gate_failed = true;
        let error = history
            .out_of_time_error(repository_gate::REPOSITORY_GATE_ID, true)
            .unwrap();
        assert!(error.contains("again after it failed"), "{error}");
    }

    #[test]
    fn a_gate_that_failed_once_cannot_publish_by_being_unavailable() {
        let id = repository_gate::REPOSITORY_GATE_ID;
        let mut history = GateHistory::default();
        // An unavailable first round blocks nothing and is not a failure.
        assert!(history.may_report_unavailable(true, false));
        history.record_repository_gate(true, false, true);
        assert!(history.may_report_unavailable(true, false));
        assert_eq!(history.out_of_time_error(id, true), None);
        // Other gates and passing rounds are never reported as unavailable.
        assert!(!history.may_report_unavailable(false, false));
        assert!(!history.may_report_unavailable(true, true));
        // A real failure: the next round, which may have lost Postgres to the
        // repair's time ("connection refused"), must block instead.
        history.record_repository_gate(true, false, false);
        assert!(!history.may_report_unavailable(true, false));
        assert!(history.out_of_time_error(id, true).is_some());
    }

    #[test]
    fn an_agent_session_gets_only_the_time_left_in_the_run() {
        let started = Instant::now();
        let limit = Duration::from_secs(3_600);
        assert_eq!(agent_session_timeout(limit, started, started), limit);
        assert_eq!(
            agent_session_timeout(limit, started, started + Duration::from_secs(3_000)),
            Duration::from_secs(600)
        );
        assert_eq!(
            agent_session_timeout(limit, started, started + Duration::from_secs(4_000)),
            Duration::from_secs(1)
        );
    }

    #[test]
    fn host_preparations_put_the_run_bin_directory_first_on_path() {
        let bin = std::path::Path::new("/srv/workspaces/run-1/gate-tools/bin");
        let path = host_gate_path(bin, true);
        assert!(
            path.starts_with("/srv/workspaces/run-1/gate-tools/bin:"),
            "{path}"
        );
        assert_eq!(
            host_gate_path(bin, false),
            "/srv/workspaces/run-1/gate-tools/bin:/usr/local/bin:/usr/bin:/bin"
        );
        assert!(policy_allows_path(&["PATH".to_owned()]));
        assert!(!policy_allows_path(&["HOME".to_owned()]));
        let directory = tempfile::tempdir().unwrap();
        let shared = directory.path().join("cache/a/b");
        tool_directory(&shared, true).unwrap();
        let private = directory.path().join("cache/a/c");
        std::fs::create_dir_all(&private).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            // A directory an earlier version left group-writable is tightened.
            std::fs::set_permissions(&private, std::fs::Permissions::from_mode(0o2775)).unwrap();
            tool_directory(&private, false).unwrap();
            let mode = |path: &std::path::Path| {
                std::fs::metadata(path).unwrap().permissions().mode() & 0o7777
            };
            // Some temporary filesystems drop the setgid bit when a mode
            // is set. Ask this one, on a directory the code under test never
            // touched, and expect the bit only where it can be kept.
            let probe = directory.path().join("setgid-probe");
            std::fs::create_dir(&probe).unwrap();
            std::fs::set_permissions(&probe, std::fs::Permissions::from_mode(0o2775)).unwrap();
            if mode(&probe) == 0o2775 {
                assert_eq!(mode(&shared), 0o2775);
            } else {
                println!(
                    "setgid not checked: {} keeps mode {:o} when 2775 is set; checking the other bits only",
                    directory.path().display(),
                    mode(&probe)
                );
                assert_eq!(mode(&shared), mode(&probe));
                assert_eq!(mode(&shared) & 0o777, 0o775);
            }
            assert_eq!(mode(&private), 0o700);
        }
    }

    #[test]
    fn a_preparation_timeout_in_a_sandbox_stops_the_run() {
        let timeout = anyhow::Error::from(command::CommandFailure::TimedOut { seconds: 900 });
        let cancelled = anyhow::Error::from(command::CommandFailure::Cancelled);
        let other = anyhow::anyhow!("sbx exec failed");
        // The sandbox executor stops the sandbox on any error: nothing to
        // carry on in.
        assert!(preparation_error_is_fatal(false, false, &other));
        assert!(preparation_error_is_fatal(false, false, &timeout));
        // On the host (local and disposable_vm), a timeout leaves the part
        // unprepared; only cancellation is fatal.
        assert!(!preparation_error_is_fatal(true, false, &timeout));
        assert!(preparation_error_is_fatal(true, false, &cancelled));
        assert!(preparation_error_is_fatal(true, true, &other));
        assert!(!preparation_error_is_fatal(true, false, &other));
    }

    #[test]
    fn codex_overrides_go_before_the_stdin_prompt() {
        let args = ["codex", "exec", "--json", "-"].map(String::from).to_vec();
        assert_eq!(
            with_codex_args(args, vec!["-c".into(), "otel.log_user_prompt=false".into()]),
            [
                "codex",
                "exec",
                "--json",
                "-c",
                "otel.log_user_prompt=false",
                "-"
            ]
        );
        let without_marker = ["codex", "exec"].map(String::from).to_vec();
        assert_eq!(
            with_codex_args(without_marker, vec!["-c".into(), "x=1".into()]),
            ["codex", "exec", "-c", "x=1"]
        );
    }

    #[test]
    fn turn_completion_is_matched_by_event_type_only() {
        assert!(is_turn_completion(
            r#"{"type":"turn.completed","usage":{}}"#
        ));
        assert!(!is_turn_completion(
            r#"{"type":"item.completed","item":{"text":"\"turn.completed\""}}"#
        ));
        assert!(!is_turn_completion("turn.completed"));
    }

    #[test]
    fn extracts_only_agent_feedback_from_codex_jsonl() {
        let message = r#"{"type":"item.completed","item":{"id":"1","type":"agent_message","text":"Implemented the parser."}}"#;
        assert_eq!(
            feedback_from_output_line(message).as_deref(),
            Some("Implemented the parser.")
        );
        let command = r#"{"type":"item.completed","item":{"id":"2","type":"command_execution","command":"cargo test"}}"#;
        assert_eq!(feedback_from_output_line(command), None);
    }

    #[test]
    fn worker_guards_apply_to_translated_claude_events() {
        use crate::agent::{AgentProvider, AgentStream};

        let gates = vec![crate::manifest::QualityGatePolicy {
            id: "gate-1".into(),
            command: "cargo test --all-features".into(),
            timeout_seconds: 900,
            required: true,
        }];
        let mut stream = AgentStream::new(AgentProvider::Claude);
        let translate = |stream: &mut AgentStream, line: &str| stream.translate(line);

        let full_gate = translate(
            &mut stream,
            r#"{"type":"assistant","message":{"id":"m","content":[{"type":"tool_use","id":"t1","name":"Bash","input":{"command":"cargo test --all-features"}}]}}"#,
        );
        assert_eq!(
            attempted_worker_owned_command(&full_gate[0], &gates).as_deref(),
            Some("cargo test --all-features")
        );

        translate(
            &mut stream,
            r#"{"type":"assistant","message":{"id":"m","content":[{"type":"tool_use","id":"t2","name":"Bash","input":{"command":"cargo test parser::"}}]}}"#,
        );
        let focused = translate(
            &mut stream,
            r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"t2","content":"ok","is_error":false}]}}"#,
        );
        assert_eq!(
            successful_focused_validation_command(&focused[0], &gates).as_deref(),
            Some("cargo test parser::")
        );

        translate(
            &mut stream,
            r#"{"type":"assistant","message":{"id":"m","content":[{"type":"tool_use","id":"t3","name":"Bash","input":{"command":"cargo test lexer::"}}]}}"#,
        );
        let failing = translate(
            &mut stream,
            r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"t3","content":"Exit code 101\ntest failed","is_error":true}]}}"#,
        );
        assert_eq!(
            successful_focused_validation_command(&failing[0], &gates),
            None
        );

        let search = translate(
            &mut stream,
            r#"{"type":"assistant","message":{"id":"m","content":[{"type":"tool_use","id":"t4","name":"Grep","input":{"pattern":"fn parse"}}]}}"#,
        );
        assert_eq!(
            derived_progress_from_line(&search[0]).map(|progress| progress.0),
            Some("searching_source".into())
        );

        let message = translate(
            &mut stream,
            r#"{"type":"assistant","message":{"id":"m2","content":[{"type":"text","text":"Blocked.\nRUSTGRID_AGENT_STATUS: BLOCKED\nHUMAN_ACTION_REQUIRED: Provide the signing key."}]}}"#,
        );
        let feedback = feedback_from_output_line(&message[0]).unwrap();
        assert_eq!(
            blocked_action_from_feedback(&feedback).as_deref(),
            Some("Provide the signing key.")
        );
    }

    #[test]
    fn gemini_gateway_session_pins_api_key_auth_and_the_run_model() {
        let token: ModelGatewayToken = serde_json::from_value(json!({
            "token": "rgmg_secret",
            "expires_at": "2026-12-15T12:00:00Z",
            "provider": "google",
            "model": "gemini-4-carbon",
            "base_path": "/agent-gateway/google"
        }))
        .unwrap();
        let environment = gemini_gateway_environment(
            "https://app.rustgrid.com/api/v1/agent-gateway/google",
            &token,
        );
        let value = |name: &str| {
            environment
                .iter()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.as_str())
        };
        assert_eq!(
            value("GOOGLE_GEMINI_BASE_URL"),
            Some("https://app.rustgrid.com/api/v1/agent-gateway/google")
        );
        assert_eq!(value("GEMINI_API_KEY"), Some("rgmg_secret"));
        assert_eq!(value("GEMINI_CLI_AUTH_OVERRIDE"), Some("gemini-api-key"));
        assert_eq!(value("GEMINI_CLI_TRUST_WORKSPACE"), Some("true"));
        assert_eq!(value("GOOGLE_API_KEY"), None);

        let args = |parts: &[&str]| {
            parts
                .iter()
                .map(|part| (*part).to_owned())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            gemini_gateway_args(
                &args(&["gemini", "--output-format", "stream-json"]),
                "gemini-4-carbon"
            ),
            args(&[
                "gemini",
                "--output-format",
                "stream-json",
                "--model",
                "gemini-4-carbon"
            ])
        );
        for named in [
            args(&["gemini", "-m", "gemini-4-carbon"]),
            args(&["gemini", "--model=gemini-4-carbon"]),
        ] {
            assert_eq!(gemini_gateway_args(&named, "gemini-4-carbon"), named);
        }
    }

    #[test]
    fn a_gemini_shell_command_without_an_exit_code_is_not_validation_evidence() {
        let gates = vec![crate::manifest::QualityGatePolicy {
            id: "tests".into(),
            command: "cargo test --all-features".into(),
            timeout_seconds: 60,
            required: true,
        }];
        let mut stream = AgentStream::new(AgentProvider::Gemini);
        stream.translate(r#"{"type":"init","session_id":"s","model":"gemini-4-carbon"}"#);
        stream.translate(
            r#"{"type":"tool_use","tool_name":"run_shell_command","tool_id":"t1","parameters":{"command":"cargo test parser::"}}"#,
        );
        let completed = stream.translate(r#"{"type":"tool_result","tool_id":"t1","status":"success","output":"test result: FAILED"}"#);
        assert_eq!(completed.len(), 1);
        assert_eq!(
            successful_focused_validation_command(&completed[0], &gates),
            None
        );
        let reported_zero = r#"{"type":"item.completed","item":{"type":"command_execution","command":"cargo test parser::","status":"completed","exit_code":0}}"#;
        assert_eq!(
            successful_focused_validation_command(reported_zero, &gates).as_deref(),
            Some("cargo test parser::")
        );
    }

    #[test]
    fn claude_gateway_environment_pins_every_model_alias_to_the_run_model() {
        let token: ModelGatewayToken = serde_json::from_value(json!({
            "token": "rgmg_secret",
            "expires_at": "2026-10-23T12:00:00Z",
            "provider": "anthropic",
            "model": "claude-opus-5-5",
            "base_path": "/agent-gateway/anthropic"
        }))
        .unwrap();
        let environment = gateway_environment(
            "https://app.rustgrid.com/api/v1/agent-gateway/anthropic",
            &token,
        );
        let value = |name: &str| {
            environment
                .iter()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.as_str())
        };
        assert_eq!(
            value("ANTHROPIC_BASE_URL"),
            Some("https://app.rustgrid.com/api/v1/agent-gateway/anthropic")
        );
        assert_eq!(value("ANTHROPIC_AUTH_TOKEN"), Some("rgmg_secret"));
        assert_eq!(value("ANTHROPIC_API_KEY"), None);
        for alias in [
            "ANTHROPIC_DEFAULT_OPUS_MODEL",
            "ANTHROPIC_DEFAULT_SONNET_MODEL",
            "ANTHROPIC_DEFAULT_HAIKU_MODEL",
            "ANTHROPIC_SMALL_FAST_MODEL",
            "CLAUDE_CODE_SUBAGENT_MODEL",
        ] {
            assert_eq!(value(alias), Some("claude-opus-5-5"), "{alias}");
        }
        assert!(!format!("{token:?}").contains("rgmg_secret"));
    }

    #[test]
    fn extracts_explicit_human_action_from_blocked_feedback() {
        let message = "I need a production credential.\nRUSTGRID_AGENT_STATUS: BLOCKED\nHUMAN_ACTION_REQUIRED: Add the signing key.";
        assert_eq!(
            blocked_action_from_feedback(message).as_deref(),
            Some("Add the signing key.")
        );
        assert_eq!(blocked_action_from_feedback("Still working"), None);
    }

    #[test]
    fn distinguishes_validation_handoffs_from_real_human_blockers() {
        assert!(is_validation_only_blocker(
            "Provide npm registry/network access so dependencies can install, then run npm test, npm run build, and visual inspection."
        ));
        assert!(!is_validation_only_blocker(
            "Provide the production credential and approve access."
        ));
        assert!(!is_validation_only_blocker(
            "Provide network access to implement the external API integration."
        ));
    }

    #[test]
    fn retries_only_recognized_transient_gate_failures() {
        assert!(is_transient_gate_failure(
            "npm error code EAI_AGAIN gateway.docker.internal"
        ));
        assert!(is_transient_gate_failure(
            "curl: could not resolve host: registry.npmjs.org"
        ));
        assert!(!is_transient_gate_failure(
            "FAIL src/theme.test.ts expected dark but received light"
        ));
    }

    #[test]
    fn required_gate_diagnostics_include_each_failure() {
        let outcome = QualityGateOutcome {
            failures: vec![
                QualityGateFailure {
                    gate_id: "test".into(),
                    command: "npm test".into(),
                    status: "exit status: 1".into(),
                    output: "one failed".into(),
                },
                QualityGateFailure {
                    gate_id: "lint".into(),
                    command: "npm run lint".into(),
                    status: "exit status: 2".into(),
                    output: "lint failed".into(),
                },
            ],
        };
        let diagnostics = outcome.diagnostics();
        assert!(diagnostics.contains("Gate test (`npm test`)"));
        assert!(diagnostics.contains("Gate lint (`npm run lint`)"));
    }

    #[test]
    fn selects_locked_dependency_bootstrap_without_lifecycle_scripts() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(directory.path().join("package.json"), "{}").unwrap();
        assert_eq!(dependency_bootstrap_command(directory.path()), None);

        std::fs::write(directory.path().join("package-lock.json"), "{}").unwrap();
        assert_eq!(
            dependency_bootstrap_command(directory.path()),
            Some((
                "npm",
                "npm ci --ignore-scripts --no-audit --no-fund --prefer-offline"
            ))
        );

        std::fs::write(directory.path().join("pnpm-lock.yaml"), "").unwrap();
        assert_eq!(
            dependency_bootstrap_command(directory.path()),
            Some((
                "pnpm",
                "pnpm install --frozen-lockfile --prefer-offline --ignore-scripts"
            ))
        );
    }

    #[test]
    fn detects_worker_owned_full_gate_but_allows_focused_variant() {
        let gates = vec![crate::manifest::QualityGatePolicy {
            id: "full".into(),
            command: "npm ci && npm test && npm run build".into(),
            timeout_seconds: 300,
            required: true,
        }];
        let full =
            r#"{"type":"item.started","item":{"type":"command_execution","command":"npm test"}}"#;
        let focused = r#"{"type":"item.started","item":{"type":"command_execution","command":"npm test -- TicketDetailPage"}}"#;
        assert_eq!(
            attempted_worker_owned_command(full, &gates).as_deref(),
            Some("npm test")
        );
        assert_eq!(attempted_worker_owned_command(focused, &gates), None);
        assert_eq!(
            attempted_worker_owned_command_for("npm test -- --run", &gates).as_deref(),
            Some("npm test -- --run")
        );
        assert_eq!(
            attempted_worker_owned_command_for("npm run build -- --mode production", &gates)
                .as_deref(),
            Some("npm run build -- --mode production")
        );
        assert_eq!(
            attempted_worker_owned_command_for("npm test && echo done", &gates).as_deref(),
            Some("npm test && echo done")
        );
        assert_eq!(
            attempted_worker_owned_command_for("npm test -- TicketDetailPage", &gates),
            None
        );
    }

    #[test]
    fn records_only_successful_focused_validation_commands() {
        let gates = vec![crate::manifest::QualityGatePolicy {
            id: "full".into(),
            command: "npm test".into(),
            timeout_seconds: 300,
            required: true,
        }];
        let focused = r#"{"type":"item.completed","item":{"type":"command_execution","command":"npm test -- TicketDetailPage","status":"completed","exit_code":0}}"#;
        let failed = r#"{"type":"item.completed","item":{"type":"command_execution","command":"npm test -- TicketDetailPage","status":"failed","exit_code":1}}"#;
        let full = r#"{"type":"item.completed","item":{"type":"command_execution","command":"npm test","status":"completed","exit_code":0}}"#;
        assert_eq!(
            successful_focused_validation_command(focused, &gates).as_deref(),
            Some("npm test -- TicketDetailPage")
        );
        assert_eq!(successful_focused_validation_command(failed, &gates), None);
        assert_eq!(successful_focused_validation_command(full, &gates), None);
    }

    #[test]
    fn unchanged_refuses_a_dirty_checkout_or_a_different_commit() {
        let directory = initialized_source_hash_repository();
        let repo = Repo {
            root: directory.path().to_owned(),
        };
        let tree = source_tree_hash(&repo.root).unwrap();
        require_original_checkout(&repo, &tree).unwrap();
        let added = repo.root.join("unexpected.txt");
        std::fs::write(&added, "new").unwrap();
        assert!(require_original_checkout(&repo, &tree).is_err());
        assert!(require_original_checkout(&repo, &source_tree_hash(&repo.root).unwrap()).is_err());
        std::fs::remove_file(added).unwrap();
        command::checked(
            "git",
            [
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.com",
                "commit",
                "--allow-empty",
                "-m",
                "other",
            ],
            &repo.root,
        )
        .unwrap();
        assert!(require_original_checkout(&repo, &tree).is_err());
    }

    #[test]
    fn unchanged_requires_current_focused_evidence_and_explicit_declaration() {
        let message = "Existing behavior satisfies the criteria.\nRUSTGRID_NO_CHANGE: ALREADY_SATISFIED\nRUSTGRID_FOCUSED_VALIDATION: PASSED\nRUSTGRID_AGENT_STATUS: COMPLETED";
        let evidence = [FocusedValidationEvidence {
            command: "cargo test writer".into(),
            source_tree_hash: "tree".into(),
            code_tree_hash: "code".into(),
        }];
        assert!(verified_declaration(message, "tree", &evidence));
        assert!(!verified_declaration(message, "different", &evidence));
        assert!(!verified_declaration(message, "tree", &[]));
        assert!(!verified_declaration(
            &format!("{message}\nRUSTGRID_AGENT_STATUS: BLOCKED"),
            "tree",
            &evidence
        ));
        assert!(!verified_declaration(
            message.split_once('\n').unwrap().1,
            "tree",
            &evidence
        ));
        for marker in ["ALREADY_SATISFIED", "PASSED", "COMPLETED"] {
            assert!(!verified_declaration(
                &message.replace(marker, "DEFERRED_TO_WORKER"),
                "tree",
                &evidence
            ));
        }
    }

    #[test]
    fn unchanged_requires_every_required_gate_on_the_original_tree() {
        let gates = ["test", "lint"].map(|cmd| crate::manifest::QualityGatePolicy {
            id: cmd.into(),
            command: cmd.into(),
            timeout_seconds: 60,
            required: true,
        });
        let mut history = GateHistory::default();
        assert!(!required_gates_passed(&[], &history, "tree"));
        history.executed.insert(("test".into(), "tree".into()));
        history.executed.insert(("lint".into(), "old".into()));
        assert!(!required_gates_passed(&gates, &history, "tree"));
        history.executed.insert(("lint".into(), "tree".into()));
        assert!(required_gates_passed(&gates, &history, "tree"));
    }

    #[test]
    fn a_validation_repair_ends_without_change_only_when_declared_and_unchanged() {
        let declared = "The cloud machine only has Chromium; no code change is needed.\nRUSTGRID_VALIDATION_REPAIR: NO_CHANGE_NEEDED\nRUSTGRID_AGENT_STATUS: COMPLETED";
        assert!(declares_validation_no_change(declared, true));
        assert!(!declares_validation_no_change(declared, false));
        assert!(!declares_validation_no_change(
            "RUSTGRID_CI_REPAIR: NO_CHANGE_NEEDED\nRUSTGRID_AGENT_STATUS: COMPLETED",
            true
        ));
        assert!(!declares_validation_no_change(
            "RUSTGRID_IMPLEMENTATION_COMPLETE: YES\nRUSTGRID_AGENT_STATUS: COMPLETED",
            true
        ));
        let failure = RunFailure::ValidationRepairDeclinedChange {
            summary: no_change_summary(declared),
            diagnostics: "npm test failed".into(),
        };
        let message = failure.to_string();
        assert!(message.contains("only has Chromium"), "{message}");
        assert_eq!(
            crate::run_error::classify(&failure.into()),
            crate::run_error::RunErrorKind::HumanBlocked
        );
    }

    #[test]
    fn only_the_explicit_line_ends_a_ci_repair_as_no_change_needed() {
        // AGENT-34: the fix was already committed and the agent changed nothing.
        let explicit = "rustgrid_ci_repair: no_change_needed\nThe job was cancelled; no test failed.\nRUSTGRID_AGENT_STATUS: COMPLETED";
        assert!(declares_no_change_needed(explicit, &[]));
        // A bare completion with an empty diff is not "no change needed": it
        // goes through the usual evidence check and the remaining repairs.
        let completed = "The AGENT-34 fix was already in commit d4e29fe; made no further changes.\nRUSTGRID_IMPLEMENTATION_COMPLETE: YES\nRUSTGRID_FOCUSED_VALIDATION: PASSED\nRUSTGRID_AGENT_STATUS: COMPLETED";
        assert!(!declares_no_change_needed(completed, &[]));
        assert!(
            completion_readiness(completed, &[], "tree", "code", &[])
                .missing
                .contains(&"committable_diff")
        );
        // A repair that changed files goes through the usual evidence check.
        assert!(!declares_no_change_needed(explicit, &["src/lib.rs".into()]));
        assert!(!declares_no_change_needed(
            "RUSTGRID_AGENT_STATUS: COMPLETED",
            &[]
        ));
        assert_eq!(
            no_change_summary(completed),
            "The AGENT-34 fix was already in commit d4e29fe; made no further changes."
        );
        assert_eq!(
            no_change_summary("RUSTGRID_CI_REPAIR: NO_CHANGE_NEEDED"),
            "The coding agent found nothing to fix."
        );
    }

    #[test]
    fn completion_requires_current_validation_for_code_changes() {
        let message = "RUSTGRID_IMPLEMENTATION_COMPLETE: YES\nRUSTGRID_FOCUSED_VALIDATION: PASSED\nRUSTGRID_AGENT_STATUS: COMPLETED";
        let evidence = vec![FocusedValidationEvidence {
            command: "npm test -- TicketDetailPage".into(),
            source_tree_hash: "tree-1".into(),
            code_tree_hash: "code-1".into(),
        }];
        assert!(
            completion_readiness(
                message,
                &["src/nav.tsx".into()],
                "tree-1",
                "code-1",
                &evidence
            )
            .ready
        );
        let stale = completion_readiness(
            message,
            &["src/nav.tsx".into()],
            "tree-2",
            "code-2",
            &evidence,
        );
        assert!(!stale.ready);
        assert!(
            stale
                .missing
                .contains(&"current_focused_validation_or_not_applicable_reason")
        );
        let no_validation = "RUSTGRID_IMPLEMENTATION_COMPLETE: YES\nRUSTGRID_FOCUSED_VALIDATION: NOT_APPLICABLE\nRUSTGRID_VALIDATION_REASON: copy-only documentation change\nRUSTGRID_AGENT_STATUS: COMPLETED";
        assert!(
            completion_readiness(
                no_validation,
                &["README.md".into()],
                "tree-2",
                "code-2",
                &[]
            )
            .ready
        );
        assert!(
            !completion_readiness(
                no_validation,
                &["src/nav.tsx".into()],
                "tree-2",
                "code-2",
                &[]
            )
            .ready
        );
        let deferred = "RUSTGRID_IMPLEMENTATION_COMPLETE: YES\nRUSTGRID_FOCUSED_VALIDATION: DEFERRED_TO_WORKER\nRUSTGRID_VALIDATION_REASON: repository exposes only the authoritative full gate\nRUSTGRID_AGENT_STATUS: COMPLETED";
        assert!(
            completion_readiness(deferred, &["src/nav.tsx".into()], "tree-2", "code-2", &[]).ready
        );
    }

    #[test]
    fn documentation_edits_after_focused_validation_keep_the_evidence_current() {
        let directory = initialized_source_hash_repository();
        let root = directory.path();
        std::fs::create_dir(root.join("src")).unwrap();
        std::fs::write(root.join("src/lib.rs"), "pub fn one() {}\n").unwrap();
        std::fs::write(root.join("README.md"), "one\n").unwrap();
        command::checked("git", ["add", "README.md"], root).unwrap();
        let evidence = vec![FocusedValidationEvidence {
            command: "cargo test --lib one".into(),
            source_tree_hash: source_tree_hash(root).unwrap(),
            code_tree_hash: code_tree_hash(root).unwrap(),
        }];
        let message = "RUSTGRID_IMPLEMENTATION_COMPLETE: YES\nRUSTGRID_FOCUSED_VALIDATION: PASSED\nRUSTGRID_AGENT_STATUS: COMPLETED";
        let readiness = |changed: &[String]| {
            completion_readiness(
                message,
                changed,
                &source_tree_hash(root).unwrap(),
                &code_tree_hash(root).unwrap(),
                &evidence,
            )
        };

        // Tracked and untracked documentation edits change only the full tree.
        std::fs::write(root.join("README.md"), "two\n").unwrap();
        std::fs::write(root.join("CHANGELOG.md"), "# Changes\n").unwrap();
        std::fs::create_dir(root.join("docs")).unwrap();
        std::fs::write(root.join("docs/Operations.MD"), "Run it.\n").unwrap();
        assert_ne!(
            source_tree_hash(root).unwrap(),
            evidence[0].source_tree_hash
        );
        let changed = [
            "CHANGELOG.md".to_owned(),
            "README.md".into(),
            "docs/Operations.MD".into(),
            "src/lib.rs".into(),
        ];
        let after_docs = readiness(&changed);
        assert!(after_docs.ready, "{:?}", after_docs.missing);
        assert_eq!(after_docs.validation_mode, "focused_passed");

        std::fs::write(root.join("src/lib.rs"), "pub fn two() {}\n").unwrap();
        let after_code = readiness(&changed);
        assert!(!after_code.ready);
        assert!(
            after_code
                .missing
                .contains(&"current_focused_validation_or_not_applicable_reason")
        );
    }

    #[test]
    fn code_tree_hash_ignores_only_documentation_paths() {
        let directory = initialized_source_hash_repository();
        let root = directory.path();
        let clean = code_tree_hash(root).unwrap();
        std::fs::write(root.join("README.md"), "docs\n").unwrap();
        std::fs::write(root.join("LICENSE"), "MIT\n").unwrap();
        std::fs::create_dir_all(root.join("docs")).unwrap();
        std::fs::write(root.join("docs/Guide.ADOC"), "guide\n").unwrap();
        assert_eq!(code_tree_hash(root).unwrap(), clean);
        // Build and test inputs that merely look like documentation stay code.
        for path in [
            "tracked.txt",
            "requirements.txt",
            "src/check_license",
            "src/license/mod.rs",
            "notes.md/lib.rs",
            "build.rs",
        ] {
            let file = root.join(path);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            let before = code_tree_hash(root).unwrap();
            std::fs::write(&file, format!("edited {path}\n")).unwrap();
            assert_ne!(code_tree_hash(root).unwrap(), before, "{path}");
        }
    }

    #[test]
    fn documentation_paths_are_named_documentation_files_only() {
        for path in [
            "README.md",
            "docs/a.MDX",
            "x/Guide.adoc",
            "LICENSE",
            "sub/License.txt",
            "COPYING",
        ] {
            assert!(is_documentation_path(path), "{path}");
        }
        for path in [
            "requirements.txt",
            "CMakeLists.txt",
            "tests/fixtures/expected.txt",
            "src/check_license",
            "license.rs",
            "notes.md/lib.rs",
        ] {
            assert!(!is_documentation_path(path), "{path}");
        }
    }

    #[test]
    fn a_silent_handoff_needs_the_same_readiness_as_a_clean_exit() {
        // The handoff re-checks the agent's last completion message against
        // the current tree. Passing evidence for the code is not enough when
        // the message itself does not report a passing or deferred validation.
        let evidence = vec![FocusedValidationEvidence {
            command: "cargo test focused".into(),
            source_tree_hash: "tree-1".into(),
            code_tree_hash: "code-1".into(),
        }];
        let failed = "RUSTGRID_IMPLEMENTATION_COMPLETE: YES\nRUSTGRID_FOCUSED_VALIDATION: FAILED\nRUSTGRID_AGENT_STATUS: COMPLETED";
        assert!(
            !completion_readiness(
                failed,
                &["src/lib.rs".into()],
                "tree-1",
                "code-1",
                &evidence
            )
            .ready
        );
        let passed = "RUSTGRID_IMPLEMENTATION_COMPLETE: YES\nRUSTGRID_FOCUSED_VALIDATION: PASSED\nRUSTGRID_AGENT_STATUS: COMPLETED";
        // Only documentation changed since validation: the code hash still matches.
        assert!(
            completion_readiness(
                passed,
                &["src/lib.rs".into(), "README.md".into()],
                "tree-2",
                "code-1",
                &evidence
            )
            .ready
        );
        // Code changed since validation: not ready.
        assert!(
            !completion_readiness(
                passed,
                &["src/lib.rs".into()],
                "tree-3",
                "code-3",
                &evidence
            )
            .ready
        );
    }

    #[test]
    fn idle_retry_attempts_never_exceed_their_maximum() {
        for max_attempts in 1..=AGENT_IDLE_ATTEMPTS {
            let mut attempt = 1;
            let mut sessions = 1;
            while let Some(next) = next_idle_attempt(attempt, max_attempts) {
                assert!(next <= max_attempts, "attempt {next} of {max_attempts}");
                attempt = next;
                sessions += 1;
            }
            assert_eq!(sessions, max_attempts);
        }
        // An attempt counter already past its bound is never retried again.
        assert_eq!(next_idle_attempt(4, AGENT_IDLE_ATTEMPTS), None);
    }

    #[test]
    fn compact_completion_handoff_retains_ordinary_idle_default() {
        let remaining = Duration::from_secs(12_600);
        assert_eq!(
            idle_duration_from_limits(None, 12_600, true, false, remaining),
            Duration::from_secs(3600)
        );
        assert_eq!(
            idle_duration_from_limits(None, 12_600, true, true, remaining),
            Duration::from_secs(300)
        );
        assert_eq!(
            idle_duration_from_limits(Some(120), 12_600, true, true, remaining),
            Duration::from_secs(120)
        );
        assert_eq!(
            idle_duration_from_limits(None, 12_600, true, false, Duration::from_secs(17)),
            Duration::from_secs(17)
        );
        assert_eq!(
            idle_duration_from_limits(None, 900, true, false, remaining),
            Duration::from_secs(900)
        );
    }

    #[test]
    fn a_silent_completion_handoff_ends_after_one_idle_timeout() {
        // The coding session gets its own bounded retries.
        assert_eq!(
            silent_session_action(1, AGENT_IDLE_ATTEMPTS, false, false),
            SilentSessionAction::Retry { attempt: 2 }
        );
        assert_eq!(
            silent_session_action(AGENT_IDLE_ATTEMPTS, AGENT_IDLE_ATTEMPTS, false, false),
            SilentSessionAction::Fail
        );
        // The handoff starts at attempt 1 of its own single attempt, whatever
        // the coding session used, and is not retried with the same prompt.
        assert_eq!(
            silent_session_action(1, COMPLETION_HANDOFF_IDLE_ATTEMPTS, true, true),
            SilentSessionAction::ProceedToGates
        );
        assert_eq!(
            silent_session_action(1, COMPLETION_HANDOFF_IDLE_ATTEMPTS, true, false),
            SilentSessionAction::RetainCompletedWork
        );
        assert_eq!(
            silent_session_action(1, COMPLETION_HANDOFF_IDLE_ATTEMPTS, false, true),
            SilentSessionAction::Fail
        );
    }

    #[test]
    fn on_a_one_prompt_route_a_clean_exit_never_restarts_for_evidence() {
        // RUSTGRID-198 run fc9c143d: Codex left a diff and declared the
        // implementation complete, but no current focused validation. The
        // Agents API takes one prompt per run, so the restart was refused.
        // Now the worker's gates validate the change instead.
        assert_eq!(
            exited_session_action(true, false, false, 0, false, true),
            ExitedSessionAction::DeferValidationToGates
        );
        // Anything else missing: no follow-up prompt, a person decides.
        assert_eq!(
            exited_session_action(true, false, false, 0, false, false),
            ExitedSessionAction::EndWithoutFollowUp
        );
        // Neither depends on a restart having been used.
        assert_eq!(
            exited_session_action(true, false, false, 1, false, true),
            ExitedSessionAction::DeferValidationToGates
        );
        // Unchanged on that route: complete evidence, an escalation, and a
        // failing exit.
        assert_eq!(
            exited_session_action(true, true, false, 0, false, false),
            ExitedSessionAction::ProceedToGates
        );
        assert_eq!(
            exited_session_action(true, false, true, 0, false, false),
            ExitedSessionAction::ProceedToGates
        );
        assert_eq!(
            exited_session_action(false, true, false, 0, false, false),
            ExitedSessionAction::ProceedDespiteFailedExit
        );
        assert_eq!(
            exited_session_action(false, false, false, 0, false, true),
            ExitedSessionAction::Fail
        );
        // Routes that take follow-up prompts keep their one restart, even
        // when only validation is missing.
        assert_eq!(
            exited_session_action(true, false, false, 0, true, true),
            ExitedSessionAction::RestartForEvidence
        );
    }

    #[test]
    fn only_a_completion_message_missing_just_its_validation_is_deferred_to_the_gates() {
        let changed = ["crates/ticket-db/src/adapters/ticket_repo/labels.rs".to_owned()];
        let evidence = |tree: &str| {
            vec![FocusedValidationEvidence {
                command: "cargo test -p ticket-db labels".into(),
                source_tree_hash: tree.into(),
                code_tree_hash: tree.into(),
            }]
        };
        let missing = |message: Option<&str>, changed: &[String], tree: &str| {
            missing_completion_evidence(message, changed, tree, tree, &evidence("tree-1"))
        };
        // Declared complete and validated, then edited: the validation is no
        // longer current, and that is all that is missing.
        let validated = "RUSTGRID_IMPLEMENTATION_COMPLETE: YES\nRUSTGRID_FOCUSED_VALIDATION: PASSED\nRUSTGRID_AGENT_STATUS: COMPLETED";
        assert!(only_validation_missing(
            missing(Some(validated), &changed, "tree-2").as_deref()
        ));
        // Declared complete with no validation line at all.
        let undeclared = "RUSTGRID_IMPLEMENTATION_COMPLETE: YES\nRUSTGRID_AGENT_STATUS: COMPLETED";
        assert!(only_validation_missing(
            missing(Some(undeclared), &changed, "tree-1").as_deref()
        ));
        // Not declared complete, no diff, or no completion message: more
        // than validation is missing, so the run goes to a person.
        let incomplete = "RUSTGRID_FOCUSED_VALIDATION: PASSED\nRUSTGRID_AGENT_STATUS: COMPLETED";
        assert!(!only_validation_missing(
            missing(Some(incomplete), &changed, "tree-2").as_deref()
        ));
        assert!(!only_validation_missing(
            missing(Some(undeclared), &[], "tree-1").as_deref()
        ));
        assert!(!only_validation_missing(
            missing(None, &changed, "tree-1").as_deref()
        ));
        // Complete evidence is not "only validation missing".
        assert!(!only_validation_missing(
            missing(Some(validated), &changed, "tree-1").as_deref()
        ));
    }

    #[test]
    fn a_completed_agent_that_exits_non_zero_continues_to_the_gates() {
        assert_eq!(
            exited_session_action(true, true, false, 0, true, false),
            ExitedSessionAction::ProceedToGates
        );
        // ADD-567: complete evidence, then a failing exit.
        assert_eq!(
            exited_session_action(false, true, false, 0, true, false),
            ExitedSessionAction::ProceedDespiteFailedExit
        );
        assert_eq!(
            exited_session_action(false, true, false, 1, true, false),
            ExitedSessionAction::ProceedDespiteFailedExit
        );
        // Without completion evidence a failing exit still fails the run.
        assert_eq!(
            exited_session_action(false, false, false, 0, true, false),
            ExitedSessionAction::Fail
        );
        assert_eq!(
            exited_session_action(false, false, true, 0, true, false),
            ExitedSessionAction::Fail
        );
        assert_eq!(
            exited_session_action(true, false, true, 1, true, false),
            ExitedSessionAction::ProceedToGates
        );
        assert_eq!(
            exited_session_action(true, false, false, 0, true, false),
            ExitedSessionAction::RestartForEvidence
        );
        assert_eq!(
            exited_session_action(true, false, false, 1, true, false),
            ExitedSessionAction::Fail
        );
    }

    #[test]
    fn deferred_playwright_specs_are_not_covered_by_unit_and_build_gates() {
        let gates = ["npm test".to_owned(), "npm run build".to_owned()];
        let changed = ["e2e/task-quality-gates.pw.ts".to_owned()];
        assert_eq!(uncovered_by_gates(&changed, &gates), changed);
        let with_playwright = ["npx playwright test".to_owned()];
        assert!(uncovered_by_gates(&changed, &with_playwright).is_empty());
        let config = ["playwright.config.ts".to_owned()];
        assert_eq!(uncovered_by_gates(&config, &gates), config);
    }

    #[test]
    fn deferred_rust_sources_need_a_cargo_gate() {
        let changed = ["src/lib.rs".to_owned(), "README.md".to_owned()];
        assert_eq!(
            uncovered_by_gates(&changed, &["npm test".to_owned()]),
            ["src/lib.rs"]
        );
        assert!(uncovered_by_gates(&changed, &["cargo test --locked".to_owned()]).is_empty());
        let other = ["src/nav.tsx".to_owned()];
        assert!(uncovered_by_gates(&other, &["npm test".to_owned()]).is_empty());
    }

    #[test]
    fn package_scripts_that_run_playwright_cover_specs() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(
            directory.path().join("package.json"),
            r#"{"scripts":{"test":"vitest run && playwright test","build":"vite build"}}"#,
        )
        .unwrap();
        let gates = ["npm test", "npm run build"]
            .map(|command| expanded_gate_command(directory.path(), command));
        assert!(gates[0].contains("playwright test"));
        assert_eq!(gates[1], "npm run build\nvite build");
        assert!(uncovered_by_gates(&["e2e/a.pw.ts".to_owned()], &gates).is_empty());
    }

    #[test]
    fn unvalidated_change_note_states_the_reason_and_paths() {
        let message = "RUSTGRID_IMPLEMENTATION_COMPLETE: YES\nRUSTGRID_FOCUSED_VALIDATION: DEFERRED_TO_WORKER\nRUSTGRID_VALIDATION_REASON: No Playwright browser on RustGrid Cloud.\nRUSTGRID_AGENT_STATUS: COMPLETED";
        let reason = validation_reason(message).unwrap();
        let note = UnvalidatedChange {
            reason,
            uncovered_paths: vec!["e2e/task-quality-gates.pw.ts".into()],
        }
        .note();
        assert_eq!(
            note,
            "Not validated: No Playwright browser on RustGrid Cloud. No worker quality gate exercises `e2e/task-quality-gates.pw.ts`."
        );
        assert_eq!(validation_reason("RUSTGRID_VALIDATION_REASON:   "), None);
    }

    #[test]
    fn accepted_completion_is_recorded_once_without_a_rejection() {
        let ready = Cell::new(false);
        let rejected = Cell::new(false);

        assert_eq!(
            completion_notice(true, &ready, &rejected),
            CompletionNotice::Ready
        );
        assert!(ready.get());
        assert!(!rejected.get());
        assert_eq!(
            completion_notice(true, &ready, &rejected),
            CompletionNotice::None
        );
        assert!(!rejected.get());
    }

    #[test]
    fn each_session_reports_its_own_completion_rejection() {
        let ready = Cell::new(false);
        let rejected = Cell::new(false);

        assert_eq!(
            completion_notice(false, &ready, &rejected),
            CompletionNotice::NotReady
        );
        assert_eq!(
            completion_notice(false, &ready, &rejected),
            CompletionNotice::None
        );
        // The session loop clears the flag when the next session starts.
        rejected.set(false);
        assert_eq!(
            completion_notice(false, &ready, &rejected),
            CompletionNotice::NotReady
        );
        assert_eq!(
            session_step_id("agent", "completion_not_ready", 1),
            "agent_completion_not_ready"
        );
        assert_eq!(
            session_step_id("agent", "completion_not_ready", 3),
            "agent_completion_not_ready_3"
        );
    }

    #[test]
    fn a_handoff_stopped_for_a_worker_owned_command_keeps_its_evidence_restart() {
        // WEB-11: the first session's completion is rejected, so the worker
        // restarts once for evidence.
        let mut restarts = 0;
        assert_eq!(
            exited_session_action(true, false, false, restarts, true, false),
            ExitedSessionAction::RestartForEvidence
        );
        restarts += 1;
        // The handoff runs the full build and the worker stops it.
        restarts = restarts_after_ownership_interrupt(restarts, true);
        // The session after that still gets its chance to hand in evidence.
        assert_eq!(
            exited_session_action(true, false, false, restarts, true, false),
            ExitedSessionAction::RestartForEvidence
        );
        // Outside a handoff an ownership interrupt changes nothing.
        assert_eq!(restarts_after_ownership_interrupt(0, false), 0);
        assert_eq!(restarts_after_ownership_interrupt(1, false), 1);
    }

    #[test]
    fn documentation_inspection_needs_a_reason_instead_of_an_unrecorded_pass() {
        let paths = ["L5-OFFICE-CHECK.md".to_string()];
        assert!(!is_validation_command(
            "grep -Fx 'Office local runner verification.' L5-OFFICE-CHECK.md"
        ));
        let guidance = crate::prompt::FOCUSED_VALIDATION_GUIDANCE;
        let (_, example) = guidance.split_once('\n').unwrap();
        assert!(completion_readiness(example, &paths, "tree", "code", &[]).ready);
        let passed = "RUSTGRID_IMPLEMENTATION_COMPLETE: YES\nRUSTGRID_FOCUSED_VALIDATION: PASSED\nRUSTGRID_AGENT_STATUS: COMPLETED";
        assert!(!completion_readiness(passed, &paths, "tree", "code", &[]).ready);
        assert!(!completion_readiness(example, &["src/lib.rs".into()], "tree", "code", &[]).ready);
    }

    #[test]
    fn missing_evidence_failure_says_what_was_missing() {
        let action = missing_evidence_action(
            "Claude Code",
            3,
            &["current_focused_validation_or_not_applicable_reason"],
        );
        assert!(action.starts_with(
            "Claude Code exited without complete delivery and validation evidence after 3 session(s)"
        ));
        assert!(action.contains("current_focused_validation_or_not_applicable_reason"));
        assert!(
            missing_evidence_action("Claude Code", 2, &[])
                .contains("never declared the implementation complete")
        );
        let failure: anyhow::Error = RunFailure::HumanIntervention { action }.into();
        let classified = crate::error::ExecutionFailure::from_anyhow(failure);
        assert!(
            !classified
                .to_string()
                .contains("unclassified local worker operation")
        );
        assert!(
            classified
                .metadata()
                .to_string()
                .contains("human_intervention")
        );
    }

    #[test]
    fn derives_routine_progress_from_tool_activity() {
        let search = r#"{"type":"item.started","item":{"type":"command_execution","command":"rg -n old src"}}"#;
        assert_eq!(
            derived_progress_from_line(search),
            Some(("searching_source".into(), "Searching relevant source files"))
        );
        assert!(should_publish_feedback("Starting now", 0));
        assert!(!should_publish_feedback("Reading the next file", 1));
        assert!(should_publish_feedback(
            "Done\nRUSTGRID_AGENT_STATUS: COMPLETED",
            1
        ));
        assert!(is_completion_feedback(
            "Done\nRUSTGRID_AGENT_STATUS: COMPLETED"
        ));
    }

    #[test]
    fn removes_redundant_bootstrap_from_combined_worker_gate() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(directory.path().join("package.json"), "{}").unwrap();
        std::fs::write(directory.path().join("package-lock.json"), "{}").unwrap();
        std::fs::create_dir(directory.path().join("node_modules")).unwrap();
        let state = DependencyState::inspect(
            directory.path(),
            "npm",
            "npm ci --ignore-scripts --no-audit --no-fund --prefer-offline",
        )
        .unwrap()
        .completed();
        let (command, reused) = gate_command_without_redundant_bootstrap(
            directory.path(),
            "npm ci --maxsockets=1 && npm test && npm run build",
            Some(&state),
        )
        .unwrap();
        assert!(reused);
        assert_eq!(command, "npm test && npm run build");

        std::fs::write(directory.path().join("package-lock.json"), "changed").unwrap();
        let (command, reused) = gate_command_without_redundant_bootstrap(
            directory.path(),
            "npm ci --maxsockets=1 && npm test",
            Some(&state),
        )
        .unwrap();
        assert!(!reused);
        assert!(command.starts_with("npm ci"));
    }

    #[test]
    fn compact_repair_controls_do_not_replay_full_history() {
        let prompt = constrained_prompt(true);
        assert!(prompt.contains("existing workspace"));
        assert!(prompt.contains("at most one focused validation"));
        assert!(prompt.contains("worker owns them"));
        assert!(!prompt.contains("tool history"));
    }

    #[test]
    fn execution_budget_thresholds_are_advisory_through_hard_limit() {
        assert!(budget_advisory(BudgetStage::Normal).is_none());
        assert_eq!(
            budget_advisory(BudgetStage::Constrained).map(|advisory| advisory.1),
            Some(70)
        );
        assert_eq!(
            budget_advisory(BudgetStage::FinalizationRequired).map(|advisory| advisory.1),
            Some(90)
        );
        let hard_limit = budget_advisory(BudgetStage::HardLimit).unwrap();
        assert_eq!(hard_limit.1, 100);
        assert!(hard_limit.2.contains("continuing"));
        assert!(hard_limit.2.contains("task completion takes priority"));
    }

    #[test]
    fn compact_handoff_preserves_ticket_diff_validation_and_budget_state() {
        let ticket = Ticket {
            id: "ticket-1".into(),
            key: "AOPS-199".into(),
            title: "Rename the navigation label".into(),
            description: Some("Change Live Fleet to Live Agents without altering routes.".into()),
            comments: vec![],
            custom_fields: serde_json::json!({}),
            previous_quality_gate_failures: vec![],
            hierarchy: None,
            status: None,
            row_version: 1,
        };
        let prompt = render_compact_handoff(
            &ticket,
            MissionClass::Configuration,
            "Preserve the existing route.",
            "Finalize the smallest correct implementation.",
            &["src/Nav.tsx".into(), "src/Nav.test.tsx".into()],
            "- `npm test -- Nav.test.tsx` at source tree abc123",
            BudgetUsage {
                inference_turns: 6,
                tool_calls: 9,
                ..BudgetUsage::default()
            },
            "- Live Fleet\n+ Live Agents",
        )
        .unwrap();
        for expected in [
            "AOPS-199",
            "without altering routes",
            "Preserve the existing route",
            "src/Nav.test.tsx",
            "npm test -- Nav.test.tsx",
            "\"inference_turns\":6",
            "Live Agents",
            "A grep match or git status alone",
            "RUSTGRID_FOCUSED_VALIDATION: NOT_APPLICABLE",
            "RUSTGRID_IMPLEMENTATION_COMPLETE: YES",
        ] {
            assert!(prompt.contains(expected), "missing {expected}");
        }
        assert!(!prompt.contains("prior tool history"));
    }

    #[test]
    fn configuration_regression_fixture_intervenes_and_preserves_gate_ownership() {
        let budget = MissionClass::Configuration.budget();
        let usage = BudgetUsage {
            initial_prompt_tokens: 4_161,
            inference_turns: 6,
            tool_calls: 9,
            cumulative_uncached_input_tokens: 21_500,
            cumulative_cached_input_tokens: 120_000,
            output_tokens: 4_000,
            ..BudgetUsage::default()
        };
        assert_eq!(usage.stage(budget), BudgetStage::Constrained);
        let gates = vec![crate::manifest::QualityGatePolicy {
            id: "ui".into(),
            command: "npm test && npm run build".into(),
            timeout_seconds: 300,
            required: true,
        }];
        assert!(attempted_worker_owned_command_for("npm test", &gates).is_some());
        assert!(
            attempted_worker_owned_command_for("npm test -- Navigation.test.tsx", &gates).is_none()
        );
        assert_eq!(budget.max_inference_turns, 8);
        assert_eq!(budget.max_tool_calls, 12);
        assert_eq!(budget.max_cumulative_uncached_input_tokens, 30_000);
        assert_eq!(budget.max_cumulative_cached_input_tokens, 200_000);
    }

    fn initialized_source_hash_repository() -> tempfile::TempDir {
        let directory = tempfile::tempdir().unwrap();
        command::checked("git", ["init", "--quiet"], directory.path()).unwrap();
        std::fs::write(directory.path().join("tracked.txt"), "one\n").unwrap();
        command::checked("git", ["add", "tracked.txt"], directory.path()).unwrap();
        command::checked(
            "git",
            [
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.com",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "--quiet",
                "-m",
                "base",
            ],
            directory.path(),
        )
        .unwrap();
        directory
    }

    #[test]
    fn local_only_refuses_drift_between_tested_worktree_and_commit() {
        let directory = initialized_source_hash_repository();
        let repo = Repo {
            root: directory.path().to_path_buf(),
        };
        std::fs::write(repo.root.join("tracked.txt"), "tested content").unwrap();
        let tested = tested_worktree_sha(&repo.root).unwrap();
        // A late mutation lands after gates have passed.
        std::fs::write(repo.root.join("tracked.txt"), "different content").unwrap();
        let commit = |message| {
            command::checked("git", ["add", "tracked.txt"], &repo.root).unwrap();
            command::checked(
                "git",
                [
                    "-c",
                    "user.name=Test",
                    "-c",
                    "user.email=test@example.com",
                    "-c",
                    "commit.gpgsign=false",
                    "commit",
                    "-m",
                    message,
                ],
                &repo.root,
            )
            .unwrap();
            command::checked("git", ["rev-parse", "HEAD"], &repo.root).unwrap()
        };
        let drifted = commit("drift");
        assert!(require_local_tested_commit(&repo, drifted.trim(), &tested).is_err());
        std::fs::write(repo.root.join("tracked.txt"), "tested content").unwrap();
        let exact = commit("exact");
        require_local_tested_commit(&repo, exact.trim(), &tested).unwrap();
    }

    #[test]
    fn tested_worktree_tree_tracks_edits_without_mutating_the_real_index() {
        let directory = initialized_source_hash_repository();
        let root = directory.path();
        let head_tree = command::checked("git", ["rev-parse", "HEAD^{tree}"], root).unwrap();
        assert_eq!(tested_worktree_sha(root).unwrap(), head_tree.trim());
        std::fs::write(root.join("tracked.txt"), "staged\n").unwrap();
        command::checked("git", ["add", "tracked.txt"], root).unwrap();
        let real_index = command::checked("git", ["write-tree"], root).unwrap();
        std::fs::write(root.join("tracked.txt"), "unstaged\n").unwrap();
        std::fs::write(root.join("untracked.txt"), "new file\n").unwrap();
        let actual = tested_worktree_sha(root).unwrap();
        assert_ne!(actual, head_tree.trim());
        assert_ne!(actual, real_index.trim());
        assert_eq!(
            command::checked("git", ["write-tree"], root).unwrap(),
            real_index
        );
        command::checked("git", ["add", "-A"], root).unwrap();
        assert_eq!(
            actual,
            command::checked("git", ["write-tree"], root)
                .unwrap()
                .trim()
        );
    }

    /// Why a gate report names no commit (ADD-652): the checkout looks the
    /// same before and after a gate that read inputs no commit holds.
    #[test]
    fn a_clean_checkout_before_and_after_a_gate_does_not_show_what_it_read() {
        let directory = initialized_source_hash_repository();
        let root = directory.path();
        let repo = Repo {
            root: root.to_path_buf(),
        };
        let outside = tempfile::tempdir().unwrap();
        let seen = outside.path().join("seen.txt");
        let sample = || {
            (
                command::checked("git", ["rev-parse", "HEAD"], root).unwrap(),
                repo.dirty_paths().unwrap(),
            )
        };
        // An input git ignores is in no commit and in no status.
        std::fs::write(root.join(".git/info/exclude"), "local.cfg\n").unwrap();
        std::fs::write(root.join("local.cfg"), "ignored input\n").unwrap();

        let before = sample();
        assert!(before.1.is_empty());
        // An ordinary gate: it generates a source input, tests with it and
        // the ignored one, then puts the tracked file back.
        let gate = format!(
            "printf 'generated\\n' > tracked.txt && cat tracked.txt local.cfg > '{}' && git checkout -q -- tracked.txt",
            seen.display()
        );
        command::checked("sh", ["-c", gate.as_str()], root).unwrap();
        let after = sample();

        // Same commit, clean both times: the samples cannot tell this gate
        // from one that read the committed file.
        assert_eq!(before, after);
        // Yet what it tested is in no commit.
        assert_eq!(
            std::fs::read_to_string(&seen).unwrap(),
            "generated\nignored input\n"
        );
        assert_eq!(
            std::fs::read_to_string(root.join("tracked.txt")).unwrap(),
            "one\n"
        );
    }

    /// A result is reported for a gate whose command never ran. It is a
    /// failure with nothing tested, so there is no commit it could name.
    #[test]
    fn a_gate_that_never_executed_is_a_failure_with_no_exit_code() {
        let preparation = GateRun::failed(
            "cargo sqlx migrate run failed on a fresh database before the gate ran:\nboom"
                .to_owned(),
        );
        let no_time = GateRun::out_of_time();
        for gate in [&preparation, &no_time] {
            assert!(!gate.success);
            assert_eq!(gate.code, None);
            assert!(gate.stdout.is_empty());
        }
        assert!(no_time.out_of_time && !preparation.out_of_time);
    }

    #[test]
    fn source_tree_hash_for_clean_repository_is_not_empty_digest() {
        let directory = initialized_source_hash_repository();
        let clean = source_tree_hash(directory.path()).unwrap();

        assert_ne!(clean, hex::encode(Sha256::digest(b"")));
    }

    #[test]
    fn source_tree_hash_changes_for_tracked_edit_and_reverts_to_clean_value() {
        let directory = initialized_source_hash_repository();
        let clean = source_tree_hash(directory.path()).unwrap();

        // Change exactly one byte (`o` to `O`) without changing the file length.
        std::fs::write(directory.path().join("tracked.txt"), "One\n").unwrap();
        let edited = source_tree_hash(directory.path()).unwrap();
        assert_ne!(edited, clean);

        std::fs::write(directory.path().join("tracked.txt"), "one\n").unwrap();
        let reverted = source_tree_hash(directory.path()).unwrap();
        assert_eq!(reverted, clean);
    }

    #[test]
    fn source_tree_hash_changes_for_an_untracked_file_only() {
        let directory = initialized_source_hash_repository();
        let clean = source_tree_hash(directory.path()).unwrap();

        std::fs::write(directory.path().join("new.txt"), "one").unwrap();
        let with_untracked_file = source_tree_hash(directory.path()).unwrap();

        assert_ne!(with_untracked_file, clean);
    }

    #[test]
    fn source_tree_hash_changes_with_untracked_file_contents() {
        let directory = initialized_source_hash_repository();
        std::fs::write(directory.path().join("new.txt"), "one").unwrap();
        let first = source_tree_hash(directory.path()).unwrap();

        std::fs::write(directory.path().join("new.txt"), "two").unwrap();
        let second = source_tree_hash(directory.path()).unwrap();
        assert_ne!(first, second);
    }

    #[test]
    fn source_tree_hash_distinguishes_different_repositories() {
        let first = initialized_source_hash_repository();
        let second = initialized_source_hash_repository();

        assert_ne!(
            source_tree_hash(first.path()).unwrap(),
            source_tree_hash(second.path()).unwrap()
        );
    }
}

/// Chromium provisioning through the Docker Sandbox executor path, against a
/// stand-in for `sbx` and a synthetic installer. No real Docker Sandbox and
/// no real download is involved: these show what the worker asks the sandbox
/// to do and how it reads the answers, not how `sbx` behaves.
#[cfg(all(test, unix))]
mod playwright_sandbox_tests {
    use std::{cell::RefCell, path::Path, path::PathBuf};

    use super::*;
    use crate::{
        agent::AgentProvider,
        credentials::{CredentialSource, CredentialStore},
    };

    /// Stands in for `sbx`. Each run has its own sandbox: a state directory
    /// beside its clone with its own home and status. Nothing is shared
    /// between two of them.
    const FAKE_SBX: &str = r#"#!/bin/sh
state="$PWD/../fake-sandbox"
mkdir -p "$state"
printf '%s\n' "$0 $*" >> "$state/calls"
case "$0" in
    ls)
        if [ -f "$state/name" ]; then
            printf '{"sandboxes":[{"name":"%s"}]}\n' "$(cat "$state/name")"
        else
            printf '{"sandboxes":[]}\n'
        fi ;;
    rm) rm -rf "$state/name" "$state/home" ;;
    policy) exit 0 ;;
    stop) echo stopped > "$state/status" ;;
    create)
        while [ $# -gt 0 ]; do
            case "$1" in
                --name) echo "$2" > "$state/name"; shift ;;
            esac
            shift
        done
        mkdir -p "$state/home"
        # What the template image holds: Chromium, where `template-browsers`
        # says, when the stand-in image has one.
        if [ -f "$state/template-browsers" ]; then
            held="$(cat "$state/template-browsers")"
            mkdir -p "$held/chromium-1228"
            : > "$held/chromium-1228/INSTALLATION_COMPLETE"
        fi
        echo created > "$state/status" ;;
    exec)
        [ "$1" = "-i" ] && shift
        dir="$PWD"
        if [ "$1" = "-w" ]; then dir="$2"; shift 2; fi
        shift
        # A stopped sandbox starts again when a command is run in it, unless
        # this one is set up not to come back.
        if [ -f "$state/restart-fails" ] && [ "$(cat "$state/status")" = stopped ]; then
            echo "sandbox did not start" >&2
            exit 1
        fi
        echo running > "$state/status"
        HOME="$state/home"; export HOME
        if [ "$1" = sh ] && [ "$4" = rustgrid-env ]; then
            set -a; . "$5"; set +a
            shift 5
        elif [ "$1" = sh ] && [ "$4" = rustgrid-run ]; then
            shift 4
        fi
        case "$1" in
            codex) echo "codex-cli 1.2.3" ;;
            true) exit 0 ;;
            uname)
                if [ -f "$state/uname-hangs-once" ]; then
                    mv "$state/uname-hangs-once" "$state/uname-hung"
                    sleep 30
                fi
                cat "$state/uname"
                [ -f "$state/uname-fails" ] && exit 1
                exit 0 ;;
            node)
                # The launch probe: Chromium starts if it is fully installed
                # in the sandbox's own browser directory.
                if [ -f "$state/launch-hangs-once" ]; then
                    rm "$state/launch-hangs-once"
                    sleep 30
                fi
                browsers="${PLAYWRIGHT_BROWSERS_PATH:-$HOME/.cache/ms-playwright}"
                echo "$browsers" >> "$state/launches"
                [ -f "$state/launch-fails" ] && exit 4
                ls "$browsers"/chromium-*/INSTALLATION_COMPLETE >/dev/null 2>&1 || exit 4 ;;
            *)
                cd "$dir" || exit 97
                program="$1"; shift
                exec sh "$program" "$@" ;;
        esac ;;
esac
"#;

    /// Stands in for `node_modules/.bin/playwright install chromium`. It
    /// leaves a half-written Chromium first, takes as long as
    /// `install-seconds` says, and only then completes the install. Nothing
    /// is downloaded.
    const SYNTHETIC_INSTALLER: &str = r#"state="$PWD/../fake-sandbox"
echo "$*" >> "$state/installs"
echo "${PLAYWRIGHT_BROWSERS_PATH:-unset}" >> "$state/install-browsers-path"
browsers="${PLAYWRIGHT_BROWSERS_PATH:-$HOME/.cache/ms-playwright}"
mkdir -p "$browsers/chromium-1228/chrome-linux"
echo partial > "$browsers/chromium-1228/chrome-linux/chrome"
if [ -f "$state/install-output" ]; then cat "$state/install-output" >&2; exit 1; fi
if [ -f "$state/download-fails-once" ]; then
    rm "$state/download-fails-once"
    echo "Error: read ECONNRESET" >&2
    exit 1
fi
sleep "$(cat "$state/install-seconds" 2>/dev/null || echo 0)"
for name in chromium-1228 chromium_headless_shell-1228 ffmpeg-1011; do
    mkdir -p "$browsers/$name/chrome-linux"
    echo "$name" > "$browsers/$name/chrome-linux/chrome"
    : > "$browsers/$name/INSTALLATION_COMPLETE"
done
"#;

    #[derive(Default)]
    struct Steps(
        RefCell<Vec<(String, String, serde_json::Value)>>,
        /// Refuses every step, as a journal that cannot be written does.
        std::cell::Cell<bool>,
    );

    impl PreparationLog for Steps {
        fn step(
            &self,
            _name: &str,
            status: StepStatus,
            message: &str,
            metadata: Option<serde_json::Value>,
        ) -> Result<()> {
            self.0.borrow_mut().push((
                status.as_str().to_owned(),
                message.to_owned(),
                metadata.unwrap_or_default(),
            ));
            if self.1.get() {
                anyhow::bail!("the recovery journal refused the step");
            }
            Ok(())
        }
    }

    impl Steps {
        fn last(&self) -> (String, String, serde_json::Value) {
            self.0.borrow().last().cloned().unwrap()
        }
    }

    fn app(workspace_root: &Path) -> AppContext {
        app_configured(workspace_root, json!({}))
    }

    fn app_configured(workspace_root: &Path, config: serde_json::Value) -> AppContext {
        let local = "http://127.0.0.1:9".to_owned();
        let config: crate::config::Config = serde_json::from_value(config).unwrap();
        config.validate().unwrap();
        AppContext {
            config,
            config_path: workspace_root.join("config.json"),
            instance_url: local.clone(),
            api_url: local.clone(),
            api_key: None,
            worker_id: None,
            tenant_id: None,
            worker_name: None,
            installation_id: "fixture".into(),
            credential_source: CredentialSource::Missing,
            credential_expires_at_unix: None,
            credential_store: CredentialStore::new(&local, "fixture").unwrap(),
            credentials_path: workspace_root.join("no-credentials"),
            workspace_root: workspace_root.to_path_buf(),
        }
    }

    /// The template every stand-in sandbox is created from.
    const TEMPLATE: &str =
        "pinned-template@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    fn executor() -> Executor {
        Executor::DockerSandbox {
            command: "/bin/sh".into(),
            template: TEMPLATE.into(),
            codex_version: "1.2.3".into(),
            claude_template: None,
            claude_version: None,
            gemini_template: None,
            gemini_version: None,
            cpus: 1,
            memory: "1g".into(),
        }
    }

    /// One run: its own clone and its own sandbox.
    struct Run {
        id: String,
        repo: Repo,
        state: PathBuf,
        handle: Option<ExecutionHandle>,
        launch_check: Duration,
    }

    impl Run {
        /// A clone that locks Playwright, with the stand-in `sbx` and the
        /// synthetic installer in it.
        fn new(workspace_root: &Path, id: &str) -> Self {
            let root = workspace_root.join(id).join("repo");
            std::fs::create_dir_all(root.join("node_modules/.bin")).unwrap();
            std::fs::create_dir(root.join(".git")).unwrap();
            std::fs::write(root.join("package.json"), "{}").unwrap();
            std::fs::write(
                root.join("package-lock.json"),
                r#"{"packages":{"node_modules/@playwright/test":{"version":"1.56.1"}}}"#,
            )
            .unwrap();
            std::fs::write(
                root.join("node_modules/.bin/playwright"),
                SYNTHETIC_INSTALLER,
            )
            .unwrap();
            // Read through the installed shell, never executed directly.
            for subcommand in ["rm", "create", "ls", "policy", "exec", "stop"] {
                std::fs::write(root.join(subcommand), FAKE_SBX).unwrap();
            }
            let state = workspace_root.join(id).join("fake-sandbox");
            std::fs::create_dir_all(&state).unwrap();
            Self {
                id: id.to_owned(),
                repo: Repo { root },
                state,
                handle: None,
                launch_check: Duration::from_secs(60),
            }
        }

        fn set(&self, name: &str, value: &str) {
            std::fs::write(self.state.join(name), value).unwrap();
        }

        fn read(&self, name: &str) -> String {
            std::fs::read_to_string(self.state.join(name)).unwrap_or_default()
        }

        fn installs(&self) -> usize {
            self.read("installs").lines().count()
        }

        /// Creates or reuses the run's sandbox the way the runner does.
        fn prepare(&mut self) {
            let retained = self.read("name");
            let handle = executor()
                .prepare(
                    AgentProvider::Codex,
                    &[],
                    &self.id,
                    &self.repo.root,
                    false,
                    (!retained.is_empty()).then(|| retained.trim()),
                    &AtomicBool::new(true),
                )
                .unwrap();
            self.handle = Some(handle);
        }

        fn creations(&self) -> usize {
            self.read("calls")
                .lines()
                .filter(|call| call.starts_with("create "))
                .count()
        }

        fn provision(
            &self,
            app: &AppContext,
            budget: Duration,
        ) -> (Result<Option<&'static str>>, Steps) {
            self.provision_reporting_to(app, budget, Steps::default())
        }

        fn provision_reporting_to(
            &self,
            app: &AppContext,
            budget: Duration,
            steps: Steps,
        ) -> (Result<Option<&'static str>>, Steps) {
            let allowlist = Vec::new();
            let result = provision_playwright(
                app,
                &steps,
                &self.repo,
                &AtomicBool::new(true),
                PreparationPolicy {
                    timeout_seconds: 60,
                    environment_allowlist: &allowlist,
                },
                &executor(),
                self.handle.as_ref().unwrap(),
                PlaywrightTiming {
                    budget,
                    still_installing_every: Duration::from_secs(1),
                    launch_check: self.launch_check,
                },
            );
            (result, steps)
        }
    }

    const BUDGET: Duration = Duration::from_secs(60);

    #[test]
    fn a_sandbox_installs_once_and_a_later_attempt_in_it_downloads_nothing() {
        let workspaces = tempfile::tempdir().unwrap();
        let app = app(workspaces.path());
        let mut run = Run::new(workspaces.path(), "run-one");
        run.prepare();

        let (result, steps) = run.provision(&app, BUDGET);
        assert_eq!(result.unwrap(), None);
        let recorded = steps.0.borrow().clone();
        assert_eq!(recorded[0].0, "running");
        assert_eq!(
            recorded[0].1,
            "Installing Playwright 1.56.1 Chromium before agent execution (attempt 1 of 3, at most 60s)"
        );
        assert_eq!(recorded[0].2["budget_seconds"], 60);
        let (status, message, details) = steps.last();
        assert_eq!(status, "completed");
        assert_eq!(
            message,
            "Installed Playwright 1.56.1 Chromium and launched it"
        );
        assert_eq!(details["source"], "installed");
        assert_eq!(details["attempt"], 1);
        assert_eq!(run.installs(), 1);

        // A later attempt reuses the sandbox and what is in it.
        run.prepare();
        assert_eq!(run.creations(), 1);
        let (result, steps) = run.provision(&app, BUDGET);
        assert_eq!(result.unwrap(), None);
        let (status, message, details) = steps.last();
        assert_eq!(status, "completed");
        assert_eq!(
            message,
            "Playwright 1.56.1 Chromium is already installed and launches; nothing was downloaded"
        );
        assert_eq!(details["source"], "already_installed");
        assert_eq!(details["install_seconds"], 0);
        // With no template listed, that is the reason given, for a retained
        // sandbox as for a new one.
        assert_eq!(
            details["template"],
            json!({"install_skipped": false, "reason": "feature_off"})
        );
        assert_eq!(steps.0.borrow().len(), 1);
        assert_eq!(run.installs(), 1);

        // Another run's sandbox gets nothing from this one.
        let mut other = Run::new(workspaces.path(), "run-two");
        other.prepare();
        let (_, steps) = other.provision(&app, BUDGET);
        assert_eq!(steps.last().2["source"], "installed");
        assert_eq!(other.installs(), 1);
        assert!(!workspaces.path().join(".cache").exists());
    }

    #[test]
    fn an_install_that_outlasts_its_budget_is_a_real_timeout_reported_as_infrastructure() {
        let workspaces = tempfile::tempdir().unwrap();
        let app = app(workspaces.path());
        let mut run = Run::new(workspaces.path(), "run-slow");
        run.prepare();
        // The installer needs 30 s; it is given one. The wall clock decides.
        run.set("install-seconds", "30");
        let started = Instant::now();

        let (result, steps) = run.provision(&app, Duration::from_secs(1));

        assert!(
            started.elapsed() < Duration::from_secs(20),
            "{:?}",
            started.elapsed()
        );
        let error = result.unwrap_err();
        let Some(RunFailure::InfrastructureTransient { detail }) =
            error.downcast_ref::<RunFailure>()
        else {
            panic!("a budget that ran out is an infrastructure failure: {error:#}");
        };
        assert_eq!(
            detail,
            "Installing Playwright 1.56.1 Chromium did not finish within its 1s budget (playwright_install_timeout_seconds) after 1 attempt(s). This is an infrastructure failure, not a code failure. Whether a partial download remains is not known"
        );
        let (status, message, details) = steps.last();
        assert_eq!(status, "failed");
        assert_eq!(&message, detail);
        assert_eq!(details["classification"], "infrastructure");
        assert_eq!(details["cause"], "playwright_install_budget_exhausted");
        assert_eq!(details["attempts"], 1);
        // It was not tried again, and the executor was stopped on the
        // timeout. The half-written Chromium is still in the sandbox.
        assert_eq!(run.installs(), 1);
        assert_eq!(run.read("status").trim(), "stopped");
        assert!(
            run.state
                .join("home/.cache/ms-playwright/chromium-1228")
                .is_dir()
        );

        // The next attempt has a usable executor: the stopped sandbox is
        // reused and started. The partial Chromium does not pass the launch
        // check, so it is installed again rather than taken as ready.
        run.set("install-seconds", "0");
        run.prepare();
        assert_eq!(run.creations(), 1);
        let (result, steps) = run.provision(&app, BUDGET);
        assert_eq!(result.unwrap(), None);
        assert_eq!(run.read("status").trim(), "running");
        let (status, message, _) = steps.last();
        assert_eq!(status, "completed");
        assert_eq!(
            message,
            "Installed Playwright 1.56.1 Chromium and launched it"
        );
        assert_eq!(run.installs(), 2);

        // A third attempt finds the complete Chromium and downloads nothing.
        run.prepare();
        let (_, steps) = run.provision(&app, BUDGET);
        assert_eq!(steps.last().2["source"], "already_installed");
        assert_eq!(run.installs(), 2);
    }

    #[test]
    fn a_failed_download_is_tried_again_and_any_other_failure_is_reported_at_once() {
        let workspaces = tempfile::tempdir().unwrap();
        let app = app(workspaces.path());

        let mut flaky = Run::new(workspaces.path(), "run-flaky");
        flaky.prepare();
        flaky.set("download-fails-once", "");
        let (result, steps) = flaky.provision(&app, BUDGET);
        assert_eq!(result.unwrap(), None);
        let messages: Vec<_> = steps.0.borrow().iter().map(|step| step.1.clone()).collect();
        assert_eq!(
            messages[1],
            "The Chromium download failed transiently; retrying attempt 2 of 3 in 2s"
        );
        assert_eq!(steps.last().2["attempt"], 2);
        assert_eq!(flaky.installs(), 2);

        let mut unsupported = Run::new(workspaces.path(), "run-unsupported");
        unsupported.prepare();
        unsupported.set(
            "install-output",
            "Playwright does not support chromium on ubuntu26.04",
        );
        let (result, steps) = unsupported.provision(&app, BUDGET);
        assert_eq!(result.unwrap(), Some(playwright::UNAVAILABLE_NOTE));
        let (status, message, details) = steps.last();
        assert_eq!(status, "failed");
        assert_eq!(message, playwright::UNAVAILABLE_NOTE);
        assert_eq!(details["attempts"], 1);
        assert_eq!(details["transient"], false);
        assert!(
            details["output"]
                .as_str()
                .unwrap()
                .contains("does not support chromium")
        );
        assert_eq!(unsupported.installs(), 1);
    }

    #[test]
    fn an_install_whose_chromium_does_not_launch_is_reported_as_unavailable() {
        let workspaces = tempfile::tempdir().unwrap();
        let app = app(workspaces.path());
        let mut run = Run::new(workspaces.path(), "run-broken");
        run.set("launch-fails", "");
        run.prepare();

        let (result, steps) = run.provision(&app, BUDGET);

        // The installer exited successfully, and that is not enough.
        assert_eq!(run.installs(), 1);
        assert_eq!(result.unwrap(), Some(playwright::UNVERIFIED_NOTE));
        let (status, message, details) = steps.last();
        assert_eq!(status, "failed");
        assert_eq!(message, playwright::UNVERIFIED_NOTE);
        assert_eq!(details["cause"], "playwright_launch_unverified");
        assert!(details.get("source").is_none());
        assert!(!steps.0.borrow().iter().any(|step| step.0 == "completed"));
    }

    #[test]
    fn a_launch_check_that_times_out_ends_the_run_unless_the_executor_answers_again() {
        let workspaces = tempfile::tempdir().unwrap();
        let app = app(workspaces.path());

        // The check hangs, the timeout stops the sandbox, and the sandbox
        // does not come back: infrastructure, and nothing else is run in it.
        let mut dead = Run::new(workspaces.path(), "run-dead");
        dead.launch_check = Duration::from_secs(1);
        dead.prepare();
        dead.set("launch-hangs-once", "");
        dead.set("restart-fails", "");
        let before = dead.read("calls").lines().count();
        let (result, steps) = dead.provision(&app, BUDGET);
        let error = result.unwrap_err();
        let Some(RunFailure::InfrastructureTransient { detail }) =
            error.downcast_ref::<RunFailure>()
        else {
            panic!("an executor that does not answer is an infrastructure failure: {error:#}");
        };
        assert_eq!(
            detail,
            "The Chromium launch check did not finish within 1s, and the executor did not answer a command afterwards (it exited with exit status: 1). This is an infrastructure failure, not a code failure. Nothing more was run in the executor; whether Chromium is installed in it is not known"
        );
        let (status, message, details) = steps.last();
        assert_eq!(status, "failed");
        assert_eq!(&message, detail);
        assert_eq!(details["cause"], "playwright_launch_check_timeout");
        assert_eq!(steps.0.borrow().len(), 1);
        assert_eq!(dead.installs(), 0);
        assert_eq!(dead.read("status").trim(), "stopped");
        let calls = dead.read("calls");
        let after: Vec<_> = calls
            .lines()
            .skip(before)
            .map(|call| call.split(' ').next().unwrap())
            .collect();
        // The check, the stop, the question whether it answers. No install.
        assert_eq!(after, ["exec", "stop", "exec"]);

        // The same timeout, but the stand-in sandbox answers afterwards: the
        // check counts as "does not launch" and the install goes ahead.
        let mut back = Run::new(workspaces.path(), "run-back");
        back.launch_check = Duration::from_secs(1);
        back.prepare();
        back.set("launch-hangs-once", "");
        let (result, steps) = back.provision(&app, BUDGET);
        assert_eq!(result.unwrap(), None);
        assert_eq!(back.installs(), 1);
        let (status, message, _) = steps.last();
        assert_eq!(status, "completed");
        assert_eq!(
            message,
            "Installed Playwright 1.56.1 Chromium and launched it"
        );
        assert!(
            back.read("calls")
                .lines()
                .any(|call| call.starts_with("stop "))
        );
    }

    #[test]
    fn only_an_executor_that_does_not_answer_becomes_a_retryable_infrastructure_failure() {
        use std::os::unix::process::ExitStatusExt;
        let exited = |code: i32| command::CommandOutput {
            status: std::process::ExitStatus::from_raw(code << 8),
            stdout: String::new(),
            stderr: String::new(),
        };
        let limit = Duration::from_secs(120);

        // It answered: the launch check counts as "does not launch".
        assert!(
            !after_launch_check_timeout(Ok(exited(0)), limit, "Chromium launch check").unwrap()
        );

        // The workspace is over its limit: that error, unchanged, so the run
        // is blocked on a resource limit and not retried as infrastructure.
        let quota = crate::workspace::WorkspaceLimitExceeded {
            limit_bytes: 10,
            used_bytes: Some(11),
        };
        let error = after_launch_check_timeout(Err(quota.into()), limit, "Chromium launch check")
            .unwrap_err();
        assert_eq!(
            error.downcast_ref::<crate::workspace::WorkspaceLimitExceeded>(),
            Some(&quota)
        );
        assert!(error.downcast_ref::<RunFailure>().is_none());

        // The run was cancelled: the cancellation, unchanged.
        let error = after_launch_check_timeout(
            Err(command::CommandFailure::Cancelled.into()),
            limit,
            "Chromium launch check",
        )
        .unwrap_err();
        assert!(matches!(
            error.downcast_ref::<command::CommandFailure>(),
            Some(command::CommandFailure::Cancelled)
        ));
        assert!(error.downcast_ref::<RunFailure>().is_none());

        // Anything else: the executor is not usable.
        for (answer, how) in [
            (Ok(exited(1)), "it exited with exit status: 1"),
            (
                Err(command::CommandFailure::TimedOut { seconds: 60 }.into()),
                "command timed out after 60 seconds",
            ),
            (
                Err(anyhow::anyhow!("failed to start sbx")),
                "failed to start sbx",
            ),
        ] {
            let error =
                after_launch_check_timeout(answer, limit, "Chromium launch check").unwrap_err();
            let Some(RunFailure::InfrastructureTransient { detail }) =
                error.downcast_ref::<RunFailure>()
            else {
                panic!("{error:#}");
            };
            assert_eq!(
                detail,
                &format!(
                    "The Chromium launch check did not finish within 120s, and the executor did not answer a command afterwards ({how}). This is an infrastructure failure, not a code failure. Nothing more was run in the executor; whether Chromium is installed in it is not known"
                )
            );
        }
    }

    #[test]
    fn a_refused_step_does_not_replace_the_budget_failure_and_is_not_hidden_otherwise() {
        let workspaces = tempfile::tempdir().unwrap();
        let app = app(workspaces.path());
        let refusing = || {
            let steps = Steps::default();
            steps.1.set(true);
            steps
        };

        // The budget runs out while no step can be recorded: the run still
        // ends with the infrastructure failure of the install.
        let mut slow = Run::new(workspaces.path(), "run-slow");
        slow.prepare();
        slow.set("install-seconds", "30");
        let (result, steps) = slow.provision_reporting_to(&app, Duration::from_secs(1), refusing());
        let error = result.unwrap_err();
        let Some(RunFailure::InfrastructureTransient { detail }) =
            error.downcast_ref::<RunFailure>()
        else {
            panic!("the install's own failure is the one returned: {error:#}");
        };
        assert!(
            detail.starts_with(
                "Installing Playwright 1.56.1 Chromium did not finish within its 1s budget"
            ),
            "{detail}"
        );
        // The failed step was still attempted.
        assert_eq!(steps.last().0, "failed");

        // An install that works while no step can be recorded: the refusal
        // is returned, not swallowed.
        let mut fine = Run::new(workspaces.path(), "run-fine");
        fine.prepare();
        let (result, _) = fine.provision_reporting_to(&app, BUDGET, refusing());
        assert_eq!(
            result.unwrap_err().to_string(),
            "the recovery journal refused the step"
        );
    }

    #[test]
    fn a_slow_install_reports_that_it_is_still_running() {
        let workspaces = tempfile::tempdir().unwrap();
        let app = app(workspaces.path());
        let mut run = Run::new(workspaces.path(), "run-quiet");
        run.prepare();
        run.set("install-seconds", "3");

        let (result, steps) = run.provision(&app, BUDGET);

        assert_eq!(result.unwrap(), None);
        let recorded = steps.0.borrow();
        let still: Vec<_> = recorded
            .iter()
            .filter(|step| {
                step.1
                    .starts_with("Still installing Playwright 1.56.1 Chromium: ")
            })
            .collect();
        // Three seconds, one line a second at most.
        assert!((1..=3).contains(&still.len()), "{recorded:?}");
        assert_eq!(still[0].0, "running");
        assert_eq!(still[0].2["attempt"], 1);
        assert_eq!(still[0].2["budget_seconds"], 60);
        assert!(still[0].2["elapsed_seconds"].as_u64().unwrap() >= 1);
    }
    /// A guest platform that is never the worker host's own: the other
    /// architecture, and Linux where a Mac runs these tests.
    fn guest() -> (&'static str, &'static str) {
        if std::env::consts::ARCH == "aarch64" {
            ("linux/amd64", "Linux x86_64")
        } else {
            ("linux/arm64", "Linux aarch64")
        }
    }

    /// A worker whose template list names the stand-in template for
    /// Playwright 1.56.1 on the stand-in guest.
    fn app_with_template(workspace_root: &Path, browsers_path: Option<&Path>) -> AppContext {
        app_configured(
            workspace_root,
            json!({
                "sandbox_guest_platform": guest().0,
                "playwright_templates": [{
                    "template": TEMPLATE,
                    "playwright_version": "1.56.1",
                    "platform": guest().0,
                    "browsers_path": browsers_path,
                }],
            }),
        )
    }

    /// Where a run's stand-in template image keeps Chromium when that is
    /// not Playwright's default place.
    fn image_browsers(workspace_root: &Path, id: &str) -> PathBuf {
        workspace_root
            .join(id)
            .join("fake-sandbox/image/opt/browsers")
    }

    /// A run whose stand-in template image holds Chromium at `held`.
    fn run_from_template(workspace_root: &Path, id: &str, held: Option<&Path>) -> Run {
        let run = Run::new(workspace_root, id);
        run.set("uname", guest().1);
        if let Some(held) = held {
            run.set("template-browsers", held.to_str().unwrap());
        }
        run
    }

    fn environment_for_agent_and_gates(app: &AppContext, run: &Run) -> Vec<(String, String)> {
        playwright_environment(
            app,
            &executor(),
            run.handle.as_ref().unwrap(),
            &run.repo.root,
        )
    }

    fn sandbox_commands(run: &Run) -> Vec<String> {
        run.read("calls")
            .lines()
            .filter(|call| call.starts_with("exec "))
            .map(str::to_owned)
            .collect()
    }

    #[test]
    fn a_fresh_sandbox_from_a_listed_template_skips_the_worker_install() {
        let workspaces = tempfile::tempdir().unwrap();
        for id in ["run-one", "run-two"] {
            let held = image_browsers(workspaces.path(), id);
            let app = app_with_template(workspaces.path(), Some(&held));
            let mut run = run_from_template(workspaces.path(), id, Some(&held));
            run.prepare();

            let (result, steps) = run.provision(&app, BUDGET);
            assert_eq!(result.unwrap(), None);
            assert_eq!(steps.0.borrow().len(), 1);
            let (status, message, details) = steps.last();
            assert_eq!(status, "completed");
            // The receipt claims a match, a passed launch and a skipped
            // worker install; it never claims that nothing was downloaded.
            assert_eq!(
                message,
                "Playwright 1.56.1: the sandbox template matches a listed entry and Chromium launched; the worker-managed Chromium install was skipped"
            );
            assert!(!message.contains("download"));
            assert_eq!(details["source"], "template_matched");
            assert_eq!(details["launch_check"], "passed");
            assert_eq!(details["worker_install"], "skipped");
            assert!(details.get("install_seconds").is_none());
            assert_eq!(
                details["template"],
                json!({
                    "install_skipped": true,
                    "digest": "a".repeat(64),
                    "platform": guest().0,
                    "guest_platform": guest().0,
                })
            );
            assert_eq!(details["browsers_path"], held.to_str().unwrap());
            assert_eq!(run.installs(), 0);
            assert_eq!(run.read("launches").trim(), held.to_str().unwrap());
            // The agent and the gates get the directory that was checked.
            assert_eq!(
                environment_for_agent_and_gates(&app, &run),
                [(
                    "PLAYWRIGHT_BROWSERS_PATH".to_owned(),
                    held.to_str().unwrap().to_owned()
                )]
            );
        }
    }

    #[test]
    fn a_template_with_browsers_in_the_default_place_sets_no_environment() {
        let workspaces = tempfile::tempdir().unwrap();
        let held = workspaces
            .path()
            .join("run-one/fake-sandbox/home/.cache/ms-playwright");
        let app = app_with_template(workspaces.path(), None);
        let mut run = run_from_template(workspaces.path(), "run-one", Some(&held));
        run.prepare();

        let (result, steps) = run.provision(&app, BUDGET);
        assert_eq!(result.unwrap(), None);
        let (_, _, details) = steps.last();
        assert_eq!(details["source"], "template_matched");
        assert!(details.get("browsers_path").is_none());
        assert_eq!(run.installs(), 0);
        assert!(environment_for_agent_and_gates(&app, &run).is_empty());
    }

    #[test]
    fn a_retained_sandbox_is_never_reported_as_template_reuse() {
        let workspaces = tempfile::tempdir().unwrap();
        let held = image_browsers(workspaces.path(), "run-one");
        let app = app_with_template(workspaces.path(), Some(&held));
        let mut run = run_from_template(workspaces.path(), "run-one", Some(&held));
        run.prepare();
        let (_, steps) = run.provision(&app, BUDGET);
        assert_eq!(steps.last().2["source"], "template_matched");
        let before = sandbox_commands(&run).len();

        // A later attempt reuses the sandbox. What it was created from is
        // not known to that attempt, so it takes the retained sandbox's own
        // path: its own Chromium, installed once, in the ordinary place.
        run.prepare();
        assert_eq!(run.creations(), 1);
        let (result, steps) = run.provision(&app, BUDGET);
        assert_eq!(result.unwrap(), None);
        let (status, _, details) = steps.last();
        assert_eq!(status, "completed");
        assert_eq!(details["source"], "installed");
        assert_eq!(
            details["template"],
            json!({"install_skipped": false, "reason": "retained_sandbox"})
        );
        assert_eq!(run.installs(), 1);
        assert_eq!(run.read("install-browsers-path").trim(), "unset");
        assert!(environment_for_agent_and_gates(&app, &run).is_empty());
        // The template's directory was not looked at again.
        assert!(
            sandbox_commands(&run)[before..]
                .iter()
                .all(|call| !call.contains("uname"))
        );
        assert_eq!(
            run.read("launches")
                .lines()
                .filter(|line| *line == held.to_str().unwrap())
                .count(),
            1
        );

        run.prepare();
        let (_, steps) = run.provision(&app, BUDGET);
        assert_eq!(steps.last().2["source"], "already_installed");
        assert_eq!(
            steps.last().2["template"],
            json!({"install_skipped": false, "reason": "retained_sandbox"})
        );
        assert_eq!(run.installs(), 1);
    }

    #[test]
    fn a_template_whose_browser_does_not_launch_leaves_the_ordinary_install_and_environment() {
        let workspaces = tempfile::tempdir().unwrap();
        let claimed = image_browsers(workspaces.path(), "run-one");
        let app = app_with_template(workspaces.path(), Some(&claimed));
        // The list says the image holds Chromium there. It does not.
        let mut run = run_from_template(workspaces.path(), "run-one", None);
        run.prepare();

        let (result, steps) = run.provision(&app, BUDGET);
        assert_eq!(result.unwrap(), None);
        let (status, message, details) = steps.last();
        assert_eq!(status, "completed");
        assert_eq!(
            message,
            "Installed Playwright 1.56.1 Chromium and launched it"
        );
        assert_eq!(details["source"], "installed");
        assert_eq!(
            details["template"],
            json!({"install_skipped": false, "reason": "template_browser_not_launchable"})
        );
        assert!(details.get("browsers_path").is_none());
        // The install ran without the template's directory, the launch after
        // it looked in the sandbox's own, and the agent and the gates get
        // the ordinary environment: for a sandbox, nothing.
        assert_eq!(run.installs(), 1);
        assert_eq!(run.read("install-browsers-path").trim(), "unset");
        let launches = run.read("launches");
        let launches = launches.lines().collect::<Vec<_>>();
        assert_eq!(launches[0], claimed.to_str().unwrap());
        assert!(launches.len() > 1);
        assert!(
            launches[1..]
                .iter()
                .all(|line| line.ends_with("/fake-sandbox/home/.cache/ms-playwright"))
        );
        assert!(environment_for_agent_and_gates(&app, &run).is_empty());
        assert!(!claimed.exists());
    }

    #[test]
    fn a_check_that_passed_earlier_does_not_outlive_one_that_fails() {
        let workspaces = tempfile::tempdir().unwrap();
        let held = image_browsers(workspaces.path(), "run-one");
        let app = app_with_template(workspaces.path(), Some(&held));
        let mut run = run_from_template(workspaces.path(), "run-one", Some(&held));
        run.prepare();
        let (_, steps) = run.provision(&app, BUDGET);
        assert_eq!(steps.last().2["source"], "template_matched");
        assert_eq!(environment_for_agent_and_gates(&app, &run).len(), 1);

        // The same handle is provisioned again and now nothing launches.
        run.set("launch-fails", "");
        let (result, steps) = run.provision(&app, BUDGET);
        assert_eq!(result.unwrap(), Some(playwright::UNVERIFIED_NOTE));
        assert_eq!(
            steps.last().2["template"],
            json!({"install_skipped": false, "reason": "template_browser_not_launchable"})
        );
        assert_eq!(run.read("install-browsers-path").trim(), "unset");
        assert!(environment_for_agent_and_gates(&app, &run).is_empty());
    }

    #[test]
    fn the_guest_can_only_withdraw_a_match_and_the_worker_host_is_never_asked() {
        let workspaces = tempfile::tempdir().unwrap();
        let reason_for = |id: &str, config: serde_json::Value, arrange: &dyn Fn(&Run)| {
            let app = app_configured(workspaces.path(), config);
            let held = image_browsers(workspaces.path(), id);
            let mut run = run_from_template(workspaces.path(), id, Some(&held));
            arrange(&run);
            run.prepare();
            let (result, steps) = run.provision(&app, BUDGET);
            assert_eq!(result.unwrap(), None, "{id}");
            let details = steps.last().2;
            assert!(
                environment_for_agent_and_gates(&app, &run).is_empty(),
                "{id}"
            );
            assert_eq!(run.installs(), 1, "{id}");
            assert_eq!(details["source"], "installed", "{id}");
            (details["template"].clone(), sandbox_commands(&run))
        };
        let listed = |id: &str, guest_platform: Option<&str>, platform: &str| {
            json!({
                "sandbox_guest_platform": guest_platform,
                "playwright_templates": [{
                    "template": TEMPLATE,
                    "playwright_version": "1.56.1",
                    "platform": platform,
                    "browsers_path": image_browsers(workspaces.path(), id),
                }],
            })
        };
        let configured = |id: &str| listed(id, Some(guest().0), guest().0);

        // The guest reports the worker host's own kind of machine, not the
        // configured one.
        let host_line = if std::env::consts::ARCH == "aarch64" {
            "Linux aarch64"
        } else {
            "Linux x86_64"
        };
        let (template, _) = reason_for("mismatch", configured("mismatch"), &|run| {
            run.set("uname", host_line)
        });
        assert_eq!(
            template,
            json!({"install_skipped": false, "reason": "guest_platform_mismatch"})
        );

        // The guest's command fails (even with the right line printed), or
        // it says something this worker cannot read.
        let silent: &dyn Fn(&Run) = &|run| run.set("uname-fails", "");
        let darwin: &dyn Fn(&Run) = &|run| run.set("uname", "Darwin arm64");
        let riscv: &dyn Fn(&Run) = &|run| run.set("uname", "Linux riscv64");
        for (id, arrange) in [("silent", silent), ("darwin", darwin), ("riscv", riscv)] {
            let (template, _) = reason_for(id, configured(id), arrange);
            assert_eq!(
                template,
                json!({"install_skipped": false, "reason": "guest_platform_unverified"}),
                "{id}"
            );
        }

        // No configured guest platform: nothing is claimed, and the guest is
        // not asked, even though it would report the listed platform.
        let (template, commands) =
            reason_for("unknown", listed("unknown", None, guest().0), &|_| {});
        assert_eq!(
            template,
            json!({"install_skipped": false, "reason": "guest_platform_unknown"})
        );
        assert!(commands.iter().all(|call| !call.contains("uname")));

        // A list for another platform than the configured guest's.
        let other = if guest().0 == "linux/amd64" {
            "linux/arm64"
        } else {
            "linux/amd64"
        };
        let (template, commands) =
            reason_for("wrong", listed("wrong", Some(guest().0), other), &|_| {});
        assert_eq!(
            template,
            json!({"install_skipped": false, "reason": "wrong_platform"})
        );
        assert!(commands.iter().all(|call| !call.contains("uname")));
    }

    #[test]
    fn a_list_that_does_not_name_this_template_or_version_changes_nothing() {
        let workspaces = tempfile::tempdir().unwrap();
        let entry = |template: &str, version: &str| {
            json!({
                "sandbox_guest_platform": guest().0,
                "playwright_templates": [{
                    "template": template,
                    "playwright_version": version,
                    "platform": guest().0,
                }],
            })
        };
        let other = TEMPLATE.replace("aaaa", "bbbb");
        for (id, config, reason) in [
            ("off", json!({}), "feature_off"),
            ("digest", entry(&other, "1.56.1"), "unknown_digest"),
            ("version", entry(TEMPLATE, "1.56.0"), "version_mismatch"),
        ] {
            let app = app_configured(workspaces.path(), config);
            let held = image_browsers(workspaces.path(), id);
            let mut run = run_from_template(workspaces.path(), id, Some(&held));
            run.prepare();
            let (result, steps) = run.provision(&app, BUDGET);
            assert_eq!(result.unwrap(), None, "{id}");
            let details = steps.last().2;
            assert_eq!(details["source"], "installed", "{id}");
            assert_eq!(
                details["template"],
                json!({"install_skipped": false, "reason": reason}),
                "{id}"
            );
            assert_eq!(run.installs(), 1, "{id}");
            assert!(
                sandbox_commands(&run)
                    .iter()
                    .all(|call| !call.contains("uname")),
                "{id}"
            );
        }
    }

    #[test]
    fn a_platform_check_that_times_out_follows_the_launch_check_rule() {
        let workspaces = tempfile::tempdir().unwrap();

        // The sandbox does not come back: infrastructure, nothing more runs.
        let held = image_browsers(workspaces.path(), "run-dead");
        let app = app_with_template(workspaces.path(), Some(&held));
        let mut dead = run_from_template(workspaces.path(), "run-dead", Some(&held));
        dead.launch_check = Duration::from_secs(1);
        dead.prepare();
        dead.set("uname-hangs-once", "");
        dead.set("restart-fails", "");
        let (result, steps) = dead.provision(&app, BUDGET);
        let error = result.unwrap_err();
        let Some(RunFailure::InfrastructureTransient { detail }) =
            error.downcast_ref::<RunFailure>()
        else {
            panic!("an executor that does not answer is an infrastructure failure: {error:#}");
        };
        assert_eq!(
            detail,
            "The sandbox platform check did not finish within 1s, and the executor did not answer a command afterwards (it exited with exit status: 1). This is an infrastructure failure, not a code failure. Nothing more was run in the executor; whether Chromium is installed in it is not known"
        );
        assert_eq!(steps.0.borrow().len(), 1);
        assert_eq!(steps.last().0, "failed");
        assert_eq!(dead.installs(), 0);
        assert_eq!(dead.read("launches"), "");
        assert!(environment_for_agent_and_gates(&app, &dead).is_empty());

        // It answers again: the platform stays unverified and the sandbox
        // installs for itself.
        let held = image_browsers(workspaces.path(), "run-back");
        let app = app_with_template(workspaces.path(), Some(&held));
        let mut back = run_from_template(workspaces.path(), "run-back", Some(&held));
        back.launch_check = Duration::from_secs(1);
        back.prepare();
        back.set("uname-hangs-once", "");
        let (result, steps) = back.provision(&app, BUDGET);
        assert_eq!(result.unwrap(), None);
        assert_eq!(
            steps.last().2["template"],
            json!({"install_skipped": false, "reason": "guest_platform_unverified"})
        );
        assert_eq!(back.installs(), 1);
        assert!(environment_for_agent_and_gates(&app, &back).is_empty());
    }

    #[test]
    fn a_refused_step_keeps_the_template_directory_from_the_agent_and_gates() {
        let workspaces = tempfile::tempdir().unwrap();
        let held = image_browsers(workspaces.path(), "run-one");
        let app = app_with_template(workspaces.path(), Some(&held));
        let mut run = run_from_template(workspaces.path(), "run-one", Some(&held));
        run.prepare();
        let refusing = Steps::default();
        refusing.1.set(true);
        let (result, _) = run.provision_reporting_to(&app, BUDGET, refusing);
        assert_eq!(
            result.unwrap_err().to_string(),
            "the recovery journal refused the step"
        );
        assert!(environment_for_agent_and_gates(&app, &run).is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn a_file_the_run_user_cannot_take_over_ends_the_run_as_infrastructure_without_the_gate() {
        use std::os::unix::fs::PermissionsExt;
        // SAFETY: geteuid has no preconditions.
        if unsafe { libc::geteuid() } == 0 {
            eprintln!("skipped: root reads any file");
            return;
        }
        let workspaces = tempfile::tempdir().unwrap();
        let app = app(workspaces.path());
        let root = workspaces.path().join("repo");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/lib.rs"), "lib").unwrap();
        std::fs::write(root.join("src/secret.rs"), "secret").unwrap();
        std::fs::set_permissions(
            root.join("src/secret.rs"),
            std::fs::Permissions::from_mode(0o0),
        )
        .unwrap();
        let steps = Steps::default();
        let running = AtomicBool::new(true);
        // As if the worker owned every file.
        let as_foreign = TAKE_OVER_WORKTREE_FILES.replace("! -user", "-user");

        let error = take_over_worktree_files(
            &app,
            &steps,
            &Repo { root: root.clone() },
            &running,
            &[],
            &Executor::Local,
            &ExecutionHandle::Local,
            &as_foreign,
        )
        .unwrap_err();

        let Some(RunFailure::InfrastructureTransient { detail }) =
            error.downcast_ref::<RunFailure>()
        else {
            panic!("a takeover failure is an infrastructure failure: {error:#}");
        };
        assert!(
            detail.contains("could not take over ./src/secret.rs"),
            "{detail}"
        );
        assert!(
            detail.ends_with(
                "This is an infrastructure failure, not a code failure; the gate was not run"
            ),
            "{detail}"
        );
        // Classified as infrastructure, never as a code failure to repair.
        assert!(matches!(
            crate::run_error::classify(&error),
            crate::run_error::RunErrorKind::Transient
        ));
        let (status, message, details) = steps.last();
        assert_eq!(status, "failed");
        assert_eq!(&message, detail);
        assert_eq!(details["classification"], "infrastructure");
        assert_eq!(details["cause"], "worktree_ownership");
        // The other file was taken over; the unreadable one is left as it
        // was, and no temporary copy remains.
        assert_eq!(
            std::fs::read_to_string(root.join("src/lib.rs")).unwrap(),
            "lib"
        );
        assert_eq!(
            std::fs::metadata(root.join("src/secret.rs"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0
        );
        assert_eq!(super::tests::temporary_copies(&root.join("src")), 0);
    }
}

#[cfg(all(test, unix))]
#[path = "execution_pinned_codex_tests.rs"]
mod pinned_codex_tests;

#[cfg(all(test, unix))]
#[path = "execution_one_prompt_tests.rs"]
mod one_prompt_tests;
