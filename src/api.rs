use std::{
    io::{BufRead, BufReader, Read},
    sync::{Arc, Mutex, PoisonError},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use reqwest::{
    Method, StatusCode,
    blocking::{Client, RequestBuilder},
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::architecture::{ArchitectureEscalation, EscalationRequest};
use crate::config::AppContext;
use crate::verification::{
    CAPABILITY as VERIFICATION_CAPABILITY, JOB_KIND as VERIFICATION_JOB_KIND, VerificationResult,
};
use crate::{
    lifecycle::{AgentRunStatus, LifecycleEvent, StepStatus, TicketStatus, WorkerStatus},
    manifest::ExecutionManifest,
    telemetry::TelemetryBatch,
    token_consumption::TokenConsumption,
};

macro_rules! remote_string_enum {
    ($name:ident { $($variant:ident => $value:literal),+ $(,)? }) => {
        #[derive(Clone, Debug, Eq, PartialEq)]
        pub enum $name {
            $($variant),+,
            Unknown(String),
        }

        impl $name {
            pub fn as_str(&self) -> &str {
                match self {
                    $(Self::$variant => $value),+,
                    Self::Unknown(value) => value,
                }
            }
        }

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
            where
                D: serde::Deserializer<'de>,
            {
                Ok(match String::deserialize(deserializer)?.as_str() {
                    $($value => Self::$variant),+,
                    value => Self::Unknown(value.to_owned()),
                })
            }
        }
    };
}

remote_string_enum!(RemoteWorkerStatus {
    Online => "online",
    Busy => "busy",
    Offline => "offline",
});

remote_string_enum!(QueueEventKind {
    WorkAvailable => "work_available",
    WorkClaimed => "work_claimed",
    WorkRequeued => "work_requeued",
    CapacityAvailable => "capacity_available",
    CapacityChanged => "capacity_changed",
    // Compatibility with queue event names emitted by older control planes.
    TicketAvailable => "ticket.available",
    RunClaimed => "run.claimed",
    RunCancelled => "run.cancelled",
});

remote_string_enum!(QualityGateStatus {
    Passed => "passed",
    Failed => "failed",
});

const WORKERS: &str = "agent-workers";
const RUNS: &str = "agent-runs";
const STANDARD_RETRY_POLICY: RetryPolicy = RetryPolicy::new(6, 250, 30_000);
const GITHUB_TOKEN_RETRY_POLICY: RetryPolicy = RetryPolicy::new(8, 1_000, 30_000);
/// A CI rerun request is retried on the worker's next poll, so it only rides
/// out a brief hiccup here rather than holding the poll.
const CI_RERUN_RETRY_POLICY: RetryPolicy = RetryPolicy::new(2, 500, 2_000);
/// For calls a person is waiting on, such as linking an IDE session.
const QUICK_RETRY_POLICY: RetryPolicy = RetryPolicy::new(2, 250, 1_000);
/// For reads made while a person waits on a hook with a hard time limit.
const SINGLE_ATTEMPT_POLICY: RetryPolicy = RetryPolicy::new(1, 0, 0);
/// For a run's own calls (manifest, step reports, lifecycle events): a `429`
/// does not use up attempts but is retried with jittered backoff, honouring
/// `Retry-After`, while the run's [`RateLimitBudget`] lasts. Other failures
/// keep the standard policy.
const RUN_CONTROL_PLANE_RETRY_POLICY: RetryPolicy = STANDARD_RETRY_POLICY.riding_out_rate_limits();
/// For the storage `GET` behind an attachment download; each attempt fetches
/// a fresh signed URL.
const ATTACHMENT_DOWNLOAD_RETRY_POLICY: RetryPolicy = RetryPolicy::new(3, 500, 5_000);
/// The longest single wait on a `429`, whatever `Retry-After` asks for.
const MAX_RATE_LIMIT_DELAY: Duration = Duration::from_secs(60);
/// How long one run may spend in total waiting out `429`s on its own calls.
pub const RUN_RATE_LIMIT_BUDGET: Duration = Duration::from_secs(300);
/// How often a wait on a `429` checks whether the run stopped.
const RATE_LIMIT_WAIT_SLICE: Duration = Duration::from_millis(100);

type StopCheck = Arc<dyn Fn() -> bool + Send + Sync>;

/// The time one run may spend waiting out RustGrid `429`s. Every clone of a
/// client bound to it with [`RustGridClient::with_rate_limit_budget`] draws on
/// the same allowance, so a step report, an event publish and the event poll
/// that reconciles it share what is left. Only time spent waiting is charged:
/// request round trips and the standard retries of other failures are not.
/// A wait ends early when the run stops or reaches the budget's end; the call
/// then falls back to the standard retry attempts instead of failing at once.
#[derive(Clone)]
pub struct RateLimitBudget(Arc<RateLimitBudgetState>);

struct RateLimitBudgetState {
    total: Duration,
    spent: Mutex<Duration>,
    until: Mutex<Option<Instant>>,
    stop: Mutex<Option<StopCheck>>,
}

impl RateLimitBudget {
    pub fn new(total: Duration) -> Self {
        Self(Arc::new(RateLimitBudgetState {
            total,
            spent: Mutex::new(Duration::ZERO),
            until: Mutex::new(None),
            stop: Mutex::new(None),
        }))
    }

    /// A run's budget before its lease is renewed: waits end within a third
    /// of `lease`, so riding out a `429` on the manifest cannot outlive it.
    pub fn for_run(lease: Duration) -> Self {
        let budget = Self::new(RUN_RATE_LIMIT_BUDGET);
        budget.set_until(Some(Instant::now() + lease / 3));
        budget
    }

    /// The moment no wait may pass, or `None` for no such limit.
    pub fn set_until(&self, until: Option<Instant>) {
        *lock(&self.0.until) = until;
    }

    /// Stops waiting, and gives up on the `429`, once `stop` returns true.
    pub fn stop_when(&self, stop: impl Fn() -> bool + Send + Sync + 'static) {
        *lock(&self.0.stop) = Some(Arc::new(stop));
    }

    fn remaining(&self) -> Duration {
        let left = self.0.total.saturating_sub(*lock(&self.0.spent));
        match *lock(&self.0.until) {
            Some(until) => left.min(until.saturating_duration_since(Instant::now())),
            None => left,
        }
    }

    fn stopped(&self) -> bool {
        let stop = lock(&self.0.stop).clone();
        stop.is_some_and(|stop| stop())
    }

    /// Waits up to `delay`, within what is left. `false`, without waiting
    /// out the delay, when nothing is left or the run stopped.
    pub(crate) fn wait(&self, delay: Duration) -> bool {
        let remaining = self.remaining();
        if remaining.is_zero() || self.stopped() {
            return false;
        }
        let started = Instant::now();
        let delay = delay.min(remaining);
        // Charge the time actually spent, so a wait shorter than the clock's
        // resolution still draws the budget down.
        let mut charged = Duration::ZERO;
        loop {
            let elapsed = started.elapsed();
            *lock(&self.0.spent) += elapsed.saturating_sub(charged);
            charged = elapsed;
            let left = delay.saturating_sub(elapsed);
            if left.is_zero() {
                break;
            }
            std::thread::sleep(left.min(RATE_LIMIT_WAIT_SLICE));
            if self.stopped() {
                *lock(&self.0.spent) += started.elapsed().saturating_sub(charged);
                return false;
            }
        }
        true
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[derive(Clone, Copy)]
struct RetryPolicy {
    max_attempts: u32,
    base_delay_ms: u64,
    max_delay_ms: u64,
    /// Whether a `429` draws on the run's [`RateLimitBudget`] instead of
    /// using up attempts.
    rides_out_rate_limits: bool,
}

impl RetryPolicy {
    const fn new(max_attempts: u32, base_delay_ms: u64, max_delay_ms: u64) -> Self {
        Self {
            max_attempts,
            base_delay_ms,
            max_delay_ms,
            rides_out_rate_limits: false,
        }
    }

    const fn riding_out_rate_limits(mut self) -> Self {
        self.rides_out_rate_limits = true;
        self
    }
}

#[derive(Clone)]
pub struct RustGridClient {
    http: Client,
    base_url: String,
    api_key: String,
    session_id: Uuid,
    max_concurrency: usize,
    capabilities: Vec<String>,
    /// Replaces every call's retry policy; see [`RustGridClient::with_single_attempts`].
    retry_override: Option<RetryPolicy>,
    /// The run's shared allowance for waiting out `429`s; without one each
    /// call gets [`RUN_RATE_LIMIT_BUDGET`] of its own.
    rate_limits: Option<RateLimitBudget>,
    #[cfg(test)]
    local_fixture: bool,
}

#[derive(Clone, Debug, Deserialize)]
pub struct Worker {
    pub id: String,
    pub status: RemoteWorkerStatus,
    #[serde(default = "default_worker_capacity")]
    pub max_concurrency: usize,
    #[serde(default)]
    pub active_runs: usize,
    #[serde(default)]
    pub available_slots: usize,
}

fn default_worker_capacity() -> usize {
    1
}

/// What this version of the worker can run besides plain coding runs.
fn default_capabilities() -> Vec<String> {
    vec![
        VERIFICATION_CAPABILITY.to_owned(),
        crate::starting_point::CAPABILITY.to_owned(),
        crate::starting_point::START_COMMIT_CAPABILITY.to_owned(),
        crate::manifest::QUALITY_GATE_POLICY_CAPABILITY.to_owned(),
        crate::manifest::LOCAL_GATES_ONLY_COMPLETION_CAPABILITY.to_owned(),
    ]
}

#[derive(Clone, Debug, Deserialize)]
pub struct Ticket {
    pub id: String,
    #[serde(alias = "ticket_key", alias = "key", alias = "project_key")]
    pub key: String,
    pub title: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub comments: Vec<Comment>,
    #[serde(default, alias = "fields")]
    pub custom_fields: Value,
    #[serde(default)]
    pub previous_quality_gate_failures: Vec<QualityGateFailure>,
    /// The parent epic and dependency context, when the ticket carries it.
    #[serde(default)]
    pub hierarchy: Option<crate::hierarchy::HierarchyContext>,
    /// The ticket's status when it was fetched.
    #[serde(default)]
    pub status: Option<String>,
    #[serde(skip)]
    pub row_version: i64,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Comment {
    #[serde(default, alias = "body", alias = "text")]
    pub content: String,
    #[serde(default, alias = "author_name", alias = "author_id")]
    pub author: Option<Value>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct QualityGateFailure {
    #[serde(default)]
    pub command: Option<String>,
    #[serde(default, alias = "output", alias = "error")]
    pub message: String,
}

#[derive(Clone, Debug, Deserialize)]
pub struct AgentRun {
    pub id: String,
    pub ticket_id: String,
    pub row_version: i64,
}

#[derive(Clone, Debug, Deserialize)]
pub struct GitHubAccessToken {
    pub token: String,
    pub expires_at: String,
    pub repository: String,
    #[serde(default)]
    pub permissions: Value,
}

/// Run-scoped credential for RustGrid's model gateway. RustGrid attaches the
/// tenant's provider key server-side; the key itself never reaches the worker.
#[derive(Clone, Deserialize)]
pub struct ModelGatewayToken {
    pub token: String,
    pub expires_at: String,
    pub provider: String,
    pub model: String,
    /// Gateway path relative to the API root, for example `/agent-gateway/anthropic`.
    pub base_path: String,
}

impl std::fmt::Debug for ModelGatewayToken {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ModelGatewayToken")
            .field("token", &"<redacted>")
            .field("expires_at", &self.expires_at)
            .field("provider", &self.provider)
            .field("model", &self.model)
            .field("base_path", &self.base_path)
            .finish()
    }
}

#[derive(Clone, Debug, Deserialize)]
pub struct AgentRunEvent {
    pub sequence: u64,
    pub data: Value,
}

#[derive(Clone, Debug, Deserialize)]
pub struct AgentRunEvents {
    pub items: Vec<AgentRunEvent>,
    pub next_sequence: u64,
}

#[derive(Clone, Debug, Deserialize)]
pub struct AgentQueueEvent {
    pub sequence: u64,
    pub event_type: QueueEventKind,
    #[serde(default)]
    pub run_id: Option<String>,
    #[serde(default)]
    pub project_id: Option<String>,
    #[serde(default)]
    pub ticket_id: Option<String>,
    #[serde(default)]
    pub worker_id: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct AgentQueueEvents {
    pub worker: Worker,
    pub items: Vec<AgentQueueEvent>,
    pub next_sequence: u64,
}

#[derive(Debug, Deserialize)]
struct Page<T> {
    items: Vec<T>,
}

#[derive(Debug, Deserialize)]
struct AgentWorkerRunPage {
    items: Vec<AgentWorkerRun>,
}

#[derive(Debug, Deserialize)]
struct AgentWorkerRun {
    id: String,
    #[serde(default)]
    ticket_id: Option<String>,
    #[serde(default)]
    project_id: String,
    worker_id: String,
    status: String,
    row_version: i64,
    /// `verification` for a verification job; absent for a coding run.
    #[serde(default)]
    kind: Option<String>,
}

/// A verification job with a fixed server lease, separate from coding runs.
#[derive(Clone, Debug)]
pub struct VerificationAssignment {
    pub id: String,
    pub lease_expires_at_unix: i64,
    pub server_time_unix: i64,
    pub deadline: Instant,
    /// The job payload, validated when the job starts so a malformed one is
    /// reported as an error rather than hiding the worker's other work.
    pub payload: Value,
}

#[derive(Debug, Deserialize)]
struct VerificationClaim {
    verification_id: String,
    kind: String,
    payload: Value,
    lease_expires_at_unix: i64,
    server_time_unix: i64,
}

impl VerificationClaim {
    fn assignment(self, request_started: Instant) -> Result<VerificationAssignment> {
        if self.kind != VERIFICATION_JOB_KIND
            || self.verification_id.trim().is_empty()
            || self.server_time_unix <= 0
            || self.lease_expires_at_unix <= self.server_time_unix
        {
            anyhow::bail!("invalid worker verification assignment");
        }
        Ok(VerificationAssignment {
            id: self.verification_id,
            payload: self.payload,
            lease_expires_at_unix: self.lease_expires_at_unix,
            server_time_unix: self.server_time_unix,
            deadline: request_started
                + Duration::from_secs(
                    self.lease_expires_at_unix
                        .saturating_sub(self.server_time_unix)
                        .saturating_sub(2)
                        .clamp(0, 14400) as u64,
                ),
        })
    }
}

pub struct VerificationRecovery {
    pub jobs: Vec<VerificationAssignment>,
    pub server_time_unix: i64,
}

#[derive(Deserialize)]
struct VerificationRecoveryPage {
    items: Vec<VerificationClaim>,
    server_time_unix: i64,
}

/// Everything RustGrid has assigned to this worker and not yet finished.
#[derive(Clone, Debug, Default)]
pub struct AssignedWork {
    pub runs: Vec<AgentRun>,
    pub verifications: Vec<VerificationAssignment>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct AgentWorkerStatus {
    pub id: String,
    pub name: String,
    pub status: String,
    #[serde(default)]
    pub last_seen_at: Option<String>,
    #[serde(default)]
    pub agent_version: Option<String>,
}

#[derive(Debug, Deserialize)]
struct AgentWorkersPage {
    items: Vec<AgentWorkerStatus>,
}

#[derive(Debug, Deserialize)]
struct QualityGateRecord {
    status: QualityGateStatus,
    #[serde(default)]
    checks: Value,
    #[serde(default)]
    summary: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct InteractiveRunStarted {
    pub run: InteractiveRun,
    pub ticket: InteractiveRunTicket,
    pub created: bool,
    /// The architecture contract the session works under
    /// (`AgentArchitectureContext`), or null when the project defines none.
    /// Kept raw so a contract this version cannot read never fails the link.
    #[serde(default)]
    pub architecture: Option<Value>,
}

/// A ticket as an IDE session sees it when it links to it.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct TicketDetails {
    pub id: String,
    pub title: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default)]
    pub priority: Option<String>,
    #[serde(default, rename = "type")]
    pub kind: Option<String>,
}

/// One file attached to a ticket.
#[derive(Clone, Debug, Deserialize)]
pub struct TicketAttachment {
    pub id: String,
    pub filename: String,
    #[serde(default)]
    pub mime: Option<String>,
    #[serde(default)]
    pub size_bytes: Option<i64>,
    #[serde(default)]
    pub sha256: Option<String>,
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default)]
    pub virus_status: Option<String>,
}

/// `AgentRunUpdatesResponse`: what changed on a run's ticket since a cursor.
/// Items can repeat across responses; they are deduplicated by `id`.
#[derive(Clone, Debug, Deserialize)]
pub struct RunUpdates {
    pub cursor: String,
    #[serde(default)]
    pub has_more: bool,
    #[serde(default)]
    pub architecture: RunArchitectureUpdate,
    /// Raised or decided since the cursor, oldest change first.
    #[serde(default)]
    pub escalations: Vec<ArchitectureEscalation>,
    /// The ticket as it is now, when it changed (always on the first poll).
    #[serde(default)]
    pub ticket: Option<RunTicketUpdate>,
    /// Comments written or edited since the cursor (all of them on the first
    /// poll).
    #[serde(default)]
    pub comments: Vec<RunCommentUpdate>,
}

/// `L1CycleResponse`: one L1 cycle of a run, as every L1 cycle operation
/// answers it. Only the fields the trace reads.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct L1Cycle {
    pub id: String,
    /// `L1CycleState`: `instructed`, `validating`, `awaiting_confirmation`,
    /// `executing`, `recommending`, `reported` or `returned`.
    pub state: String,
    /// `L1Mode`: `execute` or `recommend`.
    pub mode: String,
    pub instruction: String,
    /// 1-based position among the run's cycles.
    pub sequence: i64,
    /// `L1TerminationReason`, set once the cycle is `reported`.
    #[serde(default)]
    pub termination_reason: Option<String>,
    #[serde(default)]
    pub outcome_summary: Option<String>,
    /// The action kind the person chose when opening the cycle; the worker
    /// declares exactly this one. Null when the person left it open, or from
    /// a RustGrid older than API 3.38.0.
    #[serde(default)]
    pub chosen_action_kind: Option<String>,
    /// `L1ActionClass` of the declared action, once one is declared.
    #[serde(default)]
    pub action_class: Option<String>,
    /// The question the run asked instead of acting (`needs_clarification`).
    #[serde(default)]
    pub clarification_question: Option<String>,
    /// The person who gave the instruction. Null from a RustGrid that does
    /// not say, which is never taken to be the session's own person.
    #[serde(default)]
    pub instructed_by: Option<String>,
}

/// `L1ConfirmationResponse`: what a person must confirm or decline before a
/// held action runs. Only the fields the trace reads.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct L1Confirmation {
    /// The held action's catalogue kind, or its class.
    pub action_kind: String,
    /// The permission a person needs in the ticket's project to decide.
    pub permission: String,
    pub expires_at: String,
    /// `confirmed`, `declined`, `expired` or `void`; null while undecided.
    #[serde(default)]
    pub decision: Option<String>,
}

/// `L1ContractResponse`: the rules the run's agent follows in every cycle.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct L1Contract {
    pub version: String,
    pub text: String,
}

/// `ProjectAutonomyResponse`: `off` unless a project admin set `l1`.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct ProjectAutonomy {
    pub autonomy_level: String,
}

