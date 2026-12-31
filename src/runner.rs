use std::{
    cell::RefCell,
    collections::{BTreeSet, HashSet},
    fs::{self, OpenOptions},
    io::{Seek, Write},
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicI64, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use serde_json::json;
use sha2::{Digest, Sha256};

use crate::{
    api::{
        AgentRun, RateLimitBudget, RustGridClient, Ticket, VerificationAssignment, Worker,
        is_transient_control_plane_error, worker_credential_rejection,
    },
    attachments,
    config::AppContext,
    conflicts::{merge_conflict_failure, resolve_base_conflict},
    continuation::{self, ContinuationDecision, ContinuationInputs, ContinuationPlan, Lineage},
    coordinator::{
        ControlPlaneOutage, CoordinatorHealth, control_plane_step, retry_until_available,
    },
    execution::{
        AgentContext, CiRepairOutcome, ImplementationContext, PreparationPolicy,
        QualityGateContext, UnvalidatedChange, bootstrap_dependencies, bootstrap_playwright,
        implement_and_commit, local_commit_tree, prepare_rust_toolchain,
        require_local_tested_commit, run_ci_repair_prompt, run_gates_with_repairs, short_sha,
        verify_recovered_local_only,
    },
    executor::{ExecutionHandle, Executor, SANDBOX_PREPARE_TIMEOUT_SECONDS},
    failed_gate,
    finalization::finalize,
    git::{
        BaseRebase, ReconciledCommit, ReconciliationKind, RemoteBranchMoved, Repo,
        choose_run_branch,
    },
    github::{CiFailureClass, GitHubClient},
    github_retry,
    journal::{CheckpointState, JournalError, RecoveryPlan, RunJournal},
    lifecycle::{RunPhase, StepStatus, TicketStatus, WorkerStatus},
    manifest::ExecutionManifest,
    mission::{
        DirectOperation, ExecutionOwnership, MissionProfile, ValidationPlan, direct_operation,
    },
    outcome::{RunOutcome, RunSummary},
    playwright, prompt,
    publishing::{
        CiRerunRecord, CiRerunRequester, WorkflowRequirements, print_summary, pull_request_body,
        wait_for_required_workflows,
    },
    reporting::{Reporter, console_event},
    repository_gate,
    run_budget::{
        self, BudgetSampler, CheckpointOutcome, CheckpointTarget, RunBudget, SystemClock,
        WorkTarget,
    },
    run_error::{RunErrorKind, RunFailure, classify},
    shutdown,
    starting_point::{self, PreparedStartingPoint, StartingPoint},
    supervisor::{RunDeadline, RunSupervisor, RunSupervisorConfig, StopGrace},
    time_budget::{DurationHistory, NothingToCheckpoint, RuleConfig, TimeBudget, WindDownReason},
    token::GitHubTokenManager,
    verification,
    workspace::RunWorkspace,
};

const CI_REPAIR_ATTEMPTS: u32 = 3;

#[derive(Debug)]
struct WorkerProcessLock {
    file: fs::File,
}

impl WorkerProcessLock {
    fn acquire(context: &AppContext) -> Result<Self> {
        let worker_id = context.require_worker_id()?;
        Self::acquire_for(&context.workspace_root, worker_id)
    }

    fn acquire_for(workspace_root: &Path, worker_id: &str) -> Result<Self> {
        fs::create_dir_all(workspace_root).with_context(|| {
            format!(
                "could not create worker workspace root {}",
                workspace_root.display()
            )
        })?;
        let digest = hex::encode(Sha256::digest(worker_id.as_bytes()));
        let path = workspace_root.join(format!(".worker-{}.lock", &digest[..16]));
        let mut file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&path)
            .with_context(|| format!("could not open worker lock {}", path.display()))?;

        #[cfg(unix)]
        {
            use std::os::fd::AsRawFd;

            // SAFETY: flock only reads the valid descriptor and does not retain it.
            let result = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
            if result != 0 {
                let error = std::io::Error::last_os_error();
                if error.kind() == std::io::ErrorKind::WouldBlock {
                    bail!(
                        "another rustgrid-agent execution process already owns worker {worker_id}; stop the existing `serve`, `watch`, or `run` process before starting another"
                    );
                }
                return Err(error)
                    .with_context(|| format!("could not lock worker state {}", path.display()));
            }
        }
        #[cfg(not(unix))]
        bail!("single-worker process locking is supported on macOS and Linux");

        file.set_len(0)?;
        file.rewind()?;
        writeln!(file, "pid={}", std::process::id())?;
        file.sync_data()?;
        Ok(Self { file })
    }
}

impl Drop for WorkerProcessLock {
    fn drop(&mut self) {
        #[cfg(unix)]
        {
            use std::os::fd::AsRawFd;

            // SAFETY: the descriptor remains owned by self until this drop completes.
            let _ = unsafe { libc::flock(self.file.as_raw_fd(), libc::LOCK_UN) };
        }
    }
}

pub fn register(context: &AppContext) -> crate::error::ExecutionResult<()> {
    register_impl(context).map_err(crate::error::ExecutionFailure::from_anyhow)
}

fn register_impl(context: &AppContext) -> Result<()> {
    console_event("starting", "Connecting to announced RustGrid worker", "36");
    let api = RustGridClient::new(context)?;
    let worker = connect_worker(context, &api)?;
    println!(
        "[ complete] Worker {} is connected and healthy ({})",
        worker.id,
        worker.status.as_str()
    );
    Ok(())
}

pub fn run_ticket(
    context: &AppContext,
    ticket_id: &str,
) -> crate::error::ExecutionResult<RunSummary> {
    run_ticket_impl(context, ticket_id).map_err(crate::error::ExecutionFailure::from_anyhow)
}

fn run_ticket_impl(context: &AppContext, ticket_id: &str) -> Result<RunSummary> {
    let _process_lock = WorkerProcessLock::acquire(context)?;
    sweep_workspaces(context, &HashSet::new())?;
    let api = RustGridClient::new(context)?;
    console_event("starting", "Connecting to announced worker", "36");
    let worker = connect_worker(context, &api)?;
    run_ticket_with_worker(context, &api, &worker, ticket_id)
}

fn connect_worker(context: &AppContext, api: &RustGridClient) -> Result<Worker> {
    let worker_id = context.require_worker_id()?;
    api.heartbeat(worker_id).with_context(|| {
        format!(
            "could not connect to authenticated worker {worker_id}; run `rustgrid-agent login` again if its access was revoked"
        )
    })?;
    Ok(connected_worker(context, worker_id))
}

fn connected_worker(context: &AppContext, worker_id: &str) -> Worker {
    Worker {
        id: worker_id.to_owned(),
        status: crate::api::RemoteWorkerStatus::Online,
        max_concurrency: context.config.max_concurrency,
        active_runs: 0,
        available_slots: context.config.max_concurrency,
    }
}

/// Handles the result of one watcher call. `watch --once` fails on the first
/// error, since its scheduler retries; otherwise an outage is waited out and
/// `None` asks the caller to try again.
fn watcher_step<T>(
    once: bool,
    outage: &mut ControlPlaneOutage,
    clock: std::time::Instant,
    running: &AtomicBool,
    operation: &str,
    result: Result<T>,
) -> Result<Option<T>> {
    if once {
        return result.map(Some).map_err(typed_rejection);
    }
    control_plane_step(outage, clock, running, operation, result)
}

/// A refused worker credential as its typed error, so it exits distinctly.
fn typed_rejection(error: anyhow::Error) -> anyhow::Error {
    match worker_credential_rejection(&error) {
        Some(rejected) => anyhow::Error::new(rejected),
        None => error,
    }
}

/// Calls RustGrid until it answers, or once for `watch --once`, giving up
/// after `give_up_after` when set (a hosted worker that never connects should
/// not wait forever). `None` means the watcher was stopped while waiting.
fn watcher_call<T>(
    once: bool,
    outage: &mut ControlPlaneOutage,
    clock: std::time::Instant,
    running: &AtomicBool,
    operation: &str,
    give_up_after: Option<Duration>,
    call: impl FnMut() -> Result<T>,
) -> Result<Option<T>> {
    if once {
        let mut call = call;
        return call().map(Some).map_err(typed_rejection);
    }
    retry_until_available(outage, clock, running, operation, give_up_after, call)
}

/// Outage state per kind of watcher call, so one endpoint answering does not
/// reset another's backoff, and each logs its own outage once.
#[derive(Default)]
struct WatcherOutages {
    heartbeat: ControlPlaneOutage,
    listing: ControlPlaneOutage,
    stream: ControlPlaneOutage,
    replay: ControlPlaneOutage,
}

fn run_ticket_with_worker(
    context: &AppContext,
    api: &RustGridClient,
    worker: &Worker,
    ticket_id: &str,
) -> Result<RunSummary> {
    console_event("starting", &format!("Fetching ticket {ticket_id}"), "36");
    let ticket = api.fetch_ticket(ticket_id)?;
    let run = api
        .claim_ticket(
            &ticket.id,
            &worker.id,
            "Claimed by rustgrid-agent; execution context is resolved from the run manifest.",
        )
        .with_context(|| format!("could not claim ticket {}", ticket.key))?;
    execute_claimed(
        context,
        api,
        worker,
        &run,
        &ticket,
        Arc::new(AtomicBool::new(true)),
        // No watcher picks a continuation up after a single-ticket run.
        false,
    )
}

/// Registers a prepared executor with the outcome handler, then runs the
/// first steps that can fail. The registration comes first so that a
/// failure in `then` still leaves the sandbox to be retained or removed.
fn adopt_executor_then(
    slot: &RefCell<Option<ExecutionHandle>>,
    handle: &ExecutionHandle,
    then: impl FnOnce(&ExecutionHandle) -> Result<()>,
) -> Result<()> {
    slot.replace(Some(handle.clone()));
    then(handle)
}

