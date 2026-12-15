use std::{
    collections::HashMap,
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::{Duration, Instant},
};

use anyhow::{Result, bail};
use serde_json::{Value, json};

use crate::{
    api::{CiRerunAnswer, RustGridClient, Ticket},
    config::RepoConfig,
    execution::short_sha,
    github::{
        CheckConclusion, CheckRun, CheckStatus, CiFailureClass, GitHubClient, WorkflowFailure,
        WorkflowRun, classify_ci_failure,
    },
    github_retry,
    lifecycle::StepStatus,
    outcome::RunSummary,
    reporting::Reporter,
    run_error::RunFailure,
    token::GitHubTokenManager,
};

/// GitHub registers workflow and check runs within seconds of a push. A required name
/// with nothing on the commit after this window does not exist or is not triggered for
/// the branch, so waiting longer would only hold the run until its timeout.
const WORKFLOW_DISCOVERY_GRACE: Duration = Duration::from_secs(300);

/// GitHub shows a rerun's new attempt within seconds of RustGrid requesting
/// it. A rerun with no new attempt after this window is not coming.
const RERUN_ATTEMPT_GRACE: Duration = Duration::from_secs(300);

/// The step that reports a rerun of a required workflow.
const RERUN_STEP: &str = "required_workflows_rerun";

pub(crate) struct WorkflowRequirements<'a> {
    pub repo: &'a RepoConfig,
    pub web_base_url: &'a str,
    pub commit: &'a str,
    pub required: &'a [String],
    pub timeout: Duration,
    /// The worker's branch: only its own workflow runs are rerun.
    pub branch: &'a str,
    /// The worker's pull request: a rerun is requested only while its head is
    /// still `commit`.
    pub pull_request: u64,
}

/// Asks RustGrid to rerun a workflow run's failed jobs for this agent run. The
/// run's GitHub token only reads Actions, so the backend makes the rerun.
pub(crate) struct CiRerunRequester<'a> {
    pub api: &'a RustGridClient,
    pub run_id: &'a str,
}

impl CiRerunRequester<'_> {
    fn request(&self, workflow_run_id: u64, head_sha: &str) -> CiRerunAnswer {
        self.api
            .request_ci_rerun(self.run_id, workflow_run_id, head_sha)
    }
}

/// The workflow runs RustGrid was asked to rerun during this agent run, keyed by
/// commit and workflow run. It lives for the whole run, so a required workflow
/// is rerun at most once per commit however often the worker waits on it;
/// RustGrid's `ci_rerun_already_requested` answer covers a worker restart.
#[derive(Debug, Default)]
pub(crate) struct CiRerunRecord {
    entries: HashMap<(String, u64), CiRerun>,
}

#[derive(Clone, Debug)]
struct CiRerun {
    check: String,
    /// The workflow run's attempt when the rerun was requested; the rerun is
    /// the first attempt after it.
    attempt: u64,
    requested_at: Instant,
    /// The rerun's step was marked completed or failed.
    resolved: bool,
}

impl CiRerunRecord {
    fn get(&self, commit: &str, workflow_run_id: u64) -> Option<&CiRerun> {
        self.entries.get(&(commit.to_owned(), workflow_run_id))
    }

    fn record(&mut self, commit: &str, workflow_run_id: u64, check: &str, attempt: u64) {
        self.entries
            .entry((commit.to_owned(), workflow_run_id))
            .or_insert_with(|| CiRerun {
                check: check.to_owned(),
                attempt,
                requested_at: Instant::now(),
                resolved: false,
            });
    }

    /// Marks the rerun resolved; true the first time, when its step is reported.
    fn resolve(&mut self, commit: &str, workflow_run_id: u64) -> bool {
        self.entries
            .get_mut(&(commit.to_owned(), workflow_run_id))
            .is_some_and(|rerun| !std::mem::replace(&mut rerun.resolved, true))
    }

    fn checks_for(&self, commit: &str) -> Vec<String> {
        let mut checks = self
            .entries
            .iter()
            .filter(|((rerun_commit, _), _)| rerun_commit == commit)
            .map(|(_, rerun)| rerun.check.clone())
            .collect::<Vec<_>>();
        checks.sort();
        checks.dedup();
        checks
    }
}

pub(crate) fn has_workflows(root: &std::path::Path) -> bool {
    let dir = root.join(".github/workflows");
    if root.join(".github").is_symlink() || dir.is_symlink() {
        return false;
    }
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .any(|entry| {
            entry.file_type().is_ok_and(|kind| kind.is_file())
                && matches!(
                    entry.path().extension().and_then(|e| e.to_str()),
                    Some("yml" | "yaml")
                )
        })
}

pub(crate) fn workflow_wait_limit(
    run: &crate::manifest::ManifestRun,
    policy: Duration,
    elapsed: Duration,
    now: std::time::SystemTime,
    supervisor_remaining: Option<Duration>,
) -> Duration {
    let server_remaining = run.maximum_duration_seconds.map(|seconds| {
        let age = run
            .started_at
            .as_deref()
            .and_then(|v| crate::token::parse_rfc3339_utc(v).ok())
            .and_then(|start| now.duration_since(start).ok())
            .unwrap_or_default();
        Duration::from_secs(seconds).saturating_sub(elapsed.max(age))
    });
    // Leave time to attach the PR and report the terminal result.
    server_remaining
        .into_iter()
        .chain(supervisor_remaining)
        .map(|left| left.saturating_sub(Duration::from_secs(15)))
        .fold(policy, Duration::min)
}

