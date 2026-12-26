use std::{error::Error, fmt, path::Path};

use crate::{
    agent_exit::{AgentExitCause, AgentProcessExit},
    command::CommandFailure,
    git::RemoteBranchMoved,
    run_error::RunFailure,
    workspace::{WorkspaceLimitExceeded, human_bytes},
};

pub type ExecutionResult<T> = std::result::Result<T, ExecutionFailure>;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TerminalOutcome {
    Cancelled,
    LeaseLost,
    TimedOut,
    Blocked,
    Failed,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TelemetryErrorCode {
    ExecutionCancelled,
    WorkerShutdown,
    LeaseLost,
    AuthenticationRejected,
    AuthorizationRejected,
    InvalidSignedManifest,
    InvalidExecutionPolicy,
    ControlPlaneUnavailable,
    ControlPlaneRateLimited,
    ControlPlaneRejected,
    ProviderProtocolFailure,
    ProviderBudgetExhausted,
    InvalidModelArtifact,
    RepositoryConflict,
    RemoteBranchMoved,
    ValidationFailed,
    PublicationFailed,
    RecoveryFailed,
    LocalInfrastructureFailed,
    ExecutionTimedOut,
    HumanInterventionRequired,
    ResourceLimitExceeded,
    InternalInvariantFailed,
}

impl TelemetryErrorCode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ExecutionCancelled => "execution_cancelled",
            Self::WorkerShutdown => "worker_shutdown",
            Self::LeaseLost => "lease_lost",
            Self::AuthenticationRejected => "authentication_rejected",
            Self::AuthorizationRejected => "authorization_rejected",
            Self::InvalidSignedManifest => "invalid_signed_manifest",
            Self::InvalidExecutionPolicy => "invalid_execution_policy",
            Self::ControlPlaneUnavailable => "control_plane_unavailable",
            Self::ControlPlaneRateLimited => "control_plane_rate_limited",
            Self::ControlPlaneRejected => "control_plane_rejected",
            Self::ProviderProtocolFailure => "provider_protocol_failure",
            Self::ProviderBudgetExhausted => "provider_budget_exhausted",
            Self::InvalidModelArtifact => "invalid_model_artifact",
            Self::RepositoryConflict => "repository_conflict",
            Self::RemoteBranchMoved => "remote_branch_moved",
            Self::ValidationFailed => "validation_failed",
            Self::PublicationFailed => "publication_failed",
            Self::RecoveryFailed => "recovery_failed",
            Self::LocalInfrastructureFailed => "local_infrastructure_failed",
            Self::ExecutionTimedOut => "execution_timed_out",
            Self::HumanInterventionRequired => "human_intervention_required",
            Self::ResourceLimitExceeded => "resource_limit_exceeded",
            Self::InternalInvariantFailed => "internal_invariant_failed",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CancellationError {
    Requested,
    Command,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AccessError {
    AuthenticationRejected,
    AuthorizationRejected,
}

/// Exit status of a worker that stopped because RustGrid refused its
/// credential. Service managers can stop restarting it on this status.
pub const WORKER_CREDENTIAL_REJECTED_EXIT_CODE: u8 = 3;

/// RustGrid no longer accepts this worker's credential: it was revoked or
/// expired, or the worker was retired. Unlike an outage, retrying cannot help,
/// so the watcher stops and a person must log in again.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WorkerCredentialRejected {
    pub status: u16,
    pub operation: String,
}

impl fmt::Display for WorkerCredentialRejected {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "RustGrid no longer accepts this worker's credential (HTTP {} from {}): it was revoked or expired, or the worker was retired. Run `rustgrid-agent login` again, then restart the worker",
            self.status, self.operation
        )
    }
}

impl Error for WorkerCredentialRejected {}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ManifestError {
    InvalidSignature,
    InvalidPolicy,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ControlPlaneError {
    Retryable {
        operation: String,
        status: Option<u16>,
        request_id: Option<String>,
    },
    Rejected {
        operation: String,
        status: Option<u16>,
        request_id: Option<String>,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProviderError {
    Protocol,
    BudgetExhausted,
    InvalidArtifact,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RepositoryError {
    Conflict { path: Option<String> },
    RemoteBranchMoved { branch: String },
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ValidationError {
    pub gate: Option<String>,
    pub repairable: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PublicationError {
    pub stage: String,
    pub retryable: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RecoveryError {
    JournalRead,
    JournalWrite,
    InvalidCheckpoint,
    Publication,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct InfrastructureError {
    pub component: String,
    pub retryable: bool,
}

/// A worker resource limit stopped the run. The operator must change the
/// worker configuration before the ticket can run again.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ResourceLimitError {
    Workspace {
        limit_bytes: u64,
        used_bytes: Option<u64>,
    },
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct DiagnosticSource {
    message: String,
}

impl fmt::Display for DiagnosticSource {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl Error for DiagnosticSource {}

pub struct ExecutionFailure {
    kind: ExecutionFailureKind,
    context: String,
    source: Option<DiagnosticSource>,
    failure_kind: FailureKind,
    /// Boxed to keep `ExecutionFailure` small.
    extra: Option<Box<FailureExtras>>,
}

#[derive(Default)]
struct FailureExtras {
    /// Fields added to `metadata`, such as a merge conflict's `conflicted_files`.
    metadata: serde_json::Map<String, serde_json::Value>,
    /// Structured details for the run's failure step, such as how the agent
    /// process exited.
    details: Option<serde_json::Value>,
    /// RustGrid refused the worker's credential; the process exits with
    /// [`WORKER_CREDENTIAL_REJECTED_EXIT_CODE`].
    worker_credential_rejected: bool,
}

/// Why a run failed, as reported to RustGrid in the terminal run update's
/// `metadata.failure_kind`, so it can tell an outage from a code failure.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FailureKind {
    /// GitHub stayed unavailable through every publication retry.
    GitHubUnavailable,
    HumanIntervention,
    ResourceLimit,
    /// The change conflicts with newer changes on the base branch.
    MergeConflict,
    /// The pull request is open but a required check is red for a reason no
    /// code change addresses; a person looks at the check.
    CiNeedsAttention,
    /// A ticket status update kept losing its `If-Match` race to concurrent
    /// edits. Recoverable: the run's work is intact and the update can be retried.
    TicketVersionConflict,
    Other,
}

impl FailureKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::GitHubUnavailable => "external_service_unavailable",
            Self::HumanIntervention => "human_intervention",
            Self::ResourceLimit => "resource_limit",
            Self::MergeConflict => "merge_conflict",
            Self::CiNeedsAttention => "ci_needs_attention",
            Self::TicketVersionConflict => "ticket_version_conflict",
            Self::Other => "other",
        }
    }

    /// The free-form run `metadata` fields describing this failure.
    pub fn metadata(self) -> serde_json::Value {
        let mut metadata = serde_json::json!({"failure_kind": self.as_str()});
        if matches!(self, Self::GitHubUnavailable) {
            metadata["external_service"] = serde_json::json!("github");
        }
        metadata
    }
}

/// A diagnostic from a specific API operation, not a decision to retry.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum RecoveryFailureObservation {
    ManifestRead(ManifestReadFailure),
    StaleTicketVersion,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ManifestReadFailure {
    NotFoundOrInaccessible,
    AuthenticationRejected,
    AuthorizationRejected,
    TemporarilyUnavailable,
    StartingPointUnavailable,
    Unknown,
}

impl RecoveryFailureObservation {
    pub(crate) fn metadata(self) -> serde_json::Value {
        let (operation, reason) = match self {
            Self::ManifestRead(reason) => (
                "fetch_execution_manifest",
                match reason {
                    ManifestReadFailure::NotFoundOrInaccessible => "not_found_or_inaccessible",
                    ManifestReadFailure::AuthenticationRejected => "authentication_rejected",
                    ManifestReadFailure::AuthorizationRejected => "authorization_rejected",
                    ManifestReadFailure::TemporarilyUnavailable => "temporarily_unavailable",
                    ManifestReadFailure::StartingPointUnavailable => "starting_point_unavailable",
                    ManifestReadFailure::Unknown => "unknown",
                },
            ),
            Self::StaleTicketVersion => ("update_ticket_status", "stale_ticket_version"),
        };
        serde_json::json!({"operation": operation, "reason": reason})
    }
}

impl fmt::Display for RecoveryFailureObservation {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        use ManifestReadFailure::*;
        formatter.write_str(match self {
            Self::ManifestRead(NotFoundOrInaccessible) => {
                "the execution manifest was not found or is inaccessible"
            }
            Self::ManifestRead(AuthenticationRejected) => {
                "RustGrid rejected authentication for the execution manifest"
            }
            Self::ManifestRead(AuthorizationRejected) => {
                "RustGrid denied access to the execution manifest"
            }
            Self::ManifestRead(TemporarilyUnavailable) => {
                "the execution manifest could not be retrieved after a temporary failure"
            }
            Self::ManifestRead(StartingPointUnavailable) => {
                "RustGrid refused the run's starting point"
            }
            Self::ManifestRead(Unknown) => "the execution manifest could not be read",
            Self::StaleTicketVersion => "RustGrid rejected the stale ticket version",
        })
    }
}

impl Error for RecoveryFailureObservation {}

/// The run workspace outgrew its configured size limit.
#[derive(Debug)]
pub struct ResourceLimitExceeded {
    pub detail: String,
}

impl fmt::Display for ResourceLimitExceeded {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.detail)
    }
}

impl Error for ResourceLimitExceeded {}

/// A ticket status update still failed with `412 Precondition Failed` after its
/// bounded re-read and retry. Holds identifiers and versions only, never a
/// credential or request body.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TicketVersionConflict {
    pub run_id: String,
    pub ticket_id: String,
    pub operation: &'static str,
    pub target_status: String,
    pub attempts: u32,
    /// Ticket row versions sent with each conflicting `If-Match`, oldest first.
    pub row_versions: Vec<i64>,
}

impl TicketVersionConflict {
    pub fn metadata(&self) -> serde_json::Map<String, serde_json::Value> {
        serde_json::Map::from_iter([(
            "ticket_version_conflict".to_owned(),
            serde_json::json!({
                "run_id": self.run_id,
                "ticket_id": self.ticket_id,
                "operation": self.operation,
                "target_status": self.target_status,
                "attempts": self.attempts,
                "row_versions": self.row_versions,
            }),
        )])
    }
}

impl fmt::Display for TicketVersionConflict {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "ticket version conflict: run {} could not {} ticket {} to {} after {} attempt(s); row versions seen {:?}. The ticket changed concurrently; run the ticket again or set its status by hand.",
            self.run_id,
            self.operation,
            self.ticket_id,
            self.target_status,
            self.attempts,
            self.row_versions
        )
    }
}