/// RustGrid refused an L1 call for a reason its contract names: a `4xx`
/// whose `ErrorEnvelope.code` is one of the `l1_…` codes. Sending the same
/// call again does not change it. Any other failure (a `404`, a `403`
/// without an L1 code, a `5xx`) is an error, not a refusal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct L1Refusal {
    pub status: u16,
    /// For example `l1_worker_required` or `l1_cycle_second_action`.
    pub code: String,
    /// RustGrid's message, for a person to read.
    pub message: String,
}

/// What RustGrid answered a report on an L1 cycle.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum L1Answer {
    /// The cycle after the call.
    Cycle(L1Cycle),
    Refused(L1Refusal),
}

/// `AgentRunCommentUpdate`: a comment written or edited since the cursor.
#[derive(Clone, Debug, Deserialize)]
pub struct RunCommentUpdate {
    pub id: String,
    pub body: String,
    pub created_at: String,
    pub updated_at: String,
}

/// `AgentRunArchitectureUpdate`.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct RunArchitectureUpdate {
    #[serde(default)]
    pub changed: bool,
    #[serde(default)]
    pub current_version: Option<i32>,
    #[serde(default)]
    pub pinned_version: Option<i32>,
    #[serde(default)]
    pub stale: bool,
}

/// `AgentRunTicketUpdate`: the run's ticket as it is now.
#[derive(Clone, Debug, Deserialize)]
pub struct RunTicketUpdate {
    pub key: String,
    pub title: String,
    #[serde(default)]
    pub description: Option<String>,
    pub status: String,
}

#[derive(Deserialize)]
struct TicketAttachmentList {
    items: Vec<TicketAttachment>,
}

#[derive(Debug, Deserialize)]
pub struct InteractiveRun {
    pub id: String,
    pub status: String,
    /// The run's metadata, which holds the branch and head it reported. A
    /// metadata update replaces it, so updates start from this copy.
    #[serde(default)]
    pub metadata: Value,
    #[serde(default)]
    pub row_version: Option<i64>,
}

#[derive(Debug, Deserialize)]
pub struct InteractiveRunTicket {
    pub id: String,
    pub key: String,
    pub title: String,
}

#[derive(Debug, Deserialize)]
struct AttachmentDownloadTarget {
    url: String,
}

impl RustGridClient {
    pub fn new(context: &AppContext) -> Result<Self> {
        Self::with_timeout(context, Duration::from_secs(30))
    }

    /// A client for calls a person is waiting on, which must give up sooner.
    pub fn with_timeout(context: &AppContext, timeout: Duration) -> Result<Self> {
        Ok(Self {
            http: Client::builder()
                .timeout(timeout)
                .user_agent(concat!("rustgrid-agent/", env!("CARGO_PKG_VERSION")))
                .build()?,
            base_url: context.api_url.trim_end_matches('/').to_owned(),
            api_key: context.require_api_key()?.to_owned(),
            session_id: Uuid::new_v4(),
            max_concurrency: context.config.max_concurrency,
            capabilities: default_capabilities(),
            retry_override: None,
            rate_limits: None,
            #[cfg(test)]
            local_fixture: false,
        })
    }

    /// A client for a test server at `base_url`.
    #[cfg(test)]
    pub(crate) fn for_tests(base_url: &str) -> Self {
        Self {
            http: Client::builder()
                .timeout(Duration::from_secs(5))
                .build()
                .expect("test client must build"),
            base_url: base_url.trim_end_matches('/').to_owned(),
            api_key: "test-key".into(),
            session_id: Uuid::new_v4(),
            max_concurrency: 1,
            capabilities: default_capabilities(),
            retry_override: None,
            rate_limits: None,
            local_fixture: false,
        }
    }

    /// [`Self::for_tests`] with a credential of the test's own.
    #[cfg(test)]
    pub(crate) fn for_tests_with_key(base_url: &str, api_key: &str) -> Self {
        let mut client = Self::for_tests(base_url);
        client.api_key = api_key.to_owned();
        client
    }

    /// Only the explicit disposable IPv4 loopback fixture may use this
    /// test-only credential. Neither general nor source-route requests use
    /// system proxies or redirects in this mode.
    #[cfg(test)]
    pub(crate) fn for_local_fixture(base_url: &str, api_key: &str) -> Result<Self> {
        let url = reqwest::Url::parse(base_url)?;
        anyhow::ensure!(
            url.scheme() == "http"
                && url.host_str() == Some("127.0.0.1")
                && url.port().is_some()
                && url.username().is_empty()
                && url.password().is_none()
                && url.query().is_none()
                && url.fragment().is_none()
                && url.path() == "/api/v1",
            "local fixture requires an explicit IPv4 loopback API endpoint"
        );
        Ok(Self {
            http: Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .timeout(Duration::from_secs(5))
                .build()?,
            base_url: base_url.to_owned(),
            api_key: api_key.to_owned(),
            session_id: Uuid::new_v4(),
            max_concurrency: 1,
            capabilities: default_capabilities(),
            retry_override: None,
            rate_limits: None,
            local_fixture: true,
        })
    }

    /// Replaces the capabilities this worker advertises in its heartbeat.
    /// RustGrid only assigns work whose kind the worker advertises.
    pub fn with_capabilities(mut self, capabilities: Vec<String>) -> Self {
        self.capabilities = capabilities;
        self
    }

    /// A client that sends every call once, for callers that retry on their
    /// own schedule, such as the watcher riding out a RustGrid outage.
    pub fn with_single_attempts(mut self) -> Self {
        self.retry_override = Some(SINGLE_ATTEMPT_POLICY);
        self
    }

    /// A client whose run calls, and those of its clones, share `budget` for
    /// waiting out `429`s.
    pub fn with_rate_limit_budget(&self, budget: RateLimitBudget) -> Self {
        let mut client = self.clone();
        client.rate_limits = Some(budget);
        client
    }

    /// Whether this worker advertises `capability`, and so may run its jobs.
    pub fn advertises(&self, capability: &str) -> bool {
        self.capabilities.iter().any(|item| item == capability)
    }

    pub fn heartbeat(&self, worker_id: &str) -> Result<()> {
        self.heartbeat_with_status(worker_id, WorkerStatus::Online)
    }

    pub fn heartbeat_with_status(&self, worker_id: &str, status: WorkerStatus) -> Result<()> {
        self.send_empty(
            Method::POST,
            &format!("{WORKERS}/{worker_id}/heartbeat"),
            Some(json!({
                "status": status.as_str(),
                "max_concurrency": self.max_concurrency,
                "capabilities": self.capabilities
            })),
            None,
        )
    }

    pub fn worker_status(&self, worker_id: &str) -> Result<AgentWorkerStatus> {
        let page: AgentWorkersPage = self.send_json(Method::GET, WORKERS, None, None, &[], None)?;
        page.items
            .into_iter()
            .find(|worker| worker.id == worker_id)
            .with_context(|| format!("authenticated worker {worker_id} was not found"))
    }

    pub fn extend_lease(
        &self,
        run_id: &str,
        worker_id: &str,
        lease_seconds: u64,
    ) -> Result<AgentRun> {
        self.send_json(
            Method::POST,
            &format!("{RUNS}/{run_id}/lease"),
            Some(json!({
                "worker_id": worker_id,
                "lease_seconds": lease_seconds
            })),
            Some(&format!("lease-{run_id}-{}", Uuid::new_v4())),
            &[],
            None,
        )
    }

    pub fn execution_manifest(&self, run_id: &str) -> Result<ExecutionManifest> {
        let value = self
            .send_value_with_policy(
                Method::GET,
                &format!("{RUNS}/{run_id}/manifest"),
                None,
                None,
                None,
                RUN_CONTROL_PLANE_RETRY_POLICY,
            )
            .map_err(HttpFailure::execution_manifest_error)?;
        deserialize_envelope(value, &[]).map_err(|_| {
            crate::error::RecoveryFailureObservation::ManifestRead(
                crate::error::ManifestReadFailure::Unknown,
            )
            .into()
        })
    }

    /// Raises an architecture escalation instead of crossing a boundary. Requires
    /// an active lease on the run.
    pub fn raise_architecture_escalation(
        &self,
        run_id: &str,
        request: &EscalationRequest,
    ) -> Result<ArchitectureEscalation> {
        let body = serde_json::to_value(request)?;
        let fingerprint = payload_fingerprint(&body);
        let escalation: ArchitectureEscalation = self.send_json(
            Method::POST,
            &format!("{RUNS}/{run_id}/architecture-escalations"),
            Some(body),
            Some(&format!("architecture-escalation-{run_id}-{fingerprint}")),
            &[],
            None,
        )?;
        if escalation.id.trim().is_empty()
            || escalation
                .agent_run_id
                .as_deref()
                .is_some_and(|id| id != run_id)
        {
            bail!("RustGrid returned an invalid architecture escalation response");
        }
        Ok(escalation)
    }

    pub fn download_attachment(&self, attachment_id: &str, max_bytes: u64) -> Result<Vec<u8>> {
        self.download_attachment_path(&format!("attachments/{attachment_id}/download"), max_bytes)
    }

    pub fn download_attachment_variant(
        &self,
        attachment_id: &str,
        kind: &str,
        max_bytes: u64,
    ) -> Result<Vec<u8>> {
        self.download_attachment_path(
            &format!(
                "attachments/{attachment_id}/variants/{}/download",
                url_encode(kind)
            ),
            max_bytes,
        )
    }

    /// Fetches attachment bytes from storage, retrying a dropped connection,
    /// timeout, `408`, `429` or `5xx` with backoff. Each attempt asks RustGrid
    /// for a fresh signed URL, since an earlier one may have expired. Errors
    /// name the status or transport error kind, never the signed URL.
    fn download_attachment_path(&self, path: &str, max_bytes: u64) -> Result<Vec<u8>> {
        let policy = self
            .retry_override
            .unwrap_or(ATTACHMENT_DOWNLOAD_RETRY_POLICY);
        let mut attempt: u32 = 0;
        loop {
            let target: AttachmentDownloadTarget =
                self.send_json(Method::GET, path, None, None, &[], None)?;
            let (cause, retry_after) = match self.fetch_attachment_bytes(&target.url, max_bytes) {
                Ok(bytes) => return Ok(bytes),
                Err(StorageFetchError::Permanent(message)) => {
                    bail!("attachment storage download for {path} {message}")
                }
                Err(StorageFetchError::Transient { cause, retry_after }) => (cause, retry_after),
            };
            attempt += 1;
            if attempt >= policy.max_attempts {
                return Err(AttachmentStorageUnavailable {
                    path: path.to_owned(),
                    attempts: attempt,
                    cause,
                }
                .into());
            }
            let mut delay = match retry_after {
                Some(seconds) => {
                    Duration::from_secs(seconds).min(Duration::from_millis(policy.max_delay_ms))
                }
                None => retry_delay(attempt - 1, self.session_id, policy),
            };
            if let Some(budget) = &self.rate_limits {
                delay = delay.min(budget.remaining());
            }
            let stopped = || AttachmentStorageUnavailable {
                path: path.to_owned(),
                attempts: attempt,
                cause: format!("{cause}; the run stopped before the next attempt"),
            };
            if self
                .rate_limits
                .as_ref()
                .is_some_and(RateLimitBudget::stopped)
            {
                return Err(stopped().into());
            }
            let (next, max_attempts) = (attempt + 1, policy.max_attempts);
            let wait_ms = delay.as_millis();
            eprintln!(
                "[warning] attachment storage download for {path} failed ({cause}); retrying attempt {next} of {max_attempts} in {wait_ms}ms"
            );
            if !self.wait_before_storage_retry(delay) {
                return Err(stopped().into());
            }
        }
    }

    /// Waits `delay` before another storage attempt. With a run's budget the
    /// wait is sliced so it ends, returning `false`, as soon as the run stops.
    fn wait_before_storage_retry(&self, delay: Duration) -> bool {
        let Some(budget) = &self.rate_limits else {
            std::thread::sleep(delay);
            return true;
        };
        let deadline = Instant::now() + delay;
        loop {
            if budget.stopped() {
                return false;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return true;
            }
            std::thread::sleep(left.min(RATE_LIMIT_WAIT_SLICE));
        }
    }

    fn fetch_attachment_bytes(
        &self,
        url: &str,
        max_bytes: u64,
    ) -> std::result::Result<Vec<u8>, StorageFetchError> {
        let mut response = match self.http.get(url).send() {
            Ok(response) => response,
            Err(error) => {
                return Err(StorageFetchError::Transient {
                    cause: transport_error_kind(&error).to_owned(),
                    retry_after: None,
                });
            }
        };
        let status = response.status();
        if !status.is_success() {
            if status.is_server_error()
                || status == StatusCode::TOO_MANY_REQUESTS
                || status == StatusCode::REQUEST_TIMEOUT
            {
                let retry_after = response
                    .headers()
                    .get("retry-after")
                    .and_then(|value| value.to_str().ok())
                    .and_then(|value| value.trim().parse::<u64>().ok());
                return Err(StorageFetchError::Transient {
                    cause: format!("returned {status}"),
                    retry_after,
                });
            }
            return Err(StorageFetchError::Permanent(format!("returned {status}")));
        }
        if response
            .content_length()
            .is_some_and(|length| length > max_bytes)
        {
            return Err(StorageFetchError::Permanent(format!(
                "exceeds {max_bytes} bytes"
            )));
        }
        let mut bytes = Vec::new();
        response
            .by_ref()
            .take(max_bytes.saturating_add(1))
            .read_to_end(&mut bytes)
            .map_err(|error| {
                // Only the error kind: reqwest's message includes the signed URL.
                let cause = match error
                    .get_ref()
                    .and_then(|inner| inner.downcast_ref::<reqwest::Error>())
                {
                    Some(inner) => format!("body read failed ({})", transport_error_kind(inner)),
                    None => format!("body read failed ({:?})", error.kind()),
                };
                StorageFetchError::Transient {
                    cause,
                    retry_after: None,
                }
            })?;
        if bytes.len() as u64 > max_bytes {
            return Err(StorageFetchError::Permanent(format!(
                "exceeds {max_bytes} bytes"
            )));
        }
        Ok(bytes)
    }

    pub fn queue_events(&self, worker_id: &str, after_sequence: u64) -> Result<AgentQueueEvents> {
        self.send_json(
            Method::GET,
            &format!("{WORKERS}/{worker_id}/queue?after_sequence={after_sequence}&limit=500"),
            None,
            None,
            &[],
            None,
        )
    }

    pub fn wait_for_queue_event(
        &self,
        worker_id: &str,
        after_sequence: u64,
        timeout: Duration,
    ) -> Result<Option<u64>> {
        let path =
            format!("{WORKERS}/{worker_id}/queue/stream?after_sequence={after_sequence}&limit=100");
        let response = match self
            .request(Method::GET, &path)
            .header("Accept", "text/event-stream")
            .header("Last-Event-ID", after_sequence)
            .timeout(timeout)
            .send()
        {
            Ok(response) => response,
            Err(error) if error.is_timeout() => return Ok(None),
            Err(error) => return Err(error).context("agent queue stream failed"),
        };
        let status = response.status();
        if !status.is_success() {
            // Typed, so the watcher can tell a refused credential from an outage.
            let request_id = response
                .headers()
                .get("x-request-id")
                .and_then(|value| value.to_str().ok())
                .map(str::to_owned);
            let text = response.text().unwrap_or_default();
            return Err(HttpFailure {
                status,
                path,
                request_id,
                error_code: response_error_code(&text),
                body: truncate(&redact_remote_body(&text), 2000),
            }
            .into());
        }
        for line in BufReader::new(response).lines() {
            let line = match line {
                Ok(line) => line,
                Err(error) if is_idle_stream_timeout(&error) => return Ok(None),
                Err(error) => return Err(error).context("failed to read agent queue stream"),
            };
            if line.trim() == ": keepalive" {
                return Ok(None);
            }
            if let Some(value) = line.strip_prefix("id:") {
                return value
                    .trim()
                    .parse::<u64>()
                    .map(Some)
                    .context("agent queue stream returned an invalid sequence");
            }
        }
        Ok(None)
    }

    pub fn issue_github_token(&self, run_id: &str) -> Result<GitHubAccessToken> {
        let path = format!("{RUNS}/{run_id}/github-token");
        let idempotency_key = format!("github-token-{run_id}-{}", Uuid::new_v4());
        let token: GitHubAccessToken = deserialize_envelope(
            self.send_value_with_policy(
                Method::POST,
                &path,
                None,
                Some(&idempotency_key),
                None,
                GITHUB_TOKEN_RETRY_POLICY,
            )?,
            &[],
        )?;
        if token.token.trim().is_empty()
            || token.expires_at.trim().is_empty()
            || token.repository.trim().is_empty()
        {
            anyhow::bail!("RustGrid issued an invalid GitHub token response");
        }
        Ok(token)
    }

