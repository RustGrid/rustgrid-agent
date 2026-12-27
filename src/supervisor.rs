use std::{
    fmt,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use crate::{
    api::{RustGridClient, is_lease_lost, worker_credential_rejection},
    coordinator::ControlPlaneOutage,
    error::{ExecutionFailure, ExecutionFailureKind},
    lifecycle::{AgentRunStatus, WorkerStatus},
    shutdown,
};

/// Control-plane capabilities consumed by lease supervision.
pub trait LeaseControlPlane: Send + 'static {
    type Error: fmt::Display + Send + 'static;

    fn heartbeat(&self, worker_id: &str) -> Result<(), Self::Error>;
    fn extend_lease(
        &self,
        run_id: &str,
        worker_id: &str,
        lease_seconds: u64,
    ) -> Result<i64, LeaseRenewalError<Self::Error>>;

    /// Ends a stopped run whose worker did not report how it ended within
    /// the supervisor's grace. Work without a run of its own reports nothing.
    fn report_stopped(
        &self,
        _run_id: &str,
        _row_version: i64,
        _stop: SupervisorStop,
    ) -> Result<(), Self::Error> {
        Ok(())
    }
}

/// Why the supervisor stopped a run whose lease it still holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SupervisorStop {
    /// The run reached its deadline, this long after it started.
    TimedOut { after: Duration },
    /// The worker is shutting down.
    Shutdown,
}

impl SupervisorStop {
    fn failure(self) -> ExecutionFailure {
        let stuck = "the worker did not finish stopping the run, so its supervisor ended it";
        match self {
            Self::TimedOut { after } => ExecutionFailure::new(
                ExecutionFailureKind::TimedOut {
                    seconds: Some(after.as_secs()),
                },
                format!(
                    "agent run timed out after {} seconds; {stuck}",
                    after.as_secs()
                ),
            ),
            Self::Shutdown => ExecutionFailure::new(
                ExecutionFailureKind::Shutdown,
                format!("worker shutdown interrupted the agent run; {stuck}"),
            ),
        }
    }

    const fn status(self) -> AgentRunStatus {
        match self {
            Self::TimedOut { .. } => AgentRunStatus::Failed,
            Self::Shutdown => AgentRunStatus::Cancelled,
        }
    }
}

/// How long a stopped run keeps its lease while the worker checkpoints and
/// reports it, before the supervisor reports it instead. Zero stops renewing
/// at once and reports nothing.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StopGrace {
    pub deadline: Duration,
    pub shutdown: Duration,
}

impl StopGrace {
    /// For a run: a checkpoint and its reports take well under five minutes,
    /// and a service manager kills a stopping worker after 90 seconds.
    pub const RUN: Self = Self {
        deadline: Duration::from_secs(5 * 60),
        shutdown: Duration::from_secs(60),
    };

    const fn after(self, stop: SupervisorStop) -> Duration {
        match stop {
            SupervisorStop::TimedOut { .. } => self.deadline,
            SupervisorStop::Shutdown => self.shutdown,
        }
    }
}

/// Attempts at the supervisor's own terminal report, one per heartbeat.
const STOP_REPORT_ATTEMPTS: u32 = 5;

#[derive(Debug)]
pub enum LeaseRenewalError<E> {
    Lost(E),
    Unavailable(E),
}

impl<E: fmt::Display> fmt::Display for LeaseRenewalError<E> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Lost(error) | Self::Unavailable(error) => error.fmt(formatter),
        }
    }
}

struct RustGridLeaseControlPlane(RustGridClient);

impl LeaseControlPlane for RustGridLeaseControlPlane {
    type Error = anyhow::Error;

    fn heartbeat(&self, worker_id: &str) -> Result<(), Self::Error> {
        self.0
            .heartbeat_with_status(worker_id, WorkerStatus::Busy)
            .map(|_| ())
    }

    fn extend_lease(
        &self,
        run_id: &str,
        worker_id: &str,
        lease_seconds: u64,
    ) -> Result<i64, LeaseRenewalError<Self::Error>> {
        self.0
            .extend_lease(run_id, worker_id, lease_seconds)
            .map(|run| run.row_version)
            .map_err(|error| {
                // RustGrid refusing the worker's credential ends the claim as
                // surely as a lost lease: the run cannot report or publish.
                if is_lease_lost(&error)
                    || worker_credential_rejection(&error).is_some()
                    || crate::api::http_status(&error) == Some(403)
                {
                    LeaseRenewalError::Lost(error)
                } else {
                    LeaseRenewalError::Unavailable(error)
                }
            })
    }

    fn report_stopped(
        &self,
        run_id: &str,
        row_version: i64,
        stop: SupervisorStop,
    ) -> Result<(), Self::Error> {
        let failure = stop.failure();
        self.0
            .update_run(
                run_id,
                row_version,
                stop.status(),
                Some(&failure.to_string()),
                Some(failure.metadata()),
            )
            .map(|_| ())
    }
}

/// Host lifecycle and monotonic-time capability used by the supervisor loop.
pub trait ExecutionEnvironment: Send + 'static {
    fn now(&self) -> Duration;
    fn shutdown_requested(&self) -> bool;
    fn sleep(&self, duration: Duration);
}