pub(crate) fn wait_for_required_workflows(
    tokens: &GitHubTokenManager<'_>,
    requirements: WorkflowRequirements<'_>,
    rustgrid: &CiRerunRequester<'_>,
    reruns: &mut CiRerunRecord,
    running: &AtomicBool,
    reporter: &Reporter<'_>,
) -> Result<()> {
    if requirements.required.is_empty() {
        return Ok(());
    }
    let started = Instant::now();
    reporter.step(
        "required_workflows",
        StepStatus::Running,
        "Waiting for required GitHub workflows",
        Some(json!({"required": requirements.required})),
    )?;
    // The check whose rerun was the only thing still open at the last poll.
    let mut awaiting_rerun_only = None::<String>;
    loop {
        if !running.load(Ordering::SeqCst) {
            bail!("required workflow wait cancelled");
        }
        if started.elapsed() >= requirements.timeout {
            let seconds = requirements.timeout.as_secs();
            if let Some(check) = awaiting_rerun_only {
                let detail = format!(
                    "Its rerun did not finish within the {seconds}-second wait for required checks."
                );
                reporter.step(
                    RERUN_STEP,
                    StepStatus::Failed,
                    &format!("Required check {check}: {detail}"),
                    Some(json!({"check": check})),
                )?;
                return Err(RunFailure::RequiredCheckNeedsAttention { check, detail }.into());
            }
            return Err(RunFailure::RequiredWorkflowsTimedOut { seconds }.into());
        }
        let token = tokens.token()?;
        let github = GitHubClient::new(&token, requirements.web_base_url)?
            .with_poll_deadline(started.checked_add(requirements.timeout));
        let discovery_closed = started.elapsed()
            >= WORKFLOW_DISCOVERY_GRACE
                .min(requirements.timeout.saturating_sub(Duration::from_secs(5)));
        let poll = poll_required_workflows(
            &github,
            &requirements,
            rustgrid,
            reruns,
            discovery_closed,
            &mut |status, message, details| {
                reporter.step(RERUN_STEP, status, message, Some(details))
            },
        );
        if started.elapsed() >= requirements.timeout {
            continue;
        }
        match poll {
            Ok(Poll::Passed { not_run }) => {
                let mut message = if not_run.is_empty() {
                    "Required GitHub workflows passed".to_owned()
                } else {
                    format!(
                        "Required GitHub checks finished with skipped or neutral results for {}",
                        not_run.join(", ")
                    )
                };
                let rerun = reruns.checks_for(requirements.commit);
                if !rerun.is_empty() {
                    message.push_str(&format!(" after rerunning {}", rerun.join(", ")));
                }
                reporter.step(
                    "required_workflows",
                    StepStatus::Completed,
                    &message,
                    Some(json!({
                        "required": requirements.required,
                        "not_run": not_run,
                        "rerun": rerun,
                        "duration_ms": started.elapsed().as_millis()
                    })),
                )?;
                return Ok(());
            }
            Ok(Poll::Pending { rerun_only }) => awaiting_rerun_only = rerun_only,
            // Polling is bounded by the workflow timeout, so a GitHub hiccup only
            // delays the next observation.
            Err(error) if github_retry::is_transient(&error) => {
                eprintln!("[warning] GitHub unavailable while polling workflows: {error:#}");
            }
            Err(error) => return Err(error),
        }
        pause_between_polls(
            running,
            requirements.timeout.saturating_sub(started.elapsed()),
        )?;
    }
}

/// One observation of the required workflows on the commit.
#[derive(Debug, Eq, PartialEq)]
enum Poll {
    Passed {
        not_run: Vec<String>,
    },
    Pending {
        /// Set when the only open requirement is this check's infrastructure
        /// rerun: no new attempt yet, the new attempt still running, or
        /// RustGrid not yet able to decide on the request.
        rerun_only: Option<String>,
    },
}