    pub fn issue_model_gateway_token(&self, run_id: &str) -> Result<ModelGatewayToken> {
        let path = format!("{RUNS}/{run_id}/model-gateway-token");
        let idempotency_key = format!("model-gateway-token-{run_id}-{}", Uuid::new_v4());
        let token: ModelGatewayToken = deserialize_envelope(
            self.send_value_with_policy(
                Method::POST,
                &path,
                None,
                Some(&idempotency_key),
                None,
                GITHUB_TOKEN_RETRY_POLICY,
            )?,
            &[],
        )?;
        let base_path_is_safe = token.base_path.starts_with('/')
            && !token.base_path.contains("..")
            && token
                .base_path
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b'-' | b'_'));
        if !token.token.starts_with("rgmg_")
            || token.expires_at.trim().is_empty()
            || token.model.trim().is_empty()
            || !base_path_is_safe
        {
            anyhow::bail!("RustGrid issued an invalid model gateway token response");
        }
        Ok(token)
    }

    /// The gateway base URL for a token, under the configured API origin.
    pub fn model_gateway_base_url(&self, token: &ModelGatewayToken) -> String {
        format!("{}{}", self.base_url, token.base_path)
    }

    /// RustGrid's run-scoped OpenAI Agents API gateway (RUSTGRID-200). The
    /// run is the token's, so the path names no session.
    pub fn agents_api_gateway_url(&self) -> String {
        format!("{}/agent-gateway/openai-agents", self.base_url)
    }

    pub fn publish_run_event(
        &self,
        run_id: &str,
        event_kind: &str,
        event: &LifecycleEvent,
    ) -> Result<AgentRunEvent> {
        deserialize_envelope(
            self.send_value_with_policy(
                Method::POST,
                &format!("{RUNS}/{run_id}/events"),
                Some(json!({
                    "event_type": event_kind,
                    "data": event.metadata()
                })),
                Some(&format!("progress-{run_id}-{}", event.sequence)),
                None,
                RUN_CONTROL_PLANE_RETRY_POLICY,
            )?,
            &[],
        )
    }

    /// Polls the run's events. A `429` slows the poll down instead of
    /// stopping it; see `RUN_CONTROL_PLANE_RETRY_POLICY`.
    pub fn progress_events(&self, run_id: &str, after_sequence: u64) -> Result<AgentRunEvents> {
        deserialize_envelope(
            self.send_value_with_policy(
                Method::GET,
                &format!("{RUNS}/{run_id}/events?after_sequence={after_sequence}&limit=500"),
                None,
                None,
                None,
                RUN_CONTROL_PLANE_RETRY_POLICY,
            )?,
            &[],
        )
    }

    pub fn find_event_by_client_sequence(
        &self,
        run_id: &str,
        mut after_sequence: u64,
        client_sequence: u64,
    ) -> Result<Option<u64>> {
        for _ in 0..20 {
            let page = self.progress_events(run_id, after_sequence)?;
            if let Some(event) = page.items.iter().find(|item| {
                item.data
                    .get("sequence")
                    .and_then(serde_json::Value::as_u64)
                    == Some(client_sequence)
            }) {
                return Ok(Some(event.sequence));
            }
            if page.items.is_empty() || page.next_sequence <= after_sequence {
                return Ok(None);
            }
            after_sequence = page.next_sequence;
        }
        anyhow::bail!("agent event replay exceeded 10,000 events while reconciling cursor")
    }

    /// The ticket's title, description and status, without its comments.
    pub fn fetch_ticket_details(&self, ticket_id: &str) -> Result<TicketDetails> {
        let value = self.send_value_with_policy(
            Method::GET,
            &format!("tickets/{ticket_id}"),
            None,
            None,
            None,
            SINGLE_ATTEMPT_POLICY,
        )?;
        deserialize_envelope(value, &[])
    }

    pub fn list_ticket_attachments(&self, ticket_id: &str) -> Result<Vec<TicketAttachment>> {
        let value = self.send_value_with_policy(
            Method::GET,
            &format!("tickets/{ticket_id}/attachments"),
            None,
            None,
            None,
            SINGLE_ATTEMPT_POLICY,
        )?;
        let list: TicketAttachmentList = deserialize_envelope(value, &[])?;
        Ok(list.items)
    }

    /// What changed on the run's ticket since `since` (a cursor from an
    /// earlier call; `None` returns everything). `None` when RustGrid
    /// answered 304: nothing changed, and the cursor stays the same.
    pub fn run_updates(&self, run_id: &str, since: Option<&str>) -> Result<Option<RunUpdates>> {
        let mut path = format!("agent-runs/{run_id}/updates");
        if let Some(cursor) = since {
            path.push_str("?since=");
            path.push_str(&query_escape(cursor));
        }
        match self.send_value_with_policy(
            Method::GET,
            &path,
            None,
            None,
            None,
            SINGLE_ATTEMPT_POLICY,
        ) {
            Ok(value) => deserialize_envelope(value, &[]).map(Some),
            Err(failure) if failure.status == StatusCode::NOT_MODIFIED => Ok(None),
            Err(failure) => Err(failure.into()),
        }
    }

    pub fn fetch_ticket(&self, ticket_id: &str) -> Result<Ticket> {
        let (ticket_value, etag) = self.send_value_with_etag(
            Method::GET,
            &format!("tickets/{ticket_id}"),
            None,
            None,
            None,
        )?;
        let mut ticket: Ticket = deserialize_envelope(ticket_value, &[])?;
        ticket.row_version = parse_etag_row_version(
            etag.as_deref()
                .context("ticket response did not include an ETag")?,
            "tickets",
            &ticket.id,
        )?;
        ticket.comments = self.ticket_pages::<Comment>(ticket_id, "comments")?;
        ticket.previous_quality_gate_failures = self
            .ticket_pages::<QualityGateRecord>(ticket_id, "quality-gate-results")?
            .into_iter()
            .filter(|gate| gate.status == QualityGateStatus::Failed)
            .map(|gate| QualityGateFailure {
                command: None,
                message: gate.summary.unwrap_or_else(|| gate.checks.to_string()),
            })
            .collect();
        Ok(ticket)
    }

    fn ticket_pages<T: for<'de> Deserialize<'de>>(
        &self,
        ticket_id: &str,
        resource: &str,
    ) -> Result<Vec<T>> {
        let mut items = Vec::new();
        for page_number in 1..=100 {
            let mut page: Page<T> = self.send_json(
                Method::GET,
                &format!("tickets/{ticket_id}/{resource}?page={page_number}&size=100"),
                None,
                None,
                &[],
                None,
            )?;
            let page_len = page.items.len();
            items.append(&mut page.items);
            if page_len < 100 {
                return Ok(items);
            }
        }
        anyhow::bail!("ticket {resource} pagination exceeded 10,000 records")
    }

    pub fn create_comment(&self, ticket_id: &str, body: &str, idempotency_key: &str) -> Result<()> {
        self.send_empty(
            Method::POST,
            &format!("tickets/{ticket_id}/comments"),
            Some(json!({"body": truncate(body, 5000)})),
            Some(idempotency_key),
        )
    }

    pub fn update_ticket_status(
        &self,
        ticket_id: &str,
        row_version: i64,
        status: TicketStatus,
        idempotency_key: &str,
    ) -> Result<i64> {
        let (_, etag) = self
            .send_value_with_etag(
                Method::PATCH,
                &format!("tickets/{ticket_id}"),
                Some(json!({"status": status.as_str()})),
                Some(idempotency_key),
                Some(&format!("\"tickets:{ticket_id}:{row_version}\"")),
            )
            .map_err(HttpFailure::ticket_update_error)?;
        parse_etag_row_version(
            etag.as_deref()
                .context("ticket update did not include an ETag")?,
            "tickets",
            ticket_id,
        )
    }

    /// The ticket's current status and row version, without its comments.
    pub fn fetch_ticket_status(&self, ticket_id: &str) -> Result<(Option<String>, i64)> {
        let (value, etag) = self.send_value_with_etag(
            Method::GET,
            &format!("tickets/{ticket_id}"),
            None,
            None,
            None,
        )?;
        let details: TicketDetails = deserialize_envelope(value, &[])?;
        let row_version = parse_etag_row_version(
            etag.as_deref()
                .context("ticket response did not include an ETag")?,
            "tickets",
            ticket_id,
        )?;
        Ok((details.status, row_version))
    }

    pub fn mutate_ticket_status(
        &self,
        ticket_id: &str,
        row_version: i64,
        status: &str,
        idempotency_key: &str,
    ) -> Result<i64> {
        let (_, etag) = self
            .send_value_with_etag(
                Method::PATCH,
                &format!("tickets/{ticket_id}"),
                Some(json!({"status": status})),
                Some(idempotency_key),
                Some(&format!("\"tickets:{ticket_id}:{row_version}\"")),
            )
            .map_err(HttpFailure::ticket_update_error)?;
        parse_etag_row_version(
            etag.as_deref()
                .context("ticket update did not include an ETag")?,
            "tickets",
            ticket_id,
        )
    }

    pub fn claim_ticket(&self, ticket_id: &str, worker_id: &str, prompt: &str) -> Result<AgentRun> {
        self.send_json(
            Method::POST,
            &format!("tickets/{ticket_id}/agent-runs/claim"),
            Some(json!({
                "worker_id": worker_id,
                "input_prompt": prompt,
                "metadata": {"runner": "rustgrid-agent"},
                "lease_seconds": 3600
            })),
            Some(&format!(
                "claim-{ticket_id}-{worker_id}-{}",
                self.session_id
            )),
            &[],
            None,
        )
    }

    pub fn active_runs(&self, worker_id: &str) -> Result<Vec<AgentRun>> {
        Ok(self.assigned_work(worker_id)?.runs)
    }

    /// Coding runs leased to this worker; verification recovery is separate.
    pub fn assigned_work(&self, worker_id: &str) -> Result<AssignedWork> {
        let page: AgentWorkerRunPage = self.send_json(
            Method::GET,
            &format!(
                "{WORKERS}/{}/runs?status=running&page=1&size=100",
                url_encode(worker_id)
            ),
            None,
            None,
            &[],
            None,
        )?;
        let mut work = AssignedWork::default();
        for run in page.items {
            if run.worker_id != worker_id || run.status != "running" {
                anyhow::bail!(
                    "worker recovery returned run {} outside worker {}'s active scope",
                    run.id,
                    worker_id
                );
            }
            if run.kind.as_deref() == Some(VERIFICATION_JOB_KIND) {
                anyhow::bail!("verification assignments require the worker verification namespace");
            }
            if run.project_id.trim().is_empty() {
                anyhow::bail!("worker recovery returned run {} without a project", run.id);
            }
            let Some(ticket_id) = run.ticket_id.filter(|id| !id.trim().is_empty()) else {
                anyhow::bail!("worker recovery returned run {} without a ticket", run.id);
            };
            work.runs.push(AgentRun {
                id: run.id,
                ticket_id,
                row_version: run.row_version,
            });
        }
        Ok(work)
    }

    /// Claims one job only after the watcher has reserved a free local slot.
    pub fn claim_verification(&self, worker_id: &str) -> Result<Option<VerificationAssignment>> {
        if !self.advertises(VERIFICATION_JOB_KIND) {
            return Ok(None);
        }
        let request_started = Instant::now();
        let value = self.send_value_with_policy(
            Method::POST,
            &format!("{WORKERS}/{}/verifications/claim", url_encode(worker_id)),
            None,
            Some(&format!("verification-claim-{}", Uuid::new_v4())),
            None,
            SINGLE_ATTEMPT_POLICY,
        )?;
        if value.is_null() {
            return Ok(None);
        }
        let claim: VerificationClaim = deserialize_envelope(value, &[])?;
        Ok(Some(claim.assignment(request_started)?))
    }

    pub fn running_verifications(&self, worker_id: &str) -> Result<Vec<VerificationAssignment>> {
        Ok(self.recover_verifications(worker_id)?.jobs)
    }

    pub fn recover_verifications(&self, worker_id: &str) -> Result<VerificationRecovery> {
        if !self.advertises(VERIFICATION_JOB_KIND) {
            return Ok(VerificationRecovery {
                jobs: Vec::new(),
                server_time_unix: 0,
            });
        }
        let request_started = Instant::now();
        let page: VerificationRecoveryPage = self.send_json(
            Method::GET,
            &format!("{WORKERS}/{}/verifications", url_encode(worker_id)),
            None,
            None,
            &[],
            None,
        )?;
        if page.server_time_unix <= 0 {
            bail!("verification recovery lacks valid server time");
        }
        Ok(VerificationRecovery {
            jobs: page
                .items
                .into_iter()
                .map(|claim| claim.assignment(request_started))
                .collect::<Result<_>>()?,
            server_time_unix: page.server_time_unix,
        })
    }

    pub fn issue_verification_github_token(
        &self,
        worker_id: &str,
        job_id: &str,
    ) -> Result<GitHubAccessToken> {
        let token: GitHubAccessToken = self.send_json(
            Method::POST,
            &format!(
                "{WORKERS}/{}/verifications/{}/github-token",
                url_encode(worker_id),
                url_encode(job_id)
            ),
            None,
            Some(&format!("verification-token-{}", Uuid::new_v4())),
            &[],
            None,
        )?;
        if token.token.trim().is_empty() || token.repository.trim().is_empty() {
            anyhow::bail!("invalid verification checkout token");
        }
        Ok(token)
    }

    /// The backend's signed report uses integer exit codes; -1 is an explicit
    /// nonzero sentinel for signals/timeouts rather than a fabricated success.
    pub fn report_verification_result(
        &self,
        job_id: &str,
        result: &VerificationResult,
    ) -> Result<()> {
        let commands = result.commands.iter().map(|command| Ok(json!({
            "command": command.command,
            "exit_code": command.exit_code.unwrap_or(-1),
            "duration_ms": i64::try_from(command.duration_ms).context("verification duration exceeds wire limit")?,
            "log_sha256": command.log_sha256,
            "log_tail": command.log_tail,
        }))).collect::<Result<Vec<_>>>()?;
        let body = json!({ "head_sha": result.head_sha, "commands": commands, "passed": result.passed, "agent_version": result.agent_version, "worker_id": result.worker_id, "error": result.error });
        let fingerprint = payload_fingerprint(&body);
        self.send_empty(
            Method::POST,
            &format!(
                "{WORKERS}/{}/verifications/{}/result",
                url_encode(&result.worker_id),
                url_encode(job_id)
            ),
            Some(body),
            Some(&format!("verification-result-{job_id}-{fingerprint}")),
        )
    }

    pub fn append_step(
        &self,
        run_id: &str,
        client_sequence: u64,
        name: &str,
        status: StepStatus,
        message: &str,
        metadata: Option<Value>,
    ) -> Result<()> {
        let status = status.as_str();
        let step_key = format!("{}-{status}", name.replace('_', "-"));
        let body = json!({
            "step_key": step_key,
            "title": truncate(message, 300),
            "status": status,
            "summary": truncate(message, 5000),
            "metadata": metadata.unwrap_or_else(|| json!({}))
        });
        let fingerprint = hex::encode(Sha256::digest(
            serde_json::to_vec(&body).expect("step request body is serializable"),
        ));
        self.send_value_with_policy(
            Method::POST,
            &format!("{RUNS}/{run_id}/steps"),
            Some(body),
            Some(&format!(
                "step-{run_id}-{client_sequence}-{}",
                &fingerprint[..16]
            )),
            None,
            RUN_CONTROL_PLANE_RETRY_POLICY,
        )
        .map(|_| ())
        .map_err(Into::into)
    }

    pub fn update_run(
        &self,
        run_id: &str,
        row_version: i64,
        status: AgentRunStatus,
        message: Option<&str>,
        metadata: Option<Value>,
    ) -> Result<AgentRun> {
        let path = format!("{RUNS}/{run_id}");
        let if_match = format!("\"agent-runs:{run_id}:{row_version}\"");
        let key = format!("run-status-{run_id}-{}-{row_version}", status.as_str());
        let body = run_update_body(status, message, metadata.clone());
        let error = match self.send_json(
            Method::PATCH,
            &path,
            Some(body),
            Some(&key),
            &[],
            Some(&if_match),
        ) {
            Ok(run) => return Ok(run),
            Err(error) => error,
        };
        // A run must never stay running because RustGrid refused its report.
        let fallback = short_run_message(status);
        if message.is_none_or(|message| message == fallback) || !is_rejected_run_update(&error) {
            return Err(error);
        }
        eprintln!(
            "[warning] RustGrid rejected the {} report for run {run_id}; retrying with a short message: {error:#}",
            status.as_str()
        );
        self.send_json(
            Method::PATCH,
            &path,
            Some(run_update_body(status, Some(fallback), metadata)),
            Some(&format!("{key}-short")),
            &[],
            Some(&if_match),
        )
        .with_context(|| format!("RustGrid also rejected the short report after: {error:#}"))
    }

    pub fn report_token_consumption(
        &self,
        run_id: &str,
        provider: &str,
        consumption: TokenConsumption,
    ) -> Result<()> {
        self.send_empty(
            Method::PUT,
            &format!("{RUNS}/{run_id}/token-consumption"),
            Some(json!({
                "provider": provider,
                "input_tokens": consumption.input_tokens,
                "cached_input_tokens": consumption.cached_input_tokens,
                "output_tokens": consumption.output_tokens,
                "total_tokens": consumption.total_tokens()?
            })),
            Some(&format!("token-consumption-{run_id}")),
        )
    }

    pub fn report_telemetry_batch(&self, run_id: &str, batch: &TelemetryBatch) -> Result<()> {
        if batch.telemetry_version != crate::telemetry::TELEMETRY_VERSION
            || batch.events.is_empty()
            || batch.events.len() > 100
        {
            anyhow::bail!("invalid telemetry batch");
        }
        let batch_id = batch.stable_id();
        self.send_empty(
            Method::POST,
            &format!("{RUNS}/{run_id}/telemetry/batch"),
            Some(serde_json::to_value(batch)?),
            Some(&format!("telemetry-{run_id}-{batch_id}")),
        )
    }

    pub fn report_quality_gate(
        &self,
        ticket_id: &str,
        report: &QualityGateReport<'_>,
    ) -> Result<()> {
        let body = quality_gate_body(report);
        let fingerprint = payload_fingerprint(&body);
        self.send_empty(
            Method::POST,
            &format!("tickets/{ticket_id}/quality-gate-results"),
            Some(body),
            Some(&format!("gate-{}-{fingerprint}", report.run_id)),
        )
    }

    /// Records a gate the worker did not run. The result API only knows
    /// `running`, `passed` and `failed`, so the result is `failed` with a
    /// `not_run` check; a ticket must never look green for untested work.
    pub fn report_quality_gate_not_run(
        &self,
        ticket_id: &str,
        run_id: &str,
        gate_id: &str,
        name: &str,
        summary: &str,
    ) -> Result<()> {
        let body = quality_gate_not_run_body(run_id, gate_id, name, summary, None);
        let fingerprint = payload_fingerprint(&body);
        self.send_empty(
            Method::POST,
            &format!("tickets/{ticket_id}/quality-gate-results"),
            Some(body),
            Some(&format!("gate-{run_id}-{fingerprint}")),
        )
    }

    /// An approved incomplete result always carries policy provenance. A
    /// wholly unstarted gate has no tree; a partially executed gate does.
    /// Legacy servers keep the older representation above.
    pub fn report_approved_gate_not_run(
        &self,
        ticket_id: &str,
        run_id: &str,
        gate_id: &str,
        name: &str,
        summary: &str,
        evidence: (&crate::manifest::QualityGatePolicyProvenance, Option<&str>),
    ) -> Result<()> {
        let body = quality_gate_not_run_body(run_id, gate_id, name, summary, Some(evidence));
        let fingerprint = payload_fingerprint(&body);
        self.send_empty(
            Method::POST,
            &format!("tickets/{ticket_id}/quality-gate-results"),
            Some(body),
            Some(&format!("gate-{run_id}-{fingerprint}")),
        )
    }

    /// Starts, or continues, the interactive run for a Claude Code IDE session.
    pub fn start_interactive_run(&self, body: Value, quick: bool) -> Result<InteractiveRunStarted> {
        let idempotency = format!("interactive-start-{}", Uuid::new_v4());
        let value = self.send_value_with_policy(
            Method::POST,
            &format!("{RUNS}/interactive"),
            Some(body),
            Some(&idempotency),
            None,
            if quick {
                QUICK_RETRY_POLICY
            } else {
                STANDARD_RETRY_POLICY
            },
        )?;
        Ok(serde_json::from_value(value)?)
    }

    /// Records the branch an IDE session's run works on, so RustGrid can merge
    /// the pull request it opens from that branch. RustGrid replaces the run's
    /// metadata (keeping its control keys), so `metadata` is the run's current
    /// metadata with `branch` and `head_sha` changed.
    pub fn update_interactive_run_branch(
        &self,
        run_id: &str,
        row_version: i64,
        metadata: Value,
        quick: bool,
    ) -> Result<()> {
        let branch = metadata
            .get("branch")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let idempotency = format!(
            "interactive-branch-{run_id}-{row_version}-{}",
            crate::telemetry::stable_uuid(branch)
        );
        self.send_value_with_policy(
            Method::PATCH,
            &format!("{RUNS}/{run_id}"),
            Some(json!({ "metadata": metadata })),
            Some(&idempotency),
            Some(&format!("\"agent-runs:{run_id}:{row_version}\"")),
            if quick {
                QUICK_RETRY_POLICY
            } else {
                STANDARD_RETRY_POLICY
            },
        )?;
        Ok(())
    }

    /// Ends an IDE session's run; RustGrid posts the summary comment.
    /// `generation` counts the run's reopens, so each end of a reopened run is
    /// a new request and RustGrid writes a new summary instead of replaying
    /// the first one.
    pub fn end_interactive_run(&self, run_id: &str, generation: u32, body: Value) -> Result<()> {
        self.send_empty(
            Method::POST,
            &format!("{RUNS}/{run_id}/interactive/end"),
            Some(body),
            Some(&interactive_end_key(run_id, generation)),
        )
    }

    /// The L1 contract the run's agent follows
    /// (`GET /agent-runs/{run_id}/l1-contract`). A worker credential reads
    /// its own runs.
    pub fn l1_contract(&self, run_id: &str) -> Result<L1Contract> {
        let value = self.send_value_with_policy(
            Method::GET,
            &format!("{RUNS}/{run_id}/l1-contract"),
            None,
            None,
            None,
            QUICK_RETRY_POLICY,
        )?;
        deserialize_envelope(value, &[])
    }

    /// A project's autonomy level (`GET /projects/{project_id}/autonomy`,
    /// `projects:read`).
    pub fn project_autonomy(&self, project_id: &str) -> Result<ProjectAutonomy> {
        let value = self.send_value_with_policy(
            Method::GET,
            &format!("projects/{project_id}/autonomy"),
            None,
            None,
            None,
            QUICK_RETRY_POLICY,
        )?;
        deserialize_envelope(value, &[])
    }

    /// The run's L1 cycles in order (`GET /agent-runs/{run_id}/l1-cycles`).
    pub fn l1_cycles(&self, run_id: &str) -> Result<Vec<L1Cycle>> {
        let value = self.send_value_with_policy(
            Method::GET,
            &format!("{RUNS}/{run_id}/l1-cycles"),
            None,
            None,
            None,
            QUICK_RETRY_POLICY,
        )?;
        deserialize_envelope(value, &["items"])
    }

    /// One cycle of the run (`GET /agent-runs/{run_id}/l1-cycles/{cycle_id}`).
    pub fn l1_cycle(&self, run_id: &str, cycle_id: &str) -> Result<L1Cycle> {
        let value = self.send_value_with_policy(
            Method::GET,
            &format!("{RUNS}/{run_id}/l1-cycles/{cycle_id}"),
            None,
            None,
            None,
            QUICK_RETRY_POLICY,
        )?;
        deserialize_envelope(value, &[])
    }

    /// The confirmation a cycle's held action waits for
    /// (`GET /agent-runs/{run_id}/l1-cycles/{cycle_id}/confirmation`). Only
    /// read: confirming and declining are a person's.
    pub fn l1_confirmation(&self, run_id: &str, cycle_id: &str) -> Result<L1Confirmation> {
        let value = self.send_value_with_policy(
            Method::GET,
            &format!("{RUNS}/{run_id}/l1-cycles/{cycle_id}/confirmation"),
            None,
            None,
            None,
            QUICK_RETRY_POLICY,
        )?;
        deserialize_envelope(value, &[])
    }

    /// The signed-in principal's user id (`GET /users/me`).
    pub fn current_user_id(&self) -> Result<String> {
        #[derive(Deserialize)]
        struct CurrentUser {
            id: String,
        }
        let value = self.send_value_with_policy(
            Method::GET,
            "users/me",
            None,
            None,
            None,
            SINGLE_ATTEMPT_POLICY,
        )?;
        deserialize_envelope::<CurrentUser>(value, &[]).map(|user| user.id)
    }

    /// The project a ticket belongs to (`GET /tickets/{id}`, `tickets:read`).
    pub fn ticket_project_id(&self, ticket_id: &str) -> Result<String> {
        #[derive(Deserialize)]
        struct TicketProject {
            project_id: String,
        }
        let value = self.send_value_with_policy(
            Method::GET,
            &format!("tickets/{ticket_id}"),
            None,
            None,
            None,
            SINGLE_ATTEMPT_POLICY,
        )?;
        deserialize_envelope::<TicketProject>(value, &[]).map(|ticket| ticket.project_id)
    }

    // Opening a cycle (`POST /agent-runs/{run_id}/l1-cycles`) is not here on
    // purpose. RustGrid takes an instruction only from a person's signed-in
    // session and answers this client's worker credential, like any API key,
    // 403 `l1_person_required`, leaving a rejection entry on the ticket.

    /// Declares the one action of an `instructed` cycle
    /// (`ReportL1ActionRequest`). RustGrid answers the cycle `executing`,
    /// `recommending`, `awaiting_confirmation`, or already `reported`
    /// (`escalated`, `rejected_unauthorized`). The run's worker credential.
    pub fn report_l1_action(&self, run_id: &str, cycle_id: &str, body: Value) -> Result<L1Answer> {
        self.l1_report(run_id, cycle_id, "action", Some(body))
    }

    /// Reports how an `executing` or `recommending` cycle ended
    /// (`ReportL1ResultRequest`). The run's worker credential.
    pub fn report_l1_result(&self, run_id: &str, cycle_id: &str, body: Value) -> Result<L1Answer> {
        self.l1_report(run_id, cycle_id, "result", Some(body))
    }

    /// Ends an `instructed` cycle with one question instead of an action
    /// (`RequestL1ClarificationRequest`). The run's worker credential.
    pub fn request_l1_clarification(
        &self,
        run_id: &str,
        cycle_id: &str,
        question: &str,
    ) -> Result<L1Answer> {
        self.l1_report(
            run_id,
            cycle_id,
            "clarification",
            Some(json!({"question": question})),
        )
    }

    /// Hands control back once the cycle is `reported`. No body. The run's
    /// worker credential.
    pub fn close_l1_cycle(&self, run_id: &str, cycle_id: &str) -> Result<L1Answer> {
        self.l1_report(run_id, cycle_id, "close", None)
    }

    /// One worker-side call on a cycle. RustGrid answers each of them again
    /// with the stored cycle when it is repeated, so a retry after a network
    /// failure reports nothing twice.
    fn l1_report(
        &self,
        run_id: &str,
        cycle_id: &str,
        operation: &str,
        body: Option<Value>,
    ) -> Result<L1Answer> {
        match self.send_value(
            Method::POST,
            &format!("{RUNS}/{run_id}/l1-cycles/{cycle_id}/{operation}"),
            body,
            None,
            None,
        ) {
            Ok(value) => deserialize_envelope(value, &[]).map(L1Answer::Cycle),
            Err(failure) => match l1_refusal(&failure) {
                Some(refusal) => Ok(L1Answer::Refused(refusal)),
                None => Err(failure.into()),
            },
        }
    }

    /// Appends one already-redacted trace event (`progress`, `message` or `log`).
    pub fn publish_trace_event(
        &self,
        run_id: &str,
        event_kind: &str,
        data: Value,
        idempotency: &str,
    ) -> Result<()> {
        self.send_empty(
            Method::POST,
            &format!("{RUNS}/{run_id}/events"),
            Some(json!({"event_type": event_kind, "data": data})),
            Some(idempotency),
        )
    }

    /// Asks RustGrid to rerun the failed jobs of a workflow run on the run's
    /// pull request (RUSTGRID-87). The run's GitHub token only reads Actions,
    /// so the backend makes the rerun and records it once per commit.
    pub(crate) fn request_ci_rerun(
        &self,
        run_id: &str,
        workflow_run_id: u64,
        head_sha: &str,
    ) -> CiRerunAnswer {
        let result = self.send_value_with_policy(
            Method::POST,
            &format!("{RUNS}/{run_id}/ci-reruns"),
            Some(json!({"workflow_run_id": workflow_run_id, "head_sha": head_sha})),
            Some(&format!("ci-rerun-{run_id}-{workflow_run_id}-{head_sha}")),
            None,
            CI_RERUN_RETRY_POLICY,
        );
        match result {
            Ok(_) => CiRerunAnswer::Requested,
            Err(failure) => ci_rerun_answer(&failure.into()),
        }
    }

    /// Creates a run of `ticket_id` from `body` (`POST /tickets/{id}/agent-runs`).
    /// With this worker's `worker_id` the run is handed to it now, leased and
    /// running; a worker credential may not create runs for other workers.
    pub fn create_ticket_run(
        &self,
        ticket_id: &str,
        body: Value,
        idempotency_key: &str,
    ) -> Result<AgentRun> {
        self.send_json(
            Method::POST,
            &format!("tickets/{}/agent-runs", url_encode(ticket_id)),
            Some(body),
            Some(idempotency_key),
            &[],
            None,
        )
    }

    /// Replaces the error message of a run that already ended, without
    /// changing its status.
    pub fn amend_run_error_message(
        &self,
        run_id: &str,
        row_version: i64,
        message: &str,
    ) -> Result<AgentRun> {
        self.send_json(
            Method::PATCH,
            &format!("{RUNS}/{run_id}"),
            Some(json!({"error_message": bound_run_message(message)})),
            Some(&format!("run-message-{run_id}-{row_version}")),
            &[],
            Some(&format!("\"agent-runs:{run_id}:{row_version}\"")),
        )
    }

    pub fn attach_pr(&self, ticket_id: &str, run_id: &str, url: &str, number: u64) -> Result<()> {
        let body = json!({
            "kind": "github_pr",
            "label": format!("GitHub PR #{number}"),
            "url": url,
            "external_id": number.to_string(),
            "metadata": {"agent_run_id": run_id}
        });
        let fingerprint = payload_fingerprint(&body);
        self.send_empty(
            Method::POST,
            &format!("tickets/{ticket_id}/external-links"),
            Some(body),
            Some(&format!("pr-link-{run_id}-{fingerprint}")),
        )
    }

    /// One call on the run's Standard source route (ADD-731): `GET` reads the
    /// site's source, `POST` with a JSON `body` submits the run's whole new
    /// tree. Returns the status and at most `max_response` bytes of the
    /// answer, for `crate::standard` to decode.
    ///
    /// The worker credential and the site's data must never follow a
    /// redirect, so this call has a client of its own that follows none.
    /// Nothing of either body is logged. A transport error, a `5xx` or a
    /// `429` is tried again: the read changes nothing, and the submission
    /// carries its idempotency key in the body, so a repeat replays.
    pub(crate) fn standard_source_call(
        &self,
        run: Uuid,
        body: Option<&[u8]>,
        max_response: u64,
        with_submission: bool,
    ) -> Result<(StatusCode, Vec<u8>)> {
        const ATTEMPTS: u32 = 3;
        let builder = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(60))
            .user_agent(concat!("rustgrid-agent/", env!("CARGO_PKG_VERSION")));
        #[cfg(test)]
        let builder = if self.local_fixture {
            builder.no_proxy()
        } else {
            builder
        };
        let http = builder.build()?;
        let url = format!("{}/{RUNS}/{run}/standard-source", self.base_url);
        let mut attempt = 0;
        loop {
            attempt += 1;
            let request = match body {
                None if with_submission => http.get(&url).query(&[("with_submission", true)]),
                None => http.get(&url),
                Some(body) => http
                    .post(&url)
                    .header("Content-Type", "application/json")
                    .body(body.to_vec()),
            };
            let answer = request
                .bearer_auth(&self.api_key)
                .header("Accept", "application/json")
                .send()
                .ok()
                .and_then(|response| {
                    let status = response.status();
                    let retry_after = response
                        .headers()
                        .get("retry-after")
                        .and_then(|value| value.to_str().ok())
                        .and_then(|value| value.parse::<u64>().ok());
                    let mut bytes = Vec::new();
                    response
                        .take(max_response.saturating_add(1))
                        .read_to_end(&mut bytes)
                        .ok()?;
                    Some((status, retry_after, bytes))
                });
            let again = match &answer {
                None => true,
                Some((status, _, _)) => {
                    *status == StatusCode::TOO_MANY_REQUESTS || status.is_server_error()
                }
            };
            if again && attempt < ATTEMPTS {
                let delay = match answer.and_then(|(_, retry_after, _)| retry_after) {
                    Some(seconds) => Duration::from_secs(seconds.min(5)),
                    None => Duration::from_millis(250 * u64::from(attempt)),
                };
                std::thread::sleep(delay);
                continue;
            }
            let Some((status, _, bytes)) = answer else {
                bail!("Standard source route could not be reached");
            };
            if bytes.len() as u64 > max_response {
                bail!("Standard source route answered with too large a body");
            }
            return Ok((status, bytes));
        }
    }

    /// Whether `bytes` hold this worker's own credential.
    pub(crate) fn credential_appears_in(&self, bytes: &[u8]) -> bool {
        let key = self.api_key.as_bytes();
        !key.is_empty() && bytes.windows(key.len()).any(|window| window == key)
    }

    fn request(&self, method: Method, path: &str) -> RequestBuilder {
        self.http
            .request(method, format!("{}/{}", self.base_url, path))
            .bearer_auth(&self.api_key)
            .header("Accept", "application/json")
    }

    fn send_value(
        &self,
        method: Method,
        path: &str,
        body: Option<Value>,
        idempotency: Option<&str>,
        if_match: Option<&str>,
    ) -> std::result::Result<Value, HttpFailure> {
        self.send_value_with_etag_policy(
            method,
            path,
            body,
            idempotency,
            if_match,
            STANDARD_RETRY_POLICY,
        )
        .map(|(value, _)| value)
    }

    fn send_value_with_policy(
        &self,
        method: Method,
        path: &str,
        body: Option<Value>,
        idempotency: Option<&str>,
        if_match: Option<&str>,
        retry_policy: RetryPolicy,
    ) -> std::result::Result<Value, HttpFailure> {
        self.send_value_with_etag_policy(method, path, body, idempotency, if_match, retry_policy)
            .map(|(value, _)| value)
    }

    fn send_value_with_etag(
        &self,
        method: Method,
        path: &str,
        body: Option<Value>,
        idempotency: Option<&str>,
        if_match: Option<&str>,
    ) -> std::result::Result<(Value, Option<String>), HttpFailure> {
        self.send_value_with_etag_policy(
            method,
            path,
            body,
            idempotency,
            if_match,
            STANDARD_RETRY_POLICY,
        )
    }

    fn send_value_with_etag_policy(
        &self,
        method: Method,
        path: &str,
        body: Option<Value>,
        idempotency: Option<&str>,
        if_match: Option<&str>,
        retry_policy: RetryPolicy,
    ) -> std::result::Result<(Value, Option<String>), HttpFailure> {
        let retry_policy = self.retry_override.unwrap_or(retry_policy);
        let retry_safe = method == Method::GET || idempotency.is_some();
        let mut call_rate_limits = None;
        let mut rate_limited: u32 = 0;
        // Set once the budget refuses a wait; later 429s use the standard
        // attempts, which riding out has not consumed.
        let mut ride_out_refused = false;
        let mut attempt: u32 = 0;
        loop {
            let mut request = self.request(method.clone(), path);
            if let Some(body) = body.as_ref() {
                request = request.json(body);
            }
            if let Some(key) = idempotency {
                request = request.header("Idempotency-Key", key);
            }
            if let Some(etag) = if_match {
                request = request.header("If-Match", etag);
            }
            let response = match request.send() {
                Ok(response) => response,
                Err(error) if retry_safe && attempt + 1 < retry_policy.max_attempts => {
                    let delay = retry_delay(attempt, self.session_id, retry_policy);
                    eprintln!(
                        "[warning] RustGrid {path} transport error; retrying attempt {} of {} in {}ms: {error}",
                        attempt + 2,
                        retry_policy.max_attempts,
                        delay.as_millis()
                    );
                    std::thread::sleep(delay);
                    attempt += 1;
                    continue;
                }
                Err(error) => return Err(HttpFailure::transport(path, error)),
            };
            let status = response.status();
            let request_id = response
                .headers()
                .get("x-request-id")
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned);
            let retry_after = response
                .headers()
                .get("retry-after")
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.parse::<u64>().ok());
            let etag = response
                .headers()
                .get("etag")
                .and_then(|value| value.to_str().ok())
                .map(str::to_owned);
            let text = response
                .text()
                .map_err(|error| HttpFailure::transport(path, error))?;
            if !status.is_success() {
                let idempotency_busy = idempotency.is_some()
                    && status == StatusCode::CONFLICT
                    && is_idempotency_busy_body(&text);
                if retry_safe
                    && status == StatusCode::TOO_MANY_REQUESTS
                    && retry_policy.rides_out_rate_limits
                    && !ride_out_refused
                {
                    let budget = self.rate_limits.as_ref().unwrap_or_else(|| {
                        call_rate_limits
                            .get_or_insert_with(|| RateLimitBudget::new(RUN_RATE_LIMIT_BUDGET))
                    });
                    let remaining = budget.remaining();
                    let delay =
                        rate_limit_delay(rate_limited, retry_after, retry_policy).min(remaining);
                    rate_limited = rate_limited.saturating_add(1);
                    if !remaining.is_zero() {
                        eprintln!(
                            "[warning] RustGrid {path} returned {status}; rate limited, retrying in {}ms ({}s of the rate-limit budget left)",
                            delay.as_millis(),
                            remaining.as_secs()
                        );
                    }
                    if budget.wait(delay) {
                        continue;
                    }
                    eprintln!(
                        "[warning] RustGrid {path} is still rate limited and the run's rate-limit budget is spent or the run stopped; falling back to the standard retry attempts"
                    );
                    ride_out_refused = true;
                }
                if retry_safe
                    && attempt + 1 < retry_policy.max_attempts
                    && (status == StatusCode::TOO_MANY_REQUESTS
                        || status.is_server_error()
                        || idempotency_busy)
                {
                    let delay = if let Some(seconds) = retry_after {
                        Duration::from_secs(seconds)
                            .min(Duration::from_millis(retry_policy.max_delay_ms))
                    } else {
                        retry_delay(attempt, self.session_id, retry_policy)
                    };
                    eprintln!(
                        "[warning] RustGrid {path} returned {status}; retrying attempt {} of {} in {}ms",
                        attempt + 2,
                        retry_policy.max_attempts,
                        delay.as_millis()
                    );
                    std::thread::sleep(delay);
                    attempt += 1;
                    continue;
                }
                return Err(HttpFailure {
                    status,
                    path: path.to_owned(),
                    request_id,
                    error_code: response_error_code(&text),
                    body: truncate(&redact_remote_body(&text), 2000),
                });
            }
            if text.trim().is_empty() {
                return Ok((Value::Null, etag));
            }
            let value = serde_json::from_str(&text).map_err(|error| HttpFailure {
                status,
                path: path.to_owned(),
                request_id,
                error_code: None,
                body: format!("invalid JSON response: {error}"),
            })?;
            return Ok((value, etag));
        }
    }

    fn send_json<T: DeserializeOwned>(
        &self,
        method: Method,
        path: &str,
        body: Option<Value>,
        idempotency: Option<&str>,
        keys: &[&str],
        if_match: Option<&str>,
    ) -> Result<T> {
        deserialize_envelope(
            self.send_value(method, path, body, idempotency, if_match)?,
            keys,
        )
    }

    fn send_empty(
        &self,
        method: Method,
        path: &str,
        body: Option<Value>,
        idempotency: Option<&str>,
    ) -> Result<()> {
        self.send_value(method, path, body, idempotency, None)
            .map(|_| ())
            .map_err(Into::into)
    }
}

