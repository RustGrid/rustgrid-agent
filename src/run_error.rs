use crate::{api::is_lease_lost, command::CommandFailure};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RunErrorKind {
    Transient,
    LeaseLost,
    Cancelled,
    TimedOut,
    HumanBlocked,
    PolicyViolation,
    Authentication,
    ExternalPermanent,
    Invariant,
}

#[derive(Debug)]
pub enum RunFailure {
    RequiredWorkflowsTimedOut {
        seconds: u64,
    },
    RequiredWorkflowFailed {
        /// The required workflow or check name.
        check: String,
        diagnostics: String,
        repairable: bool,
        /// Why it failed; decides what a "no change needed" repair means.
        class: crate::github::CiFailureClass,
    },
    /// A required check is still red on an open pull request whose code is not
    /// known to be at fault: it failed for a CI infrastructure reason and a
    /// rerun did not make it pass, or the coding agent found nothing to fix.
    RequiredCheckNeedsAttention {
        check: String,
        detail: String,
    },
    /// A required check failed with a code failure (it ran and failed with a
    /// log), but the CI repair session changed nothing and declared no change
    /// needed. The failure is unexplained, so a person takes over.
    CiRepairDeclinedCodeFailure {
        check: String,
        commit: String,
        summary: String,
    },
    ValidationRepairsExhausted {
        attempts: u32,
        diagnostics: String,
    },
    /// Validation failed (worker gates, or a required GitHub check) on a
    /// route that takes one prompt per run, the OpenAI Agents API, so the
    /// coding agent cannot be asked to repair it. The failure is reported as
    /// it is instead of as a refused repair prompt.
    RepairNeedsAnotherPrompt {
        source: String,
        diagnostics: String,
    },
    /// A required quality gate was killed for lack of memory, and again on
    /// the retry with fewer build jobs, or that retry ran out of time or had
    /// no time to start.
    /// The sandbox, not the code, is at fault, so no coding agent attempt is
    /// spent on it.
    GateOutOfMemory {
        gate_id: String,
        /// What came of the retry with fewer build jobs.
        retry: crate::gate_memory::OutOfMemoryRetry,
        /// The sandbox's CPUs and memory, when the executor sets them.
        sandbox: Option<crate::gate_memory::SandboxResources>,
    },
    /// A required quality gate failed because the machine lacks something
    /// it needs (a browser, a command, a shared library or a toolchain).
    /// No code change installs it, so no coding agent attempt is spent on it.
    GateEnvironmentMissing {
        gate_id: String,
        missing: crate::gate_environment::MissingEnvironment,
    },
    /// A required quality gate failed, but the validation repair session
    /// changed nothing and declared no change needed. The agent's diagnosis
    /// goes to a person instead of another repair attempt.
    ValidationRepairDeclinedChange {
        summary: String,
        diagnostics: String,
    },
    InfrastructureTransient {
        detail: String,
    },
    HumanIntervention {
        action: String,
    },
    PolicyViolation {
        detail: String,
    },
    Invariant {
        detail: String,
    },
    /// The agent commits conflict with newer changes on the base branch, and the
    /// conflicts could not be resolved. Git's output stays in the run's diagnostic
    /// steps; the message is meant for people.
    MergeConflict {
        base_branch: String,
        conflicted_files: Vec<String>,
    },
    /// The run must start from a commit RustGrid named (a guarded recovery's
    /// reviewed commit), and the worker cannot check it out. Nothing was
    /// checked out or pushed; a person decides how to go on.
    StartCommitUnavailable {
        commit: String,
        branch: String,
        problem: StartCommitProblem,
    },
}

/// Why a run's start commit cannot be checked out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StartCommitProblem {
    /// The repository has no such commit the worker can fetch.
    Unreachable,
    /// The commit exists but is no longer on the run's branch: the branch was
    /// rewritten after the commit was reviewed.
    NotOnBranch,
}

impl StartCommitProblem {
    /// The stable code reported as the run's `start_commit_failure`.
    pub const fn code(self) -> &'static str {
        match self {
            Self::Unreachable => "unreachable",
            Self::NotOnBranch => "not_on_branch",
        }
    }
}