/// Observes the required workflows once. A failed requirement ends the wait
/// with a [`RunFailure`]; an infrastructure failure is rerun through RustGrid
/// once per commit and workflow run.
fn poll_required_workflows(
    github: &GitHubClient,
    requirements: &WorkflowRequirements<'_>,
    rustgrid: &CiRerunRequester<'_>,
    reruns: &mut CiRerunRecord,
    discovery_closed: bool,
    rerun_step: &mut dyn FnMut(StepStatus, &str, Value) -> Result<()>,
) -> Result<Poll> {
    let commit = requirements.commit;
    let workflows = github.workflow_runs(requirements.repo, commit)?;
    let needs_check_fallback = requirements
        .required
        .iter()
        .any(|name| latest_workflow_run(&workflows, name).is_none());
    let checks = if needs_check_fallback {
        github.check_runs(requirements.repo, commit)?
    } else {
        Vec::new()
    };
    let mut pending = false;
    let mut rerun_pending = None::<String>;
    let mut absent = Vec::new();
    let mut not_run = Vec::new();
    for name in requirements.required {
        let workflow = latest_workflow_run(&workflows, name);
        let check = latest_check_run(&checks, name);
        let state = workflow
            .map(|run| (&run.status, run.conclusion.as_ref()))
            .or_else(|| check.map(|check| (&check.status, check.conclusion.as_ref())));
        let recorded = workflow.and_then(|run| reruns.get(commit, run.id)).cloned();
        if let (Some(workflow), Some(rerun)) = (workflow, recorded.as_ref())
            && workflow.run_attempt <= rerun.attempt
        {
            // GitHub shows the rerun's new attempt shortly after the request.
            if rerun.requested_at.elapsed() >= RERUN_ATTEMPT_GRACE {
                let detail = format!(
                    "RustGrid accepted a rerun of it, but no new attempt of workflow run {} appeared on GitHub within {} minutes.",
                    workflow.id,
                    RERUN_ATTEMPT_GRACE.as_secs() / 60
                );
                reruns.resolve(commit, workflow.id);
                rerun_step(
                    StepStatus::Failed,
                    &format!("Required check {name}: {detail}"),
                    json!({"check": name, "workflow_run_id": workflow.id}),
                )?;
                return Err(RunFailure::RequiredCheckNeedsAttention {
                    check: name.clone(),
                    detail,
                }
                .into());
            }
            rerun_pending.get_or_insert_with(|| name.clone());
            continue;
        }
        match requirement_outcome(state, discovery_closed) {
            outcome @ (RequirementOutcome::Passed | RequirementOutcome::NotRun) => {
                if let Some(workflow) = workflow
                    && recorded.is_some()
                    && reruns.resolve(commit, workflow.id)
                {
                    rerun_step(
                        StepStatus::Completed,
                        &format!("Required check {name} passed after its rerun"),
                        json!({
                            "check": name,
                            "workflow_run_id": workflow.id,
                            "run_attempt": workflow.run_attempt
                        }),
                    )?;
                }
                if outcome == RequirementOutcome::NotRun {
                    not_run.push(name.clone());
                }
            }
            RequirementOutcome::Absent => absent.push(name.clone()),
            RequirementOutcome::Pending if recorded.is_some() => {
                rerun_pending.get_or_insert_with(|| name.clone());
            }
            RequirementOutcome::Pending => pending = true,
            RequirementOutcome::Failed => {
                let conclusion = state.and_then(|(_, conclusion)| conclusion);
                let fallback = format!(
                    "Required GitHub workflow {name} concluded as {}.",
                    conclusion.map_or("unknown", |value| value.as_str())
                );
                let failure = if let Some(workflow) = workflow {
                    github
                        .workflow_failure_diagnostics(requirements.repo, workflow)
                        .unwrap_or_else(|_| WorkflowFailure {
                            diagnostics: fallback,
                            class: classify_ci_failure(conclusion, &[]),
                        })
                } else {
                    WorkflowFailure {
                        diagnostics: match check {
                            Some(check) => format!("{fallback} Check run id: {}.", check.id),
                            None => fallback,
                        },
                        class: classify_ci_failure(conclusion, &[]),
                    }
                };
                // A run already at a later attempt on the worker's own commit was
                // rerun, by this worker before a restart or by a person.
                let already_rerun =
                    recorded.is_some() || workflow.is_some_and(|run| run.run_attempt > 1);
                let action =
                    failed_requirement_action(failure.class, already_rerun, workflow.is_some());
                if let Some(workflow) = workflow
                    && recorded.is_some()
                    && reruns.resolve(commit, workflow.id)
                {
                    rerun_step(
                        StepStatus::Failed,
                        &format!(
                            "Required check {name} still failed after its rerun ({})",
                            match failure.class {
                                CiFailureClass::Code => "a code failure; sending it to repair",
                                CiFailureClass::Infrastructure => "again with no code failure",
                                CiFailureClass::Other => "for a reason the worker cannot act on",
                            }
                        ),
                        json!({
                            "check": name,
                            "workflow_run_id": workflow.id,
                            "run_attempt": workflow.run_attempt,
                            "conclusion": conclusion.map(CheckConclusion::as_str)
                        }),
                    )?;
                }
                match action {
                    FailedRequirementAction::Repair | FailedRequirementAction::Fail => {
                        return Err(RunFailure::RequiredWorkflowFailed {
                            check: name.clone(),
                            diagnostics: failure.diagnostics,
                            repairable: action == FailedRequirementAction::Repair,
                            class: failure.class,
                        }
                        .into());
                    }
                    FailedRequirementAction::NeedsAttention => {
                        return Err(RunFailure::RequiredCheckNeedsAttention {
                            check: name.clone(),
                            detail: needs_attention_detail(already_rerun, conclusion),
                        }
                        .into());
                    }
                    FailedRequirementAction::Rerun => {
                        let workflow = workflow.expect("only a workflow run is rerun");
                        request_rerun(
                            github,
                            requirements,
                            rustgrid,
                            reruns,
                            name,
                            workflow,
                            conclusion,
                            rerun_step,
                        )?;
                        rerun_pending.get_or_insert_with(|| name.clone());
                    }
                }
            }
        }
    }
    if !absent.is_empty() {
        return Err(RunFailure::RequiredCheckNeedsAttention {
            check: absent.join(", "),
            detail: "No matching workflow or external check appeared on this commit. Verify the configured names, branch triggers and check provider.".into(),
        }.into());
    }
    if pending {
        return Ok(Poll::Pending { rerun_only: None });
    }
    if rerun_pending.is_some() {
        return Ok(Poll::Pending {
            rerun_only: rerun_pending,
        });
    }
    Ok(Poll::Passed { not_run })
}

/// Asks RustGrid to rerun an infrastructure failure, after checking locally that
/// the run is this pull request's current head. `Ok` means wait for the new
/// attempt, or ask again on the next poll; anything that stops the wait for a
/// person is an `Err`.
#[allow(clippy::too_many_arguments)]
fn request_rerun(
    github: &GitHubClient,
    requirements: &WorkflowRequirements<'_>,
    rustgrid: &CiRerunRequester<'_>,
    reruns: &mut CiRerunRecord,
    name: &str,
    workflow: &WorkflowRun,
    conclusion: Option<&CheckConclusion>,
    rerun_step: &mut dyn FnMut(StepStatus, &str, Value) -> Result<()>,
) -> Result<()> {
    let commit = requirements.commit;
    let conclusion = conclusion.map_or("unknown", CheckConclusion::as_str);
    let details = json!({
        "check": name,
        "workflow_run_id": workflow.id,
        "run_attempt": workflow.run_attempt,
        "conclusion": conclusion,
        "commit": commit
    });
    let mut stop = |detail: String| -> Result<()> {
        rerun_step(
            StepStatus::Failed,
            &format!("Required check {name} was not rerun: {detail}"),
            details.clone(),
        )?;
        Err(RunFailure::RequiredCheckNeedsAttention {
            check: name.to_owned(),
            detail,
        }
        .into())
    };
    let repository = format!("{}/{}", requirements.repo.owner, requirements.repo.name);
    let own_run = workflow.head_sha.as_deref() == Some(commit)
        && workflow.head_branch.as_deref() == Some(requirements.branch)
        && workflow
            .head_repository
            .as_ref()
            .is_some_and(|head| head.full_name.eq_ignore_ascii_case(&repository));
    if !own_run {
        return stop(format!(
            "It was {conclusion} with no code failure, but workflow run {} is not from branch {} of {repository} at commit {}, so the worker did not ask to rerun it.",
            workflow.id,
            requirements.branch,
            short_sha(commit)
        ));
    }
    match github.pull_request_head_sha(requirements.repo, requirements.pull_request) {
        Ok(head) if head.eq_ignore_ascii_case(commit) => {}
        Ok(head) => {
            return stop(stale_head_detail(commit, Some(&head)));
        }
        Err(error) if github_retry::is_transient(&error) => {
            eprintln!(
                "[warning] could not read pull request #{} before a CI rerun; trying again on the next poll: {error:#}",
                requirements.pull_request
            );
            return Ok(());
        }
        Err(error) => {
            return stop(format!(
                "It was {conclusion} with no code failure, and the worker could not confirm pull request #{} still points at commit {}: {error:#}",
                requirements.pull_request,
                short_sha(commit)
            ));
        }
    }
    match rustgrid.request(workflow.id, commit) {
        answer @ (CiRerunAnswer::Requested | CiRerunAnswer::AlreadyRequested) => {
            reruns.record(commit, workflow.id, name, workflow.run_attempt);
            rerun_step(
                StepStatus::Running,
                &if answer == CiRerunAnswer::Requested {
                    format!(
                        "Required check {name} was {conclusion} with no code failure; RustGrid is rerunning its failed jobs once instead of starting the coding agent"
                    )
                } else {
                    format!(
                        "Required check {name} was {conclusion} with no code failure; RustGrid already reran it for this commit, waiting for its new attempt"
                    )
                },
                details,
            )?;
            Ok(())
        }
        CiRerunAnswer::StaleHead => stop(stale_head_detail(commit, None)),
        CiRerunAnswer::Refused { code } => stop(format!(
            "It was {conclusion} with no code failure, and RustGrid declined to rerun it ({code})."
        )),
        CiRerunAnswer::Unavailable { status, detail } => stop(format!(
            "It was {conclusion} with no code failure, and RustGrid could not rerun it ({}). RustGrid reruns CI from version RUSTGRID-87 on; rerun the check on GitHub. {detail}",
            status.map_or_else(
                || "no response".to_owned(),
                |status| format!("HTTP {status}")
            )
        )),
        // Not a decision: nothing is recorded, and the next poll asks again.
        CiRerunAnswer::RetryLater { detail } => {
            eprintln!(
                "[warning] RustGrid could not take the CI rerun request for {name} yet; asking again on the next poll: {detail}"
            );
            Ok(())
        }
    }
}