fn execute_claimed(
    context: &AppContext,
    api: &RustGridClient,
    worker: &Worker,
    run: &AgentRun,
    ticket: &Ticket,
    running: Arc<AtomicBool>,
    continuable: bool,
) -> Result<RunSummary> {
    let row_version = Arc::new(AtomicI64::new(run.row_version));
    // Every call of this run shares one allowance for riding out 429s. Until
    // the supervisor renews the lease, waits end well within it.
    let (run_api, rate_limits) = run_rate_limited_api(
        api,
        Duration::from_secs(context.config.lease_seconds),
        Arc::clone(&running),
    );
    let api = &run_api;
    let journal_path = RunWorkspace::journal_path(&context.workspace_root, &run.id)?;
    let manifest_and_policy = (|| {
        let manifest = api
            .execution_manifest(&run.id)
            .with_context(|| format!("could not retrieve execution manifest for run {}", run.id))?;
        manifest.validate(&run.id, &ticket.id)?;
        let policy = manifest.policy()?;
        let fresh_start = manifest.fresh_start()?;
        let recovery_source = manifest.resume_from_run_id()?.map(str::to_owned);
        Ok::<_, anyhow::Error>((manifest, policy, fresh_start, recovery_source))
    })();
    let (manifest, execution_policy, fresh_start, recovery_source) = match manifest_and_policy {
        Ok(value) => value,
        Err(error) => {
            report_preparation_failure(
                api,
                run,
                ticket,
                Arc::clone(&row_version),
                &journal_path,
                &context.workspace_root,
                &error,
            )?;
            return Err(error);
        }
    };
    let recovery = match recovery_source.as_deref() {
        Some(source_run_id) => RunWorkspace::adopt_recovery(
            &context.workspace_root,
            &run.id,
            &ticket.id,
            source_run_id,
        )
        .map(|recovery| (recovery.journal, recovery.workspace_id)),
        None => RunJournal::create(&journal_path, &run.id, &ticket.id)
            .map(|journal| (journal, run.id.clone()))
            .map_err(anyhow::Error::new),
    };
    let (mut journal, workspace_id) = match recovery {
        Ok(recovery) => recovery,
        Err(error) => {
            report_preparation_failure(
                api,
                run,
                ticket,
                Arc::clone(&row_version),
                &journal_path,
                &context.workspace_root,
                &error,
            )?;
            return Err(error.context("could not adopt requested recovery work"));
        }
    };
    let retained_executor_id = journal.recoverable_executor_id().map(str::to_owned);
    if let Err(error) = journal.resume_active_run() {
        let error = anyhow::Error::new(error);
        report_preparation_failure(
            api,
            run,
            ticket,
            Arc::clone(&row_version),
            &journal_path,
            &context.workspace_root,
            &error,
        )?;
        return Err(error);
    }
    // The run's elastic time budget: its soft deadline is the run timeout,
    // extended in steps up to a hard ceiling.
    let run_timeout = Duration::from_secs(execution_policy.timeout_seconds);
    let mut resolved_budget = TimeBudget::resolve(
        run_timeout,
        context.config.run_ceiling_seconds,
        context.config.run_extension_step_seconds,
        manifest.time_budget.as_ref(),
    );
    // The person's approved run timeout is an upper bound, regardless of
    // legacy defaults or elastic extensions. Legacy manifests stay elastic.
    if execution_policy.quality_gate_policy.is_some() {
        resolved_budget.ceiling = resolved_budget.ceiling.min(run_timeout);
        resolved_budget.soft = resolved_budget.soft.min(resolved_budget.ceiling);
    }
    let time_budget = Arc::new(
        RunBudget::new(
            Box::new(SystemClock::start()),
            resolved_budget,
            RuleConfig::default(),
            run_budget::sample_interval(context.config.run_sample_interval_seconds),
        )
        .with_history(
            DurationHistory::path(&context.workspace_root),
            &manifest.repository,
        ),
    );
    let reporter = Reporter::new(
        api,
        &run.id,
        Arc::clone(&row_version),
        &ticket.id,
        ticket.row_version,
        journal,
        &context.workspace_root,
    )
    .with_agent_provider(execution_policy.agent.provider)
    .with_initial_ticket_status(ticket.status.clone())
    .with_time_budget(Arc::clone(&time_budget));

    let supervisor = RunSupervisor::start(
        api.clone(),
        worker.id.clone(),
        run.id.clone(),
        row_version,
        Arc::clone(&running),
        RunSupervisorConfig {
            heartbeat_interval: Duration::from_secs(context.config.heartbeat_interval_seconds),
            lease_seconds: context.config.lease_seconds,
            deadline: time_budget.deadline(),
            stop_grace: StopGrace::RUN,
        },
    );
    bind_rate_limits_to_deadline(&rate_limits, Arc::clone(&running), time_budget.deadline());
    let sampler = BudgetSampler::start(Arc::clone(&time_budget), Arc::clone(&running));
    let workspace = RefCell::new(None::<RunWorkspace>);
    let executor = Executor::from_config(&context.config.executor);
    let executor_handle = RefCell::new(None::<ExecutionHandle>);

    let result = (|| {
        if manifest.ticket_key != ticket.key {
            bail!("execution manifest does not match the fetched ticket");
        }
        if manifest.is_standard() {
            reporter.set_phase(RunPhase::Preparing);
            // The site step is the run's own agent session. Its failure is
            // an ordinary session failure, kept as it is for the run's end.
            let session_failure = RefCell::new(None::<anyhow::Error>);
            let session = crate::standard::session::SiteSession {
                app: context,
                api,
                reporter: &reporter,
                running: &running,
                manifest: &manifest,
                executor: &executor,
                ticket,
            };
            let mut site_step = |folder: &std::path::Path| {
                let edited = session.edit(folder).map_err(|error| {
                    session_failure.replace(Some(error));
                    crate::standard::SESSION
                })?;
                // What is left is the worker's: checking the folder and,
                // when the session changed it, handing it to RustGrid.
                reporter.set_phase(RunPhase::Verifying);
                if edited.is_some() {
                    reporter.set_phase(RunPhase::Publishing);
                }
                Ok(edited)
            };
            let result = crate::standard::execute(
                api,
                &context.config,
                &manifest,
                &execution_policy,
                &running,
                &context.workspace_root.join(&workspace_id),
                &mut site_step,
            );
            // A recovered submission has already passed publishing at the
            // server. Record its delivery without pretending a session ran
            // or that this attempt submitted another build.
            if matches!(&result, Ok(crate::standard::Delivery::Recovered(_))) {
                reporter.set_phase(RunPhase::Publishing);
            }
            // Fixed words and the typed outcome only: nothing RustGrid or
            // the site wrote reaches the step log.
            let (status, message, outcome) = match &result {
                Ok(crate::standard::Delivery::Submitted(receipt)) => (
                    StepStatus::Completed,
                    receipt.message(),
                    Some(json!({"outcome": receipt.outcome, "replayed": receipt.replayed})),
                ),
                Ok(crate::standard::Delivery::Recovered(submission)) => (
                    StepStatus::Completed,
                    submission.message(),
                    Some(
                        json!({"outcome": submission.outcome, "recovered": true, "submitted": false, "preview": submission.preview}),
                    ),
                ),
                Ok(crate::standard::Delivery::Historical(proof)) => {
                    let receipt = proof.receipt();
                    (
                        StepStatus::Completed,
                        receipt.message(),
                        Some(
                            json!({"outcome": receipt.outcome, "recovered": true, "submitted": false, "preview": receipt.preview}),
                        ),
                    )
                }
                // Nothing was delivered: the site RustGrid served stands.
                Ok(crate::standard::Delivery::Unchanged(_)) => (
                    StepStatus::Completed,
                    crate::standard::UNTOUCHED,
                    Some(json!({"outcome": "unchanged", "submitted": false})),
                ),
                Err(reason) => (StepStatus::Failed, *reason, None),
            };
            reporter.step("standard_build", status, message, outcome)?;
            if let Some(failure) = session_failure.into_inner() {
                return Err(failure);
            }
            match result.map_err(anyhow::Error::msg)? {
                // The preview RustGrid built waits for the site's owner.
                crate::standard::Delivery::Submitted(_)
                | crate::standard::Delivery::Recovered(_) => {
                    reporter.set_phase(RunPhase::AwaitingReview);
                }
                // Nothing was published and nothing new waits for review:
                // the run ends succeeded from here, and its journal says so.
                crate::standard::Delivery::Unchanged(proof) => reporter.end_unchanged(&proof),
                crate::standard::Delivery::Historical(proof) => {
                    reporter.end_historical_receipt(&proof)
                }
            }
            return Ok(non_repository_summary(ticket, message.into()));
        }
        if let Some(operation) = direct_operation(&manifest)? {
            return execute_direct_operation(api, run, ticket, &reporter, operation);
        }
        reporter.set_ticket_status(TicketStatus::InProgress)?;
        reporter.set_phase(RunPhase::Preparing);
        reporter.step(
            "ticket_fetched",
            StepStatus::Completed,
            &format!("Fetched ticket {}", ticket.key),
            Some(json!({"ticket_id": ticket.id})),
        )?;
        reporter.step(
            "ticket_claimed",
            StepStatus::Completed,
            &format!("Claimed ticket {}", ticket.key),
            Some(json!({"worker_id": worker.id})),
        )?;
        reporter.step(
            "run_created",
            StepStatus::Completed,
            &format!("Created and claimed agent run {}", run.id),
            None,
        )?;
        reporter.step(
            "workspace_prepare",
            StepStatus::Running,
            "Acquiring repository credentials and preparing the isolated checkout",
            Some(json!({"repository": manifest.repository})),
        )?;
        let tokens = GitHubTokenManager::new(
            api,
            &run.id,
            &manifest.repository,
            &manifest.required_permissions,
        );
        let clone_token = tokens.token()?;
        let prepared = RunWorkspace::prepare(
            &context.workspace_root,
            &workspace_id,
            &manifest,
            &clone_token,
        )?;
        let workspace_resumed = prepared.resumed();
        let repo = prepared.repo.clone();
        let baseline = if workspace_resumed {
            BTreeSet::new()
        } else {
            repo.ensure_safe(false)?
        };
        let staged_attachments = attachments::stage(api, &manifest, &repo.root)?;
        let attachment_image_paths = staged_attachments
            .iter()
            .filter_map(|attachment| attachment.image_path.clone())
            .collect::<Vec<_>>();
        let workspace_bytes = prepared.enforce_size_limit(context.config.max_workspace_bytes)?;
        workspace.replace(Some(prepared));
        reporter.step(
            "workspace_prepare",
            StepStatus::Completed,
            if fresh_start {
                "Prepared a fresh isolated repository workspace with no recovery context"
            } else if recovery_source.is_some() {
                "Adopted retained repository workspace from the previous attempt"
            } else {
                "Prepared isolated repository workspace"
            },
            Some(json!({
                "bytes": workspace_bytes,
                "resumed": workspace_resumed,
                "fresh_start": fresh_start,
                "recovery_source_run_id": recovery_source
            })),
        )?;
        reporter.step(
            "sandbox_prepare",
            StepStatus::Running,
            "Creating and validating the isolated execution sandbox",
            Some(json!({"timeout_seconds": SANDBOX_PREPARE_TIMEOUT_SECONDS})),
        )?;
        // A run pinned to a Codex CLI this worker does not have is refused
        // before a sandbox exists or the agent starts (AGENT-108).
        if let Some(program) = executor.pinned_codex_program(&execution_policy)? {
            reporter.step(
                "codex_cli_pinned",
                StepStatus::Completed,
                &format!(
                    "Codex CLI {} for this run's model gateway route is {program}",
                    execution_policy.pinned_codex_version().unwrap_or_default()
                ),
                Some(json!({
                    "codex_version": execution_policy.pinned_codex_version(),
                    "program": program
                })),
            )?;
        }
        let handle = executor.prepare(
            execution_policy.agent.provider,
            &model_gateway_hosts(execution_policy.uses_model_gateway(), &context.api_url),
            &run.id,
            &repo.root,
            execution_policy.requires_npm_registry() || repo.root.join("package.json").is_file(),
            retained_executor_id.as_deref(),
            &running,
        )?;
        // Everything after preparation may fail (including local journaling
        // and remote step reporting), and the outcome handler must still be
        // able to retain the sandbox for recovery.
        adopt_executor_then(&executor_handle, &handle, |handle| {
            if let Some(id) = handle.id() {
                reporter.record_executor(context.config.executor.kind(), id, "created")?;
                reporter.step(
                    "sandbox_created",
                    StepStatus::Completed,
                    &format!("Created Docker Sandbox {id}"),
                    Some(json!({"executor": context.config.executor.kind(), "sandbox_id": id})),
                )?;
            }
            Ok(())
        })?;
        reporter.step(
            "sandbox_prepare",
            StepStatus::Completed,
            "Execution sandbox is ready",
            Some(json!({"executor": context.config.executor.kind()})),
        )?;
        let mission_profile =
            MissionProfile::classify_after_checkout(ticket, &manifest, &repo.root);
        let long_coding_grace = mission_profile.class.long_coding_grace(
            execution_policy.quality_gate_policy.is_some(),
            &execution_policy.quality_gates,
            &repo.root,
        );
        if long_coding_grace {
            time_budget.set_coding_stall_after(crate::mission::LONG_CODING_GRACE);
        }
        let budget = mission_profile.budget;
        let ownership = ExecutionOwnership::default();
        let validation_plan = ValidationPlan::build(
            mission_profile.class,
            &repo.root,
            &execution_policy.quality_gates,
        );
        reporter.step(
            "mission_classified",
            StepStatus::Completed,
            &format!(
                "Analyzed the checked-out repository and classified the mission as {} for advisory telemetry",
                mission_profile.class.as_str()
            ),
            Some(json!({
                "mission_class": mission_profile.class,
                "classification_reason": mission_profile.reason,
                "explicit": mission_profile.explicit,
                "execution_ownership": ownership,
                "validation_plan": validation_plan,
                "max_initial_prompt_tokens": budget.max_initial_prompt_tokens,
                "max_inference_turns": budget.max_inference_turns,
                "max_tool_calls": budget.max_tool_calls,
                "max_peak_context_tokens": budget.max_peak_context_tokens,
                "max_cumulative_uncached_input_tokens": budget.max_cumulative_uncached_input_tokens,
                "max_cumulative_cached_input_tokens": budget.max_cumulative_cached_input_tokens,
                "max_output_tokens": budget.max_output_tokens,
                "max_codex_duration_ms": budget.max_codex_duration_ms,
                "coding_stall_after_seconds": if long_coding_grace { crate::mission::LONG_CODING_GRACE.as_secs() } else { RuleConfig::default().stall_after.as_secs() },
                "tool_bundles": mission_profile.class.tool_bundles(),
                "enforcement": "active",
                "repository_checked_out": true
            })),
        )?;
        let generated_prompt = prompt::build_with_composition(
            ticket,
            &repo.root,
            &validation_plan,
            &ownership,
            &manifest.run.input_prompt,
            &staged_attachments,
            mission_profile.class,
            manifest.hierarchy.as_ref().or(ticket.hierarchy.as_ref()),
        )?;
        let prompt_composition = generated_prompt.composition;
        let mut generated_prompt = generated_prompt.text;
        if let Some(architecture) = manifest.architecture.as_ref() {
            generated_prompt.push_str(&architecture.prompt_section()?);
        }
        let estimated_prompt_tokens = generated_prompt.len().div_ceil(4) as u64;
        reporter.step(
            "context_composed",
            StepStatus::Completed,
            &format!(
                "Composed complete {} task context (approximately {} input tokens)",
                mission_profile.class.as_str(),
                estimated_prompt_tokens
            ),
            Some(json!({
                "mission_class": mission_profile.class,
                "estimated_input_tokens": estimated_prompt_tokens,
                "max_initial_prompt_tokens": budget.max_initial_prompt_tokens,
                "budget_warning": estimated_prompt_tokens > budget.max_initial_prompt_tokens,
                "history_comments_included": ticket.comments.len(),
                "repository_context": "applicable repository instructions",
                "ticket_tokens": prompt_composition.ticket_tokens,
                "repository_instruction_tokens": prompt_composition.repository_instruction_tokens,
                "worker_instruction_tokens": prompt_composition.worker_instruction_tokens,
                "loading_strategy": "correctness_first",
                "budget_enforcement": "advisory"
            })),
        )?;
        if !staged_attachments.is_empty() {
            reporter.step(
                "attachments_staged",
                StepStatus::Completed,
                &format!(
                    "Staged {} clean ticket attachment(s) for agent context",
                    staged_attachments.len()
                ),
                Some(json!({
                    "attachments": staged_attachments.len(),
                    "image_inputs": attachment_image_paths.len()
                })),
            )?;
        }
        execute(ExecutionContext {
            app: context,
            api,
            run,
            ticket,
            reporter: &reporter,
            repo,
            baseline,
            prompt: generated_prompt,
            attachment_image_paths,
            running: &running,
            manifest: &manifest,
            executor: &executor,
            executor_handle: &handle,
        })
    })();
    let result = result.and_then(|summary| {
        if let Some(workspace) = workspace.borrow().as_ref() {
            workspace.enforce_size_limit(context.config.max_workspace_bytes)?;
        }
        Ok(summary)
    });
    if result.is_err() && !supervisor.lease_lost() {
        crate::execution::report_unstarted_approved_gates(
            api,
            &ticket.id,
            &run.id,
            &reporter,
            &execution_policy,
            "The run stopped before any approved quality gate started",
        );
    }
    time_budget.finish();
    drop(sampler);
    // A run that ends on a failed gate saves its code while its lease is still
    // renewed: a hosted VM is destroyed with whatever is left on it.
    // Read again before every change others can see.
    let run_state = || failed_gate::RunState {
        lease_lost: supervisor.lease_lost(),
        stopping: shutdown::requested() || shutdown::drain_requested(),
        running: running.load(Ordering::SeqCst)
            && !supervisor.timed_out()
            && time_budget.wind_down_reason().is_none(),
        out_of_time: time_budget.now() >= time_budget.budget().ceiling,
    };
    let result = result.map_err(|error| {
        match failed_gate::report(&error, context.config.hosted_run_id.is_some()) {
            Some(report) if run_state().may_publish() => save_failed_gate_work(
                api,
                run,
                &manifest,
                ticket,
                &reporter,
                &time_budget,
                &running,
                &run_state,
                &report,
                error,
            ),
            _ => error,
        }
    });
    // A run the time budget wound down is checkpointed while its lease is
    // still renewed, unless the lease was lost, the worker is stopping or the
    // run already reached its hard ceiling.
    let checkpointed = match (&result, time_budget.wind_down_reason()) {
        (Err(_), Some(reason))
            if !manifest.is_standard()
                && !supervisor.lease_lost()
                && !shutdown::requested()
                && time_budget.now() < time_budget.budget().ceiling =>
        {
            Some((
                reason,
                checkpoint_wound_down_run(
                    api,
                    run,
                    &manifest,
                    ticket,
                    &reporter,
                    &time_budget,
                    reason,
                ),
            ))
        }
        _ => None,
    };
    reporter.publish_time_budget_decisions();
    // A run still progressing at its ceiling continues from its checkpoint
    // in a new run, queued once this one ended.
    let continuation = checkpointed.as_ref().and_then(|(reason, (_, checkpoint))| {
        decide_continuation(
            context,
            &manifest,
            &reporter,
            &time_budget,
            ContinuationSignals {
                reason: *reason,
                checkpoint: checkpoint.as_ref(),
                lease_lost: supervisor.lease_lost(),
                policy_stop: result.as_ref().err().is_some_and(|error| {
                    matches!(
                        classify(error),
                        RunErrorKind::PolicyViolation
                            | RunErrorKind::HumanBlocked
                            | RunErrorKind::Authentication
                    )
                }),
                continuable,
            },
        )
    });
    let supervisor_healthy = supervisor.is_healthy();
    let lease_lost = supervisor.lease_lost();
    let timed_out = supervisor.timed_out();
    drop(supervisor);
    let outcome = match checkpointed.map(|(_, (message, _))| message) {
        Some(message) if !lease_lost => RunOutcome::TimedOut(crate::error::ExecutionFailure::new(
            crate::error::ExecutionFailureKind::TimedOut {
                seconds: Some(time_budget.now().as_secs()),
            },
            message,
        )),
        _ => RunOutcome::resolve(
            result.map_err(|error| {
                if context.config.hosted_run_id.is_some() {
                    crate::error::ExecutionFailure::from_anyhow_on_hosted_vm(error)
                } else {
                    crate::error::ExecutionFailure::from_anyhow_with_config(
                        error,
                        &context.config_path,
                    )
                }
            }),
            lease_lost,
            timed_out,
            running.load(Ordering::SeqCst),
            shutdown::requested() || shutdown::drain_requested(),
            // Where the supervisor stopped it: the deadline as extended.
            time_budget.deadline().current().as_secs(),
        ),
    };
    if !manifest.is_standard() && execution_policy.uses_agents_api() {
        // One session per run: it ends with the run, however the run ended.
        crate::agents_api::delete_run_session(api, &run.id);
    }
    if let Some(handle) = executor_handle.borrow().as_ref() {
        let cwd = workspace.borrow().as_ref().map_or_else(
            || context.workspace_root.clone(),
            |item| item.repo.root.clone(),
        );
        if outcome.should_retain_sandbox() {
            retain_sandbox_for_recovery(
                &executor,
                handle,
                &cwd,
                &reporter,
                context.config.executor.kind(),
            );
        }
    }
    let retain_sandbox = outcome.should_retain_sandbox();
    let finalized = finalize(outcome, &reporter, supervisor_healthy);
    if let Some((index, checkpoint)) = continuation.as_ref() {
        queue_continuation(
            api, context, worker, run, ticket, &manifest, &reporter, *index, checkpoint,
        );
    }
    if retain_sandbox {
        return finalized;
    }

    let summary = match finalized {
        Ok(summary) => summary,
        Err(error) => {
            if let Some(handle) = executor_handle.borrow().as_ref() {
                let cwd = workspace.borrow().as_ref().map_or_else(
                    || context.workspace_root.clone(),
                    |item| item.repo.root.clone(),
                );
                // The run's own error stays the one returned; what became of
                // the sandbox is logged beside it.
                retain_sandbox_for_recovery(
                    &executor,
                    handle,
                    &cwd,
                    &reporter,
                    context.config.executor.kind(),
                );
            }
            return Err(error);
        }
    };
    if let Some(handle) = executor_handle.borrow().as_ref() {
        let cwd = workspace.borrow().as_ref().map_or_else(
            || context.workspace_root.clone(),
            |item| item.repo.root.clone(),
        );
        if let Err(error) = executor.destroy(handle, &cwd) {
            let cleanup_error = error.context("run completed but sandbox cleanup failed");
            retain_sandbox_for_recovery(
                &executor,
                handle,
                &cwd,
                &reporter,
                context.config.executor.kind(),
            );
            return Err(cleanup_error);
        }
        if let Some(id) = handle.id() {
            let _ = reporter.record_executor(context.config.executor.kind(), id, "destroyed");
        }
    }
    if let Some(workspace) = workspace.borrow_mut().take() {
        workspace.cleanup()?;
    }
    Ok(summary)
}

/// Stops the run's sandbox so a later run can recover it, journals what the
/// executor answered and logs anything that went wrong. It never fails: the
/// caller already holds the error the run ends with.
fn retain_sandbox_for_recovery(
    executor: &Executor,
    handle: &ExecutionHandle,
    cwd: &std::path::Path,
    reporter: &Reporter<'_>,
    kind: &str,
) -> Retention {
    let retention = retain_sandbox(
        handle.id(),
        || executor.retain(handle, cwd),
        |id, state| reporter.record_executor(kind, id, state),
    );
    for warning in &retention.warnings {
        eprintln!("[warning] {warning}");
    }
    retention
}

/// What became of a sandbox the run tried to keep.
#[derive(Debug, Eq, PartialEq)]
struct Retention {
    /// The executor confirmed that the sandbox is stopped and kept.
    confirmed: bool,
    /// The journal took the record of that answer and confirmed it. False
    /// both when the record was not written and when it was written but the
    /// host did not confirm that it is durable.
    journaled: bool,
    warnings: Vec<String>,
}

/// Asks the executor to stop and keep the sandbox, then journals its answer:
/// `retained` only once the executor confirmed it, `retain_failed` otherwise.
/// A sandbox the executor could not stop is never called kept, and a refused
/// stop is told apart from a refused journal write.
fn retain_sandbox(
    id: Option<&str>,
    retain: impl FnOnce() -> Result<()>,
    record: impl FnOnce(&str, &str) -> Result<()>,
) -> Retention {
    let name = id.map_or_else(
        || "the run's sandbox".to_owned(),
        |id| format!("sandbox {id}"),
    );
    let mut warnings = Vec::new();
    let confirmed = match retain() {
        Ok(()) => true,
        Err(error) => {
            warnings.push(format!(
                "could not stop {name}: {error:#}. It is not confirmed stopped or kept; check it on the worker"
            ));
            false
        }
    };
    let journaled = match id {
        None => true,
        Some(id) => {
            let state = if confirmed {
                "retained"
            } else {
                "retain_failed"
            };
            match record(id, state) {
                Ok(()) => true,
                Err(error) => {
                    // What the journal holds follows from every attempt of
                    // the write and the writes before it, not from the step
                    // the last attempt stopped at.
                    let checkpoint = error
                        .downcast_ref::<JournalError>()
                        .map(JournalError::checkpoint);
                    let subject = if confirmed {
                        format!("sandbox {id} is stopped and kept")
                    } else {
                        format!("sandbox {id} was not stopped")
                    };
                    warnings.push(match checkpoint {
                        Some(CheckpointState::ReplacedUnconfirmed) => format!(
                            "{subject}. The recovery journal holds the `{state}` record, but the host did not confirm it is durable: {error:#}. After a crash or power loss the journal may hold this record or the state before it"
                        ),
                        Some(CheckpointState::PreviousUnconfirmed) => format!(
                            "{subject}, and the recovery journal could not record that: {error:#}. The journal holds an earlier write that the host did not confirm is durable"
                        ),
                        Some(CheckpointState::PreviousKept) | None => format!(
                            "{subject}, and the recovery journal could not record that: {error:#}. The journal holds the state before it"
                        ),
                    });
                    false
                }
            }
        }
    };
    Retention {
        confirmed,
        journaled,
        warnings,
    }
}

/// Saves the work of a run that ends on a failed gate (`report` says which)
/// and returns `error` naming where it is, or why it could not be saved.
/// `run_state` is read again before each change others can see. That is best
/// effort: a request already sent cannot be taken back.
#[allow(clippy::too_many_arguments)]
fn save_failed_gate_work(
    api: &RustGridClient,
    run: &AgentRun,
    manifest: &ExecutionManifest,
    ticket: &Ticket,
    reporter: &Reporter<'_>,
    budget: &RunBudget,
    running: &AtomicBool,
    run_state: &dyn Fn() -> failed_gate::RunState,
    report: &str,
    error: anyhow::Error,
) -> anyhow::Error {
    const STEP: &str = "failed_gate_checkpoint";
    let may_publish = || run_state().may_publish();
    let saved = budget
        .work()
        .context("the run stopped before its branch was prepared")
        .and_then(|work| {
            let (done, _, gate_status) = budget.checkpoint_summary();
            let repo = Repo {
                root: work.root.clone(),
            };
            let repo_config = manifest.repo_config()?;
            let tokens = GitHubTokenManager::new(
                api,
                &run.id,
                &manifest.repository,
                &manifest.required_permissions,
            );
            // Where the code was pushed, which an exhausted retry's error drops.
            let pushed = RefCell::new(None::<failed_gate::PushedTo>);
            let result = retry_github(reporter, running, STEP, || {
                failed_gate::ensure_live(&may_publish, "requesting repository access")?;
                let token = tokens.token()?;
                failed_gate::save(&failed_gate::SaveRequest {
                    repo: &repo,
                    github: &GitHubClient::new(&token, &manifest.web_base_url)?,
                    repo_config: &repo_config,
                    github_token: &token,
                    web_base_url: &manifest.web_base_url,
                    ticket_key: &ticket.key,
                    ticket_title: &ticket.title,
                    work: &work,
                    report,
                    gate_status: &gate_status,
                    done: &done,
                    may_publish: &may_publish,
                })
                .inspect_err(|error| {
                    if let Some(place) = error.downcast_ref::<failed_gate::PushedTo>() {
                        pushed.replace(Some(place.clone()));
                    }
                })
            });
            result.map_err(|error| match pushed.take() {
                Some(place) if !error.is::<failed_gate::PushedTo>() => error.context(place),
                _ => error,
            })
        });
    let (status, message, metadata) = match &saved {
        Ok(saved) => {
            let mut metadata = json!({
                "branch": saved.branch,
                "commit": saved.commit,
                "skipped_paths": saved.skipped_paths,
            });
            match &saved.kept {
                failed_gate::Kept::PullRequest {
                    number,
                    url,
                    confirmed,
                } => {
                    metadata["pull_request_url"] = json!(url);
                    metadata["draft_confirmed"] = json!(confirmed);
                    // An unconfirmed one may show other code than was saved.
                    if *confirmed
                        && may_publish()
                        && let Err(error) = api.attach_pr(&ticket.id, &run.id, url, *number)
                    {
                        eprintln!(
                            "[warning] could not attach the pull request to RustGrid: {error:#}"
                        );
                    }
                }
                failed_gate::Kept::RecoveryBranch {
                    pull_request_url, ..
                } => {
                    metadata["recovery_branch"] = json!(true);
                    metadata["unchanged_pull_request_url"] = json!(pull_request_url);
                }
                failed_gate::Kept::AlreadyPublished { pull_request_url } => {
                    metadata["unchanged_pull_request_url"] = json!(pull_request_url);
                }
            }
            (StepStatus::Completed, saved.describe(), metadata)
        }
        Err(cause) if cause.downcast_ref::<NothingToCheckpoint>().is_some() => (
            StepStatus::Completed,
            format!("No code to save: {cause:#}"),
            json!({}),
        ),
        Err(cause) => (
            StepStatus::Failed,
            format!(
                "Could not save the code to a pull request: {}",
                failed_gate::save_failure(cause)
            ),
            // Where the code is, when only its pull request is missing.
            match cause.downcast_ref::<failed_gate::PushedTo>() {
                Some(pushed) => json!({"branch": pushed.branch, "commit": pushed.commit}),
                None => json!({}),
            },
        ),
    };
    if run_state().lease_lost {
        // The run is no longer this worker's to report on.
        eprintln!("[warning] {message}");
    } else if let Err(error) = reporter.step(STEP, status, &message, Some(metadata)) {
        eprintln!("[warning] could not report the saved code: {error:#}");
    }
    failed_gate::with_saved_work(error, &saved)
}