impl std::fmt::Display for RunFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::RequiredWorkflowsTimedOut { seconds } => write!(
                formatter,
                "required GitHub workflows timed out after {seconds} seconds"
            ),
            Self::RequiredWorkflowFailed { diagnostics, .. } => {
                write!(formatter, "required GitHub workflow failed:\n{diagnostics}")
            }
            Self::RequiredCheckNeedsAttention { check, detail } => write!(
                formatter,
                "required GitHub check {check} needs attention: {} The pull request stays open; check {check} on GitHub, rerun it if needed, and review the pull request.",
                detail.trim_end()
            ),
            Self::CiRepairDeclinedCodeFailure {
                check,
                commit,
                summary,
            } => write!(
                formatter,
                "required GitHub check {check} failed on commit {commit} with a test or build failure, but the coding agent changed nothing and said no change is needed: {} A person needs to look at the failing check before the agent can continue.",
                summary.trim_end()
            ),
            Self::ValidationRepairsExhausted {
                attempts,
                diagnostics,
            } => write!(
                formatter,
                "validation is still failing after {attempts} coding agent attempt(s):\n{diagnostics}"
            ),
            Self::RepairNeedsAnotherPrompt {
                source,
                diagnostics,
            } => write!(
                formatter,
                "{source} failed, and this run's route (the OpenAI Agents API) takes one prompt per run, so the coding agent could not be asked to repair it:\n{diagnostics}"
            ),
            Self::GateOutOfMemory {
                gate_id,
                retry,
                sandbox,
            } => {
                write!(
                    formatter,
                    "quality gate `{gate_id}` was killed for lack of memory{}. ",
                    retry.describe()
                )?;
                write!(
                    formatter,
                    "This is an infrastructure failure (sandbox out of memory), not a code failure. "
                )?;
                match sandbox {
                    Some(sandbox) => write!(
                        formatter,
                        "The run sandbox had {} of memory (executor.memory) and {} CPU(s). Raise `executor.memory` in the worker configuration, with `executor.capacity_memory` if the host has room, or lower `max_concurrency`; then restart the worker and run the ticket again. The workspace is kept.",
                        crate::gate_memory::format_memory(sandbox.memory_bytes),
                        sandbox.cpus
                    ),
                    None => write!(
                        formatter,
                        "Give the machine that runs the gate more memory (`executor.memory` in the worker configuration for a Docker Sandbox worker), then run the ticket again. The workspace is kept."
                    ),
                }
            }
            Self::GateEnvironmentMissing { gate_id, missing } => write!(
                formatter,
                "quality gate `{gate_id}` failed because the machine that runs it lacks something: {} ({}). This is an infrastructure failure, not a code failure, so no repair attempt was spent on it. To fix it, {}; then run the ticket again. The workspace is kept where the worker retains it.",
                missing.missing, missing.signature, missing.remedy
            ),
            Self::ValidationRepairDeclinedChange {
                summary,
                diagnostics,
            } => write!(
                formatter,
                "a required quality gate failed, but the coding agent changed nothing and said no change is needed: {} A person needs to look at the failing gate before the agent can continue.\n{diagnostics}",
                summary.trim_end()
            ),
            Self::InfrastructureTransient { detail } => {
                write!(
                    formatter,
                    "worker infrastructure temporarily unavailable: {detail}"
                )
            }
            Self::HumanIntervention { action } => {
                write!(formatter, "human intervention required: {action}")
            }
            Self::PolicyViolation { detail } => write!(formatter, "policy violation: {detail}"),
            Self::Invariant { detail } => write!(formatter, "internal invariant failed: {detail}"),
            Self::MergeConflict {
                base_branch,
                conflicted_files,
            } => write!(
                formatter,
                "This change conflicts with newer changes on {base_branch}{}. Run the ticket again to retry, or resolve the conflict on the branch.",
                if conflicted_files.is_empty() {
                    String::new()
                } else {
                    format!(" in {}", human_list(conflicted_files))
                }
            ),
            Self::StartCommitUnavailable {
                commit,
                branch,
                problem,
            } => match problem {
                StartCommitProblem::Unreachable => write!(
                    formatter,
                    "human intervention required: the run must start from the reviewed commit {commit} on branch {branch}, but the repository has no such commit the worker can fetch. Nothing was checked out or pushed. Review the branch again and start a new recovery."
                ),
                StartCommitProblem::NotOnBranch => write!(
                    formatter,
                    "human intervention required: the run must start from the reviewed commit {commit}, but it is no longer on branch {branch} (the branch was rewritten). Nothing was checked out or pushed. Review the branch again and start a new recovery."
                ),
            },
        }
    }
}

impl std::error::Error for RunFailure {}

/// `a`, `a and b`, `a, b and c`.
pub(crate) fn human_list(items: &[String]) -> String {
    match items {
        [] => String::new(),
        [only] => only.clone(),
        [rest @ .., last] => format!("{} and {last}", rest.join(", ")),
    }
}