fn stale_head_detail(commit: &str, head: Option<&str>) -> String {
    format!(
        "The pull request's head moved off commit {}{}, so the worker stopped waiting on that commit's checks and did not rerun them. Review the pull request at its new head.",
        short_sha(commit),
        head.map(|head| format!(" to {}", short_sha(head)))
            .unwrap_or_default()
    )
}

fn pause_between_polls(running: &AtomicBool, remaining: Duration) -> Result<()> {
    let start = Instant::now();
    let delay = remaining.min(Duration::from_secs(5));
    while start.elapsed() < delay {
        if !running.load(Ordering::SeqCst) {
            bail!("required workflow wait cancelled");
        }
        thread::sleep(Duration::from_millis(250).min(delay.saturating_sub(start.elapsed())));
    }
    Ok(())
}

#[derive(Debug, Eq, PartialEq)]
enum RequirementOutcome {
    Passed,
    /// Completed without running its work (`skipped`/`neutral`), e.g. CI whose jobs are
    /// gated on a `run-ci` PR label. Not a failure: nothing was checked.
    NotRun,
    /// Nothing registered on the commit within the discovery grace window.
    Absent,
    Pending,
    Failed,
}

fn requirement_outcome(
    state: Option<(&CheckStatus, Option<&CheckConclusion>)>,
    discovery_closed: bool,
) -> RequirementOutcome {
    match state {
        Some((status, conclusion)) if status.is_completed() => match conclusion {
            Some(value) if value.is_success() => RequirementOutcome::Passed,
            Some(value) if value.did_not_run() => RequirementOutcome::NotRun,
            _ => RequirementOutcome::Failed,
        },
        Some(_) => RequirementOutcome::Pending,
        None if discovery_closed => RequirementOutcome::Absent,
        None => RequirementOutcome::Pending,
    }
}

/// What the worker does about a required check that did not pass.
#[derive(Debug, Eq, PartialEq)]
enum FailedRequirementAction {
    /// The coding agent repairs the code.
    Repair,
    /// Ask RustGrid to rerun the workflow run's failed jobs once and wait for
    /// the new attempt.
    Rerun,
    /// The pull request stays open; a person looks at the check.
    NeedsAttention,
    /// Fail the run.
    Fail,
}

fn failed_requirement_action(
    class: CiFailureClass,
    already_rerun: bool,
    is_workflow_run: bool,
) -> FailedRequirementAction {
    match class {
        // A real failure goes to the agent, after a rerun too; the CI repair
        // counter bounds it.
        CiFailureClass::Code => FailedRequirementAction::Repair,
        CiFailureClass::Infrastructure if already_rerun => FailedRequirementAction::NeedsAttention,
        CiFailureClass::Infrastructure if is_workflow_run => FailedRequirementAction::Rerun,
        CiFailureClass::Infrastructure => FailedRequirementAction::NeedsAttention,
        CiFailureClass::Other => FailedRequirementAction::Fail,
    }
}

fn needs_attention_detail(already_rerun: bool, conclusion: Option<&CheckConclusion>) -> String {
    let conclusion = conclusion.map_or("unknown", CheckConclusion::as_str);
    if already_rerun {
        format!(
            "It still concluded as {conclusion} with no code failure after its failed jobs were rerun once."
        )
    } else {
        format!(
            "It concluded as {conclusion} with no code failure, and it is not a GitHub Actions workflow run that can be rerun."
        )
    }
}

fn latest_check_run<'a>(checks: &'a [CheckRun], name: &str) -> Option<&'a CheckRun> {
    checks
        .iter()
        .filter(|check| check.name.eq_ignore_ascii_case(name))
        .max_by(|a, b| {
            let a_time = a
                .completed_at
                .as_deref()
                .or(a.started_at.as_deref())
                .unwrap_or("");
            let b_time = b
                .completed_at
                .as_deref()
                .or(b.started_at.as_deref())
                .unwrap_or("");
            (a_time, a.id).cmp(&(b_time, b.id))
        })
}