/// The refusal a failed L1 call carries: a `4xx` with one of RustGrid's
/// `l1_…` codes. Anything else is not a refusal: a wrong path, a missing
/// permission or an outage must surface as the error it is.
fn l1_refusal(failure: &HttpFailure) -> Option<L1Refusal> {
    if !failure.status.is_client_error() {
        return None;
    }
    let code = failure.error_code.as_deref()?;
    if !code.starts_with("l1_") {
        return None;
    }
    let message = serde_json::from_str::<Value>(&failure.body)
        .ok()
        .and_then(|value| {
            value
                .get("message")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .filter(|message| !message.trim().is_empty())
        .unwrap_or_else(|| format!("RustGrid answered {}", failure.status));
    Some(L1Refusal {
        status: failure.status.as_u16(),
        code: code.to_owned(),
        message,
    })
}

fn is_idempotency_busy_body(body: &str) -> bool {
    let normalized = body.to_ascii_lowercase();
    normalized.contains("idempotency key is busy")
        && normalized.contains("another attempt in-flight")
}

/// The HTTP status RustGrid answered with, if the error is an HTTP response.
/// The first end of a run keeps the key earlier releases used, so an end
/// retried across an upgrade stays idempotent.
fn interactive_end_key(run_id: &str, generation: u32) -> String {
    match generation {
        0 => format!("interactive-end-{run_id}"),
        generation => format!("interactive-end-{run_id}-{generation}"),
    }
}

pub fn http_status(error: &anyhow::Error) -> Option<u16> {
    error
        .downcast_ref::<HttpFailure>()
        .map(|failure| failure.status.as_u16())
}

/// RustGrid refused this worker itself: a `401` from any endpoint, or a `403`
/// from the worker's own `agent-workers/…` endpoints. The credential was
/// revoked or expired, or the worker was retired, so retrying cannot help. A
/// `403` elsewhere, such as on one ticket, refuses only that resource.
pub fn worker_credential_rejection(
    error: &anyhow::Error,
) -> Option<crate::error::WorkerCredentialRejected> {
    let failure = error.downcast_ref::<HttpFailure>()?;
    let worker_endpoint = failure
        .path
        .trim_start_matches('/')
        .starts_with(&format!("{WORKERS}/"));
    let rejected = failure.status == StatusCode::UNAUTHORIZED
        || (failure.status == StatusCode::FORBIDDEN && worker_endpoint);
    rejected.then(|| crate::error::WorkerCredentialRejected {
        status: failure.status.as_u16(),
        operation: failure
            .path
            .split('?')
            .next()
            .unwrap_or_default()
            .to_owned(),
    })
}

/// Whether a failed call may succeed later without anyone acting: a `429`, a
/// `5xx`, a timeout or a connection failure (a transport failure is reported
/// as a `500`). Other answers, such as a `404` from a deleted worker or a
/// RustGrid without the endpoint, and responses the worker cannot read, are
/// not an outage.
pub fn is_transient_control_plane_error(error: &anyhow::Error) -> bool {
    if let Some(failure) = error.downcast_ref::<HttpFailure>() {
        return failure.status == StatusCode::TOO_MANY_REQUESTS || failure.status.is_server_error();
    }
    error.chain().any(|cause| {
        cause.downcast_ref::<reqwest::Error>().is_some_and(|error| {
            error.is_connect() || error.is_timeout() || error.is_request() || error.is_body()
        }) || cause.downcast_ref::<std::io::Error>().is_some()
    })
}

/// Why RustGrid refused an architecture escalation that names guardrails, in
/// terms a person can act on; `None` when the request named none or the
/// failure is something else, such as a lost lease or an outage.
///
/// RustGrid API 3.20.0 refuses a guardrail that is not in its catalog
/// (`architecture_guardrail_unknown`) or not at level `ask` in the run's
/// version (`architecture_guardrail_not_ask`). An older server refuses the
/// `guardrail_ids` field itself, or a request without boundaries.
pub fn guardrail_escalation_refusal(
    error: &anyhow::Error,
    request: &EscalationRequest,
) -> Option<String> {
    if request.guardrail_ids.is_empty() {
        return None;
    }
    let failure = error.downcast_ref::<HttpFailure>()?;
    if !failure
        .path
        .split('?')
        .next()
        .unwrap_or_default()
        .ends_with("/architecture-escalations")
        || !matches!(
            failure.status,
            StatusCode::BAD_REQUEST | StatusCode::UNPROCESSABLE_ENTITY
        )
    {
        return None;
    }
    let details = serde_json::from_str::<Value>(&failure.body)
        .ok()
        .and_then(|body| {
            body.get("details")
                .or_else(|| body.get("error").and_then(|error| error.get("details")))
                .cloned()
        })
        .unwrap_or(Value::Null);
    let detail = |key: &str| details.get(key).and_then(Value::as_str).map(str::to_owned);
    let named = request.guardrail_ids.join(", ");
    let guardrail = detail("guardrail_id").unwrap_or_else(|| named.clone());
    match failure.error_code.as_deref() {
        Some("architecture_guardrail_unknown") => Some(format!(
            "RustGrid refused the architecture escalation: {guardrail} is not a guardrail it knows (architecture_guardrail_unknown), so no architect was asked. Check the guardrail IDs in the project's architecture contract, then run the ticket again."
        )),
        Some("architecture_guardrail_not_ask") => Some(match detail("level").as_deref() {
            Some("block") => format!(
                "RustGrid refused the architecture escalation: guardrail {guardrail} is at level block in this run's architecture version (architecture_guardrail_not_ask), so the work it covers is not allowed and no architect can approve it. Change the ticket so it does not need that work, or have an architect change the guardrail's level, then run the ticket again."
            ),
            Some("off") => format!(
                "RustGrid refused the architecture escalation: guardrail {guardrail} is off in this run's architecture version (architecture_guardrail_not_ask), so the work it covers needs no architect. Run the ticket again; the agent may go ahead without escalating."
            ),
            level => format!(
                "RustGrid refused the architecture escalation: guardrail {guardrail} is not at level ask{} in this run's architecture version (architecture_guardrail_not_ask), so it cannot be escalated. Check its level on the project's Architecture page, then run the ticket again.",
                level
                    .map(|level| format!(" (it is {level})"))
                    .unwrap_or_default()
            ),
        }),
        _ => {
            let body = failure.body.to_ascii_lowercase();
            (body.contains("guardrail_ids")
                || body.contains("unknown field")
                || body.contains("boundar"))
            .then(|| format!(
                "Could not escalate guardrail {named} to an architect: this RustGrid server does not accept guardrail escalations yet (they need RustGrid API 3.20.0; it answered {}: {}). The agent stopped before doing the work the guardrail covers. A person must decide on it: approve the work and run the ticket again, or change the ticket so it does not need it.",
                failure.status,
                truncate(failure.body.trim(), 300)
            ))
        }
    }
}

/// Attachment storage stayed unreachable for every download attempt. The run
/// can be retried; the message carries the cause but never the signed URL.
#[derive(Debug)]
pub struct AttachmentStorageUnavailable {
    pub path: String,
    pub attempts: u32,
    pub cause: String,
}

impl std::fmt::Display for AttachmentStorageUnavailable {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self {
            path,
            attempts,
            cause,
        } = self;
        write!(
            formatter,
            "attachment storage was unreachable for {path} after {attempts} attempts: {cause}"
        )
    }
}

impl std::error::Error for AttachmentStorageUnavailable {}

enum StorageFetchError {
    Transient {
        cause: String,
        retry_after: Option<u64>,
    },
    Permanent(String),
}

/// A transport error's kind, such as `connect` or `timeout`. reqwest's own
/// message includes the request URL, which for storage is a signed URL.
fn transport_error_kind(error: &reqwest::Error) -> &'static str {
    let mut source = std::error::Error::source(error);
    let mut chain = String::new();
    while let Some(cause) = source {
        if let Some(io) = cause.downcast_ref::<std::io::Error>() {
            match io.kind() {
                std::io::ErrorKind::ConnectionReset | std::io::ErrorKind::ConnectionAborted => {
                    return "connection reset";
                }
                std::io::ErrorKind::ConnectionRefused => return "connection refused",
                std::io::ErrorKind::TimedOut => return "timeout",
                _ => {}
            }
        }
        chain.push_str(&cause.to_string().to_ascii_lowercase());
        chain.push(' ');
        source = std::error::Error::source(cause);
    }
    if error.is_timeout() {
        "timeout"
    } else if chain.contains("refused") {
        "connection refused"
    } else if chain.contains("reset") {
        "connection reset"
    } else if ["dns", "resolve", "lookup"]
        .iter()
        .any(|word| chain.contains(word))
    {
        "dns"
    } else if ["tls", "certificate", "handshake"]
        .iter()
        .any(|word| chain.contains(word))
    {
        "tls"
    } else if error.is_connect() {
        "connect"
    } else if error.is_body() || error.is_decode() {
        "body"
    } else {
        "request"
    }
}