pub fn classify(error: &anyhow::Error) -> RunErrorKind {
    if is_lease_lost(error) {
        return RunErrorKind::LeaseLost;
    }
    if let Some(failure) = error.downcast_ref::<CommandFailure>() {
        return match failure {
            CommandFailure::Cancelled => RunErrorKind::Cancelled,
            CommandFailure::TimedOut { .. } | CommandFailure::IdleTimedOut { .. } => {
                RunErrorKind::TimedOut
            }
            CommandFailure::OutputLimit { .. } => RunErrorKind::PolicyViolation,
        };
    }
    if let Some(failure) = error.downcast_ref::<RunFailure>() {
        return match failure {
            RunFailure::RequiredWorkflowsTimedOut { .. } => RunErrorKind::TimedOut,
            RunFailure::RequiredWorkflowFailed { .. } => RunErrorKind::ExternalPermanent,
            RunFailure::RequiredCheckNeedsAttention { .. } => RunErrorKind::HumanBlocked,
            RunFailure::CiRepairDeclinedCodeFailure { .. } => RunErrorKind::HumanBlocked,
            RunFailure::ValidationRepairsExhausted { .. } => RunErrorKind::HumanBlocked,
            RunFailure::RepairNeedsAnotherPrompt { .. } => RunErrorKind::HumanBlocked,
            RunFailure::GateOutOfMemory { .. } => RunErrorKind::HumanBlocked,
            RunFailure::GateEnvironmentMissing { .. } => RunErrorKind::HumanBlocked,
            RunFailure::ValidationRepairDeclinedChange { .. } => RunErrorKind::HumanBlocked,
            RunFailure::InfrastructureTransient { .. } => RunErrorKind::Transient,
            RunFailure::HumanIntervention { .. } => RunErrorKind::HumanBlocked,
            RunFailure::PolicyViolation { .. } => RunErrorKind::PolicyViolation,
            RunFailure::Invariant { .. } => RunErrorKind::Invariant,
            RunFailure::MergeConflict { .. } => RunErrorKind::HumanBlocked,
            RunFailure::StartCommitUnavailable { .. } => RunErrorKind::HumanBlocked,
        };
    }
    if error
        .downcast_ref::<crate::error::TicketVersionConflict>()
        .is_some()
    {
        return RunErrorKind::Transient;
    }
    if crate::api::typed_access_error(error).is_some() {
        return RunErrorKind::Authentication;
    }
    match crate::api::typed_control_plane_error(error) {
        Some(crate::error::ControlPlaneError::Retryable { .. }) => RunErrorKind::Transient,
        Some(crate::error::ControlPlaneError::Rejected { .. }) | None => {
            RunErrorKind::ExternalPermanent
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_gate_environment_blocks_for_a_person_and_keeps_the_workspace() {
        let failure = RunFailure::GateEnvironmentMissing {
            gate_id: "npm_test".into(),
            missing: crate::gate_environment::MissingEnvironment {
                signature: "Playwright browserType.launch: Executable doesn't exist".into(),
                missing: "Firefox and WebKit aren't installed".into(),
                remedy: "run `playwright install firefox webkit`".into(),
            },
        };
        let message = failure.to_string();
        assert!(message.contains("`npm_test`"), "{message}");
        assert!(message.contains("Firefox and WebKit"), "{message}");
        assert!(message.contains("where the worker retains it"), "{message}");
        assert!(!message.contains("committed work"), "{message}");
        assert_eq!(classify(&failure.into()), RunErrorKind::HumanBlocked);
    }

    #[test]
    fn classifies_typed_failures_without_message_matching() {
        assert_eq!(
            classify(
                &RunFailure::InfrastructureTransient {
                    detail: "sandbox DNS failed".into()
                }
                .into()
            ),
            RunErrorKind::Transient
        );
        assert_eq!(
            classify(
                &RunFailure::HumanIntervention {
                    action: "approve access".into()
                }
                .into()
            ),
            RunErrorKind::HumanBlocked
        );
        assert_eq!(
            classify(
                &RunFailure::ValidationRepairsExhausted {
                    attempts: 3,
                    diagnostics: "CI still fails".into(),
                }
                .into()
            ),
            RunErrorKind::HumanBlocked
        );
        assert_eq!(
            classify(
                &RunFailure::RequiredCheckNeedsAttention {
                    check: "CI".into(),
                    detail: "It was cancelled again after a rerun.".into(),
                }
                .into()
            ),
            RunErrorKind::HumanBlocked
        );
        assert_eq!(
            classify(
                &RunFailure::GateOutOfMemory {
                    gate_id: "repository_gate".into(),
                    retry: crate::gate_memory::OutOfMemoryRetry::KilledAgain { build_jobs: 2 },
                    sandbox: None,
                }
                .into()
            ),
            RunErrorKind::HumanBlocked
        );
        assert_eq!(
            classify(&CommandFailure::TimedOut { seconds: 10 }.into()),
            RunErrorKind::TimedOut
        );
        assert_eq!(
            classify(
                &RunFailure::Invariant {
                    detail: "missing commit".into()
                }
                .into()
            ),
            RunErrorKind::Invariant
        );
    }
}