fn latest_workflow_run<'a>(runs: &'a [WorkflowRun], requirement: &str) -> Option<&'a WorkflowRun> {
    runs.iter()
        .filter(|run| workflow_matches(run, requirement))
        .max_by(|a, b| {
            let a_time = a
                .updated_at
                .as_deref()
                .or(a.created_at.as_deref())
                .unwrap_or("");
            let b_time = b
                .updated_at
                .as_deref()
                .or(b.created_at.as_deref())
                .unwrap_or("");
            (a.run_attempt, a_time, a.id).cmp(&(b.run_attempt, b_time, b.id))
        })
}

fn workflow_matches(run: &WorkflowRun, requirement: &str) -> bool {
    let requirement = requirement.trim();
    if run.name.eq_ignore_ascii_case(requirement) || run.path.eq_ignore_ascii_case(requirement) {
        return true;
    }
    let path = std::path::Path::new(&run.path);
    path.file_name()
        .and_then(|value| value.to_str())
        .is_some_and(|value| value.eq_ignore_ascii_case(requirement))
        || path
            .file_stem()
            .and_then(|value| value.to_str())
            .is_some_and(|value| value.eq_ignore_ascii_case(requirement))
}

pub(crate) fn pull_request_body(
    ticket: &Ticket,
    run_id: &str,
    quality_gate: &str,
    stale_branch: Option<&str>,
    validation_note: Option<&str>,
) -> String {
    let not_validated = validation_note
        .map(|note| format!("- {note}\n"))
        .unwrap_or_default();
    let mut body = format!(
        "Implements RustGrid ticket **{}**.\n\n{}\n\n### Verification\n\n- `{}`\n{}\nRustGrid agent run: `{}`\n",
        ticket.key,
        ticket
            .description
            .as_deref()
            .unwrap_or("No description provided."),
        quality_gate,
        not_validated,
        run_id
    );
    if let Some(stale) = stale_branch {
        body.push_str(&stale_branch_note(stale));
    }
    body
}

fn stale_branch_note(stale: &str) -> String {
    format!(
        "\n### Stale branch\n\nBranch `{stale}` already existed from an earlier run. This run started from a fresh branch off the base, so nothing on `{stale}` is part of this change. Review that branch and close it, or its pull request, if it is no longer needed.\n"
    )
}