impl Error for TicketVersionConflict {}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ExecutionFailureKind {
    Cancellation(CancellationError),
    Shutdown,
    LeaseLost { operation: String },
    Access(AccessError),
    Manifest(ManifestError),
    ControlPlane(ControlPlaneError),
    Provider(ProviderError),
    Repository(RepositoryError),
    Validation(ValidationError),
    Publication(PublicationError),
    Recovery(RecoveryError),
    Infrastructure(InfrastructureError),
    TimedOut { seconds: Option<u64> },
    HumanBlocked,
    ResourceLimit(ResourceLimitError),
    Invariant,
}

impl ExecutionFailure {
    pub fn new(kind: ExecutionFailureKind, context: impl Into<String>) -> Self {
        Self {
            kind,
            context: redact_diagnostic(context.into()),
            source: None,
            failure_kind: FailureKind::Other,
            extra: None,
        }
    }

    pub fn with_safe_source(
        kind: ExecutionFailureKind,
        context: impl Into<String>,
        source: impl Into<String>,
    ) -> Self {
        Self {
            kind,
            context: redact_diagnostic(context.into()),
            source: Some(DiagnosticSource {
                message: redact_diagnostic(source.into()),
            }),
            failure_kind: FailureKind::Other,
            extra: None,
        }
    }

    #[must_use]
    pub const fn with_failure_kind(mut self, failure_kind: FailureKind) -> Self {
        self.failure_kind = failure_kind;
        self
    }

    pub const fn failure_kind(&self) -> FailureKind {
        self.failure_kind
    }

    /// The terminal run update's `metadata`: `failure_kind`, plus
    /// `conflicted_files` for a merge conflict.
    pub fn metadata(&self) -> serde_json::Value {
        let mut metadata = self.failure_kind.metadata();
        if let (Some(extra), Some(fields)) = (&self.extra, metadata.as_object_mut()) {
            fields.extend(
                extra
                    .metadata
                    .iter()
                    .map(|(key, value)| (key.clone(), value.clone())),
            );
        }
        metadata
    }

    pub const fn kind(&self) -> &ExecutionFailureKind {
        &self.kind
    }

    /// Whether RustGrid refused this worker's credential, which no retry or
    /// restart fixes.
    pub fn worker_credential_rejected(&self) -> bool {
        self.extra
            .as_ref()
            .is_some_and(|extra| extra.worker_credential_rejected)
    }

    /// The process exit status for this failure.
    pub fn exit_code(&self) -> u8 {
        if self.worker_credential_rejected() {
            WORKER_CREDENTIAL_REJECTED_EXIT_CODE
        } else {
            1
        }
    }

    pub const fn retryable(&self) -> bool {
        match &self.kind {
            ExecutionFailureKind::Cancellation(_)
            | ExecutionFailureKind::Shutdown
            | ExecutionFailureKind::LeaseLost { .. }
            | ExecutionFailureKind::Access(_)
            | ExecutionFailureKind::Manifest(_)
            | ExecutionFailureKind::Provider(ProviderError::Protocol)
            | ExecutionFailureKind::Provider(ProviderError::BudgetExhausted)
            | ExecutionFailureKind::Provider(ProviderError::InvalidArtifact)
            | ExecutionFailureKind::Repository(RepositoryError::Conflict { .. })
            | ExecutionFailureKind::Repository(RepositoryError::RemoteBranchMoved { .. })
            | ExecutionFailureKind::Recovery(RecoveryError::InvalidCheckpoint)
            | ExecutionFailureKind::HumanBlocked
            | ExecutionFailureKind::ResourceLimit(_)
            | ExecutionFailureKind::Invariant => false,
            ExecutionFailureKind::ControlPlane(ControlPlaneError::Retryable { .. })
            | ExecutionFailureKind::Recovery(RecoveryError::JournalRead)
            | ExecutionFailureKind::Recovery(RecoveryError::JournalWrite)
            | ExecutionFailureKind::Recovery(RecoveryError::Publication)
            | ExecutionFailureKind::TimedOut { .. } => true,
            ExecutionFailureKind::ControlPlane(ControlPlaneError::Rejected { .. }) => false,
            ExecutionFailureKind::Validation(error) => error.repairable,
            ExecutionFailureKind::Publication(error) => error.retryable,
            ExecutionFailureKind::Infrastructure(error) => error.retryable,
        }
    }

    pub const fn terminal_outcome(&self) -> TerminalOutcome {
        match &self.kind {
            ExecutionFailureKind::Cancellation(_) | ExecutionFailureKind::Shutdown => {
                TerminalOutcome::Cancelled
            }
            ExecutionFailureKind::LeaseLost { .. } => TerminalOutcome::LeaseLost,
            ExecutionFailureKind::TimedOut { .. } => TerminalOutcome::TimedOut,
            ExecutionFailureKind::Access(_)
            | ExecutionFailureKind::Manifest(_)
            | ExecutionFailureKind::ControlPlane(ControlPlaneError::Rejected { .. })
            | ExecutionFailureKind::Provider(ProviderError::Protocol)
            | ExecutionFailureKind::Provider(ProviderError::BudgetExhausted)
            | ExecutionFailureKind::Provider(ProviderError::InvalidArtifact)
            | ExecutionFailureKind::Repository(_)
            | ExecutionFailureKind::Validation(_)
            | ExecutionFailureKind::Publication(PublicationError {
                retryable: false, ..
            })
            | ExecutionFailureKind::Recovery(RecoveryError::InvalidCheckpoint)
            | ExecutionFailureKind::Infrastructure(InfrastructureError {
                retryable: false, ..
            })
            | ExecutionFailureKind::HumanBlocked
            | ExecutionFailureKind::ResourceLimit(_) => TerminalOutcome::Blocked,
            ExecutionFailureKind::ControlPlane(ControlPlaneError::Retryable { .. })
            | ExecutionFailureKind::Publication(PublicationError {
                retryable: true, ..
            })
            | ExecutionFailureKind::Recovery(RecoveryError::JournalRead)
            | ExecutionFailureKind::Recovery(RecoveryError::JournalWrite)
            | ExecutionFailureKind::Recovery(RecoveryError::Publication)
            | ExecutionFailureKind::Infrastructure(InfrastructureError {
                retryable: true, ..
            })
            | ExecutionFailureKind::Invariant => TerminalOutcome::Failed,
        }
    }

    pub const fn telemetry_code(&self) -> TelemetryErrorCode {
        match &self.kind {
            ExecutionFailureKind::Cancellation(_) => TelemetryErrorCode::ExecutionCancelled,
            ExecutionFailureKind::Shutdown => TelemetryErrorCode::WorkerShutdown,
            ExecutionFailureKind::LeaseLost { .. } => TelemetryErrorCode::LeaseLost,
            ExecutionFailureKind::Access(AccessError::AuthenticationRejected) => {
                TelemetryErrorCode::AuthenticationRejected
            }
            ExecutionFailureKind::Access(AccessError::AuthorizationRejected) => {
                TelemetryErrorCode::AuthorizationRejected
            }
            ExecutionFailureKind::Manifest(ManifestError::InvalidSignature) => {
                TelemetryErrorCode::InvalidSignedManifest
            }
            ExecutionFailureKind::Manifest(ManifestError::InvalidPolicy) => {
                TelemetryErrorCode::InvalidExecutionPolicy
            }
            ExecutionFailureKind::ControlPlane(ControlPlaneError::Retryable {
                status: Some(429),
                ..
            }) => TelemetryErrorCode::ControlPlaneRateLimited,
            ExecutionFailureKind::ControlPlane(ControlPlaneError::Retryable { .. }) => {
                TelemetryErrorCode::ControlPlaneUnavailable
            }
            ExecutionFailureKind::ControlPlane(ControlPlaneError::Rejected { .. }) => {
                TelemetryErrorCode::ControlPlaneRejected
            }
            ExecutionFailureKind::Provider(ProviderError::Protocol) => {
                TelemetryErrorCode::ProviderProtocolFailure
            }
            ExecutionFailureKind::Provider(ProviderError::BudgetExhausted) => {
                TelemetryErrorCode::ProviderBudgetExhausted
            }
            ExecutionFailureKind::Provider(ProviderError::InvalidArtifact) => {
                TelemetryErrorCode::InvalidModelArtifact
            }
            ExecutionFailureKind::Repository(RepositoryError::Conflict { .. }) => {
                TelemetryErrorCode::RepositoryConflict
            }
            ExecutionFailureKind::Repository(RepositoryError::RemoteBranchMoved { .. }) => {
                TelemetryErrorCode::RemoteBranchMoved
            }
            ExecutionFailureKind::Validation(_) => TelemetryErrorCode::ValidationFailed,
            ExecutionFailureKind::Publication(_) => TelemetryErrorCode::PublicationFailed,
            ExecutionFailureKind::Recovery(_) => TelemetryErrorCode::RecoveryFailed,
            ExecutionFailureKind::Infrastructure(_) => {
                TelemetryErrorCode::LocalInfrastructureFailed
            }
            ExecutionFailureKind::TimedOut { .. } => TelemetryErrorCode::ExecutionTimedOut,
            ExecutionFailureKind::HumanBlocked => TelemetryErrorCode::HumanInterventionRequired,
            ExecutionFailureKind::ResourceLimit(_) => TelemetryErrorCode::ResourceLimitExceeded,
            ExecutionFailureKind::Invariant => TelemetryErrorCode::InternalInvariantFailed,
        }
    }

