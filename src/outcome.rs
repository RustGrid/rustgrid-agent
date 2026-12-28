use crate::error::{
    CancellationError, ExecutionFailure, ExecutionFailureKind, ExecutionResult, FailureKind,
    TerminalOutcome,
};

#[derive(Debug)]
pub struct RunSummary {
    pub ticket_key: String,
    pub branch: String,
    /// The ticket's earlier branch this run did not build on, if any.
    pub stale_branch: Option<String>,
    pub commit: String,
    pub pull_request_url: String,
    pub direct_operation_summary: Option<String>,
    /// Set when the agent deferred validation that no worker gate exercised.
    pub validation_note: Option<String>,
    /// What the run started from, when RustGrid gave it a starting point.
    pub starting_point: Option<String>,
}

impl RunSummary {
    pub fn output_summary(&self) -> String {
        let summary = self
            .direct_operation_summary
            .as_deref()
            .unwrap_or(&self.pull_request_url);
        let mut output = summary.to_owned();
        if let Some(starting_point) = &self.starting_point {
            output.push_str(&format!("\nStarted from {starting_point}."));
        }
        if let Some(note) = &self.validation_note {
            output.push_str(&format!("\n{note}"));
        }
        output
    }
}

#[derive(Debug)]
pub enum RunOutcome {
    Succeeded(RunSummary),
    Blocked(ExecutionFailure),
    Cancelled(ExecutionFailure),
    TimedOut(ExecutionFailure),
    LeaseLost(ExecutionFailure),
    Failed(ExecutionFailure),
}

impl RunOutcome {
    pub const fn should_retain_sandbox(&self) -> bool {
        !matches!(self, Self::Succeeded(_))
    }