struct SystemExecutionEnvironment {
    origin: Instant,
}

impl SystemExecutionEnvironment {
    fn new() -> Self {
        Self {
            origin: Instant::now(),
        }
    }
}

impl ExecutionEnvironment for SystemExecutionEnvironment {
    fn now(&self) -> Duration {
        self.origin.elapsed()
    }

    fn shutdown_requested(&self) -> bool {
        shutdown::requested()
    }

    fn sleep(&self, duration: Duration) {
        thread::sleep(duration);
    }
}

/// A run's moving deadline, measured from when its supervision started. The
/// run's time budget moves it; it never passes the ceiling.
#[derive(Clone, Debug)]
pub struct RunDeadline {
    millis: Arc<AtomicU64>,
    ceiling: Duration,
}

impl RunDeadline {
    pub fn new(initial: Duration, ceiling: Duration) -> Self {
        let deadline = Self {
            millis: Arc::default(),
            ceiling,
        };
        deadline.set(initial);
        deadline
    }

    /// A deadline nothing moves, for work without an elastic budget.
    pub fn fixed(timeout: Duration) -> Self {
        Self::new(timeout, timeout)
    }

    /// The current deadline, capped at the ceiling.
    pub fn current(&self) -> Duration {
        Duration::from_millis(self.millis.load(Ordering::SeqCst)).min(self.ceiling)
    }

    pub fn ceiling(&self) -> Duration {
        self.ceiling
    }