/// Removes the failed-gate notice an earlier run left in the branch's open
/// pull request, once this run passed. A failure only logs a warning.
fn clear_failed_gate_notice(github: &GitHubClient, repo: &crate::config::RepoConfig, branch: &str) {
    let cleared = (|| {
        let Some(open) = github.find_open_pull_request(repo, branch)? else {
            return Ok(());
        };
        match failed_gate::without_notice(open.body.as_deref().unwrap_or_default()) {
            Some(body) => github
                .update_pull_request_body(repo, open.number, &body)
                .map(|_| ()),
            None => Ok(()),
        }
    })();
    if let Err(error) = cleared {
        eprintln!("[warning] could not clear the failed-gate notice of branch {branch}: {error:#}");
    }
}

/// Checkpoints a run its time budget wound down and returns the message the
/// run ends with: `timed out with checkpoint: <branch> <PR url>`, or why the
/// checkpoint failed, with the checkpoint when it was saved.
fn checkpoint_wound_down_run(
    api: &RustGridClient,
    run: &AgentRun,
    manifest: &ExecutionManifest,
    ticket: &Ticket,
    reporter: &Reporter<'_>,
    budget: &RunBudget,
    reason: WindDownReason,
) -> (String, Option<CheckpointOutcome>) {
    let checkpointed = (|| {
        let tokens = GitHubTokenManager::new(
            api,
            &run.id,
            &manifest.repository,
            &manifest.required_permissions,
        );
        let token = tokens.token()?;
        let github = GitHubClient::new(&token, &manifest.web_base_url)?;
        let repo_config = manifest.repo_config()?;
        run_budget::checkpoint_run(
            budget,
            reason,
            &CheckpointTarget {
                github: &github,
                repo_config: &repo_config,
                github_token: &token,
                web_base_url: &manifest.web_base_url,
                ticket_key: &ticket.key,
                ticket_title: &ticket.title,
            },
        )
    })();
    let (status, message, metadata) = match &checkpointed {
        Ok(CheckpointOutcome {
            branch, checkpoint, ..
        }) => (
            StepStatus::Completed,
            format!(
                "Checkpointed the work in progress on {branch} in draft pull request #{}",
                checkpoint.pull_request_number
            ),
            json!({
                "reason": reason,
                "branch": branch,
                "commit": checkpoint.commit,
                "wip_committed": checkpoint.wip_committed,
                "skipped_paths": checkpoint.skipped_paths,
                "pull_request_url": checkpoint.pull_request_url,
            }),
        ),
        Err(error) => (
            StepStatus::Failed,
            format!("Could not checkpoint the work in progress: {error:#}"),
            json!({"reason": reason}),
        ),
    };
    if let Err(error) = reporter.step("time_budget_checkpoint", status, &message, Some(metadata)) {
        eprintln!("[warning] could not report the checkpoint: {error:#}");
    }
    match checkpointed {
        Ok(outcome) => (
            outcome.checkpoint.failure_message(&outcome.branch),
            Some(outcome),
        ),
        Err(error) => (
            format!(
                "timed out ({}); the checkpoint failed: {error:#}",
                reason.as_str()
            ),
            None,
        ),
    }
}

/// What decides whether a wound-down run continues, besides its budget.
struct ContinuationSignals<'a> {
    reason: WindDownReason,
    checkpoint: Option<&'a CheckpointOutcome>,
    lease_lost: bool,
    policy_stop: bool,
    /// A watcher runs this worker and picks a continuation up.
    continuable: bool,
}

/// Decides whether a wound-down run continues and logs the decision with
/// its inputs in the run's activity. Returns the continuation's index and
/// the checkpoint it starts from.
fn decide_continuation(
    context: &AppContext,
    manifest: &ExecutionManifest,
    reporter: &Reporter<'_>,
    budget: &RunBudget,
    signals: ContinuationSignals<'_>,
) -> Option<(u32, CheckpointOutcome)> {
    let inputs = ContinuationInputs {
        reason: signals.reason,
        progressing: budget.wound_down_progressing(),
        checkpointed: signals.checkpoint.is_some(),
        lease_lost: signals.lease_lost,
        stopping: shutdown::requested() || shutdown::drain_requested(),
        policy_stop: signals.policy_stop,
        single_run: !signals.continuable || context.config.hosted_run_id.is_some(),
        lineage_index: Lineage::of(&manifest.run.metadata).index,
        max_continuations: continuation::max_continuations(context.config.max_continuations),
    };
    let decision = continuation::decide(&inputs);
    let message = match &decision {
        ContinuationDecision::Continue { index } => format!(
            "Continuing the work in a new run from the checkpoint (continuation {index} of at most {})",
            inputs.max_continuations
        ),
        ContinuationDecision::Skip { why } => {
            format!("Not continuing the run from its checkpoint: {why}")
        }
    };
    if let Err(error) = reporter.step(
        "time_budget_continuation",
        StepStatus::Completed,
        &message,
        Some(json!({"decision": decision, "inputs": inputs})),
    ) {
        eprintln!("[warning] could not report the continuation decision: {error:#}");
    }
    match (decision, signals.checkpoint) {
        (ContinuationDecision::Continue { index }, Some(checkpoint)) => {
            Some((index, checkpoint.clone()))
        }
        _ => None,
    }
}

/// Queues the continuation of a run that just ended, and amends the ended
/// run's message to name it. A refused or failed create is logged and leaves
/// the run ended with its checkpoint message.
#[allow(clippy::too_many_arguments)]
fn queue_continuation(
    api: &RustGridClient,
    context: &AppContext,
    worker: &Worker,
    run: &AgentRun,
    ticket: &Ticket,
    manifest: &ExecutionManifest,
    reporter: &Reporter<'_>,
    index: u32,
    checkpoint: &CheckpointOutcome,
) {
    let plan = ContinuationPlan {
        ticket_id: &ticket.id,
        source_run_id: &run.id,
        source_metadata: &manifest.run.metadata,
        index,
        max_continuations: continuation::max_continuations(context.config.max_continuations),
        checkpoint,
        // Only this worker may be named by its credential, and only a worker
        // that advertises starting points takes a run with one.
        worker_id: api
            .advertises(starting_point::CAPABILITY)
            .then_some(worker.id.as_str()),
        lease_seconds: context.config.lease_seconds,
    };
    let comment = match continuation::create(api, &plan) {
        Ok(continuation_id) => {
            let message = continuation::continued_message(&continuation_id, checkpoint);
            console_event("continued", &message, "36");
            if let Err(error) = reporter.amend_error_message(&message) {
                eprintln!(
                    "[warning] could not name the continuation in run {}: {error:#}",
                    run.id
                );
            }
            format!(
                "▶️ **RustGrid Agent continues the work**\n\nRun {} reached its time budget while still making progress. Its checkpoint is on `{}` in draft pull request {}; run {continuation_id} continues from there (continuation {index} of at most {}).",
                run.id,
                checkpoint.branch,
                checkpoint.checkpoint.pull_request_url,
                plan.max_continuations
            )
        }
        Err(error) => {
            eprintln!(
                "[warning] could not queue a continuation of run {}; it ends with its checkpoint: {error:#}",
                run.id
            );
            format!(
                "⚠️ **RustGrid Agent could not continue the work**\n\nRun {} reached its time budget while still making progress, but queuing a continuation from `{}` failed: {error:#}\n\nThe checkpoint is in draft pull request {}; start a run from that branch to go on.",
                run.id, checkpoint.branch, checkpoint.checkpoint.pull_request_url
            )
        }
    };
    if let Err(error) = api.create_comment(
        &ticket.id,
        &comment,
        &format!("agent-comment-{}-continuation", run.id),
    ) {
        eprintln!("[warning] could not comment on the continuation: {error:#}");
    }
}

fn execute_direct_operation(
    api: &RustGridClient,
    run: &AgentRun,
    ticket: &Ticket,
    reporter: &Reporter<'_>,
    operation: DirectOperation,
) -> Result<RunSummary> {
    reporter.step(
        "direct_operation",
        StepStatus::Running,
        "Executing validated RustGrid operation without a coding agent or repository checkout",
        Some(json!({
            "mission_class": "metadata",
            "model_calls": 0,
            "repository_checkout": false,
            "shell_access": false
        })),
    )?;
    let key = format!("direct-operation-{}", run.id);
    let summary = match operation {
        DirectOperation::SetStatus { status } => {
            if status.trim().is_empty() || status.len() > 40 {
                bail!("direct operation status is invalid");
            }
            api.mutate_ticket_status(&ticket.id, ticket.row_version, &status, &key)?;
            format!("Set ticket status to {status}")
        }
        DirectOperation::AddComment { body } => {
            if body.trim().is_empty() {
                bail!("direct operation comment is empty");
            }
            api.create_comment(&ticket.id, &body, &key)?;
            "Added ticket comment".into()
        }
    };
    reporter.step(
        "direct_operation",
        StepStatus::Completed,
        &summary,
        Some(json!({"model_calls": 0, "tool_calls": 0})),
    )?;
    Ok(non_repository_summary(ticket, summary))
}

fn non_repository_summary(ticket: &Ticket, summary: String) -> RunSummary {
    RunSummary {
        ticket_key: ticket.key.clone(),
        branch: String::new(),
        stale_branch: None,
        commit: String::new(),
        pull_request_url: String::new(),
        direct_operation_summary: Some(summary),
        validation_note: None,
        starting_point: None,
    }
}

fn report_preparation_failure(
    api: &RustGridClient,
    run: &AgentRun,
    ticket: &Ticket,
    row_version: Arc<AtomicI64>,
    journal_path: &std::path::Path,
    workspace_root: &std::path::Path,
    error: &anyhow::Error,
) -> Result<()> {
    if classify(error) == RunErrorKind::LeaseLost {
        return Err(anyhow::anyhow!("{error:#}").context("skipped stale terminal updates"));
    }
    // The journal itself may be what failed. The terminal update is still
    // attempted then, through a journal that writes nothing, so the files on
    // disk stay as they are. Nothing of it is kept locally: it reaches
    // RustGrid only while the run holds its lease and RustGrid answers, and
    // otherwise the run ends when its lease expires, as it did before.
    let journal_failure = error
        .downcast_ref::<JournalError>()
        .filter(|failure| failure.io_failure().is_some())
        .map(crate::error::ExecutionFailure::from_journal);
    let journal = match &journal_failure {
        Some(_) => RunJournal::report_only(&run.id, &ticket.id),
        None => RunJournal::create(journal_path, &run.id, &ticket.id).unwrap_or_else(|failure| {
            eprintln!(
                "[warning] could not open the recovery journal to report the failure: {failure}"
            );
            RunJournal::report_only(&run.id, &ticket.id)
        }),
    };
    let reporter = Reporter::new(
        api,
        &run.id,
        row_version,
        &ticket.id,
        ticket.row_version,
        journal,
        workspace_root,
    )
    .with_initial_ticket_status(ticket.status.clone());
    if let Some(failure) = journal_failure {
        let retryable = failure.retryable();
        let failure = anyhow::Error::new(failure);
        return if retryable {
            reporter.fail_retryable(&failure)
        } else {
            reporter.fail(&failure)
        };
    }
    match classify(error) {
        RunErrorKind::Transient | RunErrorKind::Invariant => reporter.fail_retryable(error),
        _ => reporter.fail(error),
    }
}

/// The client for one run's own calls, which share one [`RateLimitBudget`].
/// Until the supervisor renews the lease, waits end well within it.
fn run_rate_limited_api(
    api: &RustGridClient,
    lease: Duration,
    running: Arc<AtomicBool>,
) -> (RustGridClient, RateLimitBudget) {
    let rate_limits = RateLimitBudget::for_run(lease);
    rate_limits.stop_when(rate_limit_wait_stop(running, None, shutdown_signals));
    (api.with_rate_limit_budget(rate_limits.clone()), rate_limits)
}

/// Once the supervisor renews the lease, waits are bounded by the run's
/// deadline instead.
fn bind_rate_limits_to_deadline(
    rate_limits: &RateLimitBudget,
    running: Arc<AtomicBool>,
    deadline: RunDeadline,
) {
    rate_limits.set_until(None);
    rate_limits.stop_when(rate_limit_wait_stop(
        running,
        Some((Instant::now(), deadline)),
        shutdown_signals,
    ));
}

/// How long the `index`th run started in one pass waits before its first
/// RustGrid call, so a group start does not hit RustGrid in one burst. The
/// lease runs from assignment, so the stagger stays within a sixth of it:
/// with the third the manifest may spend riding out a `429`, a run still
/// reaches lease renewal with half its lease left.
fn run_start_stagger(index: usize, lease: Duration) -> Duration {
    if index == 0 {
        return Duration::ZERO;
    }
    let jitter_ms = (uuid::Uuid::new_v4().as_u128() % 1_000) as u64;
    Duration::from_millis(RUN_START_STAGGER_MS.saturating_mul(index as u64) + jitter_ms)
        .min(lease / 6)
}

const RUN_START_STAGGER_MS: u64 = 2_000;

/// Waits out a claimed run's start stagger. A drain starts it immediately so
/// it can finish with the other in-flight runs. Shutdown still stops the wait.
fn wait_for_run_start(delay: Duration, signals: impl Fn() -> (bool, bool)) -> bool {
    let started = Instant::now();
    loop {
        let (shutdown_requested, drain_requested) = signals();
        if shutdown_requested {
            return false;
        }
        if drain_requested {
            return true;
        }
        let left = delay.saturating_sub(started.elapsed());
        if left.is_zero() {
            return true;
        }
        thread::sleep(left.min(Duration::from_millis(100)));
    }
}

/// The worker's shutdown and drain requests, in that order.
fn shutdown_signals() -> (bool, bool) {
    (shutdown::requested(), shutdown::drain_requested())
}

/// When a run's wait on a RustGrid `429` gives up early: the run stopped
/// (cancelled, lease lost or timed out), the worker is shutting down, or the
/// run passed its deadline, measured from `started`. A drain does not count:
/// it lets in-flight runs finish.
fn rate_limit_wait_stop(
    running: Arc<AtomicBool>,
    deadline: Option<(Instant, RunDeadline)>,
    signals: fn() -> (bool, bool),
) -> impl Fn() -> bool + Send + Sync + 'static {
    move || {
        let (shutdown_requested, _drain_requested) = signals();
        !running.load(Ordering::SeqCst)
            || shutdown_requested
            || deadline
                .as_ref()
                .is_some_and(|(started, deadline)| started.elapsed() >= deadline.current())
    }
}

struct ExecutionContext<'a> {
    app: &'a AppContext,
    api: &'a RustGridClient,
    run: &'a AgentRun,
    ticket: &'a Ticket,
    reporter: &'a Reporter<'a>,
    repo: Repo,
    baseline: BTreeSet<String>,
    prompt: String,
    attachment_image_paths: Vec<std::path::PathBuf>,
    running: &'a AtomicBool,
    manifest: &'a ExecutionManifest,
    executor: &'a Executor,
    executor_handle: &'a ExecutionHandle,
}

struct PublicationContext<'a> {
    app: &'a AppContext,
    api: &'a RustGridClient,
    run: &'a AgentRun,
    ticket: &'a Ticket,
    reporter: &'a Reporter<'a>,
    repo: &'a Repo,
    baseline: &'a BTreeSet<String>,
    base_branch: &'a str,
    running: &'a AtomicBool,
    manifest: &'a ExecutionManifest,
    executor: &'a Executor,
    executor_handle: &'a ExecutionHandle,
}

fn publication_agent<'a>(context: &'a PublicationContext<'a>) -> AgentContext<'a> {
    let mission_profile = MissionProfile::classify_after_checkout(
        context.ticket,
        context.manifest,
        &context.repo.root,
    );
    AgentContext {
        app: context.app,
        api: context.api,
        reporter: context.reporter,
        repo: context.repo,
        running: context.running,
        manifest: context.manifest,
        executor: context.executor,
        executor_handle: context.executor_handle,
        mission_class: mission_profile.class,
        budget: mission_profile.budget,
        baseline: context.baseline,
        ticket: context.ticket,
    }
}

fn validate_reconciled_commit(
    context: &PublicationContext<'_>,
    step_id: &str,
    branch: &str,
    commit: &mut String,
    reconciled: ReconciledCommit,
    message: &str,
) -> Result<()> {
    if !reconciled.requires_validation() {
        return Ok(());
    }
    *commit = reconciled.commit;
    context.reporter.record_commit(commit)?;
    context.reporter.step(
        step_id,
        StepStatus::Completed,
        message,
        Some(json!({
            "commit": commit,
            "strategy": match reconciled.kind {
                ReconciliationKind::RemoteAdvanced => "remote_advanced",
                ReconciliationKind::Rebased => "rebase",
                ReconciliationKind::Unchanged => "unchanged",
            }
        })),
    )?;
    let validation = run_gates_with_repairs(
        &publication_agent(context),
        QualityGateContext {
            app: context.app,
            api: context.api,
            run: context.run,
            ticket: context.ticket,
            reporter: context.reporter,
            repo: context.repo,
            running: context.running,
            manifest: context.manifest,
            executor: context.executor,
            executor_handle: context.executor_handle,
        },
        "post-reconciliation quality gates",
    )?;
    let repair_paths = context.repo.new_agent_paths(context.baseline)?;
    if !repair_paths.is_empty() {
        *commit = context.repo.commit_paths(
            &repair_paths,
            &format!(
                "{}: {} (post-reconciliation repair)",
                context.ticket.key, context.ticket.title
            ),
        )?;
        context.reporter.record_commit(commit)?;
        context.reporter.step(
            &format!("{step_id}_repair"),
            StepStatus::Completed,
            &format!(
                "Committed post-reconciliation repair {} on {branch}",
                short_sha(commit)
            ),
            Some(json!({"commit": commit, "paths": repair_paths})),
        )?;
    }
    if let Some(tree) = validation.local_tested_tree.as_deref() {
        require_local_tested_commit(context.repo, commit, tree)?;
    }
    Ok(())
}