    pub fn resolve(
        result: ExecutionResult<RunSummary>,
        lease_lost: bool,
        timed_out: bool,
        execution_running: bool,
        shutdown_requested: bool,
        timeout_seconds: u64,
    ) -> Self {
        if lease_lost {
            return Self::LeaseLost(ExecutionFailure::new(
                ExecutionFailureKind::LeaseLost {
                    operation: "run supervision".into(),
                },
                "run lease ownership was lost; stopped local execution without publishing terminal state",
            ));
        }
        if timed_out {
            return match result {
                // The time budget ran out while resolving a conflict: the run still
                // reports the conflict, so it can be retried or resolved by hand.
                Err(error) if error.failure_kind() == FailureKind::MergeConflict => {
                    Self::TimedOut(error)
                }
                _ => Self::TimedOut(ExecutionFailure::new(
                    ExecutionFailureKind::TimedOut {
                        seconds: Some(timeout_seconds),
                    },
                    format!("agent run timed out after {timeout_seconds} seconds"),
                )),
            };
        }
        match result {
            Ok(summary) => Self::Succeeded(summary),
            Err(_error) if shutdown_requested => Self::Cancelled(ExecutionFailure::new(
                ExecutionFailureKind::Shutdown,
                "worker shutdown interrupted the agent run",
            )),
            Err(_error) if !execution_running => Self::Cancelled(ExecutionFailure::new(
                ExecutionFailureKind::Cancellation(CancellationError::Requested),
                "agent run was cancelled",
            )),
            Err(error) => match error.terminal_outcome() {
                TerminalOutcome::LeaseLost => Self::LeaseLost(error),
                TerminalOutcome::Cancelled => Self::Cancelled(error),
                TerminalOutcome::TimedOut => Self::TimedOut(error),
                TerminalOutcome::Blocked => Self::Blocked(error),
                TerminalOutcome::Failed => Self::Failed(error),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::InfrastructureError;
    use crate::run_error::RunFailure;

    fn pull_request_summary() -> RunSummary {
        RunSummary {
            ticket_key: "RG-1".into(),
            branch: "agent/rg-1".into(),
            stale_branch: None,
            commit: "abc".into(),
            pull_request_url: "https://example.test/o/r/pull/1".into(),
            direct_operation_summary: None,
            validation_note: None,
            starting_point: None,
        }
    }

    #[test]
    fn output_summary_defaults_to_the_pull_request_url_alone() {
        assert_eq!(
            pull_request_summary().output_summary(),
            "https://example.test/o/r/pull/1"
        );
    }

    #[test]
    fn output_summary_prefers_direct_summary_then_appends_starting_point_and_validation_note() {
        let summary = RunSummary {
            direct_operation_summary: Some("Updated labels.".into()),
            starting_point: Some("branch main".into()),
            validation_note: Some("Validation deferred.".into()),
            ..pull_request_summary()
        };
        assert_eq!(
            summary.output_summary(),
            "Updated labels.\nStarted from branch main.\nValidation deferred."
        );
    }

    #[test]
    fn resolves_terminal_signals_before_generic_errors() {
        let result = Err(ExecutionFailure::new(
            ExecutionFailureKind::Infrastructure(InfrastructureError {
                component: "transport".into(),
                retryable: true,
            }),
            "transport failed",
        ));
        assert!(matches!(
            RunOutcome::resolve(result, true, false, true, false, 30),
            RunOutcome::LeaseLost(_)
        ));
    }

    #[test]
    fn a_conflict_resolution_cut_short_by_the_time_budget_reports_the_conflict() {
        let result = Err(ExecutionFailure::from_anyhow(anyhow::Error::new(
            RunFailure::MergeConflict {
                base_branch: "main".into(),
                conflicted_files: vec!["CHANGELOG.md".into()],
            },
        )));
        let RunOutcome::TimedOut(failure) =
            RunOutcome::resolve(result, false, true, false, false, 30)
        else {
            panic!("a timed-out run must resolve as timed out");
        };
        assert_eq!(failure.failure_kind(), FailureKind::MergeConflict);
        assert_eq!(failure.metadata()["conflicted_files"][0], "CHANGELOG.md");
    }

    #[test]
    fn resolves_human_handoffs_as_blocked() {
        let result = Err(ExecutionFailure::from_anyhow(anyhow::Error::new(
            RunFailure::HumanIntervention {
                action: "approve access".into(),
            },
        )));
        assert!(matches!(
            RunOutcome::resolve(result, false, false, true, false, 30),
            RunOutcome::Blocked(_)
        ));
    }

    #[test]
    fn resolves_gateway_outages_as_retryable_failures() {
        let result = Err(ExecutionFailure::new(
            ExecutionFailureKind::Infrastructure(InfrastructureError {
                component: "control plane".into(),
                retryable: true,
            }),
            "RustGrid github-token returned 504 Gateway Timeout",
        ));
        assert!(matches!(
            RunOutcome::resolve(result, false, false, true, false, 30),
            RunOutcome::Failed(_)
        ));
    }

    #[test]
    fn exhausted_github_retries_fail_retryably_as_an_outage() {
        let error = crate::github_retry::retry(
            &crate::github_retry::PUBLICATION_RETRY,
            |_| Ok(()),
            |_| Ok(()),
            || -> anyhow::Result<()> {
                Err(crate::github_retry::GitHubFailure::git(
                    "git push",
                    "exit status: 1",
                    "remote: fatal error in commit_refs_rules",
                )
                .into())
            },
        )
        .unwrap_err();
        let failure = ExecutionFailure::from_anyhow(error);
        assert_eq!(
            failure.to_string(),
            "GitHub was unavailable while publishing: git push exited with exit status: 1: remote: fatal error in commit_refs_rules. The commits are kept; the next run publishes them."
        );
        assert_eq!(
            failure.failure_kind().metadata(),
            serde_json::json!({
                "failure_kind": "external_service_unavailable",
                "external_service": "github"
            })
        );
        let outcome = RunOutcome::resolve(Err(failure), false, false, true, false, 30);
        assert!(matches!(outcome, RunOutcome::Failed(_)));
        assert!(outcome.should_retain_sandbox());
    }

    #[test]
    fn reports_the_kind_of_every_other_failure() {
        let kind = |error: anyhow::Error| ExecutionFailure::from_anyhow(error).failure_kind();
        assert_eq!(
            kind(
                RunFailure::HumanIntervention {
                    action: "An architect must resolve architecture escalation esc-1".into()
                }
                .into()
            ),
            FailureKind::HumanIntervention
        );
        assert_eq!(
            kind(
                crate::error::ResourceLimitExceeded {
                    detail: "sandbox workspace exceeded 67108864 bytes".into()
                }
                .into()
            ),
            FailureKind::ResourceLimit
        );
        assert_eq!(
            kind(anyhow::anyhow!("could not read the repository")),
            FailureKind::Other
        );
        assert_eq!(
            FailureKind::Other.metadata(),
            serde_json::json!({"failure_kind": "other"})
        );
    }

    #[test]
    fn retains_sandboxes_for_every_unsuccessful_terminal_outcome() {
        let failure = || {
            ExecutionFailure::new(
                ExecutionFailureKind::Infrastructure(InfrastructureError {
                    component: "test".into(),
                    retryable: false,
                }),
                "failed",
            )
        };
        assert!(RunOutcome::Blocked(failure()).should_retain_sandbox());
        assert!(RunOutcome::Failed(failure()).should_retain_sandbox());
        assert!(RunOutcome::TimedOut(failure()).should_retain_sandbox());
        assert!(RunOutcome::Cancelled(failure()).should_retain_sandbox());
        assert!(RunOutcome::LeaseLost(failure()).should_retain_sandbox());
        assert!(
            !RunOutcome::Succeeded(RunSummary {
                ticket_key: "RG-1".into(),
                branch: "agent/rg-1".into(),
                stale_branch: None,
                commit: "abc".into(),
                pull_request_url: "https://github.com/o/r/pull/1".into(),
                direct_operation_summary: None,
                validation_note: None,
                starting_point: None,
            })
            .should_retain_sandbox()
        );
    }
}