    pub const fn may_publish_terminal_state(&self) -> bool {
        !matches!(self.kind, ExecutionFailureKind::LeaseLost { .. })
    }

    /// A run stopped at `max_workspace_bytes`. The message names the setting,
    /// the configuration file that holds it, and the limit in readable units;
    /// the exact byte counts stay in [`Self::diagnostic_details`].
    pub fn workspace_limit(limit: WorkspaceLimitExceeded, config_path: Option<&Path>) -> Self {
        Self::new(
            ExecutionFailureKind::ResourceLimit(ResourceLimitError::Workspace {
                limit_bytes: limit.limit_bytes,
                used_bytes: limit.used_bytes,
            }),
            workspace_limit_message(limit.limit_bytes, config_path),
        )
        // Reported to RustGrid as a resource limit (metadata.failure_kind),
        // like every other worker limit.
        .with_failure_kind(FailureKind::ResourceLimit)
    }

    /// Structured details for the run's failure step, such as exact byte
    /// counts that the readable message rounds.
    pub fn diagnostic_details(&self) -> Option<serde_json::Value> {
        if let Some(details) = self.extra.as_ref().and_then(|extra| extra.details.as_ref()) {
            let mut details = details.clone();
            details["error_code"] = serde_json::json!(self.telemetry_code().as_str());
            return Some(details);
        }
        match self.kind {
            ExecutionFailureKind::ResourceLimit(ResourceLimitError::Workspace {
                limit_bytes,
                used_bytes,
            }) => Some(serde_json::json!({
                "error_code": self.telemetry_code().as_str(),
                "setting": "max_workspace_bytes",
                "max_workspace_bytes": limit_bytes,
                "workspace_bytes": used_bytes,
            })),
            _ => None,
        }
    }

    /// A recovery journal failure. When the operating system refused a read
    /// or a write, the run stops as a failure of the worker host, not of the
    /// code: retryable when the refusal was transient and outlasted the
    /// journal's own retries, and otherwise blocked until a person repairs
    /// the host. The details keep the operation and the last attempt's step,
    /// I/O error kind and OS error code, and separately what `journal.json`
    /// holds after all attempts.
    pub fn from_journal(failure: &crate::journal::JournalError) -> Self {
        use crate::journal::JournalOperation;

        let operation = match failure.operation {
            JournalOperation::Load => "load",
            JournalOperation::Persist => "persist",
            JournalOperation::Validate => "validate",
            JournalOperation::AdoptRecovery => "adopt_recovery",
        };
        if let Some(io) = failure.io_failure() {
            let transient = io.transient();
            // Decided by every attempt of the write and the writes before
            // it, not by the step the last attempt stopped at.
            let checkpoint = failure.checkpoint();
            let checkpoint_note = match checkpoint {
                crate::journal::CheckpointState::PreviousKept => {
                    "journal.json still holds the last checkpoint that was saved before this."
                }
                crate::journal::CheckpointState::ReplacedUnconfirmed => {
                    "journal.json already holds the new checkpoint, but the host did not confirm it is durable: after a crash or power loss it may hold this checkpoint or the one before it."
                }
                crate::journal::CheckpointState::PreviousUnconfirmed => {
                    "This checkpoint was not written. journal.json holds an earlier one that the host did not confirm is durable: after a crash or power loss it may hold that one or the one before it."
                }
            };
            let remedy = if transient {
                "The worker host kept refusing the operation; the run can be retried."
            } else {
                "Retrying will not help until the worker's workspace directory is repaired (its permissions, free space and mount)."
            };
            return Self {
                extra: Some(Box::new(FailureExtras {
                    details: Some(serde_json::json!({
                        "classification": "infrastructure",
                        "cause": "recovery_journal_io",
                        "operation": operation,
                        "step": io.step.as_str(),
                        "io_error_kind": format!("{:?}", io.kind),
                        "os_error_code": io.os_error_code,
                        "transient": transient,
                        "attempts": failure.attempts(),
                        "checkpoint": checkpoint.as_str(),
                    })),
                    ..FailureExtras::default()
                })),
                ..Self::with_safe_source(
                    ExecutionFailureKind::Infrastructure(InfrastructureError {
                        component: "recovery_journal".into(),
                        retryable: transient,
                    }),
                    format!(
                        "{failure}. This is an infrastructure failure on the worker host, not a code failure. {remedy} {checkpoint_note} A sandbox the run created is stopped for recovery when the run ends; the worker log says whether that was confirmed."
                    ),
                    "the worker host refused a recovery journal read or write",
                )
            };
        }
        let kind = match failure.operation {
            JournalOperation::Load | JournalOperation::AdoptRecovery => RecoveryError::JournalRead,
            JournalOperation::Persist => RecoveryError::JournalWrite,
            JournalOperation::Validate => RecoveryError::InvalidCheckpoint,
        };
        Self::with_safe_source(
            ExecutionFailureKind::Recovery(kind),
            failure.to_string(),
            "the recovery journal boundary rejected the operation",
        )
    }

    /// Like [`Self::from_anyhow`], on a RustGrid-hosted VM: a workspace limit
    /// names the RustGrid setting that sizes it, since neither the VM's
    /// `agent.json` nor a worker restart is in anyone's reach there.
    pub fn from_anyhow_on_hosted_vm(error: anyhow::Error) -> Self {
        if let Some(limit) = error.downcast_ref::<WorkspaceLimitExceeded>() {
            return Self::new(
                ExecutionFailureKind::ResourceLimit(ResourceLimitError::Workspace {
                    limit_bytes: limit.limit_bytes,
                    used_bytes: limit.used_bytes,
                }),
                hosted_workspace_limit_message(limit.limit_bytes),
            )
            .with_failure_kind(FailureKind::ResourceLimit);
        }
        Self::from_anyhow(error)
    }

    /// Like [`Self::from_anyhow`], but names the configuration file the worker
    /// loaded when the failure points at a worker setting.
    pub fn from_anyhow_with_config(error: anyhow::Error, config_path: &Path) -> Self {
        if let Some(limit) = error.downcast_ref::<WorkspaceLimitExceeded>() {
            return Self::workspace_limit(*limit, Some(config_path));
        }
        Self::from_anyhow(error)
    }

    /// An agent process exited unsuccessfully without completing its work.
    /// The kind follows the recognized cause; the details carry the exit code
    /// or signal and the redacted stderr tail.
    pub fn agent_process_exit(exit: &AgentProcessExit, context: impl Into<String>) -> Self {
        let kind = match exit.cause {
            AgentExitCause::OutOfCredits | AgentExitCause::SpendLimitReached => {
                ExecutionFailureKind::Provider(ProviderError::BudgetExhausted)
            }
            AgentExitCause::RateLimited => {
                ExecutionFailureKind::Infrastructure(InfrastructureError {
                    component: "model_provider".into(),
                    retryable: true,
                })
            }
            AgentExitCause::ProviderAccountRestricted
            | AgentExitCause::AgentsApiUnverified
            | AgentExitCause::AgentsApiOnePromptOnly => ExecutionFailureKind::HumanBlocked,
            AgentExitCause::KilledBySandbox => {
                ExecutionFailureKind::Infrastructure(InfrastructureError {
                    component: "sandbox".into(),
                    retryable: false,
                })
            }
            AgentExitCause::Timeout => ExecutionFailureKind::TimedOut { seconds: None },
            AgentExitCause::Unrecognized => {
                ExecutionFailureKind::Infrastructure(InfrastructureError {
                    component: "agent".into(),
                    retryable: false,
                })
            }
        };
        let failure_kind = match exit.cause {
            AgentExitCause::OutOfCredits
            | AgentExitCause::SpendLimitReached
            | AgentExitCause::AgentsApiUnverified
            | AgentExitCause::ProviderAccountRestricted => FailureKind::HumanIntervention,
            _ => FailureKind::Other,
        };
        let source = match (exit.cause, exit.provider_message()) {
            (AgentExitCause::ProviderAccountRestricted, Some(message)) => {
                format!("{}: {message}", exit.cause.description())
            }
            _ => exit.cause.description().to_owned(),
        };
        Self {
            extra: Some(Box::new(FailureExtras {
                details: Some(exit.details()),
                ..FailureExtras::default()
            })),
            ..Self::with_safe_source(kind, context, source).with_failure_kind(failure_kind)
        }
    }

    pub fn from_anyhow(error: anyhow::Error) -> Self {
        let observation = error.downcast_ref::<RecoveryFailureObservation>().copied();
        let mut failure = Self::classify_anyhow(error);
        if let Some(observation) = observation {
            failure
                .extra
                .get_or_insert_with(Default::default)
                .metadata
                .insert("recovery_failure".into(), observation.metadata());
        }
        failure
    }