/// Whether RustGrid answered `429 Too Many Requests` and nothing else failed.
pub fn is_rate_limited(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<HttpFailure>()
        .is_some_and(|failure| failure.status == StatusCode::TOO_MANY_REQUESTS)
}

pub fn is_conflict(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<HttpFailure>()
        .is_some_and(|failure| failure.status == StatusCode::CONFLICT)
}

/// The wait before retrying a `429`: `Retry-After` when RustGrid sent one,
/// otherwise exponential backoff; both plus random jitter so runs that were
/// limited together do not retry together.
fn rate_limit_delay(rate_limited: u32, retry_after: Option<u64>, policy: RetryPolicy) -> Duration {
    let base = match retry_after {
        Some(seconds) => Duration::from_secs(seconds),
        None => Duration::from_millis(
            policy
                .base_delay_ms
                .saturating_mul(1u64 << rate_limited.min(8))
                .min(policy.max_delay_ms),
        ),
    };
    let jitter_ceiling_ms = (base.as_millis() as u64 / 2).max(250);
    let jitter_ms = (Uuid::new_v4().as_u128() % u128::from(jitter_ceiling_ms)) as u64;
    let jitter = Duration::from_millis(jitter_ms);
    base.saturating_add(jitter).min(MAX_RATE_LIMIT_DELAY)
}

fn retry_delay(attempt: u32, session_id: Uuid, policy: RetryPolicy) -> Duration {
    let backoff_ms = policy
        .base_delay_ms
        .saturating_mul(1u64 << attempt.min(6))
        .min(policy.max_delay_ms);
    let jitter_ms = (session_id.as_u128() % 101) as u64;
    Duration::from_millis(backoff_ms.saturating_add(jitter_ms))
}

pub fn is_lease_lost(error: &anyhow::Error) -> bool {
    error.downcast_ref::<HttpFailure>().is_some_and(|failure| {
        (failure.status == StatusCode::NOT_FOUND && failure.path.ends_with("/lease"))
            || (failure.status == StatusCode::CONFLICT
                && (failure.path.ends_with("/lease")
                    || ((failure.path.ends_with("/events")
                        || failure.path.ends_with("/manifest")
                        || failure.path.ends_with("/architecture-escalations")
                        || failure.path.ends_with("/github-token")
                        || failure.path.ends_with("/model-gateway-token"))
                        && failure
                            .error_code
                            .as_deref()
                            .is_some_and(is_run_lease_loss_code))))
    })
}

fn is_run_lease_loss_code(code: &str) -> bool {
    matches!(
        code,
        "lease_lost"
            | "run_lease_lost"
            | "worker_lease_lost"
            | "execution_lost"
            | "execution_ownership_lost"
            | "assigned_worker_mismatch"
    )
}

/// RustGrid has no valid tenant Anthropic connection for a Claude run.
/// A write RustGrid refused because this worker does not own the run, for
/// example after the computer signed in again as a new worker.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct RefusedRun {
    pub run_id: String,
    /// The refused write was telemetry, which RustGrid checks separately.
    pub telemetry: bool,
}

/// The run a `403` refused, when the refused request wrote to one run.
pub(crate) fn refused_run(error: &anyhow::Error) -> Option<RefusedRun> {
    let failure = error.downcast_ref::<HttpFailure>()?;
    if failure.status != StatusCode::FORBIDDEN {
        return None;
    }
    let mut parts = failure.path.trim_start_matches('/').split('/');
    let run_id = loop {
        if parts.next()? == RUNS {
            break parts.next()?;
        }
    };
    Uuid::parse_str(run_id).ok()?;
    let telemetry = parts.next() == Some("telemetry");
    Some(RefusedRun {
        run_id: run_id.to_owned(),
        telemetry,
    })
}

/// RustGrid already holds a telemetry batch under this idempotency key, sent
/// by an earlier attempt whose body differed (for example, a retried
/// `execution.started` with a later timestamp). Every event in a batch has a
/// stable id, so the events are already recorded and the batch is done.
pub(crate) fn is_replayed_telemetry(error: &anyhow::Error) -> bool {
    error.downcast_ref::<HttpFailure>().is_some_and(|failure| {
        failure.status == StatusCode::CONFLICT
            && failure.path.ends_with("/telemetry/batch")
            && (failure.body.contains("idempotency_conflict")
                || failure.body.contains("reused with different data"))
    })
}

pub(crate) fn is_missing_provider_connection(error: &anyhow::Error) -> bool {
    error.downcast_ref::<HttpFailure>().is_some_and(|failure| {
        failure.path.ends_with("/model-gateway-token")
            && failure.error_code.as_deref() == Some("ai_provider_not_configured")
    })
}

pub(crate) fn typed_access_error(error: &anyhow::Error) -> Option<crate::error::AccessError> {
    let failure = error.downcast_ref::<HttpFailure>()?;
    match failure.status {
        StatusCode::UNAUTHORIZED => Some(crate::error::AccessError::AuthenticationRejected),
        StatusCode::FORBIDDEN => Some(crate::error::AccessError::AuthorizationRejected),
        _ => None,
    }
}

pub(crate) fn typed_control_plane_error(
    error: &anyhow::Error,
) -> Option<crate::error::ControlPlaneError> {
    let failure = error.downcast_ref::<HttpFailure>()?;
    let fields = (
        failure.path.clone(),
        Some(failure.status.as_u16()),
        failure.request_id.clone(),
    );
    Some(
        if failure.status == StatusCode::TOO_MANY_REQUESTS || failure.status.is_server_error() {
            crate::error::ControlPlaneError::Retryable {
                operation: fields.0,
                status: fields.1,
                request_id: fields.2,
            }
        } else {
            crate::error::ControlPlaneError::Rejected {
                operation: fields.0,
                status: fields.1,
                request_id: fields.2,
            }
        },
    )
}

/// RustGrid's answer to a CI rerun request.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum CiRerunAnswer {
    /// `202`: a rerun is requested or already in progress.
    Requested,
    /// `409 ci_rerun_already_requested`: this commit's run was already rerun.
    AlreadyRequested,
    /// `409 ci_rerun_stale_head`: the pull request's head moved.
    StaleHead,
    /// Any other `409`: RustGrid will not rerun it, for the reason `code` names.
    Refused { code: String },
    /// `429`/`5xx`, a response marked retryable, or a network error: no
    /// decision yet; ask again on the next poll.
    RetryLater { detail: String },
    /// `404` (a RustGrid without the endpoint), `403` or another refusal.
    Unavailable { status: Option<u16>, detail: String },
}

/// Classifies a failed CI rerun request by its typed control-plane error and
/// RustGrid's error code.
pub(crate) fn ci_rerun_answer(error: &anyhow::Error) -> CiRerunAnswer {
    let detail = format!("{error:#}");
    let Some(failure) = error.downcast_ref::<HttpFailure>() else {
        return CiRerunAnswer::Unavailable {
            status: None,
            detail,
        };
    };
    if response_marked_retryable(&failure.body)
        || (failure.status == StatusCode::CONFLICT && is_idempotency_busy_body(&failure.body))
    {
        return CiRerunAnswer::RetryLater { detail };
    }
    match typed_control_plane_error(error) {
        Some(crate::error::ControlPlaneError::Retryable { .. }) => {
            CiRerunAnswer::RetryLater { detail }
        }
        _ if failure.status == StatusCode::CONFLICT => match failure.error_code.as_deref() {
            Some("ci_rerun_already_requested") => CiRerunAnswer::AlreadyRequested,
            Some("ci_rerun_stale_head") => CiRerunAnswer::StaleHead,
            code => CiRerunAnswer::Refused {
                code: code.unwrap_or("unknown").to_owned(),
            },
        },
        _ => CiRerunAnswer::Unavailable {
            status: Some(failure.status.as_u16()),
            detail,
        },
    }
}

/// Whether an error body says the request may succeed if sent again.
fn response_marked_retryable(body: &str) -> bool {
    let Ok(value) = serde_json::from_str::<Value>(body) else {
        return false;
    };
    [value.get("retryable"), value.pointer("/error/retryable")]
        .into_iter()
        .flatten()
        .any(|flag| flag.as_bool() == Some(true))
}

fn is_idle_stream_timeout(error: &std::io::Error) -> bool {
    // The blocking body reader surfaces its own timeout as a wrapped reqwest error.
    matches!(
        error.kind(),
        std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
    ) || error
        .get_ref()
        .and_then(|inner| inner.downcast_ref::<reqwest::Error>())
        .is_some_and(reqwest::Error::is_timeout)
}

#[derive(Debug)]
struct HttpFailure {
    status: StatusCode,
    path: String,
    request_id: Option<String>,
    error_code: Option<String>,
    body: String,
}

impl HttpFailure {
    fn execution_manifest_error(self) -> anyhow::Error {
        use crate::error::{ManifestReadFailure, RecoveryFailureObservation};

        let reason = match self.status {
            StatusCode::NOT_FOUND => ManifestReadFailure::NotFoundOrInaccessible,
            StatusCode::UNAUTHORIZED => ManifestReadFailure::AuthenticationRejected,
            StatusCode::FORBIDDEN => ManifestReadFailure::AuthorizationRejected,
            StatusCode::CONFLICT
                if self.error_code.as_deref() == Some("starting_point_unavailable") =>
            {
                ManifestReadFailure::StartingPointUnavailable
            }
            status if status == StatusCode::TOO_MANY_REQUESTS || status.is_server_error() => {
                ManifestReadFailure::TemporarilyUnavailable
            }
            _ => ManifestReadFailure::Unknown,
        };
        self.with_recovery_observation(RecoveryFailureObservation::ManifestRead(reason))
    }

    fn ticket_update_error(self) -> anyhow::Error {
        if self.status == StatusCode::PRECONDITION_FAILED {
            return self.with_recovery_observation(
                crate::error::RecoveryFailureObservation::StaleTicketVersion,
            );
        }
        self.into()
    }

    fn with_recovery_observation(
        mut self,
        observation: crate::error::RecoveryFailureObservation,
    ) -> anyhow::Error {
        // Keep the typed HTTP status and ownership refusals for the existing
        // retry/lease checks. Do not copy upstream data into run reports.
        self.body = "remote response omitted from the run report".to_owned();
        self.request_id = self.request_id.filter(|id| Uuid::parse_str(id).is_ok());
        self.error_code = self.error_code.filter(|code| is_run_lease_loss_code(code));
        anyhow::Error::new(self).context(observation)
    }

    fn transport(path: &str, error: reqwest::Error) -> Self {
        Self {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            path: path.to_owned(),
            request_id: None,
            error_code: None,
            body: error.to_string(),
        }
    }
}

impl std::fmt::Display for HttpFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "RustGrid {} returned {}{}: {}",
            self.path,
            self.status,
            self.request_id
                .as_ref()
                .map(|id| format!(" (request {id})"))
                .unwrap_or_default(),
            self.body
        )
    }
}

impl std::error::Error for HttpFailure {}

fn response_error_code(body: &str) -> Option<String> {
    let value: Value = serde_json::from_str(body).ok()?;
    value
        .get("code")
        .or_else(|| value.get("error").and_then(|error| error.get("code")))
        .and_then(Value::as_str)
        .map(str::to_owned)
}

