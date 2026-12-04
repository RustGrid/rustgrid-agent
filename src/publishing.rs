use std::{
    collections::HashMap,
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::Duration,
};

use anyhow::{Result, bail};
use serde_json::json;

use crate::{
    api::Ticket,
    config::RepoConfig,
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

pub(crate) struct WorkflowRequirements<'a> {
    pub repo: &'a RepoConfig,
    pub web_base_url: &'a str,
    pub commit: &'a str,
    pub required: &'a [String],
    pub timeout: Duration,
}

pub(crate) fn wait_for_required_workflows(
    tokens: &GitHubTokenManager<'_>,
    requirements: WorkflowRequirements<'_>,
    running: &AtomicBool,
    reporter: &Reporter<'_>,
) -> Result<()> {
    if requirements.required.is_empty() {
        return Ok(());
    }
    reporter.step(
        "required_workflows",
        StepStatus::Running,
        "Waiting for required GitHub workflows",
        Some(json!({"required": requirements.required})),
    )?;
    let started = std::time::Instant::now();
    // The workflow-run attempt each requirement was at when the worker reran its
    // failed jobs. Each requirement is rerun at most once per commit.
    let mut reruns = HashMap::<&str, u64>::new();
    loop {
        if !running.load(Ordering::SeqCst) {
            bail!("required workflow wait cancelled");
        }
        if started.elapsed() >= requirements.timeout {
            return Err(RunFailure::RequiredWorkflowsTimedOut {
                seconds: requirements.timeout.as_secs(),
            }
            .into());
        }
        let token = tokens.token()?;
        let github = GitHubClient::new(&token, requirements.web_base_url)?;
        let observed = github
            .workflow_runs(requirements.repo, requirements.commit)
            .and_then(|workflows| {
                let needs_check_fallback = requirements
                    .required
                    .iter()
                    .any(|name| latest_workflow_run(&workflows, name).is_none());
                let checks = if needs_check_fallback {
                    github.check_runs(requirements.repo, requirements.commit)?
                } else {
                    Vec::new()
                };
                Ok((workflows, checks))
            });
        let (workflows, checks) = match observed {
            Ok(observed) => observed,
            // Polling is bounded by the workflow timeout, so a GitHub hiccup only
            // delays the next observation.
            Err(error) if github_retry::is_transient(&error) => {
                eprintln!("[warning] GitHub unavailable while polling workflows: {error:#}");
                pause_between_polls(running)?;
                continue;
            }
            Err(error) => return Err(error),
        };
        let discovery_closed = started.elapsed() >= WORKFLOW_DISCOVERY_GRACE;
        let mut all_passed = true;
        let mut absent = Vec::new();
        let mut not_run = Vec::new();
        for name in requirements.required {
            let workflow = latest_workflow_run(&workflows, name);
            let check = latest_check_run(&checks, name);
            let state = workflow
                .map(|run| (&run.status, run.conclusion.as_ref()))
                .or_else(|| check.map(|check| (&check.status, check.conclusion.as_ref())));
            let rerun_attempt = reruns.get(name.as_str()).copied();
            // GitHub shows the rerun's new attempt shortly after accepting it.
            if rerun_attempt.is_some_and(|attempt| {
                workflow.is_none_or(|workflow| workflow.run_attempt <= attempt)
            }) {
                all_passed = false;
                continue;
            }
            match requirement_outcome(state, discovery_closed) {
                RequirementOutcome::Passed => {}
                RequirementOutcome::NotRun => not_run.push(name.as_str()),
                RequirementOutcome::Absent => absent.push(name.as_str()),
                RequirementOutcome::Pending => all_passed = false,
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
                    match failed_requirement_action(
                        failure.class,
                        rerun_attempt.is_some(),
                        workflow.is_some(),
                    ) {
                        FailedRequirementAction::Repair => {
                            return Err(RunFailure::RequiredWorkflowFailed {
                                check: name.clone(),
                                diagnostics: failure.diagnostics,
                                repairable: true,
                            }
                            .into());
                        }
                        FailedRequirementAction::Fail => {
                            return Err(RunFailure::RequiredWorkflowFailed {
                                check: name.clone(),
                                diagnostics: failure.diagnostics,
                                repairable: false,
                            }
                            .into());
                        }
                        FailedRequirementAction::NeedsAttention => {
                            return Err(RunFailure::RequiredCheckNeedsAttention {
                                check: name.clone(),
                                detail: needs_attention_detail(rerun_attempt.is_some(), conclusion),
                            }
                            .into());
                        }
                        FailedRequirementAction::Rerun => {
                            let workflow = workflow.expect("only a workflow run is rerun");
                            reporter.step(
                                "required_workflows_rerun",
                                StepStatus::Running,
                                &format!(
                                    "Required check {name} was {} with no code failure; rerunning its failed jobs once instead of starting the coding agent",
                                    conclusion.map_or("unknown", |value| value.as_str())
                                ),
                                Some(json!({
                                    "check": name,
                                    "workflow_run_id": workflow.id,
                                    "run_attempt": workflow.run_attempt,
                                    "conclusion": conclusion.map(CheckConclusion::as_str)
                                })),
                            )?;
                            if let Err(error) =
                                github.rerun_failed_jobs(requirements.repo, workflow.id)
                            {
                                return Err(RunFailure::RequiredCheckNeedsAttention {
                                    check: name.clone(),
                                    detail: format!(
                                        "It was {} with no code failure, and the worker could not rerun its failed jobs: {error:#}.",
                                        conclusion.map_or("unknown", |value| value.as_str())
                                    ),
                                }
                                .into());
                            }
                            reruns.insert(name.as_str(), workflow.run_attempt);
                            all_passed = false;
                        }
                    }
                }
            }
        }
        if all_passed {
            let mut message = "Required GitHub workflows passed".to_owned();
            if !not_run.is_empty() {
                message.push_str(&format!(
                    "; {} skipped by its trigger conditions",
                    not_run.join(", ")
                ));
            }
            if !absent.is_empty() {
                message.push_str(&format!(
                    "; skipped {} that never ran on this commit",
                    absent.join(", ")
                ));
            }
            if !reruns.is_empty() {
                message.push_str(&format!(
                    " after rerunning {}",
                    reruns.keys().copied().collect::<Vec<_>>().join(", ")
                ));
            }
            reporter.step(
                "required_workflows",
                StepStatus::Completed,
                &message,
                Some(json!({
                    "required": requirements.required,
                    "absent": absent,
                    "not_run": not_run,
                    "duration_ms": started.elapsed().as_millis()
                })),
            )?;
            return Ok(());
        }
        pause_between_polls(running)?;
    }
}