    fn classify_anyhow(error: anyhow::Error) -> Self {
        if let Some(limit) = error.downcast_ref::<WorkspaceLimitExceeded>() {
            return Self::workspace_limit(*limit, None);
        }
        if let Some(exit) = error.downcast_ref::<AgentProcessExit>() {
            return Self::agent_process_exit(exit, format!("{error:#}"));
        }
        if crate::api::is_lease_lost(&error) {
            return Self::with_safe_source(
                ExecutionFailureKind::LeaseLost {
                    operation: "control-plane lease operation".into(),
                },
                error.to_string(),
                "the control plane rejected the current lease owner",
            );
        }
        if let Some(rejected) = error.downcast_ref::<WorkerCredentialRejected>() {
            let access = if rejected.status == 403 {
                AccessError::AuthorizationRejected
            } else {
                AccessError::AuthenticationRejected
            };
            return Self {
                extra: Some(Box::new(FailureExtras {
                    worker_credential_rejected: true,
                    ..FailureExtras::default()
                })),
                ..Self::new(ExecutionFailureKind::Access(access), rejected.to_string())
            };
        }
        if let Some(access) = crate::api::typed_access_error(&error) {
            return Self::with_safe_source(
                ExecutionFailureKind::Access(access),
                error.to_string(),
                "the control plane rejected the worker credential or permission",
            );
        }
        if let Some(unavailable) = error.downcast_ref::<crate::github_retry::GitHubUnavailable>() {
            return Self::with_safe_source(
                ExecutionFailureKind::Publication(PublicationError {
                    stage: "github".into(),
                    retryable: true,
                }),
                unavailable.to_string(),
                "GitHub stayed unavailable for the whole publication retry budget",
            )
            .with_failure_kind(FailureKind::GitHubUnavailable);
        }
        if let Some(unavailable) = error.downcast_ref::<crate::api::AttachmentStorageUnavailable>()
        {
            return Self::with_safe_source(
                ExecutionFailureKind::Infrastructure(InfrastructureError {
                    component: "attachment_storage".into(),
                    retryable: true,
                }),
                error.to_string(),
                unavailable.to_string(),
            );
        }
        if let Some(limit) = error.downcast_ref::<ResourceLimitExceeded>() {
            return Self::with_safe_source(
                ExecutionFailureKind::Infrastructure(InfrastructureError {
                    component: "workspace".into(),
                    retryable: false,
                }),
                error.to_string(),
                limit.to_string(),
            )
            .with_failure_kind(FailureKind::ResourceLimit);
        }
        if let Some(failure) = error.downcast_ref::<CommandFailure>() {
            let kind = match failure {
                CommandFailure::Cancelled => {
                    ExecutionFailureKind::Cancellation(CancellationError::Command)
                }
                CommandFailure::TimedOut { seconds } | CommandFailure::IdleTimedOut { seconds } => {
                    ExecutionFailureKind::TimedOut {
                        seconds: Some(*seconds),
                    }
                }
                CommandFailure::OutputLimit { .. } => {
                    ExecutionFailureKind::Manifest(ManifestError::InvalidPolicy)
                }
            };
            return Self::with_safe_source(kind, error.to_string(), failure.to_string());
        }
        if let Some(RunFailure::MergeConflict {
            conflicted_files, ..
        }) = error.downcast_ref::<RunFailure>()
        {
            // Only the short, human message: git's output is in the run's steps.
            let message = error
                .chain()
                .find_map(|cause| cause.downcast_ref::<RunFailure>())
                .map_or_else(|| error.to_string(), ToString::to_string);
            return Self {
                extra: Some(Box::new(FailureExtras {
                    metadata: serde_json::Map::from_iter([(
                        "conflicted_files".to_owned(),
                        serde_json::json!(conflicted_files),
                    )]),
                    ..FailureExtras::default()
                })),
                ..Self::new(
                    ExecutionFailureKind::Repository(RepositoryError::Conflict {
                        path: conflicted_files.first().cloned(),
                    }),
                    message,
                )
                .with_failure_kind(FailureKind::MergeConflict)
            };
        }
        if let Some(failure) = error.downcast_ref::<RunFailure>() {
            let kind = match failure {
                RunFailure::RequiredWorkflowsTimedOut { seconds } => {
                    ExecutionFailureKind::TimedOut {
                        seconds: Some(*seconds),
                    }
                }
                RunFailure::RequiredWorkflowFailed { repairable, .. } => {
                    ExecutionFailureKind::Validation(ValidationError {
                        gate: None,
                        repairable: *repairable,
                    })
                }
                RunFailure::ValidationRepairsExhausted { .. }
                | RunFailure::RepairNeedsAnotherPrompt { .. }
                | RunFailure::RequiredCheckNeedsAttention { .. }
                | RunFailure::CiRepairDeclinedCodeFailure { .. }
                | RunFailure::ValidationRepairDeclinedChange { .. }
                | RunFailure::HumanIntervention { .. }
                | RunFailure::StartCommitUnavailable { .. } => ExecutionFailureKind::HumanBlocked,
                RunFailure::InfrastructureTransient { .. } => {
                    ExecutionFailureKind::Infrastructure(InfrastructureError {
                        component: "worker".into(),
                        retryable: true,
                    })
                }
                RunFailure::GateOutOfMemory { .. } => {
                    ExecutionFailureKind::Infrastructure(InfrastructureError {
                        component: "sandbox".into(),
                        retryable: false,
                    })
                }
                RunFailure::GateEnvironmentMissing { .. } => {
                    ExecutionFailureKind::Infrastructure(InfrastructureError {
                        component: "gate_environment".into(),
                        retryable: false,
                    })
                }
                RunFailure::PolicyViolation { .. } => {
                    ExecutionFailureKind::Manifest(ManifestError::InvalidPolicy)
                }
                RunFailure::Invariant { .. } => ExecutionFailureKind::Invariant,
                RunFailure::MergeConflict {
                    conflicted_files, ..
                } => ExecutionFailureKind::Repository(RepositoryError::Conflict {
                    path: conflicted_files.first().cloned(),
                }),
            };
            let failure_kind = match failure {
                // RustGrid has no missing-environment kind: a person installs
                // what is missing. The details keep the infrastructure cause.
                RunFailure::HumanIntervention { .. }
                | RunFailure::CiRepairDeclinedCodeFailure { .. }
                | RunFailure::ValidationRepairDeclinedChange { .. }
                | RunFailure::GateEnvironmentMissing { .. }
                | RunFailure::StartCommitUnavailable { .. } => FailureKind::HumanIntervention,
                RunFailure::MergeConflict { .. } => FailureKind::MergeConflict,
                RunFailure::RequiredCheckNeedsAttention { .. } => FailureKind::CiNeedsAttention,
                RunFailure::GateOutOfMemory { .. } => FailureKind::ResourceLimit,
                _ => FailureKind::Other,
            };
            let failure_details =
                gate_out_of_memory_details(failure).or_else(|| gate_environment_details(failure));
            let metadata = start_commit_metadata(failure);
            let extra = (failure_details.is_some() || !metadata.is_empty()).then(|| {
                Box::new(FailureExtras {
                    metadata,
                    details: failure_details,
                    ..FailureExtras::default()
                })
            });
            return Self {
                extra,
                ..Self::with_safe_source(kind, error.to_string(), failure.to_string())
                    .with_failure_kind(failure_kind)
            };
        }
        if let Some(failure) = error.downcast_ref::<crate::manifest::ManifestValidationError>() {
            return Self::with_safe_source(
                ExecutionFailureKind::Manifest(failure.kind),
                failure.to_string(),
                "the signed manifest or execution policy failed validation",
            );
        }
        if let Some(failure) = error.downcast_ref::<crate::journal::JournalError>() {
            return Self::from_journal(failure);
        }
        if let Some(failure) = error.downcast_ref::<crate::mission::MissionContractError>() {
            return Self::with_safe_source(
                ExecutionFailureKind::Manifest(ManifestError::InvalidPolicy),
                failure.to_string(),
                "the signed mission operation did not match its typed contract",
            );
        }
        if let Some(moved) = error.downcast_ref::<RemoteBranchMoved>() {
            return Self::with_safe_source(
                ExecutionFailureKind::Repository(RepositoryError::RemoteBranchMoved {
                    branch: moved.branch().to_owned(),
                }),
                moved.to_string(),
                "the remote branch changed after reconciliation",
            );
        }
        if let Some(conflict) = error.downcast_ref::<TicketVersionConflict>() {
            return Self {
                extra: Some(Box::new(FailureExtras {
                    metadata: conflict.metadata(),
                    ..FailureExtras::default()
                })),
                ..Self::with_safe_source(
                    ExecutionFailureKind::ControlPlane(ControlPlaneError::Retryable {
                        operation: conflict.operation.to_owned(),
                        status: Some(412),
                        request_id: None,
                    }),
                    conflict.to_string(),
                    conflict.to_string(),
                )
                .with_failure_kind(FailureKind::TicketVersionConflict)
            };
        }
        if let Some(control_plane) = crate::api::typed_control_plane_error(&error) {
            let source = if crate::api::is_rate_limited(&error) {
                "RustGrid kept rate limiting the run past its retry budget; re-run the group"
            } else {
                "the RustGrid control-plane request failed"
            };
            return Self::with_safe_source(
                ExecutionFailureKind::ControlPlane(control_plane),
                error.to_string(),
                source,
            );
        }
        let message = error.to_string();
        Self::with_safe_source(
            ExecutionFailureKind::Infrastructure(InfrastructureError {
                component: "worker".into(),
                retryable: false,
            }),
            message,
            "an unclassified local worker operation failed",
        )
    }
}