    /// Moves the deadline, never past the ceiling.
    pub fn set(&self, deadline: Duration) {
        let millis = deadline.min(self.ceiling).as_millis();
        self.millis
            .store(u64::try_from(millis).unwrap_or(u64::MAX), Ordering::SeqCst);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LeaseDecision {
    Continue { healthy: bool, row_version: i64 },
    StopLeaseLost,
    StopTimedOut,
    StopShutdown,
}

/// Decides whether a run keeps going. A renewal RustGrid could not answer is
/// tolerated only while the last confirmed lease is safely inside its expiry
/// window (see docs/worker-api-contract.md, "Lease failure semantics"): a
/// short blip does not stop the run, but past that window RustGrid may have
/// expired the claim and handed the run to another worker, so it stops.
struct LeaseMonitor {
    started_at: Duration,
    last_lease_success: Duration,
    uncertainty_limit: Duration,
    deadline: RunDeadline,
}

impl LeaseMonitor {
    fn new(now: Duration, config: &RunSupervisorConfig) -> Self {
        Self {
            started_at: now,
            last_lease_success: now,
            uncertainty_limit: Duration::from_secs(
                config
                    .lease_seconds
                    .saturating_sub(config.heartbeat_interval.as_secs().saturating_mul(2))
                    .max(config.heartbeat_interval.as_secs()),
            ),
            deadline: config.deadline.clone(),
        }
    }

    fn before_renewal(&self, now: Duration, shutdown_requested: bool) -> Option<LeaseDecision> {
        if shutdown_requested {
            Some(LeaseDecision::StopShutdown)
        } else if now.saturating_sub(self.started_at) >= self.deadline.current() {
            Some(LeaseDecision::StopTimedOut)
        } else {
            None
        }
    }

    fn observe<E>(
        &mut self,
        now: Duration,
        heartbeat_ok: bool,
        lease: &Result<i64, LeaseRenewalError<E>>,
    ) -> LeaseDecision {
        match lease {
            Ok(row_version) => {
                self.last_lease_success = now;
                LeaseDecision::Continue {
                    healthy: heartbeat_ok,
                    row_version: *row_version,
                }
            }
            Err(LeaseRenewalError::Lost(_)) => LeaseDecision::StopLeaseLost,
            Err(LeaseRenewalError::Unavailable(_))
                if now.saturating_sub(self.last_lease_success) >= self.uncertainty_limit =>
            {
                LeaseDecision::StopLeaseLost
            }
            Err(LeaseRenewalError::Unavailable(_)) => LeaseDecision::Continue {
                healthy: false,
                row_version: 0,
            },
        }
    }
}

pub struct RunSupervisor {
    stop: Arc<AtomicBool>,
    healthy: Arc<AtomicBool>,
    lease_lost: Arc<AtomicBool>,
    timed_out: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

pub struct RunSupervisorConfig {
    pub heartbeat_interval: Duration,
    pub lease_seconds: u64,
    /// Where the run stops: the time budget's moving deadline, capped at its
    /// ceiling. Lease loss and shutdown stop it whatever the deadline.
    pub deadline: RunDeadline,
    /// How long a run stopped at its deadline or by a shutdown keeps its
    /// lease for its own terminal report.
    pub stop_grace: StopGrace,
}

impl RunSupervisor {
    pub fn start(
        api: RustGridClient,
        worker_id: String,
        run_id: String,
        row_version: Arc<AtomicI64>,
        execution_running: Arc<AtomicBool>,
        config: RunSupervisorConfig,
    ) -> Self {
        // One attempt per heartbeat: the loop below is the retry, so an outage
        // costs one quiet attempt per interval instead of a burst of them.
        Self::start_with(
            RustGridLeaseControlPlane(api.with_single_attempts()),
            SystemExecutionEnvironment::new(),
            worker_id,
            run_id,
            row_version,
            execution_running,
            config,
        )
    }

    pub(crate) fn start_control<C: LeaseControlPlane>(
        api: C,
        worker_id: String,
        job_id: String,
        execution_running: Arc<AtomicBool>,
        config: RunSupervisorConfig,
    ) -> Self {
        Self::start_with(
            api,
            SystemExecutionEnvironment::new(),
            worker_id,
            job_id,
            Arc::new(AtomicI64::new(0)),
            execution_running,
            config,
        )
    }

    fn start_with<C: LeaseControlPlane, E: ExecutionEnvironment>(
        api: C,
        environment: E,
        worker_id: String,
        run_id: String,
        row_version: Arc<AtomicI64>,
        execution_running: Arc<AtomicBool>,
        config: RunSupervisorConfig,
    ) -> Self {
        let heartbeat_interval = config.heartbeat_interval;
        let lease_seconds = config.lease_seconds;
        let stop_grace = config.stop_grace;
        let stop = Arc::new(AtomicBool::new(false));
        let healthy = Arc::new(AtomicBool::new(true));
        let lease_lost = Arc::new(AtomicBool::new(false));
        let timed_out = Arc::new(AtomicBool::new(false));
        let thread_stop = Arc::clone(&stop);
        let thread_healthy = Arc::clone(&healthy);
        let thread_lease_lost = Arc::clone(&lease_lost);
        let thread_timed_out = Arc::clone(&timed_out);
        let handle = thread::spawn(move || {
            let mut monitor = LeaseMonitor::new(environment.now(), &config);
            let mut outage = ControlPlaneOutage::new();
            // Why the run was stopped, and when its own report is overdue.
            let mut stopped = None::<(SupervisorStop, Duration)>;
            let mut report_attempts = 0;
            while !thread_stop.load(Ordering::SeqCst) {
                let now = environment.now();
                let decision = monitor.before_renewal(now, environment.shutdown_requested());
                let stop = match (decision, stopped) {
                    (Some(LeaseDecision::StopShutdown), None) => Some(SupervisorStop::Shutdown),
                    // The service manager's kill is near: the shorter grace.
                    (Some(LeaseDecision::StopShutdown), Some((earlier, report_at))) => {
                        stopped = Some((earlier, report_at.min(now + stop_grace.shutdown)));
                        None
                    }
                    (Some(_), None) => Some(SupervisorStop::TimedOut {
                        after: now.saturating_sub(monitor.started_at),
                    }),
                    _ => None,
                };
                if let Some(stop) = stop {
                    if matches!(stop, SupervisorStop::TimedOut { .. }) {
                        thread_timed_out.store(true, Ordering::SeqCst);
                    }
                    execution_running.store(false, Ordering::SeqCst);
                    let grace = stop_grace.after(stop);
                    if grace.is_zero() {
                        break;
                    }
                    eprintln!(
                        "[warning] run {run_id} is stopping ({stop:?}); its lease is renewed for up to {}s while the worker reports how it ended",
                        grace.as_secs()
                    );
                    stopped = Some((stop, now + grace));
                }
                if let Some((stop, report_at)) = stopped
                    && now >= report_at
                {
                    report_attempts += 1;
                    match api.report_stopped(&run_id, row_version.load(Ordering::SeqCst), stop) {
                        Ok(()) => {
                            eprintln!(
                                "[warning] the worker did not report how run {run_id} ended ({stop:?}); its supervisor did"
                            );
                            break;
                        }
                        Err(error) => {
                            eprintln!(
                                "[warning] could not report that run {run_id} ended ({stop:?}): {error:#}"
                            );
                            if report_attempts >= STOP_REPORT_ATTEMPTS {
                                break;
                            }
                        }
                    }
                }
                let heartbeat = api.heartbeat(&worker_id);
                let lease = api.extend_lease(&run_id, &worker_id, lease_seconds);
                let heartbeat_ok = heartbeat.is_ok();
                let failure = match (&heartbeat, &lease) {
                    (_, Err(LeaseRenewalError::Lost(_))) | (Ok(()), Ok(_)) => None,
                    (_, Err(LeaseRenewalError::Unavailable(error))) => {
                        Some(("run lease renewal", format!("{error:#}")))
                    }
                    (Err(error), Ok(_)) => Some(("worker heartbeat", format!("{error:#}"))),
                };
                match failure {
                    Some((operation, error)) => {
                        let retry = outage.record_failure(environment.now(), operation, &error);
                        if let Some(line) = retry.log {
                            eprintln!(
                                "[warning] {line}; run {run_id} keeps working while its last lease is still valid"
                            );
                        }
                    }
                    None => {
                        if let Some(line) = outage.record_success(environment.now()) {
                            eprintln!("[ notice] {line}; run {run_id} renewed its lease");
                        }
                    }
                }
                if let Err(LeaseRenewalError::Lost(error)) = &lease {
                    eprintln!("[warning] run {run_id} lease was lost: {error:#}");
                }
                match monitor.observe(environment.now(), heartbeat_ok, &lease) {
                    LeaseDecision::Continue {
                        healthy,
                        row_version: renewed_row_version,
                    } => {
                        thread_healthy.store(healthy, Ordering::SeqCst);
                        if lease.is_ok() {
                            row_version.store(renewed_row_version, Ordering::SeqCst);
                        }
                    }
                    LeaseDecision::StopLeaseLost => {
                        thread_healthy.store(false, Ordering::SeqCst);
                        thread_lease_lost.store(true, Ordering::SeqCst);
                        execution_running.store(false, Ordering::SeqCst);
                        break;
                    }
                    LeaseDecision::StopTimedOut | LeaseDecision::StopShutdown => unreachable!(),
                }
                let slices = heartbeat_interval.as_millis().div_ceil(250) as usize;
                for _ in 0..slices {
                    if thread_stop.load(Ordering::SeqCst) {
                        break;
                    }
                    environment.sleep(Duration::from_millis(250));
                }
            }
        });
        Self {
            stop,
            healthy,
            lease_lost,
            timed_out,
            handle: Some(handle),
        }
    }

    pub fn is_healthy(&self) -> bool {
        self.healthy.load(Ordering::SeqCst)
    }

    pub fn lease_lost(&self) -> bool {
        self.lease_lost.load(Ordering::SeqCst)
    }

    pub fn timed_out(&self) -> bool {
        self.timed_out.load(Ordering::SeqCst)
    }
}

impl Drop for RunSupervisor {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        io::{Read, Write},
        net::TcpListener,
        path::PathBuf,
        sync::Mutex,
    };

    use super::*;
    use crate::config::{AppContext, Config};

    #[test]
    fn lease_loss_is_a_deterministic_supervision_decision() {
        let config = RunSupervisorConfig {
            heartbeat_interval: Duration::from_secs(5),
            lease_seconds: 30,
            deadline: RunDeadline::fixed(Duration::from_secs(60)),
            stop_grace: StopGrace::RUN,
        };
        let mut monitor = LeaseMonitor::new(Duration::ZERO, &config);
        let lease: Result<i64, LeaseRenewalError<&str>> =
            Err(LeaseRenewalError::Lost("ownership changed"));

        assert_eq!(
            monitor.observe(Duration::from_secs(5), true, &lease),
            LeaseDecision::StopLeaseLost
        );
    }

    #[test]
    fn transient_lease_errors_stop_only_after_the_uncertainty_window() {
        let config = RunSupervisorConfig {
            heartbeat_interval: Duration::from_secs(5),
            lease_seconds: 30,
            deadline: RunDeadline::fixed(Duration::from_secs(60)),
            stop_grace: StopGrace::RUN,
        };
        let mut monitor = LeaseMonitor::new(Duration::ZERO, &config);
        let lease: Result<i64, LeaseRenewalError<&str>> =
            Err(LeaseRenewalError::Unavailable("temporary outage"));

        assert_eq!(
            monitor.observe(Duration::from_secs(19), false, &lease),
            LeaseDecision::Continue {
                healthy: false,
                row_version: 0,
            }
        );
        assert_eq!(
            monitor.observe(Duration::from_secs(20), false, &lease),
            LeaseDecision::StopLeaseLost
        );
    }

    #[test]
    fn a_renewed_lease_restarts_the_uncertainty_window() {
        let config = RunSupervisorConfig {
            heartbeat_interval: Duration::from_secs(5),
            lease_seconds: 30,
            deadline: RunDeadline::fixed(Duration::from_secs(3600)),
            stop_grace: StopGrace::RUN,
        };
        let mut monitor = LeaseMonitor::new(Duration::ZERO, &config);
        let unavailable: Result<i64, LeaseRenewalError<&str>> =
            Err(LeaseRenewalError::Unavailable("temporary outage"));
        assert_eq!(
            monitor.observe(Duration::from_secs(15), false, &unavailable),
            LeaseDecision::Continue {
                healthy: false,
                row_version: 0,
            }
        );
        assert_eq!(
            monitor.observe::<&str>(Duration::from_secs(16), true, &Ok(4)),
            LeaseDecision::Continue {
                healthy: true,
                row_version: 4,
            }
        );
        // 19s after the renewal: still inside the window.
        assert_eq!(
            monitor.observe(Duration::from_secs(35), false, &unavailable),
            LeaseDecision::Continue {
                healthy: false,
                row_version: 0,
            }
        );
        assert_eq!(
            monitor.observe(Duration::from_secs(36), false, &unavailable),
            LeaseDecision::StopLeaseLost
        );
    }

    #[test]
    fn the_run_stops_at_its_moving_deadline_capped_at_the_ceiling() {
        let deadline = RunDeadline::new(Duration::from_secs(60), Duration::from_secs(180));
        let config = RunSupervisorConfig {
            heartbeat_interval: Duration::from_secs(5),
            lease_seconds: 30,
            deadline: deadline.clone(),
            stop_grace: StopGrace::RUN,
        };
        let monitor = LeaseMonitor::new(Duration::ZERO, &config);
        assert_eq!(
            monitor.before_renewal(Duration::from_secs(60), false),
            Some(LeaseDecision::StopTimedOut)
        );
        // The time budget extended the run past its soft deadline.
        deadline.set(Duration::from_secs(120));
        assert_eq!(monitor.before_renewal(Duration::from_secs(90), false), None);
        assert_eq!(
            monitor.before_renewal(Duration::from_secs(120), false),
            Some(LeaseDecision::StopTimedOut)
        );
        // Never past the ceiling.
        deadline.set(Duration::from_secs(600));
        assert_eq!(deadline.current(), Duration::from_secs(180));
        assert_eq!(
            monitor.before_renewal(Duration::from_secs(180), false),
            Some(LeaseDecision::StopTimedOut)
        );
        // A drain stops it whatever the deadline.
        assert_eq!(
            monitor.before_renewal(Duration::from_secs(1), true),
            Some(LeaseDecision::StopShutdown)
        );
    }

    #[test]
    fn lease_loss_stops_an_extended_run_immediately() {
        let deadline = RunDeadline::new(Duration::from_secs(60), Duration::from_secs(3600));
        deadline.set(Duration::from_secs(3600));
        let config = RunSupervisorConfig {
            heartbeat_interval: Duration::from_secs(5),
            lease_seconds: 30,
            deadline,
            stop_grace: StopGrace::RUN,
        };
        let mut monitor = LeaseMonitor::new(Duration::ZERO, &config);
        assert_eq!(
            monitor.before_renewal(Duration::from_secs(100), false),
            None
        );
        let lost: Result<i64, LeaseRenewalError<&str>> =
            Err(LeaseRenewalError::Lost("ownership changed"));
        assert_eq!(
            monitor.observe(Duration::from_secs(100), true, &lost),
            LeaseDecision::StopLeaseLost
        );
    }

    /// Simulated time shared by the fake environment and control plane. Time
    /// stops at `end`, so a test asserting after `wait_for` sees the same
    /// simulated moment however slowly the runner gets to its assertions.
    #[derive(Clone)]
    struct SimulatedClock {
        millis: Arc<AtomicI64>,
        end: Duration,
    }

    impl SimulatedClock {
        fn until(end: Duration) -> Self {
            Self {
                millis: Arc::default(),
                end,
            }
        }

        fn now(&self) -> Duration {
            Duration::from_millis(self.millis.load(Ordering::SeqCst) as u64)
        }
    }

    impl ExecutionEnvironment for SimulatedClock {
        fn now(&self) -> Duration {
            SimulatedClock::now(self)
        }

        fn shutdown_requested(&self) -> bool {
            false
        }

        fn sleep(&self, duration: Duration) {
            if self.now() < self.end {
                self.millis
                    .fetch_add(duration.as_millis() as i64, Ordering::SeqCst);
                thread::yield_now();
            } else {
                thread::sleep(Duration::from_millis(1));
            }
        }
    }

    /// RustGrid answering 500 until `recovers_at`, then renewing the lease,
    /// then (from `expires_at`) reporting the claim expired.
    struct OutageControlPlane {
        clock: SimulatedClock,
        recovers_at: Duration,
        expires_at: Option<Duration>,
        execution_running: Arc<AtomicBool>,
        /// Lease calls that saw the run already stopped while RustGrid was down.
        stopped_during_outage: Arc<AtomicI64>,
        failed_renewals: Arc<AtomicI64>,
    }

    impl LeaseControlPlane for OutageControlPlane {
        type Error = String;

        fn heartbeat(&self, _worker_id: &str) -> Result<(), String> {
            if self.clock.now() < self.recovers_at {
                Err("500 Internal Server Error".into())
            } else {
                Ok(())
            }
        }

        fn extend_lease(
            &self,
            _run_id: &str,
            _worker_id: &str,
            _lease_seconds: u64,
        ) -> Result<i64, LeaseRenewalError<String>> {
            let now = self.clock.now();
            if now < self.recovers_at {
                if !self.execution_running.load(Ordering::SeqCst) {
                    self.stopped_during_outage.fetch_add(1, Ordering::SeqCst);
                }
                self.failed_renewals.fetch_add(1, Ordering::SeqCst);
                Err(LeaseRenewalError::Unavailable(
                    "500 Internal Server Error".into(),
                ))
            } else if self.expires_at.is_some_and(|expires_at| now >= expires_at) {
                Err(LeaseRenewalError::Lost("409 lease_lost".into()))
            } else {
                Ok(7)
            }
        }
    }

    struct Simulation {
        clock: SimulatedClock,
        execution: Arc<AtomicBool>,
        row_version: Arc<AtomicI64>,
        stopped_during_outage: Arc<AtomicI64>,
        failed_renewals: Arc<AtomicI64>,
        supervisor: RunSupervisor,
    }

    /// 500s against a 30-second lease until `recovers_at`, then RustGrid
    /// answering until simulated time stops 100s later, well inside the run
    /// timeout.
    fn outage(recovers_at: Duration, expires_at: Option<Duration>) -> Simulation {
        outage_with_deadline(
            recovers_at,
            expires_at,
            RunDeadline::fixed(Duration::from_secs(3600)),
        )
    }

    fn outage_with_deadline(
        recovers_at: Duration,
        expires_at: Option<Duration>,
        deadline: RunDeadline,
    ) -> Simulation {
        let clock = SimulatedClock::until(recovers_at + Duration::from_secs(100));
        let execution = Arc::new(AtomicBool::new(true));
        let row_version = Arc::new(AtomicI64::new(1));
        let stopped_during_outage = Arc::new(AtomicI64::new(0));
        let failed_renewals = Arc::new(AtomicI64::new(0));
        let supervisor = RunSupervisor::start_with(
            OutageControlPlane {
                clock: clock.clone(),
                recovers_at,
                expires_at,
                execution_running: Arc::clone(&execution),
                stopped_during_outage: Arc::clone(&stopped_during_outage),
                failed_renewals: Arc::clone(&failed_renewals),
            },
            clock.clone(),
            "worker-1".into(),
            "run-1".into(),
            Arc::clone(&row_version),
            Arc::clone(&execution),
            RunSupervisorConfig {
                heartbeat_interval: Duration::from_secs(5),
                lease_seconds: 30,
                deadline,
                stop_grace: StopGrace::RUN,
            },
        );
        Simulation {
            clock,
            execution,
            row_version,
            stopped_during_outage,
            failed_renewals,
            supervisor,
        }
    }

    fn wait_for(condition: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(20);
        while !condition() {
            assert!(Instant::now() < deadline, "the simulation did not advance");
            thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn a_run_keeps_working_through_a_short_outage_and_renews_when_rustgrid_recovers() {
        // 15s of 500s: inside the 20s window a 30s lease with 5s heartbeats allows.
        let simulation = outage(Duration::from_secs(15), None);
        wait_for(|| simulation.clock.now() >= Duration::from_secs(115));

        assert!(simulation.execution.load(Ordering::SeqCst));
        assert!(!simulation.supervisor.lease_lost());
        assert!(simulation.supervisor.is_healthy());
        assert_eq!(simulation.row_version.load(Ordering::SeqCst), 7);
        // The run was never stopped while RustGrid was down.
        assert_eq!(simulation.stopped_during_outage.load(Ordering::SeqCst), 0);
        assert!(simulation.failed_renewals.load(Ordering::SeqCst) >= 3);
    }

    #[test]
    fn a_long_outage_stops_the_run_once_its_last_lease_may_have_expired() {
        // Ten minutes of 500s: RustGrid may expire the claim and reassign the
        // run, so it stops after the window instead of working on.
        let simulation = outage(Duration::from_secs(600), None);
        wait_for(|| !simulation.execution.load(Ordering::SeqCst));

        assert!(simulation.supervisor.lease_lost());
        assert!(!simulation.supervisor.timed_out());
        let stopped_at = simulation.clock.now();
        assert!(
            stopped_at >= Duration::from_secs(20) && stopped_at < Duration::from_secs(60),
            "{stopped_at:?}"
        );
        assert_eq!(simulation.row_version.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_claim_rustgrid_expired_during_the_outage_stops_the_run_as_lease_lost() {
        let simulation = outage(Duration::from_secs(15), Some(Duration::from_secs(15)));
        wait_for(|| !simulation.execution.load(Ordering::SeqCst));

        assert!(simulation.supervisor.lease_lost());
        assert!(!simulation.supervisor.timed_out());
        assert!(simulation.clock.now() >= Duration::from_secs(15));
        assert_eq!(simulation.stopped_during_outage.load(Ordering::SeqCst), 0);
        assert_eq!(simulation.row_version.load(Ordering::SeqCst), 1);
    }

    /// A run the time budget extended to a two-hour ceiling.
    fn extended_deadline() -> RunDeadline {
        let deadline = RunDeadline::new(Duration::from_secs(60), Duration::from_secs(7200));
        deadline.set(Duration::from_secs(7200));
        deadline
    }

    #[test]
    fn an_extended_deadline_does_not_extend_the_lease_uncertainty_window() {
        let simulation = outage_with_deadline(Duration::from_secs(600), None, extended_deadline());
        wait_for(|| !simulation.execution.load(Ordering::SeqCst));

        assert!(simulation.supervisor.lease_lost());
        assert!(!simulation.supervisor.timed_out());
        let stopped_at = simulation.clock.now();
        assert!(
            stopped_at >= Duration::from_secs(20) && stopped_at < Duration::from_secs(60),
            "{stopped_at:?}"
        );
    }

    #[test]
    fn a_lost_claim_stops_an_extended_run_immediately() {
        let simulation = outage_with_deadline(
            Duration::ZERO,
            Some(Duration::from_secs(90)),
            extended_deadline(),
        );
        wait_for(|| !simulation.execution.load(Ordering::SeqCst));

        assert!(simulation.supervisor.lease_lost());
        assert!(!simulation.supervisor.timed_out());
        let stopped_at = simulation.clock.now();
        assert!(
            stopped_at >= Duration::from_secs(90) && stopped_at < Duration::from_secs(100),
            "{stopped_at:?}"
        );
    }

    #[test]
    fn lease_loss_cancels_only_its_execution_token() {
        let listener = match TcpListener::bind("127.0.0.1:0") {
            Ok(listener) => listener,
            Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => return,
            Err(error) => panic!("could not bind supervisor test server: {error}"),
        };
        let address = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            for response in [
                (200, r#"{"id":"worker-1","status":"busy"}"#),
                (409, r#"{"error":"lease lost"}"#),
            ] {
                let (mut stream, _) = listener.accept().unwrap();
                let mut request = [0u8; 4096];
                let _ = stream.read(&mut request).unwrap();
                let reason = if response.0 == 200 { "OK" } else { "Conflict" };
                write!(
                    stream,
                    "HTTP/1.1 {} {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    response.0,
                    reason,
                    response.1.len(),
                    response.1
                )
                .unwrap();
            }
        });
        let context = AppContext {
            config: Config {
                instance_url: Some(format!("http://{address}/api/v1")),
                installation_id: Some("00000000-0000-4000-8000-000000000099".into()),
                worker_id: Some("00000000-0000-4000-8000-000000000001".into()),
                tenant_id: Some("00000000-0000-4000-8000-000000000002".into()),
                worker_name: Some("test-worker".into()),
                credential_store: Some("private_file_fallback".into()),
                credential_expires_at_unix: None,
                project_id: Some("project-1".into()),
                project_key: None,
                repo: None,
                default_base_branch: "main".into(),
                quality_gate_command: None,
                codex_command: None,
                heartbeat_interval_seconds: 5,
                max_concurrency: 2,
                executor: crate::config::ExecutorConfig::DockerSandbox {
                    command: "sbx".into(),
                    template: "test".into(),
                    codex_version: "0.144.4".into(),
                    claude_template: None,
                    claude_version: None,
                    gemini_template: None,
                    gemini_version: None,
                    cpus: 1,
                    memory: "1g".into(),
                    capacity_cpus: 2,
                    capacity_memory: "2g".into(),
                },
                lease_seconds: 30,
                workspace_root: None,
                command_timeout_seconds: 1800,
                run_timeout_seconds: 7200,
                failed_workspace_retention_hours: 72,
                max_command_output_bytes: 8 * 1024 * 1024,
                max_workspace_bytes: 5 * 1024 * 1024 * 1024,
                max_child_memory_bytes: 8 * 1024 * 1024 * 1024,
                max_child_file_bytes: 1024 * 1024 * 1024,
                max_child_open_files: 1024,
                provision_gate_tools: true,
                run_ceiling_seconds: None,
                playwright_install_timeout_seconds: None,
                sandbox_guest_platform: None,
                playwright_templates: Vec::new(),
                run_extension_step_seconds: None,
                run_sample_interval_seconds: None,
                max_continuations: None,
                hosted_run_id: None,
            },
            config_path: PathBuf::from("test.json"),
            instance_url: format!("http://{address}"),
            api_url: format!("http://{address}"),
            api_key: Some("test-key".into()),
            worker_id: Some("00000000-0000-4000-8000-000000000001".into()),
            tenant_id: Some("00000000-0000-4000-8000-000000000002".into()),
            worker_name: Some("test-worker".into()),
            installation_id: "00000000-0000-4000-8000-000000000099".into(),
            credential_source: crate::credentials::CredentialSource::FallbackFile,
            credential_expires_at_unix: None,
            credential_store: crate::credentials::CredentialStore::new(
                &format!("http://{address}"),
                "00000000-0000-4000-8000-000000000099",
            )
            .unwrap(),
            credentials_path: PathBuf::from("test.json.credentials"),
            workspace_root: PathBuf::from("/tmp/rustgrid-agent-supervisor-test"),
        };
        let execution = Arc::new(AtomicBool::new(true));
        let unrelated = Arc::new(AtomicBool::new(true));
        let supervisor = RunSupervisor::start(
            RustGridClient::new(&context).unwrap(),
            "worker-1".into(),
            "run-1".into(),
            Arc::new(AtomicI64::new(1)),
            Arc::clone(&execution),
            RunSupervisorConfig {
                heartbeat_interval: Duration::from_millis(10),
                lease_seconds: 30,
                deadline: RunDeadline::fixed(Duration::from_secs(10)),
                stop_grace: StopGrace::RUN,
            },
        );
        for _ in 0..100 {
            if !execution.load(Ordering::SeqCst) {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert!(supervisor.lease_lost());
        assert!(!execution.load(Ordering::SeqCst));
        assert!(unrelated.load(Ordering::SeqCst));
        drop(supervisor);
        server.join().unwrap();
    }

    /// RustGrid renewing every lease and recording terminal reports, of which
    /// it refuses the first `refusals`.
    struct ReportingControlPlane {
        clock: SimulatedClock,
        last_renewal: Arc<AtomicI64>,
        refusals: AtomicI64,
        reports: Arc<Mutex<Vec<(i64, SupervisorStop, Duration)>>>,
    }

    impl LeaseControlPlane for ReportingControlPlane {
        type Error = String;

        fn heartbeat(&self, _worker_id: &str) -> Result<(), String> {
            Ok(())
        }

        fn extend_lease(
            &self,
            _run_id: &str,
            _worker_id: &str,
            _lease_seconds: u64,
        ) -> Result<i64, LeaseRenewalError<String>> {
            self.last_renewal
                .store(self.clock.now().as_secs() as i64, Ordering::SeqCst);
            Ok(7)
        }

        fn report_stopped(
            &self,
            _run_id: &str,
            row_version: i64,
            stop: SupervisorStop,
        ) -> Result<(), String> {
            if self.refusals.fetch_sub(1, Ordering::SeqCst) > 0 {
                return Err("500 Internal Server Error".into());
            }
            self.reports
                .lock()
                .unwrap()
                .push((row_version, stop, self.clock.now()));
            Ok(())
        }
    }

    type Reports = Arc<Mutex<Vec<(i64, SupervisorStop, Duration)>>>;

    /// A run with a 60-second deadline on a clock that stops at 10 minutes.
    fn run_past_its_deadline(
        stop_grace: StopGrace,
        refusals: i64,
    ) -> (SimulatedClock, Reports, Arc<AtomicI64>, RunSupervisor) {
        let clock = SimulatedClock::until(Duration::from_secs(600));
        let reports = Reports::default();
        let last_renewal = Arc::new(AtomicI64::new(0));
        let supervisor = RunSupervisor::start_with(
            ReportingControlPlane {
                clock: clock.clone(),
                last_renewal: Arc::clone(&last_renewal),
                refusals: AtomicI64::new(refusals),
                reports: Arc::clone(&reports),
            },
            clock.clone(),
            "worker-1".into(),
            "run-1".into(),
            Arc::new(AtomicI64::new(1)),
            Arc::new(AtomicBool::new(true)),
            RunSupervisorConfig {
                heartbeat_interval: Duration::from_secs(5),
                lease_seconds: 30,
                deadline: RunDeadline::fixed(Duration::from_secs(60)),
                stop_grace,
            },
        );
        (clock, reports, last_renewal, supervisor)
    }

    #[test]
    fn a_run_stuck_after_its_deadline_is_reported_by_its_supervisor() {
        // Run 1096101e stopped renewing at its deadline and never said why.
        let (_clock, reports, last_renewal, supervisor) = run_past_its_deadline(StopGrace::RUN, 2);
        wait_for(|| !reports.lock().unwrap().is_empty());

        assert!(supervisor.timed_out());
        assert!(!supervisor.lease_lost());
        let (row_version, stop, at) = reports.lock().unwrap()[0];
        assert_eq!(row_version, 7, "the latest renewal's version");
        let SupervisorStop::TimedOut { after } = stop else {
            panic!("{stop:?}");
        };
        assert!(after >= Duration::from_secs(60) && after < Duration::from_secs(70));
        // The grace, then one more heartbeat for each refused report.
        assert!(
            at >= Duration::from_secs(370) && at < Duration::from_secs(400),
            "{at:?}"
        );
        assert!(
            last_renewal.load(Ordering::SeqCst) >= 360,
            "the lease was renewed while the run was stopping"
        );
        drop(supervisor);
        assert_eq!(reports.lock().unwrap().len(), 1, "reported once");
    }

    #[test]
    fn a_run_that_ends_within_the_grace_reports_for_itself() {
        let (_clock, reports, last_renewal, supervisor) = run_past_its_deadline(
            StopGrace {
                deadline: Duration::from_secs(3600),
                shutdown: Duration::from_secs(60),
            },
            0,
        );
        wait_for(|| last_renewal.load(Ordering::SeqCst) >= 120);
        assert!(supervisor.timed_out());
        drop(supervisor);
        assert!(reports.lock().unwrap().is_empty());
    }

    #[test]
    fn without_a_grace_the_lease_ends_at_the_deadline() {
        let (clock, reports, last_renewal, supervisor) =
            run_past_its_deadline(StopGrace::default(), 0);
        wait_for(|| supervisor.timed_out());
        thread::sleep(Duration::from_millis(50));
        assert!(clock.now() < Duration::from_secs(70), "the loop ended");
        assert!(last_renewal.load(Ordering::SeqCst) < 60);
        assert!(reports.lock().unwrap().is_empty());
    }

    #[test]
    fn a_supervisors_report_names_why_the_run_ended() {
        let timed_out = SupervisorStop::TimedOut {
            after: Duration::from_secs(3720),
        };
        assert_eq!(timed_out.status(), AgentRunStatus::Failed);
        let message = timed_out.failure().to_string();
        assert!(
            message.contains("timed out after 3720 seconds"),
            "{message}"
        );
        assert_eq!(SupervisorStop::Shutdown.status(), AgentRunStatus::Cancelled);
        let message = SupervisorStop::Shutdown.failure().to_string();
        assert!(message.contains("worker shutdown"), "{message}");
    }
}