pub(crate) fn print_summary(summary: &RunSummary, gate: &str) {
    println!("\nRun complete\n");
    println!("  Ticket:       {}", summary.ticket_key);
    if let Some(operation) = &summary.direct_operation_summary {
        println!("  Operation:    {operation}");
        return;
    }
    println!("  Branch:       {}", summary.branch);
    if let Some(stale) = &summary.stale_branch {
        println!("  Stale branch: {stale} (left as is; not part of this run)");
    }
    if let Some(starting_point) = &summary.starting_point {
        println!("  Started from: {starting_point}");
    }
    println!("  Commit:       {}", summary.commit);
    println!("  Quality gate: passed ({gate})");
    if let Some(note) = &summary.validation_note {
        println!("  Validation:   {note}");
    }
    println!("  Pull request: {}", summary.pull_request_url);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn infrastructure_failures_are_rerun_once_and_code_failures_repaired() {
        use FailedRequirementAction::*;
        assert_eq!(
            failed_requirement_action(CiFailureClass::Infrastructure, false, true),
            Rerun
        );
        assert_eq!(
            failed_requirement_action(CiFailureClass::Infrastructure, true, true),
            NeedsAttention
        );
        assert_eq!(
            failed_requirement_action(CiFailureClass::Infrastructure, false, false),
            NeedsAttention,
            "a plain check run cannot be rerun through Actions"
        );
        assert_eq!(
            failed_requirement_action(CiFailureClass::Code, false, true),
            Repair
        );
        assert_eq!(
            failed_requirement_action(CiFailureClass::Code, true, true),
            Repair,
            "a real failure after a rerun goes back to the agent"
        );
        assert_eq!(
            failed_requirement_action(CiFailureClass::Other, false, true),
            Fail
        );
        assert!(
            needs_attention_detail(true, Some(&CheckConclusion::Cancelled))
                .contains("still concluded as cancelled with no code failure after")
        );
    }

    use crate::github::test_support::{http_response, scripted_github};

    const COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";
    const OTHER_COMMIT: &str = "89abcdef0123456789abcdef0123456789abcdef";
    const BRANCH: &str = "agent/rg-1-fix";

    fn ok(body: &str) -> String {
        http_response("200 OK", "", body)
    }

    fn workflow_runs(attempt: u64, status: &str, conclusion: Option<&str>) -> String {
        ok(&json!({"workflow_runs": [{
            "id": 11,
            "name": "CI",
            "path": ".github/workflows/ci.yml",
            "status": status,
            "conclusion": conclusion,
            "run_attempt": attempt,
            "head_sha": COMMIT,
            "head_branch": BRANCH,
            "head_repository": {"full_name": "o/r"}
        }]})
        .to_string())
    }

    fn jobs(conclusion: &str) -> String {
        ok(&json!({"jobs": [{
            "id": 21,
            "name": "test (macos)",
            "status": "completed",
            "conclusion": conclusion,
            "steps": []
        }]})
        .to_string())
    }

    /// A required workflow whose only job was cancelled before writing a log.
    fn cancelled_poll(attempt: u64) -> Vec<String> {
        vec![
            workflow_runs(attempt, "completed", Some("failure")),
            jobs("cancelled"),
            http_response("404 Not Found", "", r#"{"message":"Not Found"}"#),
        ]
    }

    /// A required workflow whose job ran and failed a test.
    fn code_failure_poll(attempt: u64) -> Vec<String> {
        vec![
            workflow_runs(attempt, "completed", Some("failure")),
            jobs("failure"),
            http_response("200 OK", "", "test result: FAILED. 1 failed"),
        ]
    }

    fn pull_request_head(sha: &str) -> String {
        ok(&json!({"number": 7, "head": {"sha": sha}}).to_string())
    }

    fn rustgrid_answer(status: &str, body: &str) -> String {
        http_response(status, "", body)
    }

    struct Polled {
        result: Result<Poll>,
        github: Vec<String>,
        rustgrid: Vec<String>,
        steps: Vec<(&'static str, String)>,
    }

    /// One poll against scripted GitHub and RustGrid servers. `None` when the
    /// sandbox forbids local ports.
    fn poll(
        github_responses: Vec<String>,
        rustgrid_responses: Vec<String>,
        reruns: &mut CiRerunRecord,
    ) -> Option<Polled> {
        poll_at(github_responses, rustgrid_responses, reruns, false)
    }

    fn poll_at(
        github_responses: Vec<String>,
        rustgrid_responses: Vec<String>,
        reruns: &mut CiRerunRecord,
        closed: bool,
    ) -> Option<Polled> {
        let (github_url, github_requests) = scripted_github(github_responses)?;
        let (rustgrid_url, rustgrid_requests) = scripted_github(rustgrid_responses)?;
        let github = GitHubClient::new("token", &github_url).unwrap();
        let api = RustGridClient::for_tests(&rustgrid_url);
        let repo = RepoConfig {
            owner: "o".into(),
            name: "r".into(),
        };
        let required = vec!["CI".to_owned()];
        let requirements = WorkflowRequirements {
            repo: &repo,
            web_base_url: &github_url,
            commit: COMMIT,
            required: &required,
            timeout: Duration::from_secs(60),
            branch: BRANCH,
            pull_request: 7,
        };
        let requester = CiRerunRequester {
            api: &api,
            run_id: "run-1",
        };
        let mut steps = Vec::new();
        let result = poll_required_workflows(
            &github,
            &requirements,
            &requester,
            reruns,
            closed,
            &mut |status, message, _| {
                steps.push((status.as_str(), message.to_owned()));
                Ok(())
            },
        );
        Some(Polled {
            result,
            github: github_requests.try_iter().collect(),
            rustgrid: rustgrid_requests.try_iter().collect(),
            steps,
        })
    }

    fn rerun_requested(reruns: &mut CiRerunRecord) -> Option<()> {
        let mut github = cancelled_poll(1);
        github.push(pull_request_head(COMMIT));
        let polled = poll(
            github,
            vec![rustgrid_answer(
                "202 Accepted",
                r#"{"status":"requested","workflow_run_id":11}"#,
            )],
            reruns,
        )?;
        assert_eq!(
            polled.result.unwrap(),
            Poll::Pending {
                rerun_only: Some("CI".into())
            }
        );
        assert_eq!(
            polled.rustgrid,
            vec!["POST /agent-runs/run-1/ci-reruns HTTP/1.1".to_owned()]
        );
        assert!(polled.github[3].starts_with("GET /api/v3/repos/o/r/pulls/7 "));
        assert_eq!(polled.steps[0].0, "running");
        Some(())
    }

    #[test]
    fn discovery_without_actions_requires_an_external_result() {
        let dir = tempfile::tempdir().unwrap();
        assert!(!has_workflows(dir.path()));
        let folder = dir.path().join(".github/workflows");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("ci.yaml"), "").unwrap();
        assert!(has_workflows(dir.path()));
        let observe = |checks: &str, closed| {
            poll_at(
                vec![ok(r#"{"workflow_runs":[]}"#), ok(checks)],
                vec![],
                &mut CiRerunRecord::default(),
                closed,
            )
        };
        let empty = r#"{"check_runs":[]}"#;
        let Some(first) = observe(empty, false) else {
            return;
        };
        assert!(matches!(first.result.unwrap(), Poll::Pending { .. }));
        assert!(needs_attention(observe(empty, true).unwrap().result).contains("No matching"));
        let external =
            r#"{"check_runs":[{"id":42,"name":"CI","status":"completed","conclusion":"success"}]}"#;
        assert_eq!(
            observe(external, true).unwrap().result.unwrap(),
            Poll::Passed { not_run: vec![] }
        );
    }

    #[test]
    fn check_wait_respects_server_and_local_deadlines() {
        let mut run: crate::manifest::ManifestRun =
            serde_json::from_str(r#"{"id":"r","ticket_id":"t"}"#).unwrap();
        let now = crate::token::parse_rfc3339_utc("2026-12-15T00:03:00Z").unwrap();
        let secs = Duration::from_secs;
        let wait = |r: &crate::manifest::ManifestRun, elapsed, cap| {
            workflow_wait_limit(r, secs(300), secs(elapsed), now, cap)
        };
        assert_eq!(wait(&run, 100, None), secs(300));
        run.maximum_duration_seconds = Some(300);
        run.started_at = Some("2026-12-15T00:00:00Z".into());
        assert_eq!(wait(&run, 100, None), secs(105));
        assert_eq!(wait(&run, 200, None), secs(85));
        assert_eq!(wait(&run, 200, Some(secs(28))), secs(13));
        assert_eq!(wait(&run, 299, None), Duration::ZERO);
    }

    fn needs_attention(result: Result<Poll>) -> String {
        let error = result.unwrap_err();
        match error.downcast_ref::<RunFailure>() {
            Some(RunFailure::RequiredCheckNeedsAttention { check, detail }) => {
                assert_eq!(check, "CI");
                detail.clone()
            }
            other => panic!("expected needs attention, got {other:?}"),
        }
    }

    #[test]
    fn a_cancelled_check_is_rerun_through_rustgrid_and_its_new_attempt_passes() {
        let mut reruns = CiRerunRecord::default();
        let Some(()) = rerun_requested(&mut reruns) else {
            return;
        };
        // GitHub has not shown the new attempt yet: wait, without asking again.
        let polled = poll(cancelled_poll(1)[..1].to_vec(), vec![], &mut reruns).unwrap();
        assert_eq!(
            polled.result.unwrap(),
            Poll::Pending {
                rerun_only: Some("CI".into())
            }
        );
        assert!(polled.rustgrid.is_empty());
        let polled = poll(
            vec![workflow_runs(2, "completed", Some("success"))],
            vec![],
            &mut reruns,
        )
        .unwrap();
        assert_eq!(polled.result.unwrap(), Poll::Passed { not_run: vec![] });
        assert!(polled.rustgrid.is_empty());
        assert_eq!(
            polled.steps,
            vec![(
                "completed",
                "Required check CI passed after its rerun".into()
            )]
        );
        assert_eq!(reruns.checks_for(COMMIT), vec!["CI".to_owned()]);
    }

    #[test]
    fn a_rerun_cancelled_again_needs_attention() {
        let mut reruns = CiRerunRecord::default();
        let Some(()) = rerun_requested(&mut reruns) else {
            return;
        };
        let polled = poll(cancelled_poll(2), vec![], &mut reruns).unwrap();
        assert!(needs_attention(polled.result).contains("after its failed jobs were rerun once"));
        assert!(
            polled.rustgrid.is_empty(),
            "a check is rerun once per commit"
        );
        assert_eq!(polled.steps[0].0, "failed");
    }

    #[test]
    fn a_code_failure_after_a_rerun_goes_to_repair() {
        let mut reruns = CiRerunRecord::default();
        let Some(()) = rerun_requested(&mut reruns) else {
            return;
        };
        let polled = poll(code_failure_poll(2), vec![], &mut reruns).unwrap();
        match polled.result.unwrap_err().downcast_ref::<RunFailure>() {
            Some(RunFailure::RequiredWorkflowFailed {
                check,
                repairable: true,
                class: CiFailureClass::Code,
                diagnostics,
            }) => {
                assert_eq!(check, "CI");
                assert!(diagnostics.contains("1 failed"));
            }
            other => panic!("expected a repair, got {other:?}"),
        }
        assert_eq!(polled.steps[0].0, "failed");
    }

    #[test]
    fn the_rerun_record_outlives_one_wait_on_the_same_commit() {
        let mut reruns = CiRerunRecord::default();
        let Some(()) = rerun_requested(&mut reruns) else {
            return;
        };
        // A later wait on the same commit (after a repair that changed
        // nothing) sees the old attempt still red and must not ask again.
        for _ in 0..2 {
            let polled = poll(cancelled_poll(1)[..1].to_vec(), vec![], &mut reruns).unwrap();
            assert!(matches!(polled.result.unwrap(), Poll::Pending { .. }));
            assert!(polled.rustgrid.is_empty());
        }
        // A worker that restarted has no record, but the run's later attempt
        // shows it was rerun already.
        let mut restarted = CiRerunRecord::default();
        let polled = poll(cancelled_poll(2), vec![], &mut restarted).unwrap();
        assert!(needs_attention(polled.result).contains("rerun once"));
        assert!(polled.rustgrid.is_empty());
    }

    #[test]
    fn a_rerun_already_requested_is_treated_as_rerun() {
        let mut reruns = CiRerunRecord::default();
        let mut github = cancelled_poll(1);
        github.push(pull_request_head(COMMIT));
        let Some(polled) = poll(
            github,
            vec![rustgrid_answer(
                "409 Conflict",
                r#"{"error":{"code":"ci_rerun_already_requested","message":"already rerun"}}"#,
            )],
            &mut reruns,
        ) else {
            return;
        };
        assert!(matches!(polled.result.unwrap(), Poll::Pending { .. }));
        assert_eq!(polled.rustgrid.len(), 1);
        let polled = poll(cancelled_poll(2), vec![], &mut reruns).unwrap();
        needs_attention(polled.result);
        assert!(polled.rustgrid.is_empty());
    }

    #[test]
    fn a_stale_head_stops_the_wait_without_a_rerun() {
        // RustGrid finds the pull request's head moved.
        let mut github = cancelled_poll(1);
        github.push(pull_request_head(COMMIT));
        let Some(polled) = poll(
            github,
            vec![rustgrid_answer(
                "409 Conflict",
                r#"{"code":"ci_rerun_stale_head"}"#,
            )],
            &mut CiRerunRecord::default(),
        ) else {
            return;
        };
        assert!(needs_attention(polled.result).contains("head moved off commit 0123456789ab"));
        // The worker sees it first and does not ask RustGrid.
        let mut github = cancelled_poll(1);
        github.push(pull_request_head(OTHER_COMMIT));
        let polled = poll(github, vec![], &mut CiRerunRecord::default()).unwrap();
        assert!(needs_attention(polled.result).contains("to 89abcdef0123"));
        assert!(polled.rustgrid.is_empty());
    }

    #[test]
    fn a_run_from_another_branch_or_a_fork_is_not_rerun() {
        let fork = ok(&json!({"workflow_runs": [{
            "id": 11,
            "name": "CI",
            "path": ".github/workflows/ci.yml",
            "status": "completed",
            "conclusion": "failure",
            "run_attempt": 1,
            "head_sha": COMMIT,
            "head_branch": BRANCH,
            "head_repository": {"full_name": "someone/r"}
        }]})
        .to_string());
        let Some(polled) = poll(
            vec![
                fork,
                jobs("cancelled"),
                http_response("404 Not Found", "", "{}"),
            ],
            vec![],
            &mut CiRerunRecord::default(),
        ) else {
            return;
        };
        assert!(needs_attention(polled.result).contains("is not from branch"));
        assert!(polled.rustgrid.is_empty());
    }

    #[test]
    fn rustgrid_refusals_and_old_backends_need_attention() {
        for (status, body, expected) in [
            (
                "409 Conflict",
                r#"{"code":"ci_rerun_not_applicable"}"#,
                "declined to rerun it (ci_rerun_not_applicable)",
            ),
            (
                "404 Not Found",
                r#"{"error":"not found"}"#,
                "RustGrid could not rerun it (HTTP 404)",
            ),
            (
                "403 Forbidden",
                r#"{"code":"forbidden"}"#,
                "RustGrid could not rerun it (HTTP 403)",
            ),
        ] {
            let mut github = cancelled_poll(1);
            github.push(pull_request_head(COMMIT));
            let Some(polled) = poll(
                github,
                vec![rustgrid_answer(status, body)],
                &mut CiRerunRecord::default(),
            ) else {
                return;
            };
            let detail = needs_attention(polled.result);
            assert!(detail.contains(expected), "{status}: {detail}");
            assert_eq!(polled.rustgrid.len(), 1, "{status} is not retried");
            assert_eq!(polled.steps.last().unwrap().0, "failed");
        }
    }

    #[test]
    fn an_unavailable_rustgrid_is_asked_again_on_the_next_poll() {
        let mut reruns = CiRerunRecord::default();
        let unavailable = || {
            rustgrid_answer(
                "503 Service Unavailable",
                r#"{"code":"service_unavailable"}"#,
            )
        };
        let mut github = cancelled_poll(1);
        github.push(pull_request_head(COMMIT));
        // The client retries a 503 once with the same idempotency key.
        let Some(polled) = poll(github, vec![unavailable(), unavailable()], &mut reruns) else {
            return;
        };
        assert_eq!(
            polled.result.unwrap(),
            Poll::Pending {
                rerun_only: Some("CI".into())
            }
        );
        assert_eq!(polled.rustgrid.len(), 2);
        assert!(reruns.checks_for(COMMIT).is_empty(), "no decision was made");
        assert!(polled.steps.is_empty());
        let Some(()) = rerun_requested(&mut reruns) else {
            return;
        };
    }

    #[test]
    fn a_rerun_whose_new_attempt_never_appears_needs_attention() {
        let mut reruns = CiRerunRecord::default();
        let Some(()) = rerun_requested(&mut reruns) else {
            return;
        };
        for rerun in reruns.entries.values_mut() {
            rerun.requested_at = Instant::now()
                .checked_sub(RERUN_ATTEMPT_GRACE)
                .expect("the clock is past the grace window");
        }
        let polled = poll(cancelled_poll(1)[..1].to_vec(), vec![], &mut reruns).unwrap();
        assert!(needs_attention(polled.result).contains("no new attempt of workflow run 11"));
        assert_eq!(polled.steps[0].0, "failed");
    }

    #[test]
    fn pull_request_body_marks_the_stale_branch() {
        let ticket: Ticket = serde_json::from_value(serde_json::json!({
            "id": "ticket-1",
            "key": "RG-1",
            "title": "Fix it",
            "description": "Do the thing.",
        }))
        .unwrap();
        let plain = pull_request_body(&ticket, "run-2", "cargo test", None, None);
        assert!(!plain.contains("Stale branch"));
        assert!(!plain.contains("Not validated"));
        let marked = pull_request_body(
            &ticket,
            "run-2",
            "cargo test",
            Some("agent/rg-1-fix-it"),
            None,
        );
        assert!(marked.starts_with(&plain));
        assert!(marked.contains("### Stale branch"));
        assert!(marked.contains("`agent/rg-1-fix-it`"));
    }

    #[test]
    fn pull_request_body_states_validation_was_not_run() {
        let ticket: Ticket = serde_json::from_value(serde_json::json!({
            "id": "ticket-1",
            "key": "ADD-549",
            "title": "Fix e2e",
            "description": "Fix the spec.",
        }))
        .unwrap();
        let note = "Not validated: no browser on RustGrid Cloud. No worker quality gate exercises `e2e/task-quality-gates.pw.ts`.";
        let body = pull_request_body(&ticket, "run-1", "npm test", None, Some(note));
        assert!(body.contains(&format!("### Verification\n\n- `npm test`\n- {note}\n")));
        assert!(body.contains("RustGrid agent run: `run-1`"));
    }

    #[test]
    fn skipped_or_neutral_required_workflow_is_not_a_failure() {
        let completed = CheckStatus::Completed;
        for conclusion in [CheckConclusion::Skipped, CheckConclusion::Neutral] {
            for discovery_closed in [false, true] {
                assert_eq!(
                    requirement_outcome(Some((&completed, Some(&conclusion))), discovery_closed),
                    RequirementOutcome::NotRun
                );
            }
        }
    }

    #[test]
    fn required_workflow_outcomes() {
        let completed = CheckStatus::Completed;
        assert_eq!(
            requirement_outcome(Some((&completed, Some(&CheckConclusion::Success))), false),
            RequirementOutcome::Passed
        );
        for conclusion in [
            CheckConclusion::Failure,
            CheckConclusion::Cancelled,
            CheckConclusion::TimedOut,
            CheckConclusion::Unknown("action_required".into()),
        ] {
            assert_eq!(
                requirement_outcome(Some((&completed, Some(&conclusion))), false),
                RequirementOutcome::Failed
            );
        }
        assert_eq!(
            requirement_outcome(Some((&completed, None)), false),
            RequirementOutcome::Failed
        );
        assert_eq!(
            requirement_outcome(None, false),
            RequirementOutcome::Pending
        );
        assert_eq!(requirement_outcome(None, true), RequirementOutcome::Absent);
    }

    #[test]
    fn workflow_reconciliation_uses_the_latest_run() {
        let checks = vec![
            CheckRun {
                id: 1,
                name: "CI".into(),
                status: CheckStatus::Completed,
                conclusion: Some(CheckConclusion::Failure),
                started_at: Some("2026-07-11T10:00:00Z".into()),
                completed_at: Some("2026-07-11T10:01:00Z".into()),
            },
            CheckRun {
                id: 2,
                name: "CI".into(),
                status: CheckStatus::Completed,
                conclusion: Some(CheckConclusion::Success),
                started_at: Some("2026-07-11T10:02:00Z".into()),
                completed_at: Some("2026-07-11T10:03:00Z".into()),
            },
        ];
        assert_eq!(latest_check_run(&checks, "CI").unwrap().id, 2);
    }

    #[test]
    fn workflow_requirement_matches_display_name_path_filename_and_stem() {
        let run = WorkflowRun {
            id: 1,
            name: "CI".into(),
            path: ".github/workflows/ci.yml".into(),
            status: CheckStatus::Completed,
            conclusion: Some(CheckConclusion::Success),
            run_attempt: 1,
            created_at: None,
            updated_at: None,
            head_sha: None,
            head_branch: None,
            head_repository: None,
        };

        for requirement in ["CI", "ci", "ci.yml", ".github/workflows/ci.yml"] {
            assert!(workflow_matches(&run, requirement));
        }
    }
}