/// Pushes `commit` to `branch`. `continued_head` is set for a run that
/// continues an existing branch: it is the last head of that branch the local
/// branch contains, the push is leased against the remote head the commit
/// contains, and it moves to `commit` once pushed.
fn publish_commit(
    context: PublicationContext<'_>,
    tokens: &GitHubTokenManager<'_>,
    branch: &str,
    commit: &mut String,
    cycle: u32,
    continued_head: &mut Option<String>,
) -> Result<bool> {
    starting_point::ensure_not_default_branch(branch, context.base_branch)?;
    if continued_head.is_some() {
        // The branch came from RustGrid: check it against the repository's
        // actual default branch too, not only the one the manifest names.
        let remote_default = retry_github(context.reporter, context.running, "push", || {
            context
                .repo
                .remote_default_branch(&tokens.token()?, &context.manifest.web_base_url)
        })?;
        starting_point::ensure_not_default_branch(branch, &remote_default)?;
    }
    let step_id = if cycle == 0 {
        "push".to_owned()
    } else {
        format!("push_ci_repair_{cycle}")
    };
    if context.reporter.phase() != RunPhase::Publishing {
        context.reporter.set_phase(RunPhase::Publishing);
    }
    context.reporter.step(
        &step_id,
        StepStatus::Running,
        &format!("Pushing branch {branch}"),
        Some(json!({"cycle": cycle})),
    )?;
    let mut pushed = false;
    for publish_attempt in 1..=3u32 {
        let reconciled = retry_github(context.reporter, context.running, &step_id, || {
            context.repo.reconcile_remote_branch_from(
                branch,
                commit,
                continued_head.as_deref(),
                &tokens.token()?,
                &context.manifest.web_base_url,
            )
        })?;
        let reconciliation = match reconciled.kind {
            ReconciliationKind::RemoteAdvanced => "accepted remote commits after the agent commit",
            ReconciliationKind::Rebased => "rebased the agent commit onto concurrent remote work",
            ReconciliationKind::Unchanged => "remote branch was unchanged",
        };
        validate_reconciled_commit(
            &context,
            &format!("{step_id}_reconciliation"),
            branch,
            commit,
            reconciled,
            &format!("Reconciled branch {branch}: {reconciliation}"),
        )?;

        let base_lease = retry_github(context.reporter, context.running, &step_id, || {
            context.repo.remote_branch_head(
                branch,
                &tokens.token()?,
                &context.manifest.web_base_url,
            )
        })?;
        if continued_head.is_some() {
            match base_lease.as_deref() {
                None => {
                    return Err(RunFailure::HumanIntervention {
                        action: format!(
                            "branch {branch} was deleted from the repository while the run continued it. Restore the branch, or start the run again without it."
                        ),
                    }
                    .into());
                }
                Some(lease) if !context.repo.contains_commit(lease, commit)? => {
                    if publish_attempt == 3 {
                        return Err(RemoteBranchMoved::new(branch).into());
                    }
                    context.reporter.step(
                        &format!("{step_id}_race_retry"),
                        StepStatus::Running,
                        &format!(
                            "Remote branch changed during publication; reconciling attempt {} of 3",
                            publish_attempt + 1
                        ),
                        Some(json!({"attempt": publish_attempt + 1})),
                    )?;
                    continue;
                }
                Some(_) => {}
            }
        }
        let base_rebase = retry_github(context.reporter, context.running, &step_id, || {
            context.repo.rebase_onto_remote_base(
                branch,
                context.base_branch,
                commit,
                &tokens.token()?,
                &context.manifest.web_base_url,
            )
        })?;
        let original_commit = commit.clone();
        let (base_reconciled, resolved_conflicts) = match base_rebase {
            BaseRebase::Reconciled(reconciled) => (reconciled, None),
            BaseRebase::Conflicted(conflict) => {
                let (reconciled, files) =
                    resolve_base_conflict(&publication_agent(&context), conflict, &step_id)?;
                (reconciled, Some(files))
            }
        };
        let base_changed = base_reconciled.requires_validation();
        let validated = validate_reconciled_commit(
            &context,
            &format!("{step_id}_base_reconciliation"),
            branch,
            commit,
            base_reconciled,
            &format!(
                "Rebased all agent commits onto latest remote base {}",
                context.base_branch
            ),
        );
        match (validated, resolved_conflicts) {
            (Ok(()), _) => {}
            // Gates that reject the resolution leave the conflict unresolved; the
            // resolved commits stay in the retained workspace.
            (Err(error), Some(conflicted_files)) if classify(&error) != RunErrorKind::LeaseLost => {
                return Err(merge_conflict_failure(
                    context.reporter,
                    &step_id,
                    context.base_branch,
                    conflicted_files,
                    &original_commit,
                    &[format!(
                        "quality gates failed after resolving the conflicts: {error:#}"
                    )],
                ));
            }
            (Err(error), _) => return Err(error),
        }

        // A continued branch is always pushed with a lease on the remote head
        // its commits contain, so commits pushed to it meanwhile are never lost.
        let expected_remote = if base_changed || continued_head.is_some() {
            base_lease.as_deref()
        } else {
            None
        };
        // Every attempt re-reads the remote head first, so a push that landed despite
        // a failed response is not repeated.
        let mut push_attempts = 0u32;
        let pushed_now = retry_github(context.reporter, context.running, &step_id, || {
            push_attempts += 1;
            context.repo.push_with_lease(
                branch,
                commit,
                expected_remote,
                &tokens.token()?,
                &context.manifest.web_base_url,
            )
        });
        match pushed_now {
            Ok(did_push) => {
                pushed |= did_push || push_attempts > 1;
                if continued_head.is_some() {
                    *continued_head = Some(commit.clone());
                }
                break;
            }
            Err(error)
                if !base_changed
                    && publish_attempt < 3
                    && error.downcast_ref::<RemoteBranchMoved>().is_some() =>
            {
                context.reporter.step(
                    &format!("{step_id}_race_retry"),
                    StepStatus::Running,
                    &format!(
                        "Remote branch changed during publication; reconciling attempt {} of 3",
                        publish_attempt + 1
                    ),
                    Some(json!({"attempt": publish_attempt + 1})),
                )?;
                eprintln!("[warning] git push race on attempt {publish_attempt}: {error:#}");
            }
            Err(error) => return Err(error),
        }
    }
    context.reporter.step(
        &step_id,
        StepStatus::Completed,
        &format!("Pushed branch {branch}"),
        Some(json!({"pushed": pushed, "commit": commit})),
    )?;
    Ok(pushed)
}

/// The open pull request for `head`, or a new one. The flag is `true` when it
/// already existed, so no new pull request was opened.
fn open_or_create_pull_request(
    github: &GitHubClient,
    repo: &crate::config::RepoConfig,
    title: &str,
    body: &str,
    head: &str,
    base: &str,
) -> Result<(crate::github::PullRequest, bool)> {
    match github.find_open_pull_request(repo, head)? {
        Some(existing) => Ok((existing, true)),
        None => Ok((
            github.create_pull_request(repo, title, body, head, base)?,
            false,
        )),
    }
}

/// Adds or refreshes the starting-point section of an existing pull request's
/// body. A failure only logs a warning: the pull request is already updated.
fn refresh_starting_point_section(
    github: &GitHubClient,
    repo: &crate::config::RepoConfig,
    pull_request: &crate::github::PullRequest,
    starting_point: &PreparedStartingPoint,
) {
    let body = starting_point::with_pull_request_section(
        pull_request.body.as_deref().unwrap_or_default(),
        &starting_point.pull_request_section(),
    );
    if pull_request.body.as_deref() == Some(body.as_str()) {
        return;
    }
    if let Err(error) = github.update_pull_request_body(repo, pull_request.number, &body) {
        eprintln!(
            "[warning] could not record the starting point in pull request #{}: {error:#}",
            pull_request.number
        );
    }
}

/// Creates or resumes the run's own branch, for a run without a starting point.
fn create_run_branch(
    reporter: &Reporter<'_>,
    repo: &Repo,
    branch: &str,
    base_branch: &str,
    stale_branch: Option<&str>,
) -> Result<()> {
    reporter.step(
        "branch_create",
        StepStatus::Running,
        &match stale_branch {
            Some(stale) => format!(
                "Branch {stale} already exists from an earlier run; creating fresh branch {branch} so its changes stay out of this run"
            ),
            None => format!("Creating branch {branch}"),
        },
        Some(json!({"base": base_branch, "stale_branch": stale_branch})),
    )?;
    let resumed_branch = repo.checkout_or_create_branch(branch, base_branch)?;
    reporter.record_branch(branch)?;
    reporter.step(
        "branch_create",
        StepStatus::Completed,
        &format!(
            "{} branch {branch}{}",
            if resumed_branch { "Resumed" } else { "Created" },
            stale_branch
                .map(|stale| format!(" (stale branch {stale} left untouched)"))
                .unwrap_or_default()
        ),
        Some(json!({"resumed": resumed_branch, "stale_branch": stale_branch})),
    )
}

/// Checks out the branch a run continues, or creates the run's branch, and
/// commits the starting patch, before the agent starts.
fn prepare_starting_point(
    execution: &StartingPointContext<'_>,
    requested: &StartingPoint,
    branch: &str,
    base_branch: &str,
) -> Result<PreparedStartingPoint> {
    let reporter = execution.reporter;
    reporter.step(
        "starting_point",
        StepStatus::Running,
        &format!(
            "Preparing branch {branch} from the starting point: {}",
            requested.describe_request()
        ),
        Some(json!({"branch": branch, "base": base_branch, "starting_point": requested})),
    )?;
    let prepared = ensure_not_remote_default_branch(execution, requested)
        .and_then(|()| prepare_from(execution, requested, branch, base_branch));
    let prepared = match prepared {
        Ok(prepared) => prepared,
        Err(error) => {
            if let Err(report_error) = reporter.step(
                "starting_point",
                StepStatus::Failed,
                &format!(
                    "Could not start from {}: {error:#}",
                    requested.describe_request()
                ),
                Some(json!({"branch": branch, "starting_point": requested})),
            ) {
                eprintln!(
                    "[warning] could not report the starting point failure: {report_error:#}"
                );
            }
            return Err(error);
        }
    };
    reporter.record_branch(branch)?;
    reporter.step(
        "starting_point",
        StepStatus::Completed,
        &format!(
            "{} {} on branch {branch}",
            if prepared.resumed {
                "Resumed from"
            } else {
                "Started from"
            },
            prepared.record.describe()
        ),
        Some(json!({"resumed": prepared.resumed, "starting_point": prepared.record})),
    )?;
    Ok(prepared.record)
}

/// Refuses a requested branch that is the repository's actual default branch,
/// as origin's `HEAD` names it, whatever the manifest's `default_branch` says.
fn ensure_not_remote_default_branch(
    execution: &StartingPointContext<'_>,
    requested: &StartingPoint,
) -> Result<()> {
    let Some(branch) = requested.branch.as_deref() else {
        return Ok(());
    };
    let remote_default = retry_github(
        execution.reporter,
        execution.running,
        "starting_point",
        || {
            execution
                .repo
                .remote_default_branch(&execution.tokens.token()?, &execution.manifest.web_base_url)
        },
    )?;
    starting_point::ensure_not_default_branch(branch, &remote_default)
}

fn prepare_from(
    execution: &StartingPointContext<'_>,
    requested: &StartingPoint,
    branch: &str,
    base_branch: &str,
) -> Result<starting_point::Prepared> {
    let StartingPointContext {
        api,
        reporter,
        repo,
        ticket,
        manifest,
        tokens,
        running,
    } = *execution;
    // A guarded recovery's reviewed commit, which the policy hash covers.
    let start_commit = manifest.start_commit()?;
    starting_point::prepare(
        repo,
        starting_point::StartRequest {
            requested,
            start_commit: start_commit.as_deref(),
        },
        branch,
        base_branch,
        &format!("{}: apply the starting patch", ticket.key),
        |name| {
            retry_github(reporter, running, "starting_point", || {
                starting_point::fetch_branch(repo, name, &tokens.token()?, &manifest.web_base_url)
            })
        },
        |commit| {
            retry_github(reporter, running, "starting_point", || {
                starting_point::fetch_commit(repo, commit, &tokens.token()?, &manifest.web_base_url)
            })
        },
        |attachment_id| attachments::download_patch(api, manifest, attachment_id),
    )
}

#[derive(Clone, Copy)]
struct StartingPointContext<'a> {
    api: &'a RustGridClient,
    reporter: &'a Reporter<'a>,
    repo: &'a Repo,
    ticket: &'a Ticket,
    manifest: &'a ExecutionManifest,
    tokens: &'a GitHubTokenManager<'a>,
    running: &'a AtomicBool,
}

/// Retries transient GitHub failures of one publication step, logging every retry to
/// the run's steps. Exhausted retries end in [`github_retry::GitHubUnavailable`].
fn retry_github<T>(
    reporter: &Reporter<'_>,
    running: &AtomicBool,
    step_id: &str,
    operation: impl FnMut() -> Result<T>,
) -> Result<T> {
    github_retry::retry(
        &github_retry::PUBLICATION_RETRY,
        |delay| sleep_while_running(running, delay),
        |notice| {
            eprintln!("[warning] {}: {:#}", notice.message(), notice.error);
            reporter.step(
                &format!("{step_id}_github_retry_{}", notice.attempt),
                StepStatus::Running,
                &notice.message(),
                Some(json!({
                    "attempt": notice.attempt,
                    "delay_seconds": notice.delay.as_secs(),
                    "error": format!("{:#}", notice.error),
                })),
            )
        },
        operation,
    )
}

fn sleep_while_running(running: &AtomicBool, delay: Duration) -> Result<()> {
    let deadline = std::time::Instant::now() + delay;
    loop {
        if !running.load(Ordering::SeqCst) {
            bail!("GitHub retry wait cancelled");
        }
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            return Ok(());
        }
        std::thread::sleep(remaining.min(Duration::from_millis(250)));
    }
}

const LOCAL_COMPLETION_NOTE: &str = "Required local gates passed. External GitHub checks were not evaluated by the worker (approved local-only completion); merge checks and protection are unchanged.";

/// Returns true only for the explicitly approved local-only path. The
/// reported step is a worker disposition, never a GitHub check verdict.
fn record_local_completion(
    reporter: &Reporter<'_>,
    policy: &crate::manifest::ExecutionPolicy,
    required_workflows: &[String],
    commit: &str,
    tested_tree: Option<&str>,
) -> Result<bool> {
    let Some(approved) = policy.quality_gate_policy.as_ref().filter(|approved| {
        approved.completion_mode == crate::manifest::CompletionMode::LocalGatesOnly
    }) else {
        return Ok(false);
    };
    reporter.step(
        "required_workflows",
        StepStatus::Completed,
        LOCAL_COMPLETION_NOTE,
        Some(json!({
            "required": required_workflows,
            "outcome": "not_run",
            "completion_mode": "local_gates_only",
            "duration_ms": 0,
            "commit": commit,
            "tested_tree_sha": tested_tree.ok_or_else(|| anyhow::anyhow!("local-only completion requires the validated commit tree"))?,
            "policy_version": approved.version,
            "policy_sha256": approved.policy_sha256,
        })),
    )?;
    Ok(true)
}