fn redact_remote_body(body: &str) -> String {
    fn redact(value: &mut Value) {
        match value {
            Value::Object(object) => {
                for (key, value) in object {
                    let normalized = key.to_ascii_lowercase();
                    if [
                        "token",
                        "secret",
                        "password",
                        "authorization",
                        "credential",
                        "api_key",
                    ]
                    .iter()
                    .any(|sensitive| normalized.contains(sensitive))
                    {
                        *value = Value::String("<redacted>".into());
                    } else {
                        redact(value);
                    }
                }
            }
            Value::Array(values) => values.iter_mut().for_each(redact),
            Value::String(text) => {
                *text = crate::error::redact_diagnostic(std::mem::take(text));
            }
            _ => {}
        }
    }

    if let Ok(mut value) = serde_json::from_str::<Value>(body) {
        redact(&mut value);
        serde_json::to_string(&value).unwrap_or_else(|_| "remote error response was invalid".into())
    } else {
        crate::error::redact_diagnostic(body.to_owned())
    }
}

fn deserialize_envelope<T: DeserializeOwned>(mut value: Value, keys: &[&str]) -> Result<T> {
    for key in keys {
        if let Some(inner) = value.get(*key).cloned() {
            value = inner;
            break;
        }
    }
    serde_json::from_value(value).context("RustGrid response did not match the expected schema")
}

/// Percent-encodes a query parameter value, keeping only unreserved characters.
fn query_escape(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            escaped.push(byte as char);
        } else {
            escaped.push_str(&format!("%{byte:02X}"));
        }
    }
    escaped
}

/// RustGrid rejects a run's `error_message` or `output_summary` longer than this
/// many bytes.
pub const RUN_UPDATE_MESSAGE_MAX_BYTES: usize = 5_000;

/// Caps a run message at [`RUN_UPDATE_MESSAGE_MAX_BYTES`] on a character
/// boundary, keeping its start (what failed) and its end (the final errors).
fn bound_run_message(message: &str) -> String {
    let max = RUN_UPDATE_MESSAGE_MAX_BYTES;
    if message.len() <= max {
        return message.to_owned();
    }
    let marker = |omitted: usize| {
        format!("\n… {omitted} bytes omitted; full output in the run's audit log …\n")
    };
    // The real omitted count has no more digits than the whole length.
    let budget = max.saturating_sub(marker(message.len()).len());
    let mut head = budget / 2;
    while !message.is_char_boundary(head) {
        head -= 1;
    }
    let mut tail = message.len() - (budget - budget / 2);
    while !message.is_char_boundary(tail) {
        tail += 1;
    }
    format!(
        "{}{}{}",
        &message[..head],
        marker(tail - head),
        &message[tail..]
    )
}

/// The fixed report sent when RustGrid rejects a run's full message.
fn short_run_message(status: AgentRunStatus) -> &'static str {
    match status {
        AgentRunStatus::Failed => {
            "Run failed; the full error is in the worker log and the run's audit log."
        }
        AgentRunStatus::Cancelled => {
            "Run cancelled; the full reason is in the worker log and the run's audit log."
        }
        AgentRunStatus::Succeeded => {
            "Run succeeded; the full summary is in the worker log and the run's audit log."
        }
    }
}

/// RustGrid refused the update's content, so sending it again cannot succeed.
fn is_rejected_run_update(error: &anyhow::Error) -> bool {
    error.downcast_ref::<HttpFailure>().is_some_and(|failure| {
        matches!(
            failure.status,
            StatusCode::BAD_REQUEST
                | StatusCode::PAYLOAD_TOO_LARGE
                | StatusCode::UNPROCESSABLE_ENTITY
        )
    })
}

/// `metadata` goes into the run's free-form metadata object, which older RustGrid
/// backends accept unchanged.
fn run_update_body(
    status: AgentRunStatus,
    message: Option<&str>,
    metadata: Option<Value>,
) -> Value {
    let status = status.as_str();
    let message = message.map(bound_run_message);
    let mut body = json!({"status": status});
    if status == "failed" {
        body["error_message"] = json!(message.as_deref());
    } else {
        body["output_summary"] = json!(message.as_deref());
    }
    if let Some(metadata) = metadata {
        body["metadata"] = metadata;
    }
    body
}

/// One gate result, as the worker reports it on the ticket.
///
/// It has no commit, on purpose (ADD-652). The API takes a
/// `reported_commit_sha`, the commit a result was produced on, and the worker
/// cannot establish one:
///
/// - Gates run in the run's working checkout, usually on the agent's
///   uncommitted edits, which are committed afterwards.
/// - Even on a clean checkout, `HEAD` and `git status` sampled before and
///   after a gate do not show what the command read in between: it can
///   generate or rewrite inputs and restore them, and ignored files never show
///   in the status at all.
/// - A result is also reported when the command never ran (a failed
///   preparation step, or no time left).
///
/// Naming a commit needs a gate that runs on an export of that commit which
/// the worker made and the command could not prepare. Until the worker has
/// one, a field here would only invite a claim it cannot back.
#[derive(Debug, Clone, Copy)]
pub struct QualityGateReport<'a> {
    pub run_id: &'a str,
    pub gate_id: &'a str,
    pub command: &'a str,
    pub passed: bool,
    pub output: &'a str,
    pub policy_evidence: Option<(&'a crate::manifest::QualityGatePolicyProvenance, &'a str)>,
    /// Best-effort unverified test names from this completed command attempt.
    pub tests: Option<&'a crate::test_ids::ReportedTests>,
}

fn quality_gate_body(report: &QualityGateReport<'_>) -> Value {
    let status = if report.passed { "passed" } else { "failed" };
    let mut check = json!({"id": report.gate_id, "name": report.command, "status": status, "summary": truncate(report.output, 16000)});
    // These are the reporter's unverified names, not an assertion that any
    // individual test passed. The check's own status and provenance stay
    // exactly as before, independent of whether JUnit was available.
    match report.tests {
        Some(crate::test_ids::ReportedTests::Listed(ids)) => {
            check["test_ids"] = json!(ids);
            check["test_ids_total"] = json!(ids.len());
        }
        Some(crate::test_ids::ReportedTests::Counted(total)) => {
            check["test_ids_total"] = json!(total);
        }
        None => {}
    }
    let mut body = json!({
        "run_id": report.run_id,
        "status": status,
        "checks": [check],
        "summary": truncate(if report.passed { "Local quality gate passed" } else { report.output }, 5000)
    });
    if let Some((policy, tree)) = report.policy_evidence {
        body["policy_version"] = json!(policy.version);
        body["policy_sha256"] = json!(policy.policy_sha256);
        body["tested_tree_sha"] = json!(tree);
    }
    body
}

fn quality_gate_not_run_body(
    run_id: &str,
    gate_id: &str,
    name: &str,
    summary: &str,
    approved: Option<(&crate::manifest::QualityGatePolicyProvenance, Option<&str>)>,
) -> Value {
    let mut body = json!({
        "run_id": run_id,
        "status": if approved.is_some() { "not_run" } else { "failed" },
        "checks": [{"id": gate_id, "name": name, "status": "not_run", "summary": truncate(summary, 16000)}],
        "summary": truncate(summary, 5000)
    });
    if let Some((policy, tree)) = approved {
        body["policy_version"] = json!(policy.version);
        body["policy_sha256"] = json!(policy.policy_sha256);
        if let Some(tree) = tree {
            body["tested_tree_sha"] = json!(tree);
        }
    }
    body
}

fn payload_fingerprint(value: &Value) -> String {
    let digest = hex::encode(Sha256::digest(value.to_string().as_bytes()));
    digest[..16].to_owned()
}

fn truncate(value: &str, max: usize) -> String {
    if value.len() <= max {
        return value.to_owned();
    }
    let suffix = "…";
    if max < suffix.len() {
        return String::new();
    }
    let mut end = max - suffix.len();
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{suffix}", &value[..end])
}

fn url_encode(value: &str) -> String {
    value
        .bytes()
        .map(|byte| match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (byte as char).to_string()
            }
            _ => format!("%{byte:02X}"),
        })
        .collect()
}

fn parse_etag_row_version(etag: &str, prefix: &str, id: &str) -> Result<i64> {
    let value = etag.trim().trim_matches('"');
    let expected_prefix = format!("{prefix}:{id}:");
    let version = value
        .strip_prefix(&expected_prefix)
        .with_context(|| format!("unexpected ETag {etag}"))?;
    version
        .parse::<i64>()
        .with_context(|| format!("invalid row version in ETag {etag}"))
}

#[cfg(test)]
pub(crate) mod test_support {
    use super::RustGridClient;

    /// Answers each request with the next response and sends each request's
    /// line, lowercase headers and body.
    pub(crate) fn run_server(
        responses: Vec<(&'static str, String)>,
    ) -> (RustGridClient, std::sync::mpsc::Receiver<String>) {
        serve(responses, String::new())
    }

    /// Like [`run_server`], but each failure asks to be retried after
    /// `retry_after` seconds.
    pub(crate) fn retrying_server(
        responses: Vec<(&'static str, String)>,
        retry_after: u64,
    ) -> (RustGridClient, std::sync::mpsc::Receiver<String>) {
        serve(responses, format!("Retry-After: {retry_after}\r\n"))
    }

    /// A `429` response for [`retrying_server`].
    pub(crate) fn too_many_requests() -> (&'static str, String) {
        (
            "429 Too Many Requests",
            r#"{"error":{"code":"rate_limited"}}"#.to_owned(),
        )
    }

    /// One request a [`routed_server`] received.
    #[derive(Clone, Debug)]
    pub(crate) struct Routed {
        pub method: String,
        /// The path with its query, as sent.
        pub path: String,
        pub body: String,
    }

    /// A RustGrid stand-in for a whole run: every request, from whichever of
    /// the run's threads, is answered by `answer` with a status line and a
    /// body, and kept in order of arrival.
    pub(crate) fn routed_server(
        answer: impl Fn(&Routed) -> (&'static str, String) + Send + Sync + 'static,
    ) -> (
        RustGridClient,
        std::sync::Arc<std::sync::Mutex<Vec<Routed>>>,
    ) {
        use std::io::{BufRead, BufReader, Read, Write};
        use std::sync::{Arc, Mutex};

        let listener = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap_or_else(|error| panic!("could not bind the loopback test server: {error}"));
        let url = format!("http://{}", listener.local_addr().unwrap());
        let received = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&received);
        let answer = Arc::new(answer);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { return };
                let (log, answer) = (Arc::clone(&log), Arc::clone(&answer));
                std::thread::spawn(move || {
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 {
                        return;
                    }
                    let mut parts = line.split_whitespace();
                    let method = parts.next().unwrap_or_default().to_owned();
                    let path = parts.next().unwrap_or_default().to_owned();
                    let mut length = 0;
                    loop {
                        let mut header = String::new();
                        if reader.read_line(&mut header).unwrap_or(0) == 0
                            || header.trim().is_empty()
                        {
                            break;
                        }
                        if let Some(value) =
                            header.to_ascii_lowercase().strip_prefix("content-length:")
                        {
                            length = value.trim().parse().unwrap();
                        }
                    }
                    let mut payload = vec![0; length];
                    if reader.read_exact(&mut payload).is_err() {
                        return;
                    }
                    let request = Routed {
                        method,
                        path,
                        body: String::from_utf8_lossy(&payload).into_owned(),
                    };
                    let (status, body) = answer(&request);
                    // A ticket is read with its row version, as RustGrid sends it.
                    let etag = request
                        .path
                        .strip_prefix("/tickets/")
                        .filter(|id| !id.contains(['/', '?']))
                        .map(|id| format!("ETag: \"tickets:{id}:1\"\r\n"))
                        .unwrap_or_default();
                    log.lock().unwrap().push(request);
                    let response = format!(
                        "HTTP/1.1 {status}\r\n{etag}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(response.as_bytes());
                });
            }
        });
        (RustGridClient::for_tests(&url), received)
    }

    fn serve(
        responses: Vec<(&'static str, String)>,
        failure_headers: String,
    ) -> (RustGridClient, std::sync::mpsc::Receiver<String>) {
        use std::io::{BufRead, BufReader, Read, Write};

        // Fail loudly: a test that cannot reach its server must not pass.
        let listener = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap_or_else(|error| panic!("could not bind the loopback test server: {error}"));
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (sender, receiver) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for (status, body) in responses {
                let Ok((mut stream, _)) = listener.accept() else {
                    return;
                };
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut request = String::new();
                reader.read_line(&mut request).unwrap();
                let mut length = 0;
                loop {
                    let mut header = String::new();
                    reader.read_line(&mut header).unwrap();
                    if header.trim().is_empty() {
                        break;
                    }
                    let lower = header.to_ascii_lowercase();
                    if let Some(value) = lower.strip_prefix("content-length:") {
                        length = value.trim().parse().unwrap();
                    }
                    request.push_str(&lower);
                }
                let mut payload = vec![0; length];
                reader.read_exact(&mut payload).unwrap();
                request.push_str(&String::from_utf8(payload).unwrap());
                let _ = sender.send(request);
                let extra = if status.starts_with('2') {
                    ""
                } else {
                    failure_headers.as_str()
                };
                let response = format!(
                    "HTTP/1.1 {status}\r\n{extra}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes());
            }
        });
        (RustGridClient::for_tests(&url), receiver)
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::{retrying_server, run_server, too_many_requests};
    use super::*;

    /// `ErrorEnvelope` as RustGrid sends it.
    fn envelope(code: &str, message: &str) -> String {
        json!({"code": code, "message": message, "error": message, "request_id": null}).to_string()
    }

    #[test]
    fn an_l1_refusal_is_told_apart_from_an_unexpected_answer() {
        // RustGrid names its refusal: not an error, and final.
        let (client, requests) = run_server(vec![(
            "409 Conflict",
            envelope(
                "l1_cycle_second_action",
                "an L1 cycle carries exactly one action",
            ),
        )]);
        let answer = client
            .report_l1_action("run-1", "cycle-1", json!({"action_summary": "x"}))
            .unwrap();
        assert_eq!(
            answer,
            L1Answer::Refused(L1Refusal {
                status: 409,
                code: "l1_cycle_second_action".into(),
                message: "an L1 cycle carries exactly one action".into(),
            })
        );
        let request = requests.recv().unwrap();
        assert!(
            request.starts_with("POST /agent-runs/run-1/l1-cycles/cycle-1/action "),
            "{request}"
        );

        // Anything else is an error: a wrong path, a credential without the
        // permission, an expired credential. None of them is "RustGrid
        // refused this action".
        for (status, code) in [
            ("404 Not Found", "not_found"),
            ("403 Forbidden", "forbidden"),
            ("401 Unauthorized", "unauthorized"),
            ("422 Unprocessable Entity", "validation_failed"),
        ] {
            let (client, _requests) = run_server(vec![(status, envelope(code, "no"))]);
            let error = client.close_l1_cycle("run-1", "cycle-1").unwrap_err();
            assert!(format!("{error:#}").contains(&status[..3]), "{error:#}");
        }
        // A code that only looks like one is not an L1 refusal on a 5xx.
        let failure = HttpFailure {
            status: StatusCode::BAD_GATEWAY,
            path: "agent-runs/run-1/l1-cycles/cycle-1/close".into(),
            request_id: None,
            error_code: Some("l1_cycle_state_changed".into()),
            body: String::new(),
        };
        assert!(l1_refusal(&failure).is_none());
    }

    #[test]
    fn failed_run_update_carries_failure_metadata() {
        let body = run_update_body(
            AgentRunStatus::Failed,
            Some("GitHub was unavailable while publishing: 502."),
            Some(
                json!({"failure_kind": "external_service_unavailable", "external_service": "github"}),
            ),
        );
        assert_eq!(body["status"], "failed");
        assert_eq!(
            body["error_message"],
            "GitHub was unavailable while publishing: 502."
        );
        assert_eq!(
            body["metadata"]["failure_kind"],
            "external_service_unavailable"
        );
        assert_eq!(body["metadata"]["external_service"], "github");
        let plain = run_update_body(AgentRunStatus::Succeeded, Some("done"), None);
        assert!(plain.get("metadata").is_none());
    }

    #[test]
    fn no_gate_report_names_a_commit() {
        let report = QualityGateReport {
            run_id: "run-1",
            gate_id: "gate-1",
            command: "cargo test",
            passed: true,
            output: "ok",
            policy_evidence: None,
            tests: None,
        };
        let passed = quality_gate_body(&report);
        assert_eq!(passed["status"], "passed");
        assert_eq!(passed["checks"][0]["status"], "passed");
        assert_eq!(passed["checks"][0]["id"], "gate-1");
        assert_eq!(passed["summary"], "Local quality gate passed");
        let failed = quality_gate_body(&QualityGateReport {
            passed: false,
            output: "1 test failed",
            ..report
        });
        assert_eq!(failed["status"], "failed");
        assert_eq!(failed["checks"][0]["status"], "failed");
        assert_eq!(failed["summary"], "1 test failed");
        let not_run = quality_gate_not_run_body("run-1", "gate-1", "Gate", "Not run.", None);
        // The worker cannot establish the commit a gate ran on, so no report
        // says one: not as a value, not as null.
        for body in [&passed, &failed, &not_run] {
            assert!(body.get("reported_commit_sha").is_none(), "{body}");
            assert!(!body.to_string().contains("commit"), "{body}");
        }
    }

    #[test]
    fn a_gate_report_names_its_tests_on_its_own_check() {
        use crate::test_ids::ReportedTests;
        let listed = ReportedTests::Listed(vec!["core a::b".into(), "core c".into()]);
        let report = QualityGateReport {
            run_id: "run-1",
            gate_id: "gate-1",
            command: "cargo nextest run",
            passed: false,
            output: "1 test failed",
            tests: Some(&listed),
            policy_evidence: None,
        };
        let body = quality_gate_body(&report);
        let check = &body["checks"][0];
        assert_eq!(check["status"], "failed");
        assert_eq!(check["test_ids"], json!(["core a::b", "core c"]));
        assert_eq!(check["test_ids_total"], 2);

        let counted = ReportedTests::Counted(3_336);
        let body = quality_gate_body(&QualityGateReport {
            tests: Some(&counted),
            passed: true,
            ..report
        });
        let check = &body["checks"][0];
        assert_eq!(check["status"], "passed");
        assert!(check.get("test_ids").is_none(), "{body}");
        assert_eq!(check["test_ids_total"], 3_336);

        // No report read: no member at all, not an empty list.
        let body = quality_gate_body(&QualityGateReport {
            tests: None,
            ..report
        });
        let check = &body["checks"][0];
        assert!(check.get("test_ids").is_none(), "{body}");
        assert!(check.get("test_ids_total").is_none(), "{body}");
        let not_run = quality_gate_not_run_body("run-1", "gate-1", "Gate", "Not run.", None);
        assert!(not_run["checks"][0].get("test_ids").is_none());
        assert!(not_run["checks"][0].get("test_ids_total").is_none());
    }

    #[test]
    fn not_run_gate_result_is_not_green() {
        let body = quality_gate_not_run_body(
            "run-1",
            "focused_validation",
            "Focused validation",
            "Not validated: no browser.",
            None,
        );
        assert_eq!(body["status"], "failed");
        assert_eq!(body["checks"][0]["status"], "not_run");
        assert_eq!(body["checks"][0]["id"], "focused_validation");
        assert_eq!(body["summary"], "Not validated: no browser.");
    }

    #[test]
    fn approved_not_run_names_policy_but_no_tested_tree() {
        let policy = crate::manifest::QualityGatePolicyProvenance {
            source: "approved".into(),
            version: 3,
            policy_sha256: "a".repeat(64),
            repository_id: 7,
            tooling: vec![],
            required_checks: vec![],
            completion_mode: Default::default(),
        };
        let body =
            quality_gate_not_run_body("run-1", "gate-1", "true", "No tool", Some((&policy, None)));
        assert_eq!(body["status"], "not_run");
        assert_eq!(body["policy_version"], 3);
        assert_eq!(body["policy_sha256"], policy.policy_sha256);
        assert!(body.get("tested_tree_sha").is_none());
        assert!(body.get("reported_commit_sha").is_none());
        let tree = "b".repeat(40);
        let partial = quality_gate_not_run_body(
            "run-1",
            "gate-1",
            "true",
            "Skipped database checks",
            Some((&policy, Some(&tree))),
        );
        assert_eq!(partial["status"], "not_run");
        assert_eq!(partial["tested_tree_sha"], tree);
    }

    #[test]
    fn parses_ticket_etag_versions() {
        assert_eq!(
            parse_etag_row_version("\"tickets:abc:7\"", "tickets", "abc").unwrap(),
            7
        );
        assert!(parse_etag_row_version("\"agent-runs:abc:7\"", "tickets", "abc").is_err());
    }

    #[test]
    fn only_a_refused_worker_credential_is_unrecoverable() {
        let failure = |status, path: &str| {
            anyhow::Error::new(HttpFailure {
                status,
                path: path.into(),
                request_id: None,
                error_code: None,
                body: String::new(),
            })
        };
        let revoked = worker_credential_rejection(&failure(
            StatusCode::UNAUTHORIZED,
            "agent-workers/w-1/queue?after_sequence=4&limit=500",
        ))
        .expect("a 401 refuses the credential");
        assert_eq!(revoked.status, 401);
        assert_eq!(revoked.operation, "agent-workers/w-1/queue");
        assert!(
            worker_credential_rejection(&failure(StatusCode::UNAUTHORIZED, "tickets/t-1"))
                .is_some()
        );
        assert!(
            worker_credential_rejection(&failure(
                StatusCode::FORBIDDEN,
                "agent-workers/w-1/heartbeat"
            ))
            .is_some()
        );
        for (status, path) in [
            (StatusCode::FORBIDDEN, "tickets/t-1"),
            (StatusCode::FORBIDDEN, "agent-runs/r-1/lease"),
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "agent-workers/w-1/heartbeat",
            ),
            (StatusCode::TOO_MANY_REQUESTS, "agent-workers/w-1/queue"),
            (StatusCode::NOT_FOUND, "agent-workers/w-1/runs"),
        ] {
            assert!(
                worker_credential_rejection(&failure(status, path)).is_none(),
                "{status} from {path} is not a refused credential"
            );
        }
        assert!(worker_credential_rejection(&anyhow::anyhow!("connection refused")).is_none());
        assert!(is_transient_control_plane_error(&failure(
            StatusCode::INTERNAL_SERVER_ERROR,
            "agent-workers/w-1/queue"
        )));
        assert!(is_transient_control_plane_error(&failure(
            StatusCode::TOO_MANY_REQUESTS,
            "agent-workers/w-1/queue"
        )));
        assert!(is_transient_control_plane_error(&anyhow::Error::new(
            std::io::Error::from(std::io::ErrorKind::ConnectionReset)
        )));
        // A response the worker cannot read, or any other error, is not an outage.
        assert!(!is_transient_control_plane_error(&anyhow::anyhow!(
            "invalid JSON from RustGrid"
        )));
        let parse = serde_json::from_str::<serde_json::Value>("{").unwrap_err();
        assert!(!is_transient_control_plane_error(&anyhow::Error::new(
            parse
        )));
        for status in [
            StatusCode::BAD_REQUEST,
            StatusCode::GONE,
            StatusCode::UNPROCESSABLE_ENTITY,
        ] {
            assert!(!is_transient_control_plane_error(&failure(
                status,
                "agent-workers/w-1/heartbeat"
            )));
        }
        assert!(!is_transient_control_plane_error(&failure(
            StatusCode::NOT_FOUND,
            "agent-workers/w-1/queue/stream"
        )));
    }