/// The run `metadata` of a start commit the worker could not check out: the
/// typed `start_commit_failure` (`unreachable` or `not_on_branch`), so
/// RustGrid and a person can tell why it stopped. The message names the
/// commit.
fn start_commit_metadata(failure: &RunFailure) -> serde_json::Map<String, serde_json::Value> {
    match failure {
        RunFailure::StartCommitUnavailable { problem, .. } => serde_json::Map::from_iter([(
            "start_commit_failure".to_owned(),
            serde_json::json!(problem.code()),
        )]),
        _ => serde_json::Map::new(),
    }
}

/// The failure step's details for a gate killed for lack of memory: its
/// classification, the setting to change and what the sandbox had.
fn gate_out_of_memory_details(failure: &RunFailure) -> Option<serde_json::Value> {
    let RunFailure::GateOutOfMemory {
        gate_id,
        retry,
        sandbox,
    } = failure
    else {
        return None;
    };
    Some(serde_json::json!({
        "classification": "infrastructure",
        "cause": "out_of_memory",
        "gate_id": gate_id,
        "setting": "executor.memory",
        "sandbox_memory_bytes": sandbox.map(|sandbox| sandbox.memory_bytes),
        "sandbox_cpus": sandbox.map(|sandbox| sandbox.cpus),
        "retried": retry.build_jobs().is_some(),
        "retry_outcome": retry.as_str(),
        "build_jobs": retry.build_jobs(),
    }))
}

/// The failure step's details for a gate that failed because the machine
/// lacks something: the gate, the matched signature and the remedy.
fn gate_environment_details(failure: &RunFailure) -> Option<serde_json::Value> {
    let RunFailure::GateEnvironmentMissing { gate_id, missing } = failure else {
        return None;
    };
    Some(serde_json::json!({
        "classification": "infrastructure",
        "cause": "missing_environment",
        "gate_id": gate_id,
        "signature": missing.signature,
        "missing": missing.missing,
        "remedy": missing.remedy,
    }))
}

fn workspace_limit_message(limit_bytes: u64, config_path: Option<&Path>) -> String {
    let location = config_path.map_or_else(
        || "the worker configuration".to_owned(),
        |path| display_config_path(path, std::env::var_os("HOME").as_deref().map(Path::new)),
    );
    format!(
        "The run's workspace reached the worker's {} limit (max_workspace_bytes in {location}). Raise it and restart the worker, then run the ticket again.",
        human_bytes(limit_bytes)
    )
}

fn hosted_workspace_limit_message(limit_bytes: u64) -> String {
    format!(
        "The cloud run's workspace reached its {} limit. RustGrid sizes it from the cloud server's disk: raise HOSTED_AGENTS_MAX_WORKSPACE_BYTES or choose a larger HOSTED_AGENTS_DO_SIZE on the RustGrid server, then run the ticket again.",
        human_bytes(limit_bytes)
    )
}

/// Shows a configuration path under the home directory as `~/...`.
fn display_config_path(path: &Path, home: Option<&Path>) -> String {
    match home
        .filter(|home| !home.as_os_str().is_empty())
        .and_then(|home| path.strip_prefix(home).ok())
    {
        Some(relative) => format!("~/{}", relative.display()),
        None => path.display().to_string(),
    }
}

pub(crate) fn redact_diagnostic(mut message: String) -> String {
    for marker in ["Bearer ", "token=", "api_key=", "password="] {
        let mut search_from = 0;
        while let Some(relative) = message[search_from..].find(marker) {
            let start = search_from + relative + marker.len();
            let end = message[start..]
                .find(|character: char| {
                    character.is_whitespace() || matches!(character, '&' | ',' | '}' | ']')
                })
                .map_or(message.len(), |relative| start + relative);
            message.replace_range(start..end, "<redacted>");
            search_from = start + "<redacted>".len();
        }
    }
    message
}

impl From<CancellationError> for ExecutionFailure {
    fn from(error: CancellationError) -> Self {
        Self::new(
            ExecutionFailureKind::Cancellation(error),
            "execution was cancelled",
        )
    }
}

impl From<AccessError> for ExecutionFailure {
    fn from(error: AccessError) -> Self {
        Self::new(ExecutionFailureKind::Access(error), "access was rejected")
    }
}

impl From<ManifestError> for ExecutionFailure {
    fn from(error: ManifestError) -> Self {
        Self::new(
            ExecutionFailureKind::Manifest(error),
            "execution manifest or policy was rejected",
        )
    }
}

impl From<ControlPlaneError> for ExecutionFailure {
    fn from(error: ControlPlaneError) -> Self {
        Self::new(
            ExecutionFailureKind::ControlPlane(error),
            "RustGrid control-plane operation failed",
        )
    }
}

impl From<ProviderError> for ExecutionFailure {
    fn from(error: ProviderError) -> Self {
        Self::new(
            ExecutionFailureKind::Provider(error),
            "model provider operation failed",
        )
    }
}

impl From<RepositoryError> for ExecutionFailure {
    fn from(error: RepositoryError) -> Self {
        Self::new(
            ExecutionFailureKind::Repository(error),
            "repository operation failed",
        )
    }
}

impl From<ValidationError> for ExecutionFailure {
    fn from(error: ValidationError) -> Self {
        Self::new(
            ExecutionFailureKind::Validation(error),
            "repository validation failed",
        )
    }
}

impl From<PublicationError> for ExecutionFailure {
    fn from(error: PublicationError) -> Self {
        Self::new(
            ExecutionFailureKind::Publication(error),
            "publication failed",
        )
    }
}

impl From<RecoveryError> for ExecutionFailure {
    fn from(error: RecoveryError) -> Self {
        Self::new(
            ExecutionFailureKind::Recovery(error),
            "journal or recovery operation failed",
        )
    }
}

impl From<InfrastructureError> for ExecutionFailure {
    fn from(error: InfrastructureError) -> Self {
        Self::new(
            ExecutionFailureKind::Infrastructure(error),
            "local infrastructure failed",
        )
    }
}

impl fmt::Display for ExecutionFailure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.context)
    }
}

impl fmt::Debug for ExecutionFailure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ExecutionFailure")
            .field("kind", &self.kind)
            .field("context", &self.context)
            .field("source", &self.source)
            .finish()
    }
}