fn execute(execution: ExecutionContext<'_>) -> Result<RunSummary> {
    let ExecutionContext {
        app: context,
        api,
        run,
        ticket,
        reporter,
        repo,
        baseline,
        prompt: generated_prompt,
        attachment_image_paths,
        running,
        manifest,
        executor,
        executor_handle,
    } = execution;
    let policy = manifest.policy()?;
    let required_workflows = manifest.normalized_required_workflows()?;
    let local_gates_only =
        policy.completion_mode() == crate::manifest::CompletionMode::LocalGatesOnly;
    if !local_gates_only
        && !required_workflows.is_empty()
        && !crate::publishing::has_workflows(&repo.root)
    {
        reporter.step(
            "workflow_preflight",
            StepStatus::Completed,
            &format!("No GitHub Actions workflows found. Confirm an external provider reports these GitHub checks on the pushed commit: {}. Local tests alone cannot satisfy them.", required_workflows.join(", ")),
            Some(json!({"severity":"warning","required":required_workflows})),
        )?;
    }
    let repository_gate = repository_gate::for_policy(&repo.root, &policy);
    let gate_summary = policy
        .quality_gates
        .iter()
        .chain(repository_gate.as_ref())
        .filter(|gate| gate.required)
        .map(|gate| gate.command.as_str())
        .collect::<Vec<_>>()
        .join(" && ");
    let base_branch = manifest
        .default_branch
        .as_deref()
        .unwrap_or(&context.config.default_base_branch);
    if !baseline.is_empty() {
        reporter.step(
            "working_tree_checked",
            StepStatus::Completed,
            &format!(
                "Dirty tree allowed; excluding {} pre-existing path(s) from the commit",
                baseline.len()
            ),
            Some(json!({"excluded_paths": baseline})),
        )?;
    } else {
        reporter.step(
            "working_tree_checked",
            StepStatus::Completed,
            "Git working tree is clean",
            None,
        )?;
    }

    let tokens = GitHubTokenManager::new(
        api,
        &run.id,
        &manifest.repository,
        &manifest.required_permissions,
    );
    let requested_start = manifest.starting_point()?;
    let (branch, stale_branch) = match requested_start
        .as_ref()
        .and_then(|requested| requested.branch.clone())
    {
        Some(branch) => (branch, None),
        None => {
            let run_branch = choose_run_branch(
                &repo.branch_prefix(),
                &ticket.key,
                &ticket.title,
                &run.id,
                reporter.recorded_branch().as_deref(),
                manifest.fresh_start()?,
                |usual| {
                    if repo.local_branch_exists(usual)? {
                        return Ok(true);
                    }
                    let token = tokens.token()?;
                    Ok(repo
                        .remote_branch_head(usual, &token, &manifest.web_base_url)?
                        .is_some())
                },
            )?;
            (run_branch.name, run_branch.stale)
        }
    };
    let prepared_start = match requested_start.as_ref() {
        Some(requested) => Some(prepare_starting_point(
            &StartingPointContext {
                api,
                reporter,
                repo: &repo,
                ticket,
                manifest,
                tokens: &tokens,
                running,
            },
            requested,
            &branch,
            base_branch,
        )?),
        None => {
            create_run_branch(
                reporter,
                &repo,
                &branch,
                base_branch,
                stale_branch.as_deref(),
            )?;
            None
        }
    };
    let starting_point_note = prepared_start.as_ref().map(PreparedStartingPoint::describe);
    let mut continued_head = prepared_start
        .as_ref()
        .and_then(PreparedStartingPoint::continued_head);
    if let Some(budget) = reporter.time_budget() {
        budget.set_work(WorkTarget {
            root: repo.root.clone(),
            branch: branch.clone(),
            base_branch: base_branch.to_owned(),
            baseline: baseline.clone(),
            expected_remote: continued_head.clone(),
        });
    }

    bootstrap_dependencies(
        context,
        reporter,
        &repo,
        running,
        PreparationPolicy::of(&policy),
        executor,
        executor_handle,
    )?;
    let playwright_note = bootstrap_playwright(
        context,
        reporter,
        &repo,
        running,
        PreparationPolicy::of(&policy),
        executor,
        executor_handle,
    )?;
    let rust_readiness = prepare_rust_toolchain(
        context,
        reporter,
        &repo,
        running,
        PreparationPolicy::of(&policy),
        executor,
        executor_handle,
    )?;
    crate::execution::check_approved_gate_tooling(crate::execution::QualityGateContext {
        app: context,
        api,
        run,
        ticket,
        reporter,
        repo: &repo,
        running,
        manifest,
        executor,
        executor_handle,
    })?;
    let generated_prompt = playwright::with_agent_notice(&generated_prompt, playwright_note);
    let generated_prompt = match rust_readiness.prompt_section() {
        Some(section) => format!("{generated_prompt}{section}"),
        None => generated_prompt,
    };
    let generated_prompt = match prepared_start.as_ref() {
        Some(prepared) => format!("{generated_prompt}{}", prepared.prompt_section()),
        None => generated_prompt,
    };

    let recovery = reporter.recovery_plan()?;
    let recovered_commit = match &recovery {
        RecoveryPlan::Fresh => None,
        RecoveryPlan::ResumeFromCommit { commit }
        | RecoveryPlan::ResumeFromPullRequest { commit, .. } => Some(commit.clone()),
    };
    let (mut commit, unvalidated) = if let Some(commit) = recovered_commit {
        if !repo.has_commit(&commit)? {
            bail!("recovery journal commit {commit} is missing from the run workspace");
        }
        reporter.step(
            "recovery",
            StepStatus::Completed,
            &format!("Resuming from commit {}", short_sha(&commit)),
            Some(json!({"commit": commit})),
        )?;
        if local_gates_only {
            verify_recovered_local_only(
                QualityGateContext {
                    app: context,
                    api,
                    run,
                    ticket,
                    reporter,
                    repo: &repo,
                    running,
                    manifest,
                    executor,
                    executor_handle,
                },
                &commit,
            )?;
        }
        (commit, None)
    } else {
        match implement_and_commit(ImplementationContext {
            app: context,
            api,
            run,
            ticket,
            reporter,
            repo: &repo,
            baseline: &baseline,
            prompt: &generated_prompt,
            image_paths: &attachment_image_paths,
            running,
            manifest,
            executor,
            executor_handle,
        })? {
            crate::execution::ImplementationResult::Committed(commit, note) => (commit, note),
            crate::execution::ImplementationResult::VerifiedUnchanged => {
                let message = "Verified existing implementation on an unchanged tree. No commit or pull request was created. Review acceptance evidence.";
                reporter.set_phase(RunPhase::AwaitingReview);
                reporter.step(
                    "run_complete",
                    StepStatus::Completed,
                    message,
                    Some(json!({"outcome":"verified_unchanged","validated":true})),
                )?;
                reporter.set_ticket_status(TicketStatus::AwaitingReview)?;
                return Ok(RunSummary {
                    ticket_key: ticket.key.clone(),
                    branch: String::new(),
                    stale_branch: None,
                    commit: String::new(),
                    pull_request_url: String::new(),
                    direct_operation_summary: Some(message.into()),
                    validation_note: None,
                    starting_point: starting_point_note,
                });
            }
        }
    };

    if local_gates_only && unvalidated.is_some() {
        return Err(RunFailure::PolicyViolation {
            detail: "Local-only completion requires validation of the delivered change; focused validation was deferred without an applicable worker gate".into(),
        }.into());
    }
    let validation_note = [
        unvalidated.as_ref().map(UnvalidatedChange::note),
        rust_readiness.note(),
        local_gates_only.then(|| LOCAL_COMPLETION_NOTE.to_owned()),
    ]
    .into_iter()
    .flatten()
    .reduce(|notes, note| format!("{notes} {note}"));
    let validation_note = playwright::with_summary_note(validation_note, playwright_note);
    if reporter.phase() == RunPhase::Preparing {
        reporter.set_phase(RunPhase::Publishing);
    }

    publish_commit(
        PublicationContext {
            app: context,
            api,
            run,
            ticket,
            reporter,
            repo: &repo,
            baseline: &baseline,
            base_branch,
            running,
            manifest,
            executor,
            executor_handle,
        },
        &tokens,
        &branch,
        &mut commit,
        0,
        &mut continued_head,
    )?;
    if let Some(budget) = reporter.time_budget() {
        budget.set_expected_remote(Some(commit.clone()));
    }
    let validation_note = match repository_gate.as_ref().and_then(|gate| {
        repository_gate::skipped_note(&gate.command, &reporter.repository_gate_skips())
    }) {
        Some(skipped) => playwright::with_summary_note(validation_note, Some(&skipped)),
        None => validation_note,
    };

    reporter.step(
        "pull_request",
        StepStatus::Running,
        "Opening GitHub pull request",
        None,
    )?;
    let recovered_pr = match recovery {
        RecoveryPlan::ResumeFromPullRequest { url, number, .. } => Some((url, number)),
        RecoveryPlan::Fresh | RecoveryPlan::ResumeFromCommit { .. } => None,
    };
    let recovered = recovered_pr.is_some();
    let (pr, existing_pr) = if let Some((html_url, number)) = recovered_pr {
        let pr = crate::github::PullRequest {
            number,
            html_url,
            node_id: None,
            draft: false,
            body: None,
        };
        (pr, false)
    } else {
        let repo_config = manifest.repo_config()?;
        let body = pull_request_body(
            ticket,
            &run.id,
            &gate_summary,
            stale_branch.as_deref(),
            validation_note.as_deref(),
        );
        let body = match prepared_start.as_ref() {
            Some(prepared) => {
                starting_point::with_pull_request_section(&body, &prepared.pull_request_section())
            }
            None => body,
        };
        // Looking up first on every attempt keeps a create that GitHub applied but
        // answered with an error from failing the retry as a duplicate.
        let (pr, existing) = retry_github(reporter, running, "pull_request", || {
            let github = GitHubClient::new(&tokens.token()?, &manifest.web_base_url)?;
            open_or_create_pull_request(
                &github,
                &repo_config,
                &format!("{}: {}", ticket.key, ticket.title),
                &body,
                &branch,
                base_branch,
            )
        })?;
        if existing && let Some(prepared) = prepared_start.as_ref() {
            match GitHubClient::new(&tokens.token()?, &manifest.web_base_url) {
                Ok(github) => refresh_starting_point_section(&github, &repo_config, &pr, prepared),
                Err(error) => eprintln!(
                    "[warning] could not record the starting point in pull request #{}: {error:#}",
                    pr.number
                ),
            }
        }
        (pr, existing)
    };
    let reused_pr = recovered || existing_pr;
    reporter.record_pull_request(&pr.html_url, pr.number)?;
    reporter.step(
        "pull_request",
        StepStatus::Completed,
        &if existing_pr && prepared_start.is_some() {
            format!(
                "Updated existing pull request #{} for branch {branch}",
                pr.number
            )
        } else {
            format!("Opened pull request #{}", pr.number)
        },
        Some(match prepared_start {
            Some(_) => json!({"url": pr.html_url, "existing": existing_pr}),
            None => json!({"url": pr.html_url}),
        }),
    )?;

    let local_tested_tree = local_gates_only
        .then(|| local_commit_tree(&repo, &commit))
        .transpose()?;
    if !record_local_completion(
        reporter,
        &policy,
        &required_workflows,
        &commit,
        local_tested_tree.as_deref(),
    )? && !required_workflows.is_empty()
    {
        let repo_config = manifest.repo_config()?;
        let mut repair_attempt = 0u32;
        // Every rerun RustGrid was asked for during this run, so a required
        // workflow is rerun at most once per commit across repeated waits.
        let mut ci_reruns = CiRerunRecord::default();
        let rerun_requester = CiRerunRequester {
            api,
            run_id: &run.id,
        };
        loop {
            let (check, failure, class) = match wait_for_required_workflows(
                &tokens,
                WorkflowRequirements {
                    repo: &repo_config,
                    web_base_url: &manifest.web_base_url,
                    commit: &commit,
                    required: &required_workflows,
                    timeout: crate::publishing::workflow_wait_limit(
                        &manifest.run,
                        Duration::from_secs(policy.timeout_seconds),
                        reporter.run_started().elapsed(),
                        std::time::SystemTime::now(),
                        reporter
                            .time_budget()
                            .map(|b| b.deadline().current().saturating_sub(b.now())),
                    ),
                    branch: &branch,
                    pull_request: pr.number,
                },
                &rerun_requester,
                &mut ci_reruns,
                running,
                reporter,
            ) {
                Ok(()) => break,
                Err(error) => match error.downcast_ref::<RunFailure>() {
                    Some(RunFailure::RequiredWorkflowFailed {
                        check,
                        diagnostics,
                        repairable: true,
                        class,
                    }) => (check.clone(), diagnostics.clone(), *class),
                    Some(
                        RunFailure::RequiredCheckNeedsAttention { .. }
                        | RunFailure::RequiredWorkflowsTimedOut { .. },
                    ) => {
                        return Err(attach_pull_request_for_attention(
                            api, ticket, run, &pr, error,
                        ));
                    }
                    _ => return Err(error),
                },
            };
            // One failed attempt for the time budget's loop rule.
            if let Some(budget) = reporter.time_budget() {
                let signature = hex::encode(Sha256::digest(format!("{check}\n{failure}")));
                budget.record_error(&signature[..16]);
            }
            if repair_attempt == CI_REPAIR_ATTEMPTS {
                return Err(RunFailure::ValidationRepairsExhausted {
                    attempts: CI_REPAIR_ATTEMPTS,
                    diagnostics: failure,
                }
                .into());
            }
            // A CI repair is a second prompt, which a one-prompt route refuses.
            if !crate::execution::takes_repair_prompts(manifest)? {
                return Err(RunFailure::RepairNeedsAnotherPrompt {
                    source: format!("required GitHub check {check}"),
                    diagnostics: failure,
                }
                .into());
            }
            repair_attempt += 1;
            reporter.step(
                &format!("ci_repair_{repair_attempt}"),
                StepStatus::Running,
                &format!(
                    "Required CI failed; asking the coding agent to repair attempt {repair_attempt} of {CI_REPAIR_ATTEMPTS}"
                ),
                Some(json!({"attempt": repair_attempt, "commit": commit})),
            )?;
            let mission_profile =
                MissionProfile::classify_after_checkout(ticket, manifest, &repo.root);
            let codex = AgentContext {
                app: context,
                api,
                reporter,
                repo: &repo,
                running,
                manifest,
                executor,
                executor_handle,
                mission_class: mission_profile.class,
                budget: mission_profile.budget,
                baseline: &baseline,
                ticket,
            };
            let changed = repo.new_agent_paths(&baseline)?;
            let diff = crate::command::capture(
                "git",
                ["diff", "--no-ext-diff", "--unified=3", "HEAD", "--"],
                &repo.root,
            )?
            .stdout;
            let repair_prompt = ci_repair_prompt(
                ticket,
                &check,
                &changed.into_iter().collect::<Vec<_>>(),
                &failure,
                &diff,
            );
            let outcome = run_ci_repair_prompt(
                &codex,
                &repair_prompt,
                &format!(
                    "ci_repair_{repair_attempt}_{}",
                    codex.manifest.policy()?.agent.provider.as_str()
                ),
                "Running coding agent CI repair",
            )?;
            if let CiRepairOutcome::NoChangeNeeded { summary } = outcome {
                let failure = no_change_needed_failure(class, &check, &commit, &summary);
                let code_failure =
                    matches!(failure, RunFailure::CiRepairDeclinedCodeFailure { .. });
                reporter.step(
                    &format!("ci_repair_{repair_attempt}"),
                    if code_failure {
                        StepStatus::Failed
                    } else {
                        StepStatus::Completed
                    },
                    &if code_failure {
                        format!(
                            "The coding agent declared no change needed for a code failure of required check {check}; stopping for a person"
                        )
                    } else {
                        format!(
                            "No change needed: the coding agent found nothing to fix for required check {check}"
                        )
                    },
                    Some(json!({
                        "attempt": repair_attempt,
                        "outcome": "no_change_needed",
                        "check": check,
                        "summary": summary,
                        "commit": commit
                    })),
                )?;
                return Err(attach_pull_request_for_attention(
                    api,
                    ticket,
                    run,
                    &pr,
                    failure.into(),
                ));
            }
            // A gate killed for lack of memory, missing part of its
            // environment, or whose repair declined to change anything stops
            // the run for a person while the pull request stays open: link
            // it, as for a check that needs attention.
            run_gates_with_repairs(
                &codex,
                QualityGateContext {
                    app: context,
                    api,
                    run,
                    ticket,
                    reporter,
                    repo: &repo,
                    running,
                    manifest,
                    executor,
                    executor_handle,
                },
                "CI repair local quality gates",
            )
            .map_err(|error| {
                if gate_failure_needs_pull_request(&error) {
                    attach_pull_request_for_attention(api, ticket, run, &pr, error)
                } else {
                    error
                }
            })?;
            let paths = repo.new_agent_paths(&baseline)?;
            if paths.is_empty() {
                reporter.step(
                    &format!("ci_repair_{repair_attempt}"),
                    StepStatus::Failed,
                    "Coding agent CI repair produced no committable changes; another repair attempt is required",
                    Some(json!({"attempt": repair_attempt})),
                )?;
                continue;
            }
            reporter.step(
                &format!("ci_repair_{repair_attempt}_commit"),
                StepStatus::Running,
                "Committing CI repair",
                Some(json!({"paths": paths})),
            )?;
            commit = repo.commit_paths(
                &paths,
                &format!(
                    "{}: {} (CI repair {repair_attempt})",
                    ticket.key, ticket.title
                ),
            )?;
            reporter.record_commit(&commit)?;
            reporter.step(
                &format!("ci_repair_{repair_attempt}_commit"),
                StepStatus::Completed,
                &format!("Created CI repair commit {}", short_sha(&commit)),
                Some(json!({"commit": commit})),
            )?;
            publish_commit(
                PublicationContext {
                    app: context,
                    api,
                    run,
                    ticket,
                    reporter,
                    repo: &repo,
                    baseline: &baseline,
                    base_branch,
                    running,
                    manifest,
                    executor,
                    executor_handle,
                },
                &tokens,
                &branch,
                &mut commit,
                repair_attempt,
                &mut continued_head,
            )?;
            if let Some(budget) = reporter.time_budget() {
                budget.set_expected_remote(Some(commit.clone()));
            }
            reporter.step(
                &format!("ci_repair_{repair_attempt}"),
                StepStatus::Completed,
                "Published CI repair; waiting for required workflows on the new commit",
                Some(json!({"attempt": repair_attempt, "commit": commit})),
            )?;
        }
    }

    if reused_pr {
        match tokens
            .token()
            .and_then(|token| GitHubClient::new(&token, &manifest.web_base_url))
        {
            Ok(github) => clear_failed_gate_notice(&github, &manifest.repo_config()?, &branch),
            Err(error) => eprintln!(
                "[warning] could not check pull request #{} for a failed-gate notice: {error:#}",
                pr.number
            ),
        }
    }
    api.attach_pr(&ticket.id, &run.id, &pr.html_url, pr.number)?;
    reporter.set_phase(RunPhase::AwaitingReview);
    reporter.step(
        "rustgrid_attachment",
        StepStatus::Completed,
        "Attached pull request to RustGrid",
        Some(json!({"url": pr.html_url})),
    )?;
    reporter.step(
        "run_complete",
        StepStatus::Completed,
        validation_note
            .as_deref()
            .unwrap_or("Agent run completed successfully"),
        unvalidated.as_ref().map(|unvalidated| {
            json!({
                "validation_mode": "deferred_to_worker",
                "validated": false,
                "reason": unvalidated.reason,
                "uncovered_paths": unvalidated.uncovered_paths
            })
        }),
    )?;
    reporter.set_ticket_status(TicketStatus::AwaitingReview)?;
    let summary = RunSummary {
        ticket_key: ticket.key.clone(),
        branch,
        stale_branch,
        commit,
        pull_request_url: pr.html_url,
        direct_operation_summary: None,
        validation_note,
        starting_point: starting_point_note,
    };
    print_summary(&summary, &gate_summary);
    Ok(summary)
}

/// How a CI repair that declared `RUSTGRID_CI_REPAIR: NO_CHANGE_NEEDED` ends.
/// A check that ran and failed with a log (a code failure) still has an
/// unexplained failure, so the run is blocked for a person; for an
/// infrastructure failure the pull request stays open and the check needs a look.
fn no_change_needed_failure(
    class: CiFailureClass,
    check: &str,
    commit: &str,
    summary: &str,
) -> RunFailure {
    match class {
        CiFailureClass::Code => RunFailure::CiRepairDeclinedCodeFailure {
            check: check.to_owned(),
            commit: short_sha(commit).to_owned(),
            summary: summary.to_owned(),
        },
        CiFailureClass::Infrastructure | CiFailureClass::Other => {
            RunFailure::RequiredCheckNeedsAttention {
                check: check.to_owned(),
                detail: format!(
                    "It failed on commit {} with no code failure, and the coding agent found nothing to fix: {summary}",
                    short_sha(commit)
                ),
            }
        }
    }
}

/// The prompt of a compact CI repair session for one failed required check.
fn ci_repair_prompt(
    ticket: &Ticket,
    check: &str,
    changed: &[String],
    failure: &str,
    diff: &str,
) -> String {
    format!(
        "This is a compact CI repair session for {} - {}. Fix only the failure of required CI check {check} below in the existing workspace. Do not repeat broad discovery, reinstall dependencies, run full repository gates, commit, push, or open a pull request; the worker owns deterministic validation and publication. Run at most one focused diagnostic, inspect the diff, and finish.\n\nIf the branch already contains the fix or the failure needs no code change, change nothing and end with `RUSTGRID_CI_REPAIR: NO_CHANGE_NEEDED`, a one-sentence reason, and `RUSTGRID_AGENT_STATUS: COMPLETED`. Otherwise end with `RUSTGRID_IMPLEMENTATION_COMPLETE: YES`, then `RUSTGRID_FOCUSED_VALIDATION: PASSED` after a successful focused command, or `DEFERRED_TO_WORKER` with `RUSTGRID_VALIDATION_REASON: <reason>`, and `RUSTGRID_AGENT_STATUS: COMPLETED`.\n\nChanged files: {}\n\nCI failure summary:\n{}\n\nCurrent bounded diff:\n{}",
        ticket.key,
        ticket.title,
        changed.join(", "),
        bounded_text(failure, 20_000),
        bounded_text(diff, 20_000),
    )
}

/// Whether a CI repair's local gate failure stops the run with its pull request open.
fn gate_failure_needs_pull_request(error: &anyhow::Error) -> bool {
    matches!(
        error.downcast_ref::<RunFailure>(),
        Some(
            RunFailure::GateOutOfMemory { .. }
                | RunFailure::GateEnvironmentMissing { .. }
                | RunFailure::ValidationRepairDeclinedChange { .. }
        )
    )
}

/// Attaches the open pull request to the ticket before a run stops for a person
/// over a required check its code is not known to have broken, so the ticket
/// still leads to the pull request. Returns `error` for the run to fail with.
fn attach_pull_request_for_attention(
    api: &RustGridClient,
    ticket: &Ticket,
    run: &AgentRun,
    pr: &crate::github::PullRequest,
    error: anyhow::Error,
) -> anyhow::Error {
    if let Err(attach_error) = api.attach_pr(&ticket.id, &run.id, &pr.html_url, pr.number) {
        eprintln!("[warning] could not attach the pull request to RustGrid: {attach_error:#}");
    }
    error
}

pub fn watch(
    context: &AppContext,
    interval: Duration,
    once: bool,
) -> crate::error::ExecutionResult<()> {
    watch_impl(context, interval, once, false).map_err(crate::error::ExecutionFailure::from_anyhow)
}

/// How long a hosted VM waits for its assigned run before giving up. RustGrid
/// claims the run before creating the VM, so it is normally there at once.
const HOSTED_ASSIGNMENT_WAIT: Duration = Duration::from_secs(5 * 60);