    #[test]
    fn a_refused_queue_stream_reports_its_status() {
        use std::io::{Read, Write};
        let listener = match std::net::TcpListener::bind("127.0.0.1:0") {
            Ok(listener) => listener,
            Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => return,
            Err(error) => panic!("could not bind queue stream test server: {error}"),
        };
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0u8; 4096];
            let _ = stream.read(&mut request).unwrap();
            let body = r#"{"error":{"code":"worker_credential_revoked"}}"#;
            write!(
                stream,
                "HTTP/1.1 401 Unauthorized\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        });
        let client = RustGridClient::for_tests(&format!("http://{address}"));
        let error = client
            .wait_for_queue_event("w-1", 3, Duration::from_secs(5))
            .unwrap_err();
        server.join().unwrap();
        assert_eq!(http_status(&error), Some(401));
        assert!(worker_credential_rejection(&error).is_some());
    }

    fn report_workspace_prepare(client: &RustGridClient) -> Result<()> {
        client
            .append_step(
                "run-1",
                1,
                "workspace_prepare",
                StepStatus::Completed,
                "workspace ready",
                None,
            )
            .context("could not report step workspace_prepare to RustGrid")
    }

    #[test]
    fn a_run_rides_out_repeated_429s_on_workspace_prepare_and_the_events_poll() {
        // More 429s in a row than the standard policy's attempts.
        let streak = STANDARD_RETRY_POLICY.max_attempts as usize + 2;
        let mut responses = vec![too_many_requests(); streak];
        responses.push(("201 Created", "{}".to_owned()));
        responses.extend(std::iter::repeat_n(too_many_requests(), streak));
        responses.push(("200 OK", r#"{"items":[],"next_sequence":7}"#.to_owned()));
        let (client, requests) = retrying_server(responses, 0);
        let client = client.with_rate_limit_budget(RateLimitBudget::new(RUN_RATE_LIMIT_BUDGET));
        report_workspace_prepare(&client)
            .expect("workspace_prepare is reported once the rate limit lifts");
        let events = client
            .progress_events("run-1", 6)
            .expect("the events poll slows down instead of failing");
        assert_eq!(events.next_sequence, 7);
        assert_eq!(requests.try_iter().count(), 2 * streak + 2);
    }

    #[test]
    fn a_429_past_the_budget_fails_the_run_as_rate_limited_and_retryable() {
        let budget = Duration::from_millis(600);
        // Ends in a success the client must not reach within the budget.
        let mut responses = vec![too_many_requests(); 200];
        responses.push(("201 Created", "{}".to_owned()));
        let (client, requests) = retrying_server(responses, 0);
        let client = client.with_rate_limit_budget(RateLimitBudget::new(budget));
        let started = Instant::now();
        let error = report_workspace_prepare(&client).unwrap_err();
        let elapsed = started.elapsed();
        let attempts = requests.try_iter().count();
        // Each wait is under 250 ms, so the budget took at least three.
        assert!((4..200).contains(&attempts), "{attempts} requests");
        assert!(
            elapsed >= budget && elapsed < budget + Duration::from_secs(3),
            "gave up after {elapsed:?}"
        );
        assert!(is_rate_limited(&error));
        assert_eq!(
            crate::run_error::classify(&error),
            crate::run_error::RunErrorKind::Transient
        );
        let failure = crate::error::ExecutionFailure::from_anyhow(error);
        assert!(failure.retryable());
        assert_eq!(
            failure.telemetry_code(),
            crate::error::TelemetryErrorCode::ControlPlaneRateLimited
        );
        assert_eq!(
            failure.terminal_outcome(),
            crate::error::TerminalOutcome::Failed
        );
    }

    #[test]
    fn a_runs_calls_share_one_rate_limit_budget() {
        let (client, requests) = retrying_server(vec![too_many_requests(); 100], 0);
        let client =
            client.with_rate_limit_budget(RateLimitBudget::new(Duration::from_millis(300)));
        assert!(is_rate_limited(
            &report_workspace_prepare(&client).unwrap_err()
        ));
        let spent_on_the_step = requests.try_iter().count();
        assert!(spent_on_the_step > 1);
        // The reconciliation's poll, on a clone, finds the budget spent and
        // gets only the standard attempts.
        let poll = client.clone().progress_events("run-1", 0).unwrap_err();
        assert!(is_rate_limited(&poll));
        assert_eq!(
            requests.try_iter().count(),
            STANDARD_RETRY_POLICY.max_attempts as usize
        );
    }

    #[test]
    fn a_429_retries_with_standard_attempts_once_the_run_stopped() {
        let (client, requests) = retrying_server(
            vec![too_many_requests(), ("201 Created", "{}".to_owned())],
            0,
        );
        let budget = RateLimitBudget::new(RUN_RATE_LIMIT_BUDGET);
        budget.stop_when(|| true);
        let client = client.with_rate_limit_budget(budget);
        report_workspace_prepare(&client).expect("the standard retry still applies");
        assert_eq!(requests.try_iter().count(), 2);
    }

    #[test]
    fn a_429_retries_with_standard_attempts_once_the_budget_is_spent() {
        let (client, requests) = retrying_server(
            vec![too_many_requests(), ("201 Created", "{}".to_owned())],
            0,
        );
        let client = client.with_rate_limit_budget(RateLimitBudget::new(Duration::ZERO));
        report_workspace_prepare(&client).expect("the standard retry still applies");
        assert_eq!(requests.try_iter().count(), 2);
    }

    #[test]
    fn riding_out_429s_does_not_use_up_the_standard_attempts() {
        // Waits draw the 100 ms budget down; a 429 that outlasts it still gets
        // every standard attempt afterwards.
        let (client, requests) = retrying_server(vec![too_many_requests(); 400], 0);
        let budget = RateLimitBudget::new(Duration::from_millis(100));
        let check = budget.clone();
        let client = client.with_rate_limit_budget(budget);
        report_workspace_prepare(&client).unwrap_err();
        assert!(check.remaining().is_zero());
        let ridden_out = requests.try_iter().count();
        assert!(ridden_out > STANDARD_RETRY_POLICY.max_attempts as usize);
        // A second call, on the spent budget, makes exactly the standard attempts.
        report_workspace_prepare(&client).unwrap_err();
        assert_eq!(
            requests.try_iter().count(),
            STANDARD_RETRY_POLICY.max_attempts as usize
        );
    }

    #[test]
    fn only_waits_on_429s_draw_the_rate_limit_budget_down() {
        let (client, _requests) = retrying_server(
            vec![
                ("503 Service Unavailable", "{}".to_owned()),
                ("503 Service Unavailable", "{}".to_owned()),
                ("201 Created", "{}".to_owned()),
            ],
            0,
        );
        let budget = RateLimitBudget::new(Duration::from_millis(500));
        let check = budget.clone();
        let client = client.with_rate_limit_budget(budget);
        report_workspace_prepare(&client).unwrap();
        assert_eq!(check.remaining(), Duration::from_millis(500));
    }

    #[test]
    fn a_wait_on_a_429_ends_when_the_run_stops() {
        let budget = RateLimitBudget::new(RUN_RATE_LIMIT_BUDGET);
        let running = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let check = Arc::clone(&running);
        budget.stop_when(move || !check.load(std::sync::atomic::Ordering::SeqCst));
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            running.store(false, std::sync::atomic::Ordering::SeqCst);
        });
        let started = Instant::now();
        assert!(!budget.wait(Duration::from_secs(30)));
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn riding_out_a_429_on_the_manifest_cannot_outlive_a_short_lease() {
        let lease = Duration::from_millis(900);
        let budget = RateLimitBudget::for_run(lease);
        let started = Instant::now();
        budget.wait(Duration::from_secs(30));
        assert!(started.elapsed() < lease, "waited {:?}", started.elapsed());
        assert!(!budget.wait(Duration::from_secs(30)));
    }

    #[test]
    fn non_429_failures_keep_the_standard_attempt_limit() {
        let attempts = STANDARD_RETRY_POLICY.max_attempts as usize;
        let mut responses = vec![("503 Service Unavailable", "{}".to_owned()); attempts];
        responses.push(("200 OK", r#"{"items":[],"next_sequence":1}"#.to_owned()));
        let (client, requests) = retrying_server(responses, 0);
        let client = client.with_rate_limit_budget(RateLimitBudget::new(RUN_RATE_LIMIT_BUDGET));
        let error = client.progress_events("run-1", 0).unwrap_err();
        assert_eq!(http_status(&error), Some(503));
        assert_eq!(requests.try_iter().count(), attempts);
        let failure = crate::error::ExecutionFailure::from_anyhow(error);
        assert_eq!(
            failure.telemetry_code(),
            crate::error::TelemetryErrorCode::ControlPlaneUnavailable
        );
    }

    #[test]
    fn names_the_run_a_forbidden_write_targeted() {
        let failure = |status, path: &str| {
            anyhow::Error::new(HttpFailure {
                status,
                path: path.into(),
                request_id: None,
                error_code: Some("forbidden".into()),
                body: "agent worker credential cannot report telemetry for this run".into(),
            })
        };
        let run = "dc3d82a4-199d-44bc-b6ba-f70040ae70b2";
        assert_eq!(
            refused_run(&failure(
                StatusCode::FORBIDDEN,
                &format!("agent-runs/{run}/telemetry/batch")
            )),
            Some(RefusedRun {
                run_id: run.into(),
                telemetry: true
            })
        );
        assert_eq!(
            refused_run(&failure(
                StatusCode::FORBIDDEN,
                &format!("/agent-runs/{run}/events")
            )),
            Some(RefusedRun {
                run_id: run.into(),
                telemetry: false
            })
        );
        assert_eq!(
            refused_run(&failure(StatusCode::FORBIDDEN, "agent-runs/interactive")),
            None
        );
        assert_eq!(
            refused_run(&failure(StatusCode::FORBIDDEN, "tickets/t-1/links")),
            None
        );
        assert_eq!(
            refused_run(&failure(
                StatusCode::NOT_FOUND,
                &format!("agent-runs/{run}/events")
            )),
            None
        );
    }

    #[test]
    fn each_end_of_a_reopened_run_is_a_new_request() {
        assert_eq!(interactive_end_key("run-1", 0), "interactive-end-run-1");
        assert_eq!(interactive_end_key("run-1", 2), "interactive-end-run-1-2");
    }

    #[test]
    fn recognizes_replayed_telemetry_batches() {
        let body = r#"{"code":"conflict","error":"telemetry idempotency key was reused with different data","where_":"repo.agent_usage.ingest.idempotency_conflict"}"#;
        let replayed = anyhow::Error::new(HttpFailure {
            status: StatusCode::CONFLICT,
            path: "agent-runs/run/telemetry/batch".into(),
            request_id: None,
            error_code: Some("conflict".into()),
            body: body.into(),
        });
        assert!(is_replayed_telemetry(&replayed));

        let other_path = anyhow::Error::new(HttpFailure {
            status: StatusCode::CONFLICT,
            path: "agent-runs/run/events".into(),
            request_id: None,
            error_code: Some("conflict".into()),
            body: body.into(),
        });
        assert!(!is_replayed_telemetry(&other_path));

        let busy = anyhow::Error::new(HttpFailure {
            status: StatusCode::CONFLICT,
            path: "agent-runs/run/telemetry/batch".into(),
            request_id: None,
            error_code: Some("conflict".into()),
            body: r#"{"error":"idempotency key is busy; another attempt in-flight","code":"conflict"}"#.into(),
        });
        assert!(!is_replayed_telemetry(&busy));
    }

    #[test]
    fn classifies_cursor_conflicts_and_lost_leases() {
        let conflict = anyhow::Error::new(HttpFailure {
            status: StatusCode::CONFLICT,
            path: "agent-runs/run/lease".into(),
            request_id: None,
            error_code: Some("run_lease_lost".into()),
            body: "run lease ownership was lost".into(),
        });
        assert!(is_conflict(&conflict));
        assert!(is_lease_lost(&conflict));

        let ambiguous_manifest = anyhow::Error::new(HttpFailure {
            status: StatusCode::CONFLICT,
            path: "agent-runs/run/manifest".into(),
            request_id: None,
            error_code: Some("manifest_ambiguous".into()),
            body: "multiple repositories".into(),
        });
        assert!(!is_lease_lost(&ambiguous_manifest));

        let expired_manifest = anyhow::Error::new(HttpFailure {
            status: StatusCode::CONFLICT,
            path: "agent-runs/run/manifest".into(),
            request_id: None,
            error_code: Some("run_lease_lost".into()),
            body: "agent run lease is not active for this worker".into(),
        });
        assert!(is_lease_lost(&expired_manifest));

        let github_permissions = anyhow::Error::new(HttpFailure {
            status: StatusCode::CONFLICT,
            path: "agent-runs/run/github-token".into(),
            request_id: None,
            error_code: Some("github_permissions_invalid".into()),
            body: "GitHub App installation requires contents:write".into(),
        });
        assert!(!is_lease_lost(&github_permissions));

        let transient = anyhow::Error::new(HttpFailure {
            status: StatusCode::SERVICE_UNAVAILABLE,
            path: "agent-runs/run/lease".into(),
            request_id: None,
            error_code: None,
            body: "retry".into(),
        });
        assert!(!is_conflict(&transient));
        assert!(!is_lease_lost(&transient));
    }

    #[test]
    fn retries_only_explicit_in_flight_idempotency_conflicts() {
        assert!(is_idempotency_busy_body(
            r#"{"error":"idempotency key is busy; another attempt in-flight","code":"conflict"}"#
        ));
        assert!(!is_idempotency_busy_body(
            r#"{"error":"idempotency key reused with a different request fingerprint","code":"conflict"}"#
        ));
        assert!(!is_idempotency_busy_body(
            r#"{"error":"agent run lease is not active for this worker","code":"conflict"}"#
        ));
    }

    #[test]
    fn remote_error_diagnostics_redact_secret_fields_and_bearer_values() {
        let secret = "rg_secret_123";
        let body = format!(
            r#"{{"code":"denied","access_token":"{secret}","message":"authorization Bearer {secret}"}}"#
        );
        let redacted = redact_remote_body(&body);
        assert!(!redacted.contains(secret));
        assert!(redacted.contains("<redacted>"));
    }

    #[test]
    fn parses_progress_replay_cursor() {
        let events: AgentRunEvents = serde_json::from_value(json!({
            "items": [{"sequence": 7, "data": {"sequence": 4}}],
            "next_sequence": 7
        }))
        .unwrap();
        assert_eq!(events.next_sequence, 7);
    }

    #[test]
    fn long_run_messages_keep_their_start_and_end_within_the_limit() {
        let mut message = String::from("first line: gate `cargo xtask ci-gate` failed\n");
        let mut line = 0;
        while message.len() < 200_000 {
            message.push_str(&format!("ligne {line}: erreur — résultat inattendu ✗\n"));
            line += 1;
        }
        message.push_str("last line: error: could not compile `rustgrid` ✗");

        let bounded = bound_run_message(&message);
        assert!(
            bounded.len() <= RUN_UPDATE_MESSAGE_MAX_BYTES,
            "{}",
            bounded.len()
        );
        assert!(bounded.starts_with("first line: gate `cargo xtask ci-gate` failed\n"));
        assert!(bounded.ends_with("last line: error: could not compile `rustgrid` ✗"));
        assert!(bounded.contains(" bytes omitted; full output in the run's audit log …\n"));

        let body = run_update_body(AgentRunStatus::Failed, Some(&message), None);
        assert_eq!(body["error_message"], bounded.as_str());
        let body = run_update_body(AgentRunStatus::Succeeded, Some(&message), None);
        assert_eq!(body["output_summary"], bounded.as_str());
    }

    #[test]
    fn run_messages_under_the_limit_are_sent_unchanged() {
        let message = "é".repeat(RUN_UPDATE_MESSAGE_MAX_BYTES / 2);
        assert_eq!(bound_run_message(&message), message);
        let body = run_update_body(AgentRunStatus::Failed, Some(&message), None);
        assert_eq!(body["error_message"], message.as_str());
    }

    #[test]
    fn an_ended_runs_message_is_amended_without_changing_its_status() {
        let (client, requests) = run_server(vec![(
            "200 OK",
            r#"{"id":"run-1","ticket_id":"t-1","row_version":9}"#.into(),
        )]);
        let run = client
            .amend_run_error_message("run-1", 8, "continued as run run-2")
            .unwrap();
        assert_eq!(run.row_version, 9);
        let request = requests.recv().unwrap();
        assert!(request.starts_with("PATCH /agent-runs/run-1 "), "{request}");
        assert!(
            request.contains("if-match: \"agent-runs:run-1:8\""),
            "{request}"
        );
        let body: Value = serde_json::from_str(&request[request.find('{').unwrap()..]).unwrap();
        assert_eq!(body, json!({"error_message": "continued as run run-2"}));
    }

    #[test]
    fn a_rejected_failure_report_is_retried_with_a_short_message() {
        let rejected = r#"{"code":"bad_request","error":"validation failed: __all__: error_message_too_long"}"#;
        let accepted = r#"{"id":"run-1","ticket_id":"t-1","row_version":8}"#;
        let (client, requests) = run_server(vec![
            ("400 Bad Request", rejected.into()),
            ("200 OK", accepted.into()),
        ]);

        let run = client
            .update_run(
                "run-1",
                7,
                AgentRunStatus::Failed,
                Some("validation is still failing"),
                Some(json!({"failure_kind": "validation"})),
            )
            .unwrap();
        assert_eq!(run.row_version, 8);

        let first = requests.recv().unwrap();
        assert!(first.starts_with("PATCH /agent-runs/run-1 "), "{first}");
        assert!(first.contains("validation is still failing"), "{first}");
        let retry = requests.recv().unwrap();
        assert!(retry.starts_with("PATCH /agent-runs/run-1 "), "{retry}");
        assert!(
            retry.contains("if-match: \"agent-runs:run-1:7\""),
            "{retry}"
        );
        assert!(
            retry.contains("idempotency-key: run-status-run-1-failed-7-short"),
            "{retry}"
        );
        let body: Value = serde_json::from_str(&retry[retry.find('{').unwrap()..]).unwrap();
        assert_eq!(body["status"], "failed");
        assert_eq!(
            body["error_message"],
            "Run failed; the full error is in the worker log and the run's audit log."
        );
        assert_eq!(body["metadata"]["failure_kind"], "validation");
    }

    #[test]
    fn a_run_update_that_is_not_a_validation_error_is_not_retried_with_a_short_message() {
        let (client, requests) = run_server(vec![(
            "409 Conflict",
            r#"{"code":"conflict","error":"row version mismatch"}"#.into(),
        )]);
        let error = client
            .update_run("run-1", 7, AgentRunStatus::Failed, Some("failed"), None)
            .unwrap_err();
        assert!(is_conflict(&error), "{error:#}");
        requests.recv().unwrap();
        assert!(requests.try_recv().is_err());
    }

    #[test]
    fn ci_rerun_requests_name_the_commit_and_read_rustgrids_answer() {
        const SHA: &str = "0123456789abcdef0123456789abcdef01234567";
        let (client, requests) = run_server(vec![(
            "202 Accepted",
            r#"{"status":"requested","workflow_run_id":11}"#.into(),
        )]);
        assert_eq!(
            client.request_ci_rerun("run-1", 11, SHA),
            CiRerunAnswer::Requested
        );
        let request = requests.recv().unwrap();
        assert!(request.starts_with("POST /agent-runs/run-1/ci-reruns "));
        assert!(request.contains(&format!("idempotency-key: ci-rerun-run-1-11-{SHA}")));
        assert!(request.contains(&format!(r#"{{"head_sha":"{SHA}","workflow_run_id":11}}"#)));

        for (status, body, expected) in [
            (
                "409 Conflict",
                r#"{"code":"ci_rerun_already_requested"}"#,
                CiRerunAnswer::AlreadyRequested,
            ),
            (
                "409 Conflict",
                r#"{"error":{"code":"ci_rerun_stale_head"}}"#,
                CiRerunAnswer::StaleHead,
            ),
            (
                "409 Conflict",
                r#"{"code":"ci_rerun_failed"}"#,
                CiRerunAnswer::Refused {
                    code: "ci_rerun_failed".into(),
                },
            ),
        ] {
            let (client, _) = run_server(vec![(status, body.into())]);
            assert_eq!(
                client.request_ci_rerun("run-1", 11, SHA),
                expected,
                "{body}"
            );
        }
        for (status, code) in [("404 Not Found", 404), ("403 Forbidden", 403)] {
            let (client, _) = run_server(vec![(status, r#"{"code":"x"}"#.into())]);
            assert!(matches!(
                client.request_ci_rerun("run-1", 11, SHA),
                CiRerunAnswer::Unavailable { status: Some(answered), .. } if answered == code
            ));
        }
        // A refusal RustGrid marks retryable is no decision either.
        let (client, _) = run_server(vec![(
            "409 Conflict",
            r#"{"code":"ci_rerun_unavailable","retryable":true}"#.into(),
        )]);
        assert!(matches!(
            client.request_ci_rerun("run-1", 11, SHA),
            CiRerunAnswer::RetryLater { .. }
        ));
    }

    #[test]
    fn truncation_includes_the_suffix_in_the_limit() {
        assert_eq!(truncate("abcdef", 5), "ab…");
        assert!(truncate("éééé", 7).len() <= 7);
        assert_eq!(truncate("abc", 2), "");
    }

    #[test]
    fn github_token_retries_use_bounded_production_backoff() {
        let session = Uuid::nil();
        assert_eq!(
            retry_delay(0, session, GITHUB_TOKEN_RETRY_POLICY),
            Duration::from_secs(1)
        );
        assert_eq!(
            retry_delay(6, session, GITHUB_TOKEN_RETRY_POLICY),
            Duration::from_secs(30)
        );
        assert_eq!(GITHUB_TOKEN_RETRY_POLICY.max_attempts, 8);
    }

    #[test]
    fn idle_stream_timeouts_are_not_reported_as_queue_failures() {
        assert!(is_idle_stream_timeout(&std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "operation timed out",
        )));
        assert!(!is_idle_stream_timeout(&std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "invalid event stream",
        )));
    }

    fn guardrail_request() -> EscalationRequest {
        EscalationRequest {
            boundary_ids: Vec::new(),
            guardrail_ids: vec!["scope.dependencies".into()],
            reason: "The importer needs the csv crate.".into(),
            proposed_change: Some("Add csv 1.3.".into()),
        }
    }

    #[test]
    fn raises_a_guardrail_escalation_and_reads_guardrail_ids_back() {
        let (client, requests) = run_server(vec![(
            "201 Created",
            r#"{"id":"esc-1","agent_run_id":"run-1","architecture_version":2,"boundary_ids":[],"guardrail_ids":["scope.dependencies"],"reason":"csv","source":"agent","status":"open"}"#.into(),
        )]);
        let escalation = client
            .raise_architecture_escalation("run-1", &guardrail_request())
            .unwrap();
        assert_eq!(escalation.guardrail_ids, ["scope.dependencies"]);
        let request = requests.recv().unwrap();
        assert!(request.starts_with("POST /agent-runs/run-1/architecture-escalations "));
        assert!(
            request.contains(r#""guardrail_ids":["scope.dependencies"]"#),
            "{request}"
        );
        assert!(request.contains(r#""boundary_ids":[]"#), "{request}");
    }

    #[test]
    fn explains_each_guardrail_escalation_refusal() {
        let refusal = |status: &'static str, body: &str| {
            let (client, _) = run_server(vec![(status, body.into())]);
            let error = client
                .raise_architecture_escalation("run-1", &guardrail_request())
                .unwrap_err();
            guardrail_escalation_refusal(&error, &guardrail_request())
        };

        let unknown = refusal(
            "400 Bad Request",
            r#"{"code":"architecture_guardrail_unknown","error":"guardrail scope.made_up is not a known guardrail","details":{"guardrail_id":"scope.made_up"}}"#,
        )
        .unwrap();
        assert!(
            unknown.contains("scope.made_up is not a guardrail it knows"),
            "{unknown}"
        );

        let block = refusal(
            "400 Bad Request",
            r#"{"code":"architecture_guardrail_not_ask","details":{"guardrail_id":"scope.dependencies","level":"block"}}"#,
        )
        .unwrap();
        assert!(block.contains("is at level block"), "{block}");
        assert!(block.contains("no architect can approve it"), "{block}");

        let off = refusal(
            "400 Bad Request",
            r#"{"code":"architecture_guardrail_not_ask","details":{"guardrail_id":"scope.dependencies","level":"off"}}"#,
        )
        .unwrap();
        assert!(off.contains("is off"), "{off}");

        // Servers before RustGrid API 3.20.0 refuse the field, or a request
        // without boundaries.
        for (status, body) in [
            (
                "422 Unprocessable Entity",
                "Failed to deserialize the JSON body into the target type: unknown field `guardrail_ids`, expected one of `boundary_ids`, `reason`, `proposed_change`",
            ),
            (
                "400 Bad Request",
                r#"{"code":"bad_request","error":"at least one boundary is required"}"#,
            ),
        ] {
            let old = refusal(status, body).unwrap();
            assert!(
                old.contains("does not accept guardrail escalations yet"),
                "{old}"
            );
            assert!(old.contains("scope.dependencies"), "{old}");
        }

        // Other failures stay what they are.
        assert!(refusal("409 Conflict", r#"{"code":"lease_lost"}"#).is_none());
        assert!(
            refusal(
                "400 Bad Request",
                r#"{"code":"bad_request","error":"reason too long"}"#
            )
            .is_none()
        );
        let (client, _) = run_server(vec![(
            "400 Bad Request",
            r#"{"code":"bad_request","error":"unknown boundary billing"}"#.into(),
        )]);
        let boundary_only = EscalationRequest {
            boundary_ids: vec!["billing".into()],
            guardrail_ids: Vec::new(),
            reason: "x".into(),
            proposed_change: None,
        };
        let error = client
            .raise_architecture_escalation("run-1", &boundary_only)
            .unwrap_err();
        assert!(guardrail_escalation_refusal(&error, &boundary_only).is_none());
    }

    /// A signed storage URL served by `storage`, with a secret query.
    fn signed_url(storage: &RustGridClient) -> String {
        format!("{}/blob?X-Signature=s3cr3t-signature", storage.base_url)
    }

    /// A signed URL whose host refuses connections.
    fn unreachable_signed_url() -> String {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        drop(listener);
        format!("http://{address}/blob?X-Signature=s3cr3t-signature")
    }

    fn download_target(url: &str) -> (&'static str, String) {
        ("200 OK", json!({ "url": url }).to_string())
    }

    #[test]
    fn an_attachment_download_rides_out_a_dropped_connection_and_a_5xx() {
        let (storage, storage_requests) = run_server(vec![
            ("503 Service Unavailable", String::new()),
            ("200 OK", "png-bytes".to_owned()),
        ]);
        let (client, requests) = run_server(vec![
            download_target(&unreachable_signed_url()),
            download_target(&signed_url(&storage)),
            download_target(&signed_url(&storage)),
        ]);
        let bytes = client
            .download_attachment("a1", 1024)
            .expect("a transient storage failure does not fail the download");
        assert_eq!(bytes, b"png-bytes");
        // A fresh signed URL for every attempt.
        assert_eq!(requests.try_iter().count(), 3);
        assert_eq!(storage_requests.try_iter().count(), 2);
    }

    #[test]
    fn an_attachment_download_that_keeps_failing_is_retryable_and_names_the_cause() {
        let (client, requests) = run_server(vec![
            download_target(&unreachable_signed_url()),
            download_target(&unreachable_signed_url()),
            download_target(&unreachable_signed_url()),
        ]);
        let error = client.download_attachment("a1", 1024).unwrap_err();
        assert_eq!(requests.try_iter().count(), 3);
        let unavailable = error
            .downcast_ref::<AttachmentStorageUnavailable>()
            .expect("a typed attachment storage failure");
        assert_eq!(unavailable.cause, "connection refused");
        let failure = crate::error::ExecutionFailure::from_anyhow(error);
        assert!(failure.retryable());
        assert!(matches!(
            failure.kind(),
            crate::error::ExecutionFailureKind::Infrastructure(infrastructure)
                if infrastructure.component == "attachment_storage"
        ));
        let source = std::error::Error::source(&failure).unwrap().to_string();
        assert!(
            source.starts_with("attachment storage was unreachable for"),
            "{source}"
        );
        assert!(
            source.ends_with("after 3 attempts: connection refused"),
            "{source}"
        );
        for text in [source, failure.to_string(), format!("{failure:?}")] {
            assert!(!text.contains("s3cr3t"), "{text}");
            assert!(!text.contains("/blob"), "{text}");
        }
    }

    #[test]
    fn an_attachment_download_does_not_retry_a_4xx_or_pass_the_size_cap() {
        let (storage, _) = run_server(vec![
            ("403 Forbidden", String::new()),
            ("200 OK", "too-many-bytes".to_owned()),
        ]);
        let (client, requests) = run_server(vec![
            download_target(&signed_url(&storage)),
            download_target(&signed_url(&storage)),
        ]);
        let error = client.download_attachment("a1", 1024).unwrap_err();
        assert_eq!(requests.try_iter().count(), 1);
        assert!(
            error.to_string().ends_with("returned 403 Forbidden"),
            "{error}"
        );
        assert!(!error.to_string().contains("s3cr3t"));
        let error = client.download_attachment("a1", 4).unwrap_err();
        assert!(error.to_string().ends_with("exceeds 4 bytes"), "{error}");
    }

    #[test]
    fn an_attachment_download_retries_a_429_and_a_408_with_retry_after() {
        let (storage, storage_requests) = retrying_server(
            vec![
                too_many_requests(),
                ("408 Request Timeout", String::new()),
                ("200 OK", "png-bytes".to_owned()),
            ],
            0,
        );
        let (client, requests) = run_server(vec![download_target(&signed_url(&storage)); 3]);
        let bytes = client.download_attachment("a1", 1024).unwrap();
        assert_eq!(bytes, b"png-bytes");
        assert_eq!(requests.try_iter().count(), 3);
        assert_eq!(storage_requests.try_iter().count(), 3);
    }

    #[test]
    fn an_attachment_download_caps_retry_after_at_the_policy_delay() {
        let (storage, _) = retrying_server(
            vec![
                ("503 Service Unavailable", String::new()),
                ("200 OK", "png-bytes".to_owned()),
            ],
            3600,
        );
        let (mut client, _) = run_server(vec![download_target(&signed_url(&storage)); 2]);
        client.retry_override = Some(RetryPolicy::new(3, 1, 50));
        let started = Instant::now();
        let bytes = client.download_attachment("a1", 1024).unwrap();
        assert_eq!(bytes, b"png-bytes");
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn an_attachment_download_gives_up_at_once_when_the_run_stopped() {
        let (client, requests) = run_server(vec![
            download_target(&unreachable_signed_url()),
            download_target(&unreachable_signed_url()),
        ]);
        let budget = RateLimitBudget::new(RUN_RATE_LIMIT_BUDGET);
        budget.stop_when(|| true);
        let client = client.with_rate_limit_budget(budget);
        let started = Instant::now();
        let error = client.download_attachment("a1", 1024).unwrap_err();
        assert!(started.elapsed() < Duration::from_millis(400));
        assert_eq!(requests.try_iter().count(), 1);
        let unavailable = error
            .downcast_ref::<AttachmentStorageUnavailable>()
            .expect("a typed attachment storage failure");
        assert_eq!(unavailable.attempts, 1);
        assert!(unavailable.cause.starts_with("connection refused"));
        assert!(!error.to_string().contains("s3cr3t"));
    }

    #[test]
    fn an_attachment_download_waits_no_longer_than_the_budget_left() {
        let (storage, _) = retrying_server(
            vec![
                ("503 Service Unavailable", String::new()),
                ("200 OK", "png-bytes".to_owned()),
            ],
            3600,
        );
        let (mut client, _) = run_server(vec![download_target(&signed_url(&storage)); 2]);
        client.retry_override = Some(RetryPolicy::new(3, 1, 3_600_000));
        let budget = RateLimitBudget::new(Duration::from_millis(50));
        let client = client.with_rate_limit_budget(budget);
        let started = Instant::now();
        assert_eq!(
            client.download_attachment("a1", 1024).unwrap(),
            b"png-bytes"
        );
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    /// A storage server that writes each raw HTTP response and closes.
    fn raw_storage(responses: Vec<&'static str>) -> String {
        use std::io::{BufRead, BufReader, Write};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!(
            "http://{}/blob?X-Signature=s3cr3t-signature",
            listener.local_addr().unwrap()
        );
        std::thread::spawn(move || {
            for response in responses {
                let Ok((mut stream, _)) = listener.accept() else {
                    return;
                };
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                        break;
                    }
                }
                let _ = stream.write_all(response.as_bytes());
            }
        });
        url
    }

    #[test]
    fn an_attachment_download_retries_a_body_cut_off_partway() {
        let cut_off = "HTTP/1.1 200 OK\r\nContent-Length: 100\r\nConnection: close\r\n\r\npng";
        let url = raw_storage(vec![
            cut_off,
            "HTTP/1.1 200 OK\r\nContent-Length: 9\r\nConnection: close\r\n\r\npng-bytes",
        ]);
        let (client, requests) = run_server(vec![download_target(&url); 2]);
        let bytes = client.download_attachment("a1", 1024).unwrap();
        assert_eq!(bytes, b"png-bytes");
        assert_eq!(requests.try_iter().count(), 2);

        let url = raw_storage(vec![cut_off; 3]);
        let (client, _) = run_server(vec![download_target(&url); 3]);
        let error = client.download_attachment("a1", 1024).unwrap_err();
        let unavailable = error
            .downcast_ref::<AttachmentStorageUnavailable>()
            .expect("a typed attachment storage failure");
        assert!(
            unavailable.cause.starts_with("body read failed ("),
            "{}",
            unavailable.cause
        );
        assert!(!error.to_string().contains("s3cr3t"), "{error}");
        assert!(!error.to_string().contains("/blob?"), "{error}");
    }

    #[test]
    fn an_attachment_download_rejects_a_chunked_body_over_the_size_cap() {
        let url = raw_storage(vec![
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\ne\r\ntoo-many-bytes\r\n0\r\n\r\n",
        ]);
        let (client, requests) = run_server(vec![download_target(&url)]);
        let error = client.download_attachment("a1", 4).unwrap_err();
        assert!(error.to_string().ends_with("exceeds 4 bytes"), "{error}");
        assert_eq!(requests.try_iter().count(), 1);
    }
}
