//! Saving the work of a run that ends on a failed quality gate or required
//! check (AGENT-112).
//!
//! The run still ends failed. Its changes are committed, pushed to its branch
//! and kept in a draft pull request that says what failed, instead of staying
//! on a machine that may be destroyed.

use anyhow::Result;

use crate::{
    error::redact_diagnostic, execution::truncate_text, github_retry::GitHubUnavailable,
    run_budget::CheckpointOutcome, run_error::RunFailure, time_budget::NothingToCheckpoint,
    trace::redact::redact,
};

/// Longest gate output shown in the pull request.
const MAX_REPORT_CHARS: usize = 12_000;

/// Context of a quality gate stopped at its time limit. Displays as `message`.
#[derive(Debug)]
pub(crate) struct GateTimedOut {
    pub gate_id: String,
    pub message: String,
}

impl std::fmt::Display for GateTimedOut {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

/// How the run stands when its gate failed.
#[derive(Clone, Copy, Debug)]
pub(crate) struct RunState {
    pub lease_lost: bool,
    /// The worker is shutting down or draining.
    pub stopping: bool,
    /// The run was neither cancelled nor stopped at its deadline.
    pub running: bool,
    /// The run is at its hard ceiling.
    pub out_of_time: bool,
}

impl RunState {
    /// Whether the run may still publish anything.
    pub(crate) fn may_publish(self) -> bool {
        self.running && !self.lease_lost && !self.stopping && !self.out_of_time
    }
}

/// What the pull request says failed, or `None` when `error` is not a failed
/// gate whose work is saved.
///
/// Failures no agent prompt could repair (out of memory, a missing tool, a
/// timeout, a repair the agent declined) are saved only on a hosted VM, which
/// is destroyed with the work. Elsewhere the workspace is kept with its
/// uncommitted changes, and running the ticket again picks them up.
pub(crate) fn report(error: &anyhow::Error, hosted: bool) -> Option<String> {
    if crate::api::is_lease_lost(error) {
        return None;
    }
    let report = match error.downcast_ref::<RunFailure>() {
        Some(RunFailure::ValidationRepairsExhausted {
            attempts,
            diagnostics,
        }) => format!("Still failing after {attempts} attempt(s).\n\n{diagnostics}"),
        Some(RunFailure::RepairNeedsAnotherPrompt {
            source,
            diagnostics,
        }) => format!("Failed: {source}.\n\n{diagnostics}"),
        Some(
            failure @ (RunFailure::GateOutOfMemory { .. }
            | RunFailure::GateEnvironmentMissing { .. }
            | RunFailure::ValidationRepairDeclinedChange { .. }),
        ) if hosted => failure.to_string(),
        Some(_) => return None,
        None => {
            let timeout = error.downcast_ref::<GateTimedOut>().filter(|_| hosted)?;
            format!("Quality gate {}: {}", timeout.gate_id, timeout.message)
        }
    };
    // Redacted before it is cut, so a cut cannot hide part of a secret from
    // the redaction.
    Some(truncate_text(
        &redact_diagnostic(redact(&report)),
        MAX_REPORT_CHARS,
    ))
}

/// Why the work could not be saved. A GitHub outage is told by its last error:
/// its own message promises that the next run publishes the commits, which a
/// destroyed machine cannot.
pub(crate) fn save_failure(cause: &anyhow::Error) -> String {
    match cause.downcast_ref::<GitHubUnavailable>() {
        Some(outage) => format!("GitHub was unavailable: {}", outage.last_error),
        None => format!("{cause:#}"),
    }
}

/// `error` with where its work is saved in front, or why it is not. It keeps
/// its type, so the run ends the way it would have without saving.
pub(crate) fn with_saved_work(
    error: anyhow::Error,
    saved: &Result<CheckpointOutcome>,
) -> anyhow::Error {
    let note = match saved {
        Ok(CheckpointOutcome {
            branch, checkpoint, ..
        }) => format!(
            "The code is saved in {} {} (branch {branch}) and is not ready to merge",
            if checkpoint.draft {
                "draft pull request"
            } else {
                "pull request"
            },
            checkpoint.pull_request_url
        ),
        Err(cause) if cause.downcast_ref::<NothingToCheckpoint>().is_some() => return error,
        Err(cause) => format!(
            "The code could not be saved to a pull request ({})",
            save_failure(cause)
        ),
    };
    // A `RunFailure` stays visible as the error's source. Other errors are
    // reported by their outermost message, so it has to carry theirs.
    let note = if error.downcast_ref::<RunFailure>().is_some() {
        note
    } else {
        format!("{note}. {error}")
    };
    error.context(note)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        command::CommandFailure,
        error::{ExecutionFailure, TerminalOutcome},
        time_budget::Checkpoint,
    };

    fn one_prompt_failure() -> anyhow::Error {
        RunFailure::RepairNeedsAnotherPrompt {
            source: "local quality gates".into(),
            diagnostics: "Gate npm_test (`npm test`) failed with exit status: 1:\n10 failed".into(),
        }
        .into()
    }

    fn timeout() -> anyhow::Error {
        anyhow::Error::new(CommandFailure::TimedOut { seconds: 5400 }).context(GateTimedOut {
            gate_id: "test".into(),
            message: "Approved gate timed out: 311/402 tests completed".into(),
        })
    }