fn pause_between_polls(running: &AtomicBool) -> Result<()> {
    for _ in 0..20 {
        if !running.load(Ordering::SeqCst) {
            bail!("required workflow wait cancelled");
        }
        thread::sleep(Duration::from_millis(250));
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
    /// Rerun the workflow run's failed jobs once and wait for the new attempt.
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
        // A rerun is for infrastructure: whatever it shows, a person decides next.
        _ if already_rerun => FailedRequirementAction::NeedsAttention,
        CiFailureClass::Code => FailedRequirementAction::Repair,
        CiFailureClass::Infrastructure if is_workflow_run => FailedRequirementAction::Rerun,
        CiFailureClass::Infrastructure => FailedRequirementAction::NeedsAttention,
        CiFailureClass::Other => FailedRequirementAction::Fail,
    }
}

fn needs_attention_detail(already_rerun: bool, conclusion: Option<&CheckConclusion>) -> String {
    let conclusion = conclusion.map_or("unknown", CheckConclusion::as_str);
    if already_rerun {
        format!("It still concluded as {conclusion} after the worker reran its failed jobs once.")
    } else {
        format!(
            "It concluded as {conclusion} with no code failure, and it is not a GitHub Actions workflow run the worker can rerun."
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
    fn infrastructure_failures_are_rerun_once_instead_of_repaired() {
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
            NeedsAttention,
            "a check still red after its rerun goes to a person"
        );
        assert_eq!(
            failed_requirement_action(CiFailureClass::Other, false, true),
            Fail
        );
        assert!(
            needs_attention_detail(true, Some(&CheckConclusion::Cancelled))
                .contains("still concluded as cancelled after the worker reran")
        );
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
        };

        for requirement in ["CI", "ci", "ci.yml", ".github/workflows/ci.yml"] {
            assert!(workflow_matches(&run, requirement));
        }
    }
}