fn watch_impl(
    context: &AppContext,
    interval: Duration,
    once: bool,
    exit_after_run: bool,
) -> Result<()> {
    let started_at = std::time::Instant::now();
    let _process_lock = WorkerProcessLock::acquire(context)?;
    if once && context.config.max_concurrency != 1 {
        bail!(
            "watch --once requires max_concurrency=1 so one runtime boundary owns at most one run"
        );
    }
    let api = RustGridClient::new(context)?;
    // The watcher's own calls are sent once each: it retries them itself, for
    // as long as RustGrid is down, instead of exiting. `--once` keeps the
    // client's bounded retries and fails, since its scheduler retries.
    let control = if once {
        api.clone()
    } else {
        api.clone().with_single_attempts()
    };
    let mut outages = WatcherOutages::default();
    // A hosted worker gives up on a RustGrid it cannot reach at all, as it
    // gives up on an assignment that never comes.
    let startup_limit = exit_after_run.then_some(HOSTED_ASSIGNMENT_WAIT);
    let running = Arc::new(AtomicBool::new(true));
    let signal = Arc::clone(&running);
    ctrlc::set_handler(move || {
        shutdown::request();
        signal.store(false, Ordering::SeqCst);
    })
    .context("could not install Ctrl-C handler")?;
    let worker_id = context.require_worker_id()?;
    let stopped = || {
        console_event("stopped", "Watcher stopped", "33");
        Ok(())
    };
    let Some(()) = watcher_call(
        once,
        &mut outages.heartbeat,
        started_at,
        &running,
        "worker heartbeat",
        startup_limit,
        || {
            control
                .heartbeat(worker_id)
                .with_context(|| format!("could not connect to authenticated worker {worker_id}"))
        },
    )?
    else {
        return stopped();
    };
    let worker = connected_worker(context, worker_id);
    // A watcher that keeps running picks up the continuation of a run its
    // time budget wound down; a hosted or one-shot watcher does not.
    let continuable = !exit_after_run && !once;
    println!(
        "[ watching] Tenant worker {} is streaming RustGrid queue events with capacity {}",
        worker.id, context.config.max_concurrency
    );
    let mut coordinator = CoordinatorHealth::starting();
    coordinator.record_success();

    let Some(active_work) = watcher_call(
        once,
        &mut outages.listing,
        started_at,
        &running,
        "active-run recovery",
        startup_limit,
        || control.assigned_work(&worker.id),
    )?
    else {
        return stopped();
    };
    let active_runs = active_work.runs;
    // Verification jobs are protected too; they restart fresh in the loop below.
    let active_run_ids = active_runs
        .iter()
        .map(|run| run.id.clone())
        .chain(active_work.verifications.iter().map(|job| job.id.clone()))
        .collect::<HashSet<_>>();
    let retention = Duration::from_secs(
        context
            .config
            .failed_workspace_retention_hours
            .saturating_mul(3600),
    );
    let mut protected_sandbox_names = active_run_ids
        .iter()
        .map(|run_id| Executor::sandbox_name_for_run(run_id))
        .collect::<HashSet<_>>();
    protected_sandbox_names.extend(RunWorkspace::recoverable_sandbox_names(
        &context.workspace_root,
        retention,
    )?);
    let removed_orphans = Executor::from_config(&context.config.executor)
        .reconcile_orphans(&protected_sandbox_names, &context.workspace_root)?;
    if removed_orphans > 0 {
        console_event(
            "cleanup",
            &format!("Removed {removed_orphans} orphan Docker Sandbox(es)"),
            "33",
        );
    }
    sweep_workspaces(context, &active_run_ids)?;
    report_retained_workspaces(context);
    // Each task is keyed by its ticket so a ticket never has two attempts in flight,
    // while a retry RustGrid assigns after the previous attempt finished still starts.
    let mut tasks: Vec<(String, thread::JoinHandle<()>)> = Vec::new();
    let mut started_run_ids = HashSet::new();
    for run in select_unstarted_assignments(
        active_runs,
        &started_run_ids,
        &HashSet::new(),
        context.config.max_concurrency,
    ) {
        let ticket = match api.fetch_ticket(&run.ticket_id) {
            Ok(ticket) => ticket,
            Err(error) => {
                eprintln!(
                    "[warning] could not recover run {} because ticket {} was unavailable: {error:#}",
                    run.id, run.ticket_id
                );
                continue;
            }
        };
        println!(
            "[ recovery] Resuming assigned run {} for {}",
            run.id, ticket.key
        );
        let task_context = context.clone();
        let task_api = api.clone();
        let task_worker = worker.clone();
        started_run_ids.insert(run.id.clone());
        tasks.push((
            run.ticket_id.clone(),
            thread::spawn(move || {
                if let Err(error) = execute_claimed(
                    &task_context,
                    &task_api,
                    &task_worker,
                    &run,
                    &ticket,
                    Arc::new(AtomicBool::new(true)),
                    continuable,
                ) {
                    eprintln!("[error] recovered ticket {} failed: {error:#}", ticket.key);
                }
            }),
        ));
    }
    // A refused credential ends the loop; active runs are cancelled and
    // joined before the watcher returns it.
    let mut fatal: Option<anyhow::Error> = None;
    let mut queue_sequence = match watcher_call(
        once,
        &mut outages.replay,
        started_at,
        &running,
        "queue replay",
        startup_limit,
        || control.queue_events(&worker.id, 0),
    ) {
        Ok(events) => events.map_or(0, |events| events.next_sequence),
        Err(error) => {
            fatal = Some(error);
            0
        }
    };
    while fatal.is_none() && running.load(Ordering::SeqCst) && !shutdown::requested() {
        let mut index = 0;
        while index < tasks.len() {
            if tasks[index].1.is_finished() {
                let (task_id, task) = tasks.swap_remove(index);
                if let Some(id) = task_id.strip_prefix("verification:") {
                    started_run_ids.remove(id);
                }
                if task.join().is_err() {
                    eprintln!("[error] worker execution thread panicked");
                }
            } else {
                index += 1;
            }
        }
        if shutdown::drain_requested() && tasks.is_empty() {
            console_event("drained", "All active runs finished", "33");
            break;
        }
        if exit_after_run && tasks.is_empty() {
            if !started_run_ids.is_empty() {
                console_event("finished", "The hosted run finished", "33");
                break;
            }
            if started_at.elapsed() >= HOSTED_ASSIGNMENT_WAIT {
                bail!("no run was assigned to this hosted worker");
            }
        }
        if shutdown::drain_requested() {
            coordinator.start_draining();
        }
        let worker_status = if tasks.is_empty() {
            WorkerStatus::Online
        } else {
            WorkerStatus::Busy
        };
        // An outage pauses new claims; finished runs are still reaped above.
        match watcher_step(
            once,
            &mut outages.heartbeat,
            started_at,
            &running,
            "worker heartbeat",
            control.heartbeat_with_status(&worker.id, worker_status),
        ) {
            Ok(Some(())) => coordinator.record_success(),
            Ok(None) => {
                coordinator.record_transient_failure();
                continue;
            }
            Err(error) => {
                fatal = Some(error);
                break;
            }
        }
        let available_slots = if shutdown::drain_requested() {
            0
        } else {
            context.config.max_concurrency.saturating_sub(tasks.len())
        };
        let mut assigned = 0usize;
        let mut work = match watcher_step(
            once,
            &mut outages.listing,
            started_at,
            &running,
            "assigned-run listing",
            control.assigned_work(&worker.id),
        ) {
            Ok(Some(work)) => work,
            Ok(None) => continue,
            Err(error) => {
                fatal = Some(error);
                break;
            }
        };
        let assigned_runs = work.runs;
        let in_flight_ticket_ids = tasks
            .iter()
            .map(|(ticket_id, _)| ticket_id.clone())
            .collect::<HashSet<_>>();
        for run in select_unstarted_assignments(
            assigned_runs,
            &started_run_ids,
            &in_flight_ticket_ids,
            available_slots,
        ) {
            let ticket = match api.fetch_ticket(&run.ticket_id) {
                Ok(ticket) => ticket,
                Err(error) => {
                    eprintln!(
                        "[warning] assigned run {} could not start because ticket {} was unavailable: {error:#}",
                        run.id, run.ticket_id
                    );
                    continue;
                }
            };
            console_event(
                "assigned",
                &format!("RustGrid assigned {}", ticket.key),
                "32",
            );
            started_run_ids.insert(run.id.clone());
            let task_ticket_id = run.ticket_id.clone();
            let task_context = context.clone();
            let task_api = api.clone();
            let task_worker = worker.clone();
            let task_running = Arc::new(AtomicBool::new(true));
            let start_delay =
                run_start_stagger(assigned, Duration::from_secs(context.config.lease_seconds));
            tasks.push((
                task_ticket_id,
                thread::spawn(move || {
                    if !wait_for_run_start(start_delay, shutdown_signals) {
                        eprintln!(
                            "[ notice] ticket {} was not started because the worker is stopping",
                            ticket.key
                        );
                        return;
                    }
                    if let Err(error) = execute_claimed(
                        &task_context,
                        &task_api,
                        &task_worker,
                        &run,
                        &ticket,
                        task_running,
                        continuable,
                    ) {
                        eprintln!("[error] ticket {} failed: {error:#}", ticket.key);
                    }
                }),
            ));
            assigned += 1;
        }
        let verification_slots = available_slots.saturating_sub(assigned);
        match verification_work(
            context,
            &api,
            &worker.id,
            &started_run_ids,
            verification_slots,
        ) {
            Ok(jobs) => work.verifications = jobs,
            Err(error) => eprintln!("[warning] verification recovery unavailable: {error:#}"),
        }
        for job in select_unstarted_verifications(
            work.verifications,
            &started_run_ids,
            api.advertises(verification::CAPABILITY),
            available_slots.saturating_sub(assigned),
        ) {
            console_event(
                "assigned",
                &format!("RustGrid assigned verification job {}", job.id),
                "32",
            );
            started_run_ids.insert(job.id.clone());
            let task_context = context.clone();
            let task_api = api.clone();
            let task_worker = worker.clone();
            tasks.push((
                format!("verification:{}", job.id),
                thread::spawn(move || {
                    if let Err(error) = verification::execute_assignment(
                        &task_context,
                        &task_api,
                        &task_worker,
                        &job,
                        Arc::new(AtomicBool::new(true)),
                    ) {
                        eprintln!("[error] verification job {} failed: {error:#}", job.id);
                    }
                }),
            ));
            assigned += 1;
        }
        if once {
            break;
        }
        if shutdown::drain_requested() {
            thread::sleep(Duration::from_millis(250));
            continue;
        }
        if assigned == 0 {
            match control.wait_for_queue_event(&worker.id, queue_sequence, interval) {
                Ok(Some(sequence)) => queue_sequence = sequence,
                Ok(None) => {}
                Err(error)
                    if is_transient_control_plane_error(&error)
                        || worker_credential_rejection(&error).is_some() =>
                {
                    if let Err(error) = watcher_step::<()>(
                        once,
                        &mut outages.stream,
                        started_at,
                        &running,
                        "queue stream",
                        Err(error),
                    ) {
                        fatal = Some(error);
                        break;
                    }
                }
                Err(error) => {
                    eprintln!(
                        "[warning] queue stream unavailable; falling back to poll: {error:#}"
                    );
                    thread::sleep(interval.min(Duration::from_secs(5)));
                }
            }
            let replay = match control.queue_events(&worker.id, queue_sequence) {
                Err(error)
                    if !is_transient_control_plane_error(&error)
                        && worker_credential_rejection(&error).is_none() =>
                {
                    eprintln!(
                        "[warning] queue replay failed; restarting retained replay: {error:#}"
                    );
                    control.queue_events(&worker.id, 0)
                }
                replay => replay,
            };
            // A failed replay keeps its cursor; the active-run listing above
            // stays the source of truth for assignments.
            match watcher_step(
                once,
                &mut outages.replay,
                started_at,
                &running,
                "queue replay",
                replay,
            ) {
                Ok(Some(events)) => queue_sequence = events.next_sequence,
                Ok(None) => {}
                Err(error) => {
                    fatal = Some(error);
                    break;
                }
            }
        }
    }
    if fatal.is_some() {
        // Cancel active runs and wait for them before stopping.
        shutdown::request();
        running.store(false, Ordering::SeqCst);
    }
    for (_, task) in tasks {
        let _ = task.join();
    }
    coordinator.stop();
    if let Some(error) = fatal {
        if error
            .downcast_ref::<crate::error::WorkerCredentialRejected>()
            .is_some()
        {
            console_event(
                "stopped",
                "Watcher stopped: RustGrid refused this worker's credential",
                "31",
            );
        }
        return Err(error);
    }
    console_event("stopped", "Watcher stopped", "33");
    Ok(())
}

fn select_unstarted_assignments(
    assigned_runs: Vec<AgentRun>,
    started_run_ids: &HashSet<String>,
    in_flight_ticket_ids: &HashSet<String>,
    available_slots: usize,
) -> Vec<AgentRun> {
    let mut selected_ticket_ids = in_flight_ticket_ids.clone();
    assigned_runs
        .into_iter()
        .filter(|run| !started_run_ids.contains(&run.id))
        .filter(|run| selected_ticket_ids.insert(run.ticket_id.clone()))
        .take(available_slots)
        .collect()
}

pub(crate) fn verification_work(
    context: &AppContext,
    api: &RustGridClient,
    worker_id: &str,
    started: &HashSet<String>,
    slots: usize,
) -> Result<Vec<VerificationAssignment>> {
    if !api.advertises(verification::CAPABILITY) || slots == 0 {
        return Ok(Vec::new());
    }
    // Recover successfully before claiming: a lost response may have already
    // reserved one of this worker's execution slots.
    let recovered = api.recover_verifications(worker_id)?;
    verification::sweep_results(context, recovered.server_time_unix);
    let mut jobs = recovered.jobs;
    let recovered = select_unstarted_verifications(jobs.clone(), started, true, slots).len();
    for _ in recovered..slots {
        match api.claim_verification(worker_id) {
            Ok(Some(job)) => jobs.push(job),
            Ok(None) => break,
            Err(error) => {
                eprintln!("[warning] verification claim unavailable: {error:#}");
                break;
            }
        }
    }
    Ok(jobs)
}

/// Verification jobs to start now. A worker that does not advertise the
/// verification capability never starts one, even if one is assigned to it.
fn select_unstarted_verifications(
    jobs: Vec<VerificationAssignment>,
    started_run_ids: &HashSet<String>,
    advertises_verification: bool,
    available_slots: usize,
) -> Vec<VerificationAssignment> {
    if !advertises_verification {
        return Vec::new();
    }
    jobs.into_iter()
        .filter(|job| {
            !started_run_ids.contains(&job.id) && job.deadline > std::time::Instant::now()
        })
        .take(available_slots)
        .collect()
}

fn bounded_text(value: &str, max: usize) -> String {
    if value.len() <= max {
        return value.to_owned();
    }
    let mut end = max;
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}\n...[truncated]", &value[..end])
}

pub fn serve(
    context: &AppContext,
    interval: Duration,
    exit_after_run: bool,
) -> crate::error::ExecutionResult<()> {
    serve_impl(context, interval, exit_after_run)
        .map_err(crate::error::ExecutionFailure::from_anyhow)
}

fn serve_impl(context: &AppContext, interval: Duration, exit_after_run: bool) -> Result<()> {
    context
        .config
        .executor
        .validate_production(context.config.max_concurrency)?;
    for warning in context
        .config
        .executor
        .memory_warnings(context.config.max_concurrency)
    {
        eprintln!("[warning] {warning}");
    }
    Executor::from_config(&context.config.executor).preflight(&context.workspace_root)?;
    watch_impl(context, interval, false, exit_after_run)
}

fn sweep_workspaces(context: &AppContext, protected_run_ids: &HashSet<String>) -> Result<()> {
    let removed = RunWorkspace::sweep_stale(
        &context.workspace_root,
        Duration::from_secs(
            context
                .config
                .failed_workspace_retention_hours
                .saturating_mul(3600),
        ),
        protected_run_ids,
    )?;
    if removed > 0 {
        println!("[  cleanup] Removed {removed} expired run workspace(s)");
    }
    Ok(())
}

/// Retained failed workspaces can each hold up to `max_workspace_bytes`, so
/// tell the operator at startup when together they use more than that.
fn report_retained_workspaces(context: &AppContext) {
    let (count, total_bytes) = match RunWorkspace::retained_usage(&context.workspace_root) {
        Ok(usage) => usage,
        Err(error) => {
            eprintln!("[warning] could not measure retained run workspaces: {error:#}");
            return;
        }
    };
    if let Some(notice) = crate::workspace::retained_workspace_notice(
        &context.workspace_root,
        count,
        total_bytes,
        context.config.max_workspace_bytes,
        context.config.failed_workspace_retention_hours,
    ) {
        console_event("disk", &notice, "33");
    }
}

pub fn status(context: &AppContext, json_output: bool) -> Result<()> {
    crate::health::status(context, json_output)
}