impl Error for ExecutionFailure {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        self.source.as_ref().map(|source| source as &dyn Error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn all_failures() -> Vec<(ExecutionFailure, TerminalOutcome, TelemetryErrorCode)> {
        use ExecutionFailureKind as K;
        vec![
            (
                ExecutionFailure::new(K::Cancellation(CancellationError::Requested), "cancelled"),
                TerminalOutcome::Cancelled,
                TelemetryErrorCode::ExecutionCancelled,
            ),
            (
                ExecutionFailure::new(K::Shutdown, "shutdown"),
                TerminalOutcome::Cancelled,
                TelemetryErrorCode::WorkerShutdown,
            ),
            (
                ExecutionFailure::new(
                    K::LeaseLost {
                        operation: "heartbeat".into(),
                    },
                    "lease",
                ),
                TerminalOutcome::LeaseLost,
                TelemetryErrorCode::LeaseLost,
            ),
            (
                ExecutionFailure::new(K::Access(AccessError::AuthenticationRejected), "authn"),
                TerminalOutcome::Blocked,
                TelemetryErrorCode::AuthenticationRejected,
            ),
            (
                ExecutionFailure::new(K::Access(AccessError::AuthorizationRejected), "authz"),
                TerminalOutcome::Blocked,
                TelemetryErrorCode::AuthorizationRejected,
            ),
            (
                ExecutionFailure::new(K::Manifest(ManifestError::InvalidSignature), "manifest"),
                TerminalOutcome::Blocked,
                TelemetryErrorCode::InvalidSignedManifest,
            ),
            (
                ExecutionFailure::new(K::Manifest(ManifestError::InvalidPolicy), "policy"),
                TerminalOutcome::Blocked,
                TelemetryErrorCode::InvalidExecutionPolicy,
            ),
            (
                ExecutionFailure::new(
                    K::ControlPlane(ControlPlaneError::Retryable {
                        operation: "claim".into(),
                        status: Some(503),
                        request_id: None,
                    }),
                    "cp",
                ),
                TerminalOutcome::Failed,
                TelemetryErrorCode::ControlPlaneUnavailable,
            ),
            (
                ExecutionFailure::new(
                    K::ControlPlane(ControlPlaneError::Rejected {
                        operation: "claim".into(),
                        status: Some(422),
                        request_id: None,
                    }),
                    "cp",
                ),
                TerminalOutcome::Blocked,
                TelemetryErrorCode::ControlPlaneRejected,
            ),
            (
                ExecutionFailure::new(K::Provider(ProviderError::Protocol), "provider"),
                TerminalOutcome::Blocked,
                TelemetryErrorCode::ProviderProtocolFailure,
            ),
            (
                ExecutionFailure::new(K::Provider(ProviderError::BudgetExhausted), "budget"),
                TerminalOutcome::Blocked,
                TelemetryErrorCode::ProviderBudgetExhausted,
            ),
            (
                ExecutionFailure::new(K::Provider(ProviderError::InvalidArtifact), "artifact"),
                TerminalOutcome::Blocked,
                TelemetryErrorCode::InvalidModelArtifact,
            ),
            (
                ExecutionFailure::new(
                    K::Repository(RepositoryError::Conflict { path: None }),
                    "conflict",
                ),
                TerminalOutcome::Blocked,
                TelemetryErrorCode::RepositoryConflict,
            ),
            (
                ExecutionFailure::new(
                    K::Repository(RepositoryError::RemoteBranchMoved { branch: "b".into() }),
                    "remote",
                ),
                TerminalOutcome::Blocked,
                TelemetryErrorCode::RemoteBranchMoved,
            ),
            (
                ExecutionFailure::new(
                    K::Validation(ValidationError {
                        gate: None,
                        repairable: false,
                    }),
                    "validation",
                ),
                TerminalOutcome::Blocked,
                TelemetryErrorCode::ValidationFailed,
            ),
            (
                ExecutionFailure::new(
                    K::Publication(PublicationError {
                        stage: "push".into(),
                        retryable: false,
                    }),
                    "publish",
                ),
                TerminalOutcome::Blocked,
                TelemetryErrorCode::PublicationFailed,
            ),
            (
                ExecutionFailure::new(K::Recovery(RecoveryError::JournalRead), "journal"),
                TerminalOutcome::Failed,
                TelemetryErrorCode::RecoveryFailed,
            ),
            (
                ExecutionFailure::new(
                    K::Infrastructure(InfrastructureError {
                        component: "sandbox".into(),
                        retryable: true,
                    }),
                    "infra",
                ),
                TerminalOutcome::Failed,
                TelemetryErrorCode::LocalInfrastructureFailed,
            ),
            (
                ExecutionFailure::new(K::TimedOut { seconds: Some(30) }, "timeout"),
                TerminalOutcome::TimedOut,
                TelemetryErrorCode::ExecutionTimedOut,
            ),
            (
                ExecutionFailure::new(K::HumanBlocked, "human"),
                TerminalOutcome::Blocked,
                TelemetryErrorCode::HumanInterventionRequired,
            ),
            (
                ExecutionFailure::new(
                    K::ResourceLimit(ResourceLimitError::Workspace {
                        limit_bytes: 1,
                        used_bytes: None,
                    }),
                    "workspace",
                ),
                TerminalOutcome::Blocked,
                TelemetryErrorCode::ResourceLimitExceeded,
            ),
            (
                ExecutionFailure::new(K::Invariant, "invariant"),
                TerminalOutcome::Failed,
                TelemetryErrorCode::InternalInvariantFailed,
            ),
        ]
    }

    /// Refuses every journal write with one OS error, at the first step or
    /// at the directory sync that follows the rename.
    #[cfg(unix)]
    #[derive(Debug)]
    struct RefusingJournalStore(i32, crate::journal::JournalStep);

    /// The failure of one write whose attempts follow `script`, after a
    /// journal was created and `earlier` writes were made on the same store.
    #[cfg(unix)]
    fn scripted_journal_failure(
        script: &[crate::journal::test_support::Write],
        earlier_failures: usize,
    ) -> ExecutionFailure {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("journal.json");
        let mut all = vec![crate::journal::test_support::Write::Complete];
        all.extend_from_slice(script);
        let mut journal = crate::journal::RunJournal::create_with_store(
            &path,
            "run-1",
            "ticket-1",
            crate::journal::test_support::scripted(&all),
        )
        .unwrap();
        for _ in 0..earlier_failures {
            journal.record_branch("agent/rg-1").unwrap_err();
        }
        ExecutionFailure::from_anyhow(anyhow::Error::new(
            journal.record_commit("abc123").unwrap_err(),
        ))
    }

    #[cfg(unix)]
    #[test]
    fn the_checkpoint_reported_follows_every_attempt_not_the_last_step() {
        use crate::journal::test_support::Write;

        // Replaced in attempt 1, refused before the rename in attempt 2.
        let failure = scripted_journal_failure(
            &[
                Write::SyncRefused(libc::EINTR),
                Write::OpenRefused(libc::EACCES),
            ],
            0,
        );
        let details = failure.diagnostic_details().unwrap();
        assert_eq!(details["step"], "open_temporary");
        assert_eq!(details["os_error_code"], libc::EACCES);
        assert_eq!(details["attempts"], 2);
        assert_eq!(details["checkpoint"], "replaced_unconfirmed");
        let message = failure.to_string();
        assert!(
            message.contains("already holds the new checkpoint"),
            "{message}"
        );
        assert!(
            !message.contains("still holds the last checkpoint"),
            "{message}"
        );

        // The reverse order.
        let failure = scripted_journal_failure(
            &[
                Write::OpenRefused(libc::EAGAIN),
                Write::SyncRefused(libc::EIO),
            ],
            0,
        );
        let details = failure.diagnostic_details().unwrap();
        assert_eq!(details["step"], "sync_directory");
        assert_eq!(details["checkpoint"], "replaced_unconfirmed");

        // An earlier write was left unconfirmed; this one never got written.
        let failure = scripted_journal_failure(
            &[
                Write::SyncRefused(libc::EIO),
                Write::OpenRefused(libc::EACCES),
            ],
            1,
        );
        let details = failure.diagnostic_details().unwrap();
        assert_eq!(details["step"], "open_temporary");
        assert_eq!(details["attempts"], 1);
        assert_eq!(details["checkpoint"], "previous_unconfirmed");
        let message = failure.to_string();
        assert!(
            message.contains("This checkpoint was not written"),
            "{message}"
        );
        assert!(
            message.contains("an earlier one that the host did not confirm"),
            "{message}"
        );
        assert!(
            !message.contains("still holds the last checkpoint"),
            "{message}"
        );

        // Nothing got past the rename in any attempt.
        let failure = scripted_journal_failure(
            &[
                Write::OpenRefused(libc::EAGAIN),
                Write::OpenRefused(libc::EACCES),
            ],
            0,
        );
        assert_eq!(
            failure.diagnostic_details().unwrap()["checkpoint"],
            "previous_kept"
        );
        assert!(
            failure
                .to_string()
                .contains("still holds the last checkpoint")
        );
    }

    #[cfg(unix)]
    impl crate::journal::EventStore for RefusingJournalStore {
        type Error = anyhow::Error;

        fn load(&self, _path: &Path) -> anyhow::Result<Option<Vec<u8>>> {
            Ok(None)
        }

        fn persist_atomic(&self, _path: &Path, _contents: &[u8]) -> anyhow::Result<()> {
            Err(anyhow::Error::new(crate::journal::JournalIoFailure::new(
                self.1,
                &std::io::Error::from_raw_os_error(self.0),
            )))
        }
    }

    #[cfg(unix)]
    fn refused_journal_write(os_error: i32) -> ExecutionFailure {
        refused_journal_step(os_error, crate::journal::JournalStep::OpenTemporary)
    }

    #[cfg(unix)]
    fn refused_journal_step(os_error: i32, step: crate::journal::JournalStep) -> ExecutionFailure {
        let error = crate::journal::RunJournal::create_with_store(
            Path::new("memory/journal.json"),
            "run-1",
            "ticket-1",
            std::sync::Arc::new(RefusingJournalStore(os_error, step)),
        )
        .unwrap_err();
        // The runner sees it under whatever context the caller added.
        ExecutionFailure::from_anyhow(
            anyhow::Error::new(error).context("could not record the commit"),
        )
    }

    #[cfg(unix)]
    #[test]
    fn a_persistent_journal_failure_blocks_the_run_as_infrastructure_with_its_cause() {
        let failure = refused_journal_write(libc::EACCES);

        assert_eq!(
            failure.kind(),
            &ExecutionFailureKind::Infrastructure(InfrastructureError {
                component: "recovery_journal".into(),
                retryable: false,
            })
        );
        assert!(!failure.retryable());
        assert_eq!(failure.terminal_outcome(), TerminalOutcome::Blocked);
        assert_eq!(
            failure.telemetry_code(),
            TelemetryErrorCode::LocalInfrastructureFailed
        );
        assert_eq!(
            failure.diagnostic_details().unwrap(),
            serde_json::json!({
                "error_code": "local_infrastructure_failed",
                "classification": "infrastructure",
                "cause": "recovery_journal_io",
                "operation": "persist",
                "step": "open_temporary",
                "io_error_kind": "PermissionDenied",
                "os_error_code": libc::EACCES,
                "transient": false,
                "attempts": 1,
                "checkpoint": "previous_kept",
            })
        );
        let message = failure.to_string();
        assert!(message.contains(&format!("permission denied (os error {})", libc::EACCES)));
        assert!(message.contains("not a code failure"));
        assert!(message.contains("Retrying will not help"));
        assert!(message.contains("still holds the last checkpoint that was saved"));
        // Whether the sandbox was stopped is the executor's to confirm.
        assert!(message.contains("the worker log says whether that was confirmed"));
        assert!(!message.contains("are kept"));
    }

    #[cfg(unix)]
    #[test]
    fn a_transient_journal_failure_that_outlasted_its_retries_is_a_retryable_infrastructure_failure()
     {
        let failure = refused_journal_write(libc::EAGAIN);

        assert_eq!(
            failure.kind(),
            &ExecutionFailureKind::Infrastructure(InfrastructureError {
                component: "recovery_journal".into(),
                retryable: true,
            })
        );
        assert_eq!(failure.terminal_outcome(), TerminalOutcome::Failed);
        let details = failure.diagnostic_details().unwrap();
        assert_eq!(details["transient"], true);
        assert_eq!(details["attempts"], 3);
        assert_eq!(details["os_error_code"], libc::EAGAIN);
        assert!(failure.to_string().contains("can be retried"));
    }

    #[cfg(unix)]
    #[test]
    fn a_journal_failure_never_resolves_as_success_and_keeps_the_sandbox() {
        use crate::outcome::RunOutcome;

        let blocked = RunOutcome::resolve(
            Err(refused_journal_write(libc::ENOSPC)),
            false,
            false,
            true,
            false,
            30,
        );
        assert!(matches!(blocked, RunOutcome::Blocked(_)), "{blocked:?}");
        assert!(blocked.should_retain_sandbox());
        let failed = RunOutcome::resolve(
            Err(refused_journal_write(libc::EBUSY)),
            false,
            false,
            true,
            false,
            30,
        );
        assert!(matches!(failed, RunOutcome::Failed(_)), "{failed:?}");
        assert!(failed.should_retain_sandbox());
    }

    #[cfg(unix)]
    #[test]
    fn a_failure_after_the_rename_does_not_promise_the_previous_checkpoint() {
        let failure = refused_journal_step(libc::EIO, crate::journal::JournalStep::SyncDirectory);

        let details = failure.diagnostic_details().unwrap();
        assert_eq!(details["step"], "sync_directory");
        assert_eq!(details["checkpoint"], "replaced_unconfirmed");
        assert_eq!(details["classification"], "infrastructure");
        assert_eq!(failure.terminal_outcome(), TerminalOutcome::Blocked);
        let message = failure.to_string();
        assert!(
            message.contains("already holds the new checkpoint"),
            "{message}"
        );
        assert!(
            message.contains("did not confirm it is durable"),
            "{message}"
        );
        assert!(
            !message.contains("still holds the last checkpoint"),
            "{message}"
        );
    }

    #[test]
    fn a_journal_that_fails_validation_is_still_an_invalid_checkpoint() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("journal.json");
        std::fs::write(&path, br#"{"schema_version":1,"run_id":"run-1""#).unwrap();
        let error = crate::journal::RunJournal::create(&path, "run-1", "ticket-1").unwrap_err();

        let failure = ExecutionFailure::from_anyhow(anyhow::Error::new(error));

        assert_eq!(
            failure.kind(),
            &ExecutionFailureKind::Recovery(RecoveryError::InvalidCheckpoint)
        );
        assert_eq!(failure.terminal_outcome(), TerminalOutcome::Blocked);
        assert!(failure.diagnostic_details().is_none());
    }

    #[test]
    fn every_top_level_failure_has_one_terminal_outcome_and_telemetry_code() {
        for (failure, outcome, code) in all_failures() {
            assert_eq!(failure.terminal_outcome(), outcome);
            assert_eq!(failure.telemetry_code(), code);
            assert!(!failure.telemetry_code().as_str().is_empty());
        }
    }

    #[test]
    fn policy_fields_cover_every_retryability_dependent_outcome() {
        let cases = [
            ExecutionFailure::from(CancellationError::Command),
            ExecutionFailure::from(ValidationError {
                gate: Some("test".into()),
                repairable: true,
            }),
            ExecutionFailure::from(PublicationError {
                stage: "push".into(),
                retryable: true,
            }),
            ExecutionFailure::from(PublicationError {
                stage: "pull_request".into(),
                retryable: false,
            }),
            ExecutionFailure::from(RecoveryError::JournalWrite),
            ExecutionFailure::from(RecoveryError::InvalidCheckpoint),
            ExecutionFailure::from(RecoveryError::Publication),
            ExecutionFailure::from(InfrastructureError {
                component: "sandbox".into(),
                retryable: false,
            }),
        ];
        let expected = [
            (false, TerminalOutcome::Cancelled),
            (true, TerminalOutcome::Blocked),
            (true, TerminalOutcome::Failed),
            (false, TerminalOutcome::Blocked),
            (true, TerminalOutcome::Failed),
            (false, TerminalOutcome::Blocked),
            (true, TerminalOutcome::Failed),
            (false, TerminalOutcome::Blocked),
        ];
        for (failure, expected) in cases.into_iter().zip(expected) {
            assert_eq!(failure.retryable(), expected.0);
            assert_eq!(failure.terminal_outcome(), expected.1);
        }
    }

    #[test]
    fn retryability_survives_anyhow_conversion() {
        let original = RunFailure::InfrastructureTransient {
            detail: "dns".into(),
        };
        let failure = ExecutionFailure::from_anyhow(anyhow::Error::new(original));
        assert!(failure.retryable());

        let control_plane = ExecutionFailure::from(ControlPlaneError::Retryable {
            operation: "heartbeat".into(),
            status: Some(503),
            request_id: Some("request-1".into()),
        });
        assert!(control_plane.retryable());
    }

    #[test]
    fn formatted_errors_and_sources_do_not_contain_sensitive_fields() {
        let secret = "rg_secret_token_123";
        let failure = ExecutionFailure::with_safe_source(
            ExecutionFailureKind::Access(AccessError::AuthenticationRejected),
            format!("authentication was rejected: authorization Bearer {secret}"),
            format!("credential token={secret}"),
        );
        let chain = format!(
            "{}: {}",
            failure,
            failure.source().expect("safe diagnostic source")
        );
        assert!(!format!("{failure:?}").contains(secret));
        assert!(!format!("{failure}").contains(secret));
        assert!(!chain.contains(secret));
        assert!(failure.source().is_some());
    }

    #[test]
    fn workspace_limit_message_names_the_setting_path_and_readable_size() {
        let home = Path::new("/home/operator");
        let path = home.join(".config/rustgrid-agent/config.json");
        assert_eq!(
            display_config_path(&path, Some(home)),
            "~/.config/rustgrid-agent/config.json"
        );
        assert_eq!(
            display_config_path(Path::new("/etc/rustgrid-agent/agent.json"), Some(home)),
            "/etc/rustgrid-agent/agent.json"
        );
        assert_eq!(
            workspace_limit_message(
                21_474_836_480,
                Some(Path::new("/etc/rustgrid-agent/agent.json"))
            ),
            "The run's workspace reached the worker's 20.0 GiB limit (max_workspace_bytes in /etc/rustgrid-agent/agent.json). Raise it and restart the worker, then run the ticket again."
        );
    }

    #[test]
    fn a_hosted_vm_workspace_limit_names_the_cloud_setting() {
        let failure = ExecutionFailure::from_anyhow_on_hosted_vm(anyhow::Error::new(
            WorkspaceLimitExceeded {
                limit_bytes: 128_849_018_880,
                used_bytes: Some(128_849_018_881),
            },
        ));
        assert_eq!(failure.failure_kind(), FailureKind::ResourceLimit);
        assert!(!failure.retryable());
        let message = format!("{:#}", anyhow::Error::new(failure));
        assert_eq!(
            message,
            "The cloud run's workspace reached its 120.0 GiB limit. RustGrid sizes it from the cloud server's disk: raise HOSTED_AGENTS_MAX_WORKSPACE_BYTES or choose a larger HOSTED_AGENTS_DO_SIZE on the RustGrid server, then run the ticket again."
        );
        assert!(!message.contains("agent.json"));
    }

    #[test]
    fn workspace_limit_stops_are_classified_with_exact_bytes_in_details() {
        let path = Path::new("/etc/rustgrid-agent/agent.json");
        let error = anyhow::Error::new(WorkspaceLimitExceeded {
            limit_bytes: 21_474_836_480,
            used_bytes: None,
        })
        .context("agent session failed");
        let failure = ExecutionFailure::from_anyhow_with_config(error, path);

        assert_eq!(
            failure.kind(),
            &ExecutionFailureKind::ResourceLimit(ResourceLimitError::Workspace {
                limit_bytes: 21_474_836_480,
                used_bytes: None,
            })
        );
        assert!(!failure.retryable());
        assert_eq!(failure.terminal_outcome(), TerminalOutcome::Blocked);
        assert_eq!(
            failure.telemetry_code(),
            TelemetryErrorCode::ResourceLimitExceeded
        );
        // Reported to RustGrid as a resource limit, as AGENT-28 defines.
        assert_eq!(failure.failure_kind(), FailureKind::ResourceLimit);
        let message = format!("{:#}", anyhow::Error::new(failure));
        assert_eq!(
            message,
            "The run's workspace reached the worker's 20.0 GiB limit (max_workspace_bytes in /etc/rustgrid-agent/agent.json). Raise it and restart the worker, then run the ticket again."
        );
        assert!(!message.contains("unclassified"));

        let measured = ExecutionFailure::from_anyhow_with_config(
            anyhow::Error::new(WorkspaceLimitExceeded {
                limit_bytes: 5_368_709_120,
                used_bytes: Some(5_368_709_121),
            }),
            path,
        );
        let details = measured.diagnostic_details().unwrap();
        assert_eq!(details["max_workspace_bytes"], 5_368_709_120u64);
        assert_eq!(details["workspace_bytes"], 5_368_709_121u64);
        assert_eq!(details["error_code"], "resource_limit_exceeded");
    }

    #[test]
    fn provider_account_restrictions_block_for_a_person_with_the_provider_message() {
        let path = Path::new("/etc/rustgrid-agent/agent.json");
        let reported = r#"{"error": {"code": "codex_byok_restricted_by_api_credit_promo", "message": "This organization cannot be used for Codex usage. An Organization Owner must cancel the benefit.", "type": "invalid_request_error"}}"#;
        let exit = AgentProcessExit::from_parts(
            "Codex",
            Some(1),
            None,
            "Reading prompt from stdin...",
            Some(reported),
        );
        let failure = ExecutionFailure::from_anyhow_with_config(anyhow::Error::new(exit), path);
        assert_eq!(failure.kind(), &ExecutionFailureKind::HumanBlocked);
        assert_eq!(failure.terminal_outcome(), TerminalOutcome::Blocked);
        assert_eq!(failure.failure_kind(), FailureKind::HumanIntervention);
        let details = failure.diagnostic_details().unwrap();
        assert_eq!(details["cause"], "provider_account_restricted");
        assert_ne!(details["error_code"], "local_infrastructure_failed");
        let message = format!("{:#}", anyhow::Error::new(failure));
        assert_eq!(
            message,
            "Codex exited unsuccessfully (exit code 1): the model provider refused this account or organization: This organization cannot be used for Codex usage. An Organization Owner must cancel the benefit."
        );
    }

    #[test]
    fn agent_process_exits_carry_their_exit_and_stderr_and_are_classified() {
        let path = Path::new("/etc/rustgrid-agent/agent.json");
        let exit = AgentProcessExit::from_parts(
            "Claude Code",
            Some(1),
            None,
            "starting\nAPI Error: 400 Your credit balance is too low",
            None,
        );
        let failure = ExecutionFailure::from_anyhow_with_config(anyhow::Error::new(exit), path);
        assert_eq!(
            failure.kind(),
            &ExecutionFailureKind::Provider(ProviderError::BudgetExhausted)
        );
        assert_eq!(failure.terminal_outcome(), TerminalOutcome::Blocked);
        assert_eq!(failure.failure_kind(), FailureKind::HumanIntervention);
        let details = failure.diagnostic_details().unwrap();
        assert_eq!(details["exit_code"], 1);
        assert_eq!(details["cause"], "out_of_credits");
        assert_eq!(details["error_code"], "provider_budget_exhausted");
        assert!(
            details["stderr_tail"]
                .as_str()
                .unwrap()
                .contains("credit balance is too low")
        );
        let message = format!("{:#}", anyhow::Error::new(failure));
        assert_eq!(
            message,
            "Claude Code exited unsuccessfully (exit code 1): the model provider account is out of credits"
        );

        let rate_limited = ExecutionFailure::from_anyhow(anyhow::Error::new(
            AgentProcessExit::from_parts("Codex", Some(1), None, "", Some("429 Too Many Requests")),
        ));
        assert!(rate_limited.retryable());
        assert_eq!(rate_limited.terminal_outcome(), TerminalOutcome::Failed);

        let killed = ExecutionFailure::from_anyhow(anyhow::Error::new(
            AgentProcessExit::from_parts("Codex", None, Some(9), "", None),
        ));
        assert_eq!(killed.terminal_outcome(), TerminalOutcome::Blocked);
        assert_eq!(killed.diagnostic_details().unwrap()["signal"], 9);

        let timed_out = ExecutionFailure::from_anyhow(anyhow::Error::new(
            AgentProcessExit::from_parts("Codex", Some(124), None, "", None),
        ));
        assert_eq!(timed_out.terminal_outcome(), TerminalOutcome::TimedOut);

        let unrecognized = ExecutionFailure::from_anyhow(
            anyhow::Error::new(AgentProcessExit::from_parts(
                "Claude Code",
                Some(1),
                None,
                "boom",
                None,
            ))
            .context("agent session failed"),
        );
        assert_eq!(unrecognized.terminal_outcome(), TerminalOutcome::Blocked);
        let message = format!("{:#}", anyhow::Error::new(unrecognized));
        assert!(!message.contains("unclassified"), "{message}");
        assert!(
            message.contains("the agent process failed without a recognizable cause"),
            "{message}"
        );
    }

    #[test]
    fn a_gate_out_of_memory_is_infrastructure_and_names_executor_memory() {
        let failure = ExecutionFailure::from_anyhow(
            RunFailure::GateOutOfMemory {
                gate_id: "repository_gate".into(),
                retry: crate::gate_memory::OutOfMemoryRetry::KilledAgain { build_jobs: 2 },
                sandbox: Some(crate::gate_memory::SandboxResources {
                    cpus: 4,
                    memory_bytes: 8 * 1024 * 1024 * 1024,
                }),
            }
            .into(),
        );
        assert_eq!(failure.terminal_outcome(), TerminalOutcome::Blocked);
        assert!(!failure.retryable());
        assert_eq!(
            failure.telemetry_code(),
            TelemetryErrorCode::LocalInfrastructureFailed
        );
        assert_eq!(failure.failure_kind(), FailureKind::ResourceLimit);
        let details = failure.diagnostic_details().unwrap();
        assert_eq!(details["classification"], "infrastructure");
        assert_eq!(details["cause"], "out_of_memory");
        assert_eq!(details["setting"], "executor.memory");
        assert_eq!(details["sandbox_memory_bytes"], 8u64 * 1024 * 1024 * 1024);
        let message = format!("{:#}", anyhow::Error::new(failure));
        assert!(message.contains("not a code failure"), "{message}");
        assert!(message.contains("`executor.memory`"), "{message}");
        assert!(message.contains("8 GiB"), "{message}");
    }

    #[test]
    fn an_unavailable_start_commit_is_a_typed_failure_for_a_person() {
        for (problem, code) in [
            (
                crate::run_error::StartCommitProblem::Unreachable,
                "unreachable",
            ),
            (
                crate::run_error::StartCommitProblem::NotOnBranch,
                "not_on_branch",
            ),
        ] {
            let failure = ExecutionFailure::from_anyhow(
                RunFailure::StartCommitUnavailable {
                    commit: "0123456789abcdef0123456789abcdef01234567".into(),
                    branch: "agent/rg-1-fix".into(),
                    problem,
                }
                .into(),
            );
            assert_eq!(failure.terminal_outcome(), TerminalOutcome::Blocked);
            assert!(!failure.retryable());
            assert_eq!(failure.failure_kind(), FailureKind::HumanIntervention);
            assert_eq!(
                failure.metadata(),
                serde_json::json!({
                    "failure_kind": "human_intervention",
                    "start_commit_failure": code,
                })
            );
        }
    }

    #[test]
    fn a_missing_gate_environment_is_sent_as_human_intervention_with_its_details() {
        let failure = ExecutionFailure::from_anyhow(
            RunFailure::GateEnvironmentMissing {
                gate_id: "npm_test".into(),
                missing: crate::gate_environment::MissingEnvironment {
                    signature: "Playwright browserType.launch: Executable doesn't exist".into(),
                    missing: "Firefox and WebKit aren't installed".into(),
                    remedy: "run `playwright install firefox webkit`".into(),
                },
            }
            .into(),
        );
        assert_eq!(failure.terminal_outcome(), TerminalOutcome::Blocked);
        assert!(!failure.retryable());
        // RustGrid's AgentRunFailureKind has no missing-environment value.
        assert_eq!(failure.failure_kind(), FailureKind::HumanIntervention);
        assert_eq!(failure.failure_kind().as_str(), "human_intervention");
        let details = failure.diagnostic_details().unwrap();
        assert_eq!(details["classification"], "infrastructure");
        assert_eq!(details["gate_id"], "npm_test");
        assert_eq!(
            details["signature"],
            "Playwright browserType.launch: Executable doesn't exist"
        );
        assert_eq!(details["missing"], "Firefox and WebKit aren't installed");
        assert_eq!(details["remedy"], "run `playwright install firefox webkit`");

        let declined = ExecutionFailure::from_anyhow(
            RunFailure::ValidationRepairDeclinedChange {
                summary: "Only Chromium is installed.".into(),
                diagnostics: "npm test failed".into(),
            }
            .into(),
        );
        assert_eq!(declined.failure_kind(), FailureKind::HumanIntervention);
        assert_eq!(declined.terminal_outcome(), TerminalOutcome::Blocked);
    }

    #[test]
    fn other_unclassified_failures_keep_their_message() {
        let path = Path::new("/etc/rustgrid-agent/agent.json");
        let failure =
            ExecutionFailure::from_anyhow_with_config(anyhow::anyhow!("disk is read-only"), path);
        assert!(failure.diagnostic_details().is_none());
        assert_eq!(
            format!("{:#}", anyhow::Error::new(failure)),
            "disk is read-only: an unclassified local worker operation failed"
        );
    }

    #[test]
    fn lease_loss_forbids_terminal_writes_and_cancellation_is_not_infrastructure() {
        let lease = ExecutionFailure::new(
            ExecutionFailureKind::LeaseLost {
                operation: "heartbeat".into(),
            },
            "lease lost",
        );
        assert!(!lease.may_publish_terminal_state());

        let cancellation = ExecutionFailure::from(CancellationError::Requested);
        assert!(cancellation.may_publish_terminal_state());
        assert_eq!(cancellation.terminal_outcome(), TerminalOutcome::Cancelled);
        assert_eq!(
            cancellation.telemetry_code(),
            TelemetryErrorCode::ExecutionCancelled
        );
    }

    #[test]
    fn a_refused_worker_credential_has_its_own_exit_status() {
        let refused = ExecutionFailure::from_anyhow(
            anyhow::Error::new(WorkerCredentialRejected {
                status: 401,
                operation: "agent-workers/w-1/heartbeat".into(),
            })
            .context("RustGrid refused the watcher"),
        );
        assert!(refused.worker_credential_rejected());
        assert_eq!(refused.exit_code(), WORKER_CREDENTIAL_REJECTED_EXIT_CODE);
        assert_eq!(
            refused.kind(),
            &ExecutionFailureKind::Access(AccessError::AuthenticationRejected)
        );
        assert!(refused.to_string().contains("rustgrid-agent login"));

        let outage = ExecutionFailure::from(ControlPlaneError::Retryable {
            operation: "agent-workers/w-1/heartbeat".into(),
            status: Some(500),
            request_id: None,
        });
        assert!(!outage.worker_credential_rejected());
        assert_eq!(outage.exit_code(), 1);
    }
}