    fn environment() -> anyhow::Error {
        RunFailure::GateEnvironmentMissing {
            gate_id: "browser".into(),
            missing: crate::gate_environment::classify(
                "  1) [firefox] › tests/board.spec.ts:12:3 › shows columns\n    Error: browserType.launch: Executable doesn't exist at /home/agent/.cache/ms-playwright/firefox-1532/firefox/firefox\n",
                std::path::Path::new("/fixture"),
            )
            .expect("a missing browser is recognized"),
        }
        .into()
    }

    fn saved(draft: bool) -> Result<CheckpointOutcome> {
        Ok(CheckpointOutcome {
            branch: "agent/rg-1-fix".into(),
            checkpoint: Checkpoint {
                commit: "a".repeat(40),
                wip_committed: true,
                skipped_paths: Vec::new(),
                pull_request_number: 9,
                pull_request_url: "https://github.com/o/r/pull/9".into(),
                draft,
            },
            done: String::new(),
            remaining: String::new(),
            gate_status: String::new(),
        })
    }

    #[test]
    fn both_repair_failures_are_saved_everywhere() {
        for hosted in [false, true] {
            let report_text = report(&one_prompt_failure(), hosted).unwrap();
            assert!(report_text.contains("Gate npm_test"), "{report_text}");
            assert!(report_text.contains("10 failed"), "{report_text}");
            let exhausted = RunFailure::ValidationRepairsExhausted {
                attempts: 3,
                diagnostics: "lint failed".into(),
            };
            assert!(
                report(&exhausted.into(), hosted)
                    .unwrap()
                    .contains("lint failed")
            );
        }
    }

    #[test]
    fn failures_a_kept_workspace_recovers_are_saved_only_on_a_hosted_vm() {
        for error in [timeout(), environment()] {
            assert_eq!(report(&error, false), None);
            assert!(report(&error, true).is_some());
        }
        assert!(
            report(&timeout(), true)
                .unwrap()
                .contains("Quality gate test")
        );
    }

    #[test]
    fn other_stops_are_never_saved() {
        for error in [
            RunFailure::PolicyViolation {
                detail: "refused".into(),
            }
            .into(),
            RunFailure::HumanIntervention {
                action: "approve".into(),
            }
            .into(),
            anyhow::Error::new(CommandFailure::Cancelled),
            // An agent session's timeout, not a gate's.
            anyhow::Error::new(CommandFailure::TimedOut { seconds: 60 }),
            anyhow::anyhow!("could not read the repository"),
        ] {
            assert_eq!(report(&error, true), None, "{error:#}");
        }
    }

    #[test]
    fn nothing_is_published_once_the_run_was_stopped() {
        let going = RunState {
            lease_lost: false,
            stopping: false,
            running: true,
            out_of_time: false,
        };
        assert!(going.may_publish());
        for stopped in [
            RunState {
                lease_lost: true,
                ..going
            },
            RunState {
                stopping: true,
                ..going
            },
            RunState {
                running: false,
                ..going
            },
            RunState {
                out_of_time: true,
                ..going
            },
        ] {
            assert!(!stopped.may_publish(), "{stopped:?}");
        }
    }

    #[test]
    fn the_report_is_redacted_before_it_is_cut() {
        // The secret straddles the cut.
        let secret = format!("ghp_{}", "a".repeat(36));
        let error = RunFailure::RepairNeedsAnotherPrompt {
            source: "gates".into(),
            diagnostics: format!("{} {secret}", "x".repeat(MAX_REPORT_CHARS - 40)),
        }
        .into();
        let report = report(&error, false).unwrap();
        assert!(!report.contains("ghp_"), "{}", &report[report.len() - 80..]);
    }

    #[test]
    fn the_run_still_ends_as_it_would_have_and_names_the_pull_request() {
        let failure =
            ExecutionFailure::from_anyhow(with_saved_work(one_prompt_failure(), &saved(true)));
        assert_eq!(failure.terminal_outcome(), TerminalOutcome::Blocked);
        let message = format!("{:#}", anyhow::Error::new(failure));
        assert!(
            message.starts_with("The code is saved in draft pull request https://github.com/o/r/pull/9 (branch agent/rg-1-fix) and is not ready to merge"),
            "{message}"
        );
        assert!(message.contains("10 failed"), "{message}");

        let failure = ExecutionFailure::from_anyhow(with_saved_work(timeout(), &saved(false)));
        assert_eq!(failure.terminal_outcome(), TerminalOutcome::TimedOut);
        let message = format!("{:#}", anyhow::Error::new(failure));
        assert!(message.contains("in pull request https"), "{message}");
        assert!(message.contains("311/402 tests completed"), "{message}");
    }

    #[test]
    fn a_failed_save_is_reported_beside_the_gate_failure() {
        let error = with_saved_work(
            one_prompt_failure(),
            &Err(anyhow::anyhow!("remote rejected").context("could not push the checkpoint")),
        );
        let failure = ExecutionFailure::from_anyhow(error);
        assert_eq!(failure.terminal_outcome(), TerminalOutcome::Blocked);
        let message = format!("{:#}", anyhow::Error::new(failure));
        assert!(message.contains("remote rejected"), "{message}");
        assert!(message.contains("10 failed"), "{message}");

        let outage = with_saved_work(
            one_prompt_failure(),
            &Err(GitHubUnavailable {
                last_error: "git push returned 503".into(),
            }
            .into()),
        );
        let message = format!("{outage:#}");
        assert!(message.contains("git push returned 503"), "{message}");
        assert!(!message.contains("next run publishes"), "{message}");
    }
}