/// Gateway-backed runs (Claude Code, and Codex on API-key models) reach their
/// model through the RustGrid model gateway, so the run's sandbox must reach
/// the RustGrid API host.
fn model_gateway_hosts(uses_model_gateway: bool, api_url: &str) -> Vec<String> {
    if !uses_model_gateway {
        return Vec::new();
    }
    reqwest::Url::parse(api_url)
        .ok()
        .and_then(|url| {
            let host = url.host_str()?.to_owned();
            Some(match url.port() {
                Some(port) => format!("{host}:{port}"),
                None => host,
            })
        })
        .into_iter()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_only_reports_not_run_with_exact_commit_and_default_reports_nothing() {
        use crate::api::test_support::run_server;
        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../tests/fixtures/rustgrid203-backend-policies.json"
        ))
        .unwrap();
        let mut policy: crate::manifest::ExecutionPolicy =
            serde_json::from_value(fixture["approved"].clone()).unwrap();
        let (api, requests) = run_server(vec![
            ("201 Created", r#"{"sequence":1,"data":{}}"#.into()),
            ("201 Created", "{}".into()),
        ]);
        let directory = tempfile::tempdir().unwrap();
        let journal =
            RunJournal::create(&directory.path().join("journal.json"), "run-1", "t-1").unwrap();
        let reporter = Reporter::new(
            &api,
            "run-1",
            Arc::new(AtomicI64::new(1)),
            "t-1",
            1,
            journal,
            directory.path(),
        );
        let commit = "a".repeat(40);
        let required = vec!["CI".to_owned()];
        assert!(!record_local_completion(&reporter, &policy, &required, &commit, None).unwrap());
        assert!(requests.try_recv().is_err());
        let provenance = policy.quality_gate_policy.as_mut().unwrap();
        provenance.completion_mode = crate::manifest::CompletionMode::LocalGatesOnly;
        assert!(record_local_completion(&reporter, &policy, &required, &commit, None).is_err());
        assert!(requests.try_recv().is_err());
        let tree = "b".repeat(40);
        assert!(
            record_local_completion(&reporter, &policy, &required, &commit, Some(&tree)).unwrap()
        );
        let bodies: Vec<_> = requests.try_iter().collect();
        assert_eq!(bodies.len(), 2);
        let joined = bodies.join("\n");
        assert!(joined.contains(r#""outcome":"not_run""#), "{joined}");
        assert!(
            joined.contains(r#""completion_mode":"local_gates_only""#),
            "{joined}"
        );
        assert!(joined.contains(&commit));
        assert!(joined.contains(&tree));
        assert!(joined.contains("CI"));
    }

    /// Reports a preparation failure against a fake RustGrid and returns the
    /// requests it received.
    #[cfg(unix)]
    fn reported_preparation_failure(
        journal_path: &std::path::Path,
        error: &anyhow::Error,
    ) -> Vec<String> {
        use crate::api::test_support::run_server;

        let (api, requests) = run_server(vec![
            ("201 Created", r#"{"sequence":1,"data":{}}"#.into()),
            ("201 Created", "{}".into()),
            ("201 Created", "{}".into()),
            ("404 Not Found", r#"{"code":"not_found"}"#.into()),
            (
                "200 OK",
                r#"{"id":"run-1","ticket_id":"t-1","row_version":2}"#.into(),
            ),
        ]);
        let ticket: Ticket =
            serde_json::from_value(json!({"id": "t-1", "key": "T-1", "title": "Ticket"})).unwrap();
        report_preparation_failure(
            &api,
            &AgentRun {
                id: "run-1".into(),
                ticket_id: "t-1".into(),
                row_version: 1,
            },
            &ticket,
            Arc::new(AtomicI64::new(1)),
            journal_path,
            journal_path.parent().unwrap(),
            error,
        )
        .unwrap();
        requests.try_iter().collect()
    }

    #[test]
    fn a_sandbox_is_recorded_as_kept_only_after_the_executor_confirms_it() {
        let recorded = RefCell::new(Vec::new());
        let record = |id: &str, state: &str| {
            recorded.borrow_mut().push(format!("{id}={state}"));
            Ok(())
        };

        let kept = retain_sandbox(Some("rustgrid-1"), || Ok(()), record);

        assert_eq!(
            kept,
            Retention {
                confirmed: true,
                journaled: true,
                warnings: Vec::new(),
            }
        );
        assert_eq!(*recorded.borrow(), ["rustgrid-1=retained"]);
    }

    #[test]
    fn a_sandbox_the_executor_could_not_stop_is_never_recorded_or_called_kept() {
        let recorded = RefCell::new(Vec::new());
        let record = |id: &str, state: &str| {
            recorded.borrow_mut().push(format!("{id}={state}"));
            Ok(())
        };

        let failed = retain_sandbox(
            Some("rustgrid-1"),
            || bail!("docker sandbox stop exited with exit status: 1"),
            record,
        );

        assert!(!failed.confirmed);
        assert!(failed.journaled);
        assert_eq!(*recorded.borrow(), ["rustgrid-1=retain_failed"]);
        assert_eq!(
            failed.warnings,
            [
                "could not stop sandbox rustgrid-1: docker sandbox stop exited with exit status: 1. It is not confirmed stopped or kept; check it on the worker"
            ]
        );
        assert!(
            failed
                .warnings
                .iter()
                .all(|warning| !warning.contains("is stopped and kept"))
        );
    }

    #[test]
    fn a_refused_retention_record_leaves_a_provisioning_failure_as_the_runs_error() {
        // What the Chromium install returns when its budget runs out.
        let detail = "Installing Playwright 1.56.1 Chromium did not finish within its 1800s budget (playwright_install_timeout_seconds) after 1 attempt(s). This is an infrastructure failure, not a code failure. Whether a partial download remains is not known";
        let provisioning: anyhow::Error = RunFailure::InfrastructureTransient {
            detail: detail.into(),
        }
        .into();
        let outcome = RunOutcome::resolve(
            Err(crate::error::ExecutionFailure::from_anyhow(provisioning)),
            false,
            false,
            true,
            false,
            30,
        );
        assert!(outcome.should_retain_sandbox());

        // Keeping the sandbox: the stop is refused and so is the journal.
        // Retention reports both and has no way to replace the outcome.
        let retention = retain_sandbox(
            Some("rustgrid-1"),
            || bail!("stop failed"),
            |_, _| bail!("permission denied (os error 13)"),
        );
        assert!(!retention.confirmed);
        assert!(!retention.journaled);
        assert_eq!(retention.warnings.len(), 2);

        let RunOutcome::Failed(failure) = outcome else {
            panic!("the run ends with its own failure");
        };
        assert!(failure.retryable());
        assert!(failure.to_string().contains(detail), "{failure}");
        assert!(!failure.to_string().contains("recovery journal"));
    }

    #[test]
    fn a_refused_journal_write_is_told_apart_from_a_refused_stop() {
        let journal_refused = retain_sandbox(
            Some("rustgrid-1"),
            || Ok(()),
            |_, _| bail!("permission denied (os error 13)"),
        );
        assert!(journal_refused.confirmed);
        assert!(!journal_refused.journaled);
        assert_eq!(journal_refused.warnings.len(), 1);
        assert!(
            journal_refused.warnings[0].starts_with(
                "sandbox rustgrid-1 is stopped and kept, and the recovery journal could not record that: permission denied (os error 13)"
            ),
            "{:?}",
            journal_refused.warnings
        );

        let both_refused = retain_sandbox(
            Some("rustgrid-1"),
            || bail!("stop failed"),
            |_, _| bail!("permission denied (os error 13)"),
        );
        assert!(!both_refused.confirmed);
        assert!(!both_refused.journaled);
        assert_eq!(both_refused.warnings.len(), 2);
        assert!(
            both_refused.warnings[0].starts_with("could not stop sandbox rustgrid-1: stop failed")
        );
        assert_eq!(
            both_refused.warnings[1],
            "sandbox rustgrid-1 was not stopped, and the recovery journal could not record that: permission denied (os error 13). The journal holds the state before it"
        );
        assert!(
            both_refused
                .warnings
                .iter()
                .all(|warning| !warning.contains("is stopped and kept"))
        );
    }

    #[test]
    fn an_executor_without_a_sandbox_id_records_nothing() {
        let kept = retain_sandbox(None, || Ok(()), |_, _| panic!("there is nothing to record"));
        assert!(kept.confirmed && kept.journaled && kept.warnings.is_empty());

        let failed = retain_sandbox(None, || bail!("stop failed"), |_, _| panic!("no id"));
        assert!(!failed.confirmed);
        assert!(failed.warnings[0].starts_with("could not stop the run's sandbox: stop failed"));
    }

    /// A Docker Sandbox executor whose every command is `program`, so a
    /// stop succeeds with `/usr/bin/true` and fails with `/usr/bin/false`.
    #[cfg(unix)]
    fn sandbox_executor(program: &str) -> (Executor, ExecutionHandle) {
        (
            Executor::DockerSandbox {
                command: program.into(),
                template: "default".into(),
                codex_version: "0.144.4".into(),
                claude_template: None,
                claude_version: None,
                gemini_template: None,
                gemini_version: None,
                cpus: 1,
                memory: "1g".into(),
            },
            ExecutionHandle::retained_sandbox("rustgrid-0123456789abcdef0123456789abcdef"),
        )
    }

    /// Runs the retention step against a real journal file with the given
    /// stop program and returns its answer with the journaled executor state.
    #[cfg(unix)]
    fn retention_with(program: &str, journal_writable: bool) -> (Retention, String) {
        use std::os::unix::fs::PermissionsExt;

        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("journal.json");
        let mut journal = RunJournal::create(&path, "run-1", "t-1").unwrap();
        journal
            .record_executor(
                "docker_sandbox",
                "rustgrid-0123456789abcdef0123456789abcdef",
                "created",
            )
            .unwrap();
        // Nothing is sent: journaling the executor state makes no request.
        let api = RustGridClient::for_tests("http://127.0.0.1:9");
        let reporter = Reporter::new(
            &api,
            "run-1",
            Arc::new(AtomicI64::new(1)),
            "t-1",
            1,
            journal,
            root.path(),
        );
        let (executor, handle) = sandbox_executor(program);
        if !journal_writable {
            fs::set_permissions(root.path(), fs::Permissions::from_mode(0o555)).unwrap();
        }

        let retention = retain_sandbox_for_recovery(
            &executor,
            &handle,
            root.path(),
            &reporter,
            "docker_sandbox",
        );

        fs::set_permissions(root.path(), fs::Permissions::from_mode(0o755)).unwrap();
        let saved: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        (
            retention,
            saved["executor"]["state"].as_str().unwrap().to_owned(),
        )
    }

    #[cfg(unix)]
    #[test]
    fn a_stopped_sandbox_is_journaled_as_retained() {
        let (retention, state) = retention_with("/usr/bin/true", true);

        assert!(retention.confirmed && retention.journaled, "{retention:?}");
        assert!(retention.warnings.is_empty(), "{retention:?}");
        assert_eq!(state, "retained");
    }

    #[cfg(unix)]
    #[test]
    fn a_sandbox_whose_stop_failed_is_journaled_as_retain_failed_not_retained() {
        let (retention, state) = retention_with("/usr/bin/false", true);

        assert!(!retention.confirmed, "{retention:?}");
        assert!(retention.journaled, "{retention:?}");
        assert_eq!(state, "retain_failed");
        assert_eq!(retention.warnings.len(), 1);
        assert!(
            retention.warnings[0].starts_with(
                "could not stop sandbox rustgrid-0123456789abcdef0123456789abcdef: could not stop Docker Sandbox"
            ),
            "{retention:?}"
        );
        assert!(!retention.warnings[0].contains("is stopped and kept"));
    }

    #[cfg(unix)]
    #[test]
    fn a_stopped_sandbox_the_journal_refuses_to_record_keeps_the_earlier_state_and_says_so() {
        // SAFETY: geteuid has no preconditions and cannot fail.
        if unsafe { libc::geteuid() } == 0 {
            // Root ignores directory permissions, so nothing would be refused.
            return;
        }
        let (retention, state) = retention_with("/usr/bin/true", false);

        assert!(retention.confirmed, "{retention:?}");
        assert!(!retention.journaled, "{retention:?}");
        assert_eq!(state, "created");
        assert_eq!(retention.warnings.len(), 1);
        assert!(
            retention.warnings[0].contains(&format!(
                "is stopped and kept, and the recovery journal could not record that: could not open the recovery journal's temporary file journal.json.tmp: permission denied (os error {}). The journal holds the state before it",
                libc::EACCES
            )),
            "{retention:?}"
        );
    }

    /// Retention through the real executor on a journal whose writes after
    /// its creation and its `created` record follow `script`. Returns the
    /// answer and the executor state the file holds.
    #[cfg(unix)]
    fn scripted_retention(
        script: &[crate::journal::test_support::Write],
        earlier_failures: usize,
    ) -> (Retention, String) {
        use crate::journal::test_support::{Write, scripted};

        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("journal.json");
        let mut all = vec![Write::Complete, Write::Complete];
        all.extend_from_slice(script);
        let mut journal =
            RunJournal::create_with_store(&path, "run-1", "t-1", scripted(&all)).unwrap();
        journal
            .record_executor(
                "docker_sandbox",
                "rustgrid-0123456789abcdef0123456789abcdef",
                "created",
            )
            .unwrap();
        for _ in 0..earlier_failures {
            journal.record_branch("agent/rg-1").unwrap_err();
        }
        let api = RustGridClient::for_tests("http://127.0.0.1:9");
        let reporter = Reporter::new(
            &api,
            "run-1",
            Arc::new(AtomicI64::new(1)),
            "t-1",
            1,
            journal,
            root.path(),
        );
        let (executor, handle) = sandbox_executor("/usr/bin/true");
        let retention = retain_sandbox_for_recovery(
            &executor,
            &handle,
            root.path(),
            &reporter,
            "docker_sandbox",
        );
        let saved: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        (
            retention,
            saved["executor"]["state"].as_str().unwrap().to_owned(),
        )
    }

    #[cfg(unix)]
    #[test]
    fn the_retention_warning_follows_every_attempt_of_the_record_not_the_last_step() {
        use crate::journal::test_support::Write;

        // The record was renamed into place in attempt 1; attempt 2 stopped
        // before the rename. The record is there, unconfirmed.
        let (retention, state) = scripted_retention(
            &[
                Write::SyncRefused(libc::EINTR),
                Write::OpenRefused(libc::EACCES),
            ],
            0,
        );
        assert_eq!(state, "retained");
        assert!(!retention.journaled);
        let warning = &retention.warnings[0];
        assert!(warning.contains("The recovery journal holds the `retained` record, but the host did not confirm it is durable"), "{warning}");
        assert!(
            warning.contains("could not open the recovery journal's temporary file"),
            "{warning}"
        );
        assert!(
            !warning.contains("The journal holds the state before it"),
            "{warning}"
        );
        assert!(!warning.contains("could not record that"), "{warning}");

        // The reverse order.
        let (retention, state) = scripted_retention(
            &[
                Write::OpenRefused(libc::EAGAIN),
                Write::SyncRefused(libc::EIO),
            ],
            0,
        );
        assert_eq!(state, "retained");
        assert!(
            retention.warnings[0].contains("holds the `retained` record"),
            "{retention:?}"
        );

        // An earlier write is in the file unconfirmed and the record itself
        // was never written: neither "holds the record" nor "the state
        // before it" as if that were confirmed.
        let (retention, state) = scripted_retention(
            &[
                Write::SyncRefused(libc::EIO),
                Write::OpenRefused(libc::EACCES),
            ],
            1,
        );
        assert_eq!(state, "created");
        let warning = &retention.warnings[0];
        assert!(warning.contains("could not record that"), "{warning}");
        assert!(
            warning.ends_with(
                "The journal holds an earlier write that the host did not confirm is durable"
            ),
            "{warning}"
        );
        assert!(
            !warning.contains("holds the `retained` record"),
            "{warning}"
        );

        // After a write that completed, a refused record is the plain case.
        let (retention, state) = scripted_retention(
            &[
                Write::SyncRefused(libc::EINTR),
                Write::Complete,
                Write::OpenRefused(libc::EACCES),
            ],
            0,
        );
        // The retained record itself completed on its second attempt.
        assert_eq!(state, "retained");
        assert!(
            retention.journaled && retention.warnings.is_empty(),
            "{retention:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_retained_record_whose_directory_sync_failed_is_visible_but_not_promised() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("journal.json");
        let mut journal = RunJournal::create_with_store(
            &path,
            "run-1",
            "t-1",
            crate::journal::test_support::unsynced_after(2),
        )
        .unwrap();
        journal
            .record_executor(
                "docker_sandbox",
                "rustgrid-0123456789abcdef0123456789abcdef",
                "created",
            )
            .unwrap();
        let api = RustGridClient::for_tests("http://127.0.0.1:9");
        let reporter = Reporter::new(
            &api,
            "run-1",
            Arc::new(AtomicI64::new(1)),
            "t-1",
            1,
            journal,
            root.path(),
        );
        let (executor, handle) = sandbox_executor("/usr/bin/true");

        let retention = retain_sandbox_for_recovery(
            &executor,
            &handle,
            root.path(),
            &reporter,
            "docker_sandbox",
        );

        assert!(retention.confirmed, "{retention:?}");
        assert!(!retention.journaled, "{retention:?}");
        // The rename happened, so the record is there to read.
        let saved: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(saved["executor"]["state"], "retained");
        assert_eq!(retention.warnings.len(), 1);
        let warning = &retention.warnings[0];
        assert!(
            warning.starts_with(
                "sandbox rustgrid-0123456789abcdef0123456789abcdef is stopped and kept. The recovery journal holds the `retained` record, but the host did not confirm it is durable: could not sync the recovery journal's directory after journal.json was replaced"
            ),
            "{warning}"
        );
        assert!(
            warning.ends_with("the journal may hold this record or the state before it"),
            "{warning}"
        );
        assert!(!warning.contains("could not record that"), "{warning}");
        assert!(
            !warning.contains("The journal holds the state before it"),
            "{warning}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_report_only_terminal_update_that_rustgrid_never_receives_still_returns_and_writes_nothing()
    {
        use std::os::unix::fs::PermissionsExt;

        // SAFETY: geteuid has no preconditions and cannot fail.
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let root = tempfile::tempdir().unwrap();
        fs::set_permissions(root.path(), fs::Permissions::from_mode(0o555)).unwrap();
        let journal_path = root.path().join("run-1").join("journal.json");
        let error =
            anyhow::Error::new(RunJournal::create(&journal_path, "run-1", "t-1").unwrap_err());
        // Every request is refused: RustGrid is told nothing.
        let (api, requests) = crate::api::test_support::run_server(
            (0..5)
                .map(|_| ("403 Forbidden", r#"{"code":"forbidden"}"#.to_owned()))
                .collect(),
        );
        let ticket: Ticket =
            serde_json::from_value(json!({"id": "t-1", "key": "T-1", "title": "Ticket"})).unwrap();

        let reported = report_preparation_failure(
            &api,
            &AgentRun {
                id: "run-1".into(),
                ticket_id: "t-1".into(),
                row_version: 1,
            },
            &ticket,
            Arc::new(AtomicI64::new(1)),
            &journal_path,
            root.path(),
            &error,
        );

        fs::set_permissions(root.path(), fs::Permissions::from_mode(0o755)).unwrap();
        // The attempt is made and its refusal does not replace the journal
        // error the caller returns; no local record of the update exists.
        reported.unwrap();
        let sent: Vec<String> = requests.try_iter().collect();
        assert!(!sent.is_empty());
        assert!(
            sent.iter()
                .any(|request| request.starts_with("PATCH /agent-runs/run-1 ")),
            "{sent:#?}"
        );
        assert_eq!(fs::read_dir(root.path()).unwrap().count(), 0);
        assert!(error.downcast_ref::<JournalError>().is_some());
    }

    #[cfg(unix)]
    #[test]
    fn a_journal_that_cannot_be_created_still_ends_the_run_as_an_infrastructure_failure() {
        use std::os::unix::fs::PermissionsExt;

        // SAFETY: geteuid has no preconditions and cannot fail.
        if unsafe { libc::geteuid() } == 0 {
            // Root ignores directory permissions, so nothing would be refused.
            return;
        }
        let root = tempfile::tempdir().unwrap();
        fs::set_permissions(root.path(), fs::Permissions::from_mode(0o555)).unwrap();
        let journal_path = root.path().join("run-1").join("journal.json");
        let error =
            anyhow::Error::new(RunJournal::create(&journal_path, "run-1", "t-1").unwrap_err());

        let sent = reported_preparation_failure(&journal_path, &error);

        fs::set_permissions(root.path(), fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(fs::read_dir(root.path()).unwrap().count(), 0);
        assert_eq!(sent.len(), 5, "{sent:#?}");
        assert!(
            sent[1].starts_with("POST /agent-runs/run-1/steps "),
            "{}",
            sent[1]
        );
        let step: serde_json::Value =
            serde_json::from_str(sent[1].lines().last().unwrap()).unwrap();
        assert_eq!(step["status"], "failed");
        let details = step.to_string();
        for field in [
            r#""classification":"infrastructure""#.to_owned(),
            r#""cause":"recovery_journal_io""#.to_owned(),
            r#""step":"create_directory""#.to_owned(),
            r#""io_error_kind":"PermissionDenied""#.to_owned(),
            format!(r#""os_error_code":{}"#, libc::EACCES),
        ] {
            assert!(
                details.contains(&field),
                "{field} is missing from {details}"
            );
        }
        // Persistent: the ticket is blocked for a person, not returned to todo.
        assert!(sent[2].contains("RustGrid Agent blocked"), "{}", sent[2]);
        assert!(sent[2].contains("not a code failure"), "{}", sent[2]);
        assert!(sent[4].starts_with("PATCH /agent-runs/run-1 "));
        let run: serde_json::Value = serde_json::from_str(sent[4].lines().last().unwrap()).unwrap();
        assert_eq!(run["status"], "failed");
        assert!(
            sent.iter()
                .all(|request| !request.contains(root.path().to_str().unwrap()))
        );
    }

    /// Ends a run with unsaved changes on a failed gate, against a local bare
    /// remote, a scripted GitHub and a RustGrid that answers `token_response`
    /// to the token request. GitHub shows the new pull request as a draft if
    /// `draft`. The run may publish `allowed` times and then is as
    /// `stopped` says. Returns the error the run ends with, what RustGrid was
    /// sent and the files on the pushed branch, if any.
    fn failed_gate_run(
        token_response: (&'static str, String),
        draft: bool,
        allowed: usize,
        stopped: failed_gate::RunState,
    ) -> Option<(anyhow::Error, Vec<String>, String)> {
        use crate::github::test_support::{http_response, scripted_github};

        let directory = tempfile::tempdir().unwrap();
        let git = |root: &Path, args: &[&str]| crate::command::checked("git", args, root).unwrap();
        let remote = directory.path().join("remote.git");
        let clone = directory.path().join("clone");
        let (remote_path, clone_path) = (remote.to_str().unwrap(), clone.to_str().unwrap());
        git(
            directory.path(),
            &[
                "init",
                "--quiet",
                "--bare",
                "--initial-branch=main",
                remote_path,
            ],
        );
        git(
            directory.path(),
            &["clone", "--quiet", remote_path, clone_path],
        );
        git(&clone, &["config", "user.email", "agent@example.com"]);
        git(&clone, &["config", "user.name", "Agent Test"]);
        git(&clone, &["switch", "--quiet", "-c", "main"]);
        fs::write(clone.join("file.txt"), "base\n").unwrap();
        git(&clone, &["add", "--all"]);
        git(&clone, &["commit", "--quiet", "-m", "base"]);
        git(&clone, &["push", "--quiet", "origin", "main"]);
        git(&clone, &["switch", "--quiet", "-c", "agent/t-1-fix"]);
        fs::write(clone.join("change.txt"), "the change\n").unwrap();

        // The commit is made here, as saving finds it, so its id is known.
        git(&clone, &["add", "--all"]);
        git(&clone, &["commit", "--quiet", "-m", "change"]);
        let commit = git(&clone, &["rev-parse", "HEAD"]);
        let recovery_branch = format!("agent/t-1-fix-failed-gate-{}", &commit[..12]);
        let (github, _github_requests) = scripted_github(vec![
            http_response("200 OK", "", "[]"),
            http_response("200 OK", "", "[]"),
            http_response(
                "201 Created",
                "",
                r#"{"number":9,"html_url":"https://github.com/o/r/pull/9","draft":true}"#,
            ),
            http_response(
                "200 OK",
                "",
                &json!({"draft": draft, "head": {"sha": commit}}).to_string(),
            ),
        ])?;
        let mut responses = vec![token_response];
        responses.extend(vec![
            ("200 OK", r#"{"sequence":1,"data":{}}"#.to_owned());
            8
        ]);
        let (api, requests) = crate::api::test_support::run_server(responses);
        let run = AgentRun {
            id: "run-1".into(),
            ticket_id: "t-1".into(),
            row_version: 1,
        };
        let ticket: Ticket =
            serde_json::from_value(json!({"id": "t-1", "key": "T-1", "title": "Fix"})).unwrap();
        let manifest: ExecutionManifest = serde_json::from_value(json!({
            "manifest_version": 1, "run": {"id": "run-1", "ticket_id": "t-1", "agent_name": "fixture", "input_prompt": "fixture", "metadata": {}},
            "project_id": "p", "project_key": "T", "project_name": "T",
            "ticket_id": "t-1", "ticket_key": "T-1", "ticket_title": "Fix",
            "repository_id": 1, "repository": "o/r",
            "clone_url": "https://example.invalid/o/r.git", "web_base_url": github,
            "installation_id": 1, "execution_policy_sha256": "", "execution_policy": {}
        }))
        .unwrap();
        let journal =
            RunJournal::create(&directory.path().join("journal.json"), "run-1", "t-1").unwrap();
        let reporter = Reporter::new(
            &api,
            "run-1",
            Arc::new(AtomicI64::new(1)),
            "t-1",
            1,
            journal,
            directory.path(),
        );
        let budget = RunBudget::new(
            Box::new(SystemClock::start()),
            TimeBudget::resolve(Duration::from_secs(3600), None, None, None),
            RuleConfig::default(),
            Duration::from_secs(60),
        );
        budget.set_work(WorkTarget {
            root: clone,
            branch: "agent/t-1-fix".into(),
            base_branch: "main".into(),
            baseline: BTreeSet::new(),
            expected_remote: None,
        });

        let left = std::cell::Cell::new(allowed);
        let error = save_failed_gate_work(
            &api,
            &run,
            &manifest,
            &ticket,
            &reporter,
            &budget,
            &AtomicBool::new(true),
            &|| {
                if left.get() == 0 {
                    return stopped;
                }
                left.set(left.get() - 1);
                GOING
            },
            "Gate npm_test failed",
            RunFailure::RepairNeedsAnotherPrompt {
                source: "local quality gates".into(),
                diagnostics: "10 failed".into(),
            }
            .into(),
        );
        let files = crate::command::capture(
            "git",
            ["ls-tree", "-r", "--name-only", &recovery_branch],
            &remote,
        )
        .unwrap()
        .stdout;
        // The journal must not record the unvalidated commit: a recovery
        // would publish it without running the gates again.
        assert!(matches!(
            reporter.recovery_plan().unwrap(),
            RecoveryPlan::Fresh
        ));
        Some((error, requests.try_iter().collect(), files))
    }

    const GOING: failed_gate::RunState = failed_gate::RunState {
        lease_lost: false,
        stopping: false,
        running: true,
        out_of_time: false,
    };

    fn issued_token() -> (&'static str, String) {
        let token = json!({
            "token": "token", "expires_at": "2099-01-01T00:00:00Z", "repository": "o/r",
            "permissions": {"contents": "write", "pull_requests": "write"}
        });
        ("200 OK", token.to_string())
    }

    /// The run was live when saving started and stopped later: before the
    /// token request, before the push, and between the push and the pull
    /// request.
    #[test]
    fn a_run_stopped_while_saving_publishes_nothing_more() {
        let cancelled = failed_gate::RunState {
            running: false,
            ..GOING
        };
        let deadline = failed_gate::RunState {
            out_of_time: true,
            ..GOING
        };
        let lease_lost = failed_gate::RunState {
            lease_lost: true,
            ..GOING
        };
        for stopped in [cancelled, deadline, lease_lost] {
            for allowed in 0..3 {
                // Stopped at once, the first request is the report.
                let first = if allowed == 0 {
                    ("200 OK", r#"{"sequence":1,"data":{}}"#.to_owned())
                } else {
                    issued_token()
                };
                let Some((error, sent, files)) = failed_gate_run(first, true, allowed, stopped)
                else {
                    return;
                };
                let case = format!("{stopped:?} after {allowed}: {error:#}\n{sent:#?}");
                assert_eq!(classify(&error), RunErrorKind::HumanBlocked, "{case}");
                assert!(format!("{error:#}").contains("10 failed"), "{case}");
                assert_eq!(files.contains("change.txt"), allowed == 2, "{case}");
                assert_eq!(
                    error
                        .to_string()
                        .contains("on branch agent/t-1-fix-failed-gate-"),
                    allowed == 2,
                    "{case}"
                );
                assert_eq!(
                    sent.iter().any(|request| request.contains("/github-token")),
                    allowed > 0,
                    "{case}"
                );
                assert!(
                    !sent
                        .iter()
                        .any(|request| request.contains("/external-links")),
                    "{case}"
                );
                // Another worker may hold the run once the lease is lost.
                let step = sent.iter().find(|request| request.contains("/steps "));
                assert_eq!(step.is_some(), !stopped.lease_lost, "{case}");
                if let Some(step) = step {
                    assert_eq!(
                        step.contains(r#""branch":"agent/t-1-fix-failed-gate-"#),
                        allowed == 2,
                        "{case}"
                    );
                }
            }
        }
    }

    #[test]
    fn a_run_that_ends_on_a_failed_gate_links_the_pull_request_with_its_code() {
        let Some((error, sent, files)) = failed_gate_run(issued_token(), true, usize::MAX, GOING)
        else {
            return;
        };

        assert_eq!(
            files.lines().collect::<Vec<_>>(),
            ["change.txt", "file.txt"]
        );
        assert_eq!(classify(&error), RunErrorKind::HumanBlocked);
        assert!(
            error.to_string().contains("https://github.com/o/r/pull/9"),
            "{error:#}"
        );
        assert!(
            sent.iter().any(
                |request| request.starts_with("POST /tickets/t-1/external-links ")
                    && request.contains("https://github.com/o/r/pull/9")
            ),
            "{sent:#?}"
        );
        let step = sent
            .iter()
            .find(|request| request.starts_with("POST /agent-runs/run-1/steps "))
            .unwrap();
        assert!(step.contains("failed-gate-checkpoint-completed"), "{step}");
        assert!(step.contains(r#""status":"completed""#), "{step}");
        // Saving never touches the ticket's status.
        assert!(
            !sent.iter().any(|request| request.starts_with("PATCH ")),
            "{sent:#?}"
        );
    }

    #[test]
    fn a_pull_request_not_confirmed_as_a_draft_is_reported_but_not_linked() {
        let Some((error, sent, files)) = failed_gate_run(issued_token(), false, usize::MAX, GOING)
        else {
            return;
        };

        assert!(files.contains("change.txt"));
        let message = error.to_string();
        assert!(
            message.contains("https://github.com/o/r/pull/9"),
            "{message}"
        );
        assert!(message.contains("did not confirm"), "{message}");
        assert!(
            !sent
                .iter()
                .any(|request| request.contains("/external-links")),
            "{sent:#?}"
        );
        assert!(
            sent.iter()
                .any(|request| request.contains(r#""draft_confirmed":false"#)),
            "{sent:#?}"
        );
    }

    #[test]
    fn a_run_that_cannot_save_its_code_still_reports_the_failed_gate() {
        let refused = ("403 Forbidden", r#"{"code":"forbidden"}"#.to_owned());
        let Some((error, sent, files)) = failed_gate_run(refused, true, usize::MAX, GOING) else {
            return;
        };

        assert_eq!(files, "");
        assert_eq!(classify(&error), RunErrorKind::HumanBlocked);
        let message = format!("{error:#}");
        assert!(message.contains("could not be saved"), "{message}");
        assert!(message.contains("10 failed"), "{message}");
        assert!(
            sent.iter()
                .any(|request| request.contains("failed-gate-checkpoint-failed")
                    && request.contains(r#""status":"failed""#)),
            "{sent:#?}"
        );
    }

    #[test]
    fn a_later_passing_run_removes_only_the_failed_gate_notice() {
        use crate::github::test_support::{http_response, scripted_github};

        let repo = crate::config::RepoConfig {
            owner: "o".into(),
            name: "r".into(),
        };
        let notice = "<!-- rustgrid-agent:failed-gate -->\nfailed\n<!-- /rustgrid-agent:failed-gate -->\n\nFixes it.";
        for (body, requests_expected) in [(notice, 2), ("Fixes it.", 1)] {
            let open =
                json!({"number": 4, "html_url": "https://github.com/o/r/pull/4", "body": body});
            let Some((url, requests)) = scripted_github(vec![
                http_response("200 OK", "", &json!([open]).to_string()),
                http_response("200 OK", "", &open.to_string()),
            ]) else {
                return;
            };
            let github = GitHubClient::new("token", &url).unwrap();
            clear_failed_gate_notice(&github, &repo, "agent/t-1-fix");
            assert_eq!(requests.try_iter().count(), requests_expected, "{body}");
        }
    }

    #[test]
    fn a_new_sandbox_is_registered_for_cleanup_before_the_first_step_that_can_fail() {
        let slot = RefCell::new(None::<ExecutionHandle>);
        let handle = ExecutionHandle::retained_sandbox("rustgrid-new");

        let seen_when_the_step_ran = RefCell::new(None);
        let error = adopt_executor_then(&slot, &handle, |_| {
            seen_when_the_step_ran.replace(
                slot.borrow()
                    .as_ref()
                    .and_then(|h| h.id().map(str::to_owned)),
            );
            anyhow::bail!("the journal could not record the sandbox")
        })
        .unwrap_err();

        assert_eq!(
            error.to_string(),
            "the journal could not record the sandbox"
        );
        // Registered before the failing step ran, and still registered after.
        assert_eq!(
            seen_when_the_step_ran.into_inner().as_deref(),
            Some("rustgrid-new")
        );
        assert_eq!(
            slot.borrow().as_ref().and_then(ExecutionHandle::id),
            Some("rustgrid-new")
        );
    }

    #[test]
    fn gate_stops_for_a_person_link_the_pull_request() {
        let missing = RunFailure::GateEnvironmentMissing {
            gate_id: "npm_test".into(),
            missing: crate::gate_environment::MissingEnvironment {
                signature: "error while loading shared libraries".into(),
                missing: "the shared library `libnss3.so` isn't installed".into(),
                remedy: "install it".into(),
            },
        };
        assert!(gate_failure_needs_pull_request(&missing.into()));
        let declined = RunFailure::ValidationRepairDeclinedChange {
            summary: "No change needed.".into(),
            diagnostics: "npm test failed".into(),
        };
        assert!(gate_failure_needs_pull_request(&declined.into()));
        let exhausted = RunFailure::ValidationRepairsExhausted {
            attempts: 3,
            diagnostics: "npm test failed".into(),
        };
        assert!(!gate_failure_needs_pull_request(&exhausted.into()));
        assert!(!gate_failure_needs_pull_request(&anyhow::anyhow!(
            "disk is read-only"
        )));
    }

    #[test]
    fn a_run_from_a_branch_updates_its_open_pull_request_instead_of_opening_one() {
        use crate::github::test_support::{http_response, scripted_github};
        let existing = r#"[{"number":12,"html_url":"https://github.com/o/r/pull/12","body":"Implements RG-1."}]"#;
        let updated = r#"{"number":12,"html_url":"https://github.com/o/r/pull/12"}"#;
        let Some((url, requests)) = scripted_github(vec![
            http_response("200 OK", "", existing),
            http_response("200 OK", "", updated),
        ]) else {
            return;
        };
        let github = GitHubClient::new("token", &url).unwrap();
        let repo = crate::config::RepoConfig {
            owner: "o".into(),
            name: "r".into(),
        };

        let (pr, existing) = open_or_create_pull_request(
            &github,
            &repo,
            "RG-1: Fix",
            "body",
            "agent/rg-1-fix",
            "main",
        )
        .unwrap();
        assert!(existing);
        assert_eq!(pr.number, 12);
        let lookup = requests.recv().unwrap();
        assert!(
            lookup.starts_with("GET /api/v3/repos/o/r/pulls?state=open&head="),
            "{lookup}"
        );

        let prepared = PreparedStartingPoint {
            requested: StartingPoint {
                branch: Some("agent/rg-1-fix".into()),
                patch_attachment_id: None,
                commit: None,
            },
            branch: "agent/rg-1-fix".into(),
            branch_head: Some("0123456789abcdef0123456789abcdef01234567".into()),
            start_commit: None,
            patch: None,
        };
        refresh_starting_point_section(&github, &repo, &pr, &prepared);
        assert_eq!(
            requests.recv().unwrap(),
            "PATCH /api/v3/repos/o/r/pulls/12 HTTP/1.1"
        );
        // Nothing else was sent: no pull request was created.
        assert!(requests.recv().is_err());
    }

    #[test]
    fn a_no_change_ci_repair_ends_by_the_failure_class() {
        let commit = "0123456789abcdef0123456789abcdef01234567";
        // The explicit line on an infrastructure failure: the pull request
        // waits for review and a person looks at the check.
        let failure = no_change_needed_failure(
            CiFailureClass::Infrastructure,
            "CI",
            commit,
            "The job was cancelled; no test failed.",
        );
        assert!(matches!(
            &failure,
            RunFailure::RequiredCheckNeedsAttention { check, detail }
                if check == "CI" && detail.contains("no code failure")
        ));
        let failure = crate::error::ExecutionFailure::from_anyhow(failure.into());
        assert_eq!(
            failure.failure_kind(),
            crate::error::FailureKind::CiNeedsAttention
        );
        // The explicit line on a code failure: the run is blocked, with its own message.
        let failure =
            no_change_needed_failure(CiFailureClass::Code, "CI", commit, "The test is flaky.");
        assert!(matches!(
            failure,
            RunFailure::CiRepairDeclinedCodeFailure { .. }
        ));
        let message = failure.to_string();
        assert!(message.contains("required GitHub check CI failed on commit 0123456789ab"));
        assert!(message.contains("said no change is needed: The test is flaky."));
        let error: anyhow::Error = failure.into();
        assert_eq!(classify(&error), RunErrorKind::HumanBlocked);
        let failure = crate::error::ExecutionFailure::from_anyhow(error);
        assert_eq!(
            failure.failure_kind(),
            crate::error::FailureKind::HumanIntervention
        );
    }

    #[test]
    fn the_ci_repair_prompt_asks_for_the_explicit_no_change_line() {
        let ticket: Ticket = serde_json::from_value(json!({
            "id": "t-1",
            "key": "RG-1",
            "title": "Fix",
            "status": "in_progress"
        }))
        .unwrap();
        let prompt = ci_repair_prompt(&ticket, "CI", &[], "failure", "");
        assert!(
            prompt.contains("change nothing and end with `RUSTGRID_CI_REPAIR: NO_CHANGE_NEEDED`")
        );
    }

    #[test]
    fn only_gateway_runs_open_the_rustgrid_gateway_host() {
        assert_eq!(
            model_gateway_hosts(true, "https://app.rustgrid.com/api/v1"),
            ["app.rustgrid.com"]
        );
        assert_eq!(
            model_gateway_hosts(true, "https://rustgrid.internal:8443/api/v1"),
            ["rustgrid.internal:8443"]
        );
        assert!(model_gateway_hosts(false, "https://app.rustgrid.com/api/v1").is_empty());
    }

    fn run(id: &str) -> AgentRun {
        AgentRun {
            id: id.into(),
            ticket_id: format!("ticket-{id}"),
            row_version: 0,
        }
    }

    fn verification_job(id: &str) -> VerificationAssignment {
        VerificationAssignment {
            id: id.into(),
            lease_expires_at_unix: i64::MAX,
            server_time_unix: 1,
            deadline: std::time::Instant::now() + Duration::from_secs(3600),
            payload: serde_json::json!({}),
        }
    }

    #[test]
    fn a_worker_without_the_verification_capability_never_starts_verification_jobs() {
        let jobs = vec![verification_job("job-1"), verification_job("job-2")];
        assert!(select_unstarted_verifications(jobs.clone(), &HashSet::new(), false, 4).is_empty());

        let started = HashSet::from(["job-1".to_owned()]);
        let selected = select_unstarted_verifications(jobs, &started, true, 4);
        assert_eq!(
            selected
                .iter()
                .map(|job| job.id.as_str())
                .collect::<Vec<_>>(),
            ["job-2"]
        );
        let jobs = vec![verification_job("job-3"), verification_job("job-4")];
        assert_eq!(
            select_unstarted_verifications(jobs, &HashSet::new(), true, 1).len(),
            1
        );
    }

    #[test]
    fn a_staggered_start_waits_its_delay() {
        let delay = Duration::from_millis(250);
        let started = Instant::now();
        assert!(wait_for_run_start(delay, || (false, false)));
        assert!(started.elapsed() >= delay);
    }

    #[test]
    fn drain_starts_an_already_claimed_run_without_waiting_out_its_stagger() {
        let started = Instant::now();
        let drain_after = Duration::from_millis(150);
        assert!(wait_for_run_start(Duration::from_secs(4), || {
            (false, started.elapsed() >= drain_after)
        }));
        assert!(started.elapsed() >= drain_after);
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn shutdown_aborts_a_stagger_even_if_a_drain_was_requested() {
        let started = Instant::now();
        assert!(!wait_for_run_start(Duration::from_secs(4), || {
            (started.elapsed() >= Duration::from_millis(150), false)
        }));
        assert!(started.elapsed() < Duration::from_secs(2));
        assert!(!wait_for_run_start(Duration::ZERO, || (true, true)));
    }

    #[test]
    fn a_rate_limit_wait_stops_with_the_run_or_its_deadline() {
        let running = Arc::new(AtomicBool::new(true));
        let open = rate_limit_wait_stop(
            Arc::clone(&running),
            Some((
                Instant::now(),
                RunDeadline::fixed(Duration::from_secs(3600)),
            )),
            || (false, false),
        );
        assert!(!open());
        let past_deadline = rate_limit_wait_stop(
            Arc::clone(&running),
            Some((Instant::now(), RunDeadline::fixed(Duration::ZERO))),
            || (false, false),
        );
        assert!(past_deadline());
        let shutting_down = rate_limit_wait_stop(Arc::clone(&running), None, || (true, false));
        assert!(shutting_down());
        // In-flight runs keep riding out 429s through a drain.
        let draining = rate_limit_wait_stop(Arc::clone(&running), None, || (false, true));
        assert!(!draining());
        running.store(false, Ordering::SeqCst);
        assert!(open());
        assert!(draining());
    }

    #[test]
    fn a_runs_calls_ride_out_429s_on_its_budget_until_it_stops_or_passes_its_deadline() {
        // More 429s than the standard attempts, then success: only a client
        // bound to the run's budget gets through.
        let streak = 8;
        let mut responses = vec![crate::api::test_support::too_many_requests(); streak];
        responses.push(("200 OK", r#"{"items":[],"next_sequence":3}"#.to_owned()));
        let (api, _requests) = crate::api::test_support::retrying_server(responses, 0);
        let running = Arc::new(AtomicBool::new(true));
        let (run_api, rate_limits) =
            run_rate_limited_api(&api, Duration::from_secs(900), Arc::clone(&running));
        assert_eq!(
            run_api.progress_events("run-1", 0).unwrap().next_sequence,
            3
        );

        // The budget stops waiting when the run stops...
        running.store(false, Ordering::SeqCst);
        let started = Instant::now();
        assert!(!rate_limits_wait(&rate_limits));
        running.store(true, Ordering::SeqCst);
        // ...and, once bound to it, when the run passes its deadline.
        bind_rate_limits_to_deadline(
            &rate_limits,
            Arc::clone(&running),
            RunDeadline::fixed(Duration::ZERO),
        );
        assert!(!rate_limits_wait(&rate_limits));
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    fn rate_limits_wait(rate_limits: &RateLimitBudget) -> bool {
        rate_limits.wait(Duration::from_secs(30))
    }

    #[test]
    fn runs_started_together_are_spread_out() {
        let lease = Duration::from_secs(900);
        assert_eq!(run_start_stagger(0, lease), Duration::ZERO);
        for index in 1..4 {
            let delay = run_start_stagger(index, lease);
            let floor = Duration::from_millis(RUN_START_STAGGER_MS * index as u64);
            assert!(delay >= floor && delay < floor + Duration::from_secs(1));
        }
    }

    #[test]
    fn a_runs_start_stagger_leaves_most_of_its_lease() {
        let lease = Duration::from_secs(30);
        for index in 1..20 {
            assert!(run_start_stagger(index, lease) <= lease / 6);
        }
    }

    #[test]
    fn assigned_run_selection_never_restarts_a_seen_run_and_respects_capacity() {
        let started = HashSet::from(["run-1".to_owned()]);

        let selected = select_unstarted_assignments(
            vec![run("run-1"), run("run-2"), run("run-3")],
            &started,
            &HashSet::new(),
            1,
        );

        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].id, "run-2");
    }

    #[test]
    fn assigned_run_selection_starts_at_most_one_attempt_per_ticket() {
        let mut duplicate = run("run-2");
        duplicate.ticket_id = "ticket-run-1".into();

        let selected = select_unstarted_assignments(
            vec![run("run-1"), duplicate, run("run-3")],
            &HashSet::new(),
            &HashSet::new(),
            4,
        );

        assert_eq!(selected.len(), 2);
        assert_eq!(selected[0].id, "run-1");
        assert_eq!(selected[1].id, "run-3");
    }

    #[test]
    fn assigned_run_selection_waits_for_the_in_flight_attempt_of_a_ticket() {
        let selected = select_unstarted_assignments(
            vec![run("run-2")],
            &HashSet::new(),
            &HashSet::from(["ticket-run-2".to_owned()]),
            1,
        );

        assert!(selected.is_empty());
    }

    #[test]
    fn assigned_run_selection_starts_a_retry_once_the_previous_attempt_finished() {
        let started = HashSet::from(["run-1".to_owned()]);
        let mut retry = run("run-2");
        retry.ticket_id = "ticket-run-1".into();

        let selected =
            select_unstarted_assignments(vec![run("run-1"), retry], &started, &HashSet::new(), 1);

        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].id, "run-2");
    }

    #[cfg(unix)]
    #[test]
    fn worker_process_lock_rejects_a_second_execution_owner() {
        let directory = tempfile::tempdir().unwrap();
        let first = WorkerProcessLock::acquire_for(directory.path(), "worker-1").unwrap();

        let error = WorkerProcessLock::acquire_for(directory.path(), "worker-1").unwrap_err();
        assert!(error.to_string().contains("already owns worker worker-1"));

        drop(first);
        WorkerProcessLock::acquire_for(directory.path(), "worker-1").unwrap();
    }
}

#[cfg(all(test, unix))]
#[path = "runner_standard_tests.rs"]
mod standard_tests;
