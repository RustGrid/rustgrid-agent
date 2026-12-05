use std::{
    fmt,
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::{Duration, Instant},
};

use anyhow::Result;

use crate::{
    api::{is_transient_control_plane_error, worker_credential_rejection},
    reporting::console_event,
    shutdown,
    telemetry::now_rfc3339,
};

/// Wait before the first retry while RustGrid is unavailable.
const OUTAGE_FIRST_DELAY: Duration = Duration::from_secs(1);
/// Longest wait between attempts while RustGrid is unavailable.
const OUTAGE_MAX_DELAY: Duration = Duration::from_secs(60);
/// The worker logs an outage at most once per this interval, also when
/// RustGrid flaps.
const OUTAGE_LOG_INTERVAL: Duration = Duration::from_secs(60);
/// Longest wait between attempts while a drain is in progress, so the worker
/// notices its last run finishing and stops soon after.
const DRAIN_MAX_DELAY: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CoordinatorState {
    Starting,
    Healthy,
    Degraded,
    Draining,
    Stopped,
}

#[derive(Debug)]
pub struct CoordinatorHealth {
    state: CoordinatorState,
}

impl CoordinatorHealth {
    pub fn starting() -> Self {
        Self {
            state: CoordinatorState::Starting,
        }
    }

    pub fn state(&self) -> CoordinatorState {
        self.state
    }

    pub fn record_success(&mut self) {
        if !matches!(
            self.state,
            CoordinatorState::Draining | CoordinatorState::Stopped
        ) {
            self.state = CoordinatorState::Healthy;
        }
    }

    /// Marks the coordinator degraded; the wait is [`ControlPlaneOutage`]'s.
    pub fn record_transient_failure(&mut self) {
        if !matches!(
            self.state,
            CoordinatorState::Draining | CoordinatorState::Stopped
        ) {
            self.state = CoordinatorState::Degraded;
        }
    }

    pub fn start_draining(&mut self) {
        if self.state != CoordinatorState::Stopped {
            self.state = CoordinatorState::Draining;
        }
    }

    pub fn stop(&mut self) {
        self.state = CoordinatorState::Stopped;
    }
}

/// A RustGrid outage as one caller sees it: how long to wait before the next
/// attempt, and when to say so. Waits grow exponentially with jitter up to a
/// cap and never give up; only [`control_plane_step`]'s caller decides to stop.
#[derive(Debug)]
pub struct ControlPlaneOutage {
    first_delay: Duration,
    max_delay: Duration,
    consecutive_failures: u32,
    /// When the current outage began, on the caller's monotonic clock and as
    /// a readable wall-clock time.
    since: Option<(Duration, String)>,
    /// Whether the current outage was logged, so its end is logged too.
    logged: bool,
    last_logged: Option<Duration>,
}

/// What to do after a failed call.
#[derive(Debug)]
pub struct OutageRetry {
    pub delay: Duration,
    /// The line to log, when one is due.
    pub log: Option<String>,
}

impl Default for ControlPlaneOutage {
    fn default() -> Self {
        Self::with_delays(OUTAGE_FIRST_DELAY, OUTAGE_MAX_DELAY)
    }
}

impl ControlPlaneOutage {
    pub fn new() -> Self {
        Self::default()
    }

    fn with_delays(first_delay: Duration, max_delay: Duration) -> Self {
        Self {
            first_delay,
            max_delay,
            consecutive_failures: 0,
            since: None,
            logged: false,
            last_logged: None,
        }
    }

    pub fn is_unavailable(&self) -> bool {
        self.since.is_some()
    }

    /// Records a failed call at `now` on the caller's monotonic clock.
    pub fn record_failure(
        &mut self,
        now: Duration,
        operation: &str,
        error: &dyn fmt::Display,
    ) -> OutageRetry {
        self.consecutive_failures = self.consecutive_failures.saturating_add(1);
        let (started, since) = self
            .since
            .get_or_insert_with(|| (now, now_rfc3339()))
            .clone();
        let delay = outage_delay(
            self.first_delay,
            self.max_delay,
            self.consecutive_failures,
            jitter_sample(),
        );
        let due = self
            .last_logged
            .is_none_or(|last| now.saturating_sub(last) >= OUTAGE_LOG_INTERVAL);
        let log = due.then(|| {
            self.last_logged = Some(now);
            self.logged = true;
            format!(
                "RustGrid unavailable since {since} ({}s); {operation} failed: {error}",
                now.saturating_sub(started).as_secs()
            )
        });
        OutageRetry { delay, log }
    }

    /// Records a successful call. Returns the line to log when it ends a
    /// logged outage.
    pub fn record_success(&mut self, now: Duration) -> Option<String> {
        self.consecutive_failures = 0;
        let (started, since) = self.since.take()?;
        std::mem::take(&mut self.logged).then(|| {
            format!(
                "RustGrid is reachable again after {}s (unavailable since {since})",
                now.saturating_sub(started).as_secs()
            )
        })
    }
}

/// The wait before retry number `failures`: `first_delay` doubled per
/// failure up to `max_delay`, then jittered into its upper half by `sample`
/// so workers do not return in lockstep.
fn outage_delay(
    first_delay: Duration,
    max_delay: Duration,
    failures: u32,
    sample: u64,
) -> Duration {
    let exponent = failures.saturating_sub(1).min(16);
    let capped = first_delay.saturating_mul(1 << exponent).min(max_delay);
    let half = capped / 2;
    half + half.mul_f64((sample % 1001) as f64 / 1000.0)
}

fn jitter_sample() -> u64 {
    uuid::Uuid::new_v4().as_u128() as u64
}

/// Handles the result of one watcher call to RustGrid.
///
/// - A refused worker credential ends the watcher with
///   [`crate::error::WorkerCredentialRejected`].
/// - A transient failure (a `5xx`, a `429`, a timeout or a connection
///   failure) is an outage: it is logged at most once a minute, the backoff is
///   waited out (ending early if `running` clears, shutdown is requested or a
///   drain begins), and `None` tells the caller to try again.
/// - Any other failure, such as a `404` from a deleted worker or a response
///   the worker cannot read, is returned: retrying cannot fix it.
pub fn control_plane_step<T>(
    outage: &mut ControlPlaneOutage,
    clock: Instant,
    running: &AtomicBool,
    operation: &str,
    result: Result<T>,
) -> Result<Option<T>> {
    step_with(
        outage,
        clock,
        running,
        &shutdown::drain_requested,
        operation,
        result,
    )
}

fn step_with<T>(
    outage: &mut ControlPlaneOutage,
    clock: Instant,
    running: &AtomicBool,
    draining: &dyn Fn() -> bool,
    operation: &str,
    result: Result<T>,
) -> Result<Option<T>> {
    match result {
        Ok(value) => {
            if let Some(line) = outage.record_success(clock.elapsed()) {
                console_event("reachable", &line, "32");
            }
            Ok(Some(value))
        }
        Err(error) => {
            if let Some(rejected) = worker_credential_rejection(&error) {
                return Err(anyhow::Error::new(rejected));
            }
            if !is_transient_control_plane_error(&error) {
                return Err(error);
            }
            let retry =
                outage.record_failure(clock.elapsed(), operation, &format_args!("{error:#}"));
            if let Some(line) = retry.log {
                eprintln!(
                    "[warning] {line}; retrying in {:.1}s (logged at most once a minute)",
                    retry.delay.as_secs_f64()
                );
            }
            let delay = if draining() {
                retry.delay.min(DRAIN_MAX_DELAY)
            } else {
                retry.delay
            };
            wait_unless_stopped(running, draining, delay);
            Ok(None)
        }
    }
}

/// Calls RustGrid until it answers, through an outage of any length, or
/// until `give_up_after` (on `clock`) when one is set. Returns `None` when
/// `running` clears, shutdown is requested or a drain begins first.
pub fn retry_until_available<T>(
    outage: &mut ControlPlaneOutage,
    clock: Instant,
    running: &AtomicBool,
    operation: &str,
    give_up_after: Option<Duration>,
    call: impl FnMut() -> Result<T>,
) -> Result<Option<T>> {
    retry_with(
        outage,
        clock,
        running,
        &shutdown::drain_requested,
        operation,
        give_up_after,
        call,
    )
}

fn retry_with<T>(
    outage: &mut ControlPlaneOutage,
    clock: Instant,
    running: &AtomicBool,
    draining: &dyn Fn() -> bool,
    operation: &str,
    give_up_after: Option<Duration>,
    mut call: impl FnMut() -> Result<T>,
) -> Result<Option<T>> {
    while running.load(Ordering::SeqCst) && !shutdown::requested() && !draining() {
        let result = match (call(), give_up_after) {
            (Err(error), Some(limit))
                if clock.elapsed() >= limit
                    && is_transient_control_plane_error(&error)
                    && worker_credential_rejection(&error).is_none() =>
            {
                return Err(error.context(format!(
                    "RustGrid stayed unavailable for {}s; {operation} gave up",
                    clock.elapsed().as_secs()
                )));
            }
            (result, _) => result,
        };
        if let Some(value) = step_with(outage, clock, running, draining, operation, result)? {
            return Ok(Some(value));
        }
    }
    Ok(None)
}

/// Sleeps for `delay`, waking early when `running` clears, shutdown is
/// requested, or a drain (SIGTERM) begins during the wait.
fn wait_unless_stopped(running: &AtomicBool, draining: &dyn Fn() -> bool, delay: Duration) {
    let draining_already = draining();
    let deadline = Instant::now() + delay;
    while running.load(Ordering::SeqCst)
        && !shutdown::requested()
        && (draining_already || !draining())
    {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return;
        }
        thread::sleep(remaining.min(Duration::from_millis(250)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transient_failures_degrade_until_a_success() {
        let mut health = CoordinatorHealth::starting();
        health.record_success();
        assert_eq!(health.state(), CoordinatorState::Healthy);
        health.record_transient_failure();
        assert_eq!(health.state(), CoordinatorState::Degraded);
        health.record_transient_failure();
        assert_eq!(health.state(), CoordinatorState::Degraded);
        health.record_success();
        assert_eq!(health.state(), CoordinatorState::Healthy);
    }

    #[test]
    fn draining_is_not_reversed_by_late_success() {
        let mut health = CoordinatorHealth::starting();
        health.start_draining();
        health.record_success();
        assert_eq!(health.state(), CoordinatorState::Draining);
        health.stop();
        assert_eq!(health.state(), CoordinatorState::Stopped);
    }

    #[test]
    fn outage_waits_grow_to_a_capped_jittered_minute() {
        let first = Duration::from_secs(1);
        let max = Duration::from_secs(60);
        assert_eq!(outage_delay(first, max, 1, 0), Duration::from_millis(500));
        assert_eq!(outage_delay(first, max, 1, 1000), Duration::from_secs(1));
        assert_eq!(outage_delay(first, max, 3, 1000), Duration::from_secs(4));
        for failures in [7, 8, 50, u32::MAX] {
            for sample in [0, 500, 1000, u64::MAX] {
                let delay = outage_delay(first, max, failures, sample);
                assert!(
                    delay >= Duration::from_secs(30) && delay <= max,
                    "{delay:?}"
                );
            }
        }
        let mut outage = ControlPlaneOutage::new();
        for _ in 0..100 {
            let retry = outage.record_failure(Duration::ZERO, "heartbeat", &"500");
            assert!(retry.delay <= OUTAGE_MAX_DELAY);
        }
    }

    #[test]
    fn an_outage_is_logged_at_most_once_a_minute_even_when_it_flaps() {
        let mut outage = ControlPlaneOutage::new();
        let at = Duration::from_secs;
        let first = outage.record_failure(at(0), "heartbeat", &"500 Internal Server Error");
        let line = first.log.expect("the first failure is logged");
        assert!(line.starts_with("RustGrid unavailable since "), "{line}");
        assert!(
            line.ends_with("; heartbeat failed: 500 Internal Server Error"),
            "{line}"
        );
        assert!(outage.is_unavailable());
        for second in 1..60 {
            assert!(
                outage
                    .record_failure(at(second), "queue replay", &"500")
                    .log
                    .is_none()
            );
        }
        let reminder = outage
            .record_failure(at(60), "queue replay", &"500")
            .log
            .unwrap();
        assert!(reminder.contains("(60s)"), "{reminder}");
        let recovered = outage
            .record_success(at(61))
            .expect("a logged outage ends visibly");
        assert!(recovered.starts_with("RustGrid is reachable again after 61s"));
        assert!(!outage.is_unavailable());
        assert!(outage.record_success(at(62)).is_none());
        // Flapping: a new outage within the minute stays quiet.
        assert!(
            outage
                .record_failure(at(70), "heartbeat", &"502")
                .log
                .is_none()
        );
        assert!(outage.record_success(at(71)).is_none());
        assert!(
            outage
                .record_failure(at(120), "heartbeat", &"502")
                .log
                .is_some()
        );
    }

    /// A RustGrid stand-in that answers each request with the next status
    /// and body, and reports how many requests it served.
    fn mock_rustgrid(
        responses: Vec<(u16, &'static str)>,
    ) -> Option<(String, thread::JoinHandle<usize>)> {
        use std::io::{Read, Write};
        let listener = match std::net::TcpListener::bind("127.0.0.1:0") {
            Ok(listener) => listener,
            Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => return None,
            Err(error) => panic!("could not bind mock RustGrid: {error}"),
        };
        let address = format!("http://{}", listener.local_addr().unwrap());
        let server = thread::spawn(move || {
            let mut served = 0;
            for (status, body) in responses {
                let (mut stream, _) = listener.accept().unwrap();
                let mut request = [0u8; 8192];
                let _ = stream.read(&mut request).unwrap();
                write!(
                    stream,
                    "HTTP/1.1 {status} Mock\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
                served += 1;
            }
            served
        });
        Some((address, server))
    }

    fn outage_then(count: usize, recovery: (u16, &'static str)) -> Vec<(u16, &'static str)> {
        let mut responses = vec![(500, r#"{"error":"internal server error"}"#); count];
        responses.push(recovery);
        responses
    }

    fn test_outage() -> ControlPlaneOutage {
        ControlPlaneOutage::with_delays(Duration::from_millis(1), Duration::from_millis(5))
    }

    #[test]
    fn the_heartbeat_rides_out_an_outage_and_resumes() {
        let Some((address, server)) = mock_rustgrid(outage_then(18, (200, "{}"))) else {
            return;
        };
        let client = crate::api::RustGridClient::for_tests(&address).with_single_attempts();
        let running = AtomicBool::new(true);
        let mut outage = test_outage();
        let answered = retry_until_available(
            &mut outage,
            Instant::now(),
            &running,
            "heartbeat",
            None,
            || client.heartbeat("w-1"),
        )
        .unwrap();
        assert_eq!(answered, Some(()));
        assert_eq!(server.join().unwrap(), 19);
        assert!(!outage.is_unavailable());
    }

    #[test]
    fn the_queue_replay_rides_out_an_outage_and_resumes_streaming() {
        let queue = r#"{"worker":{"id":"w-1","status":"online"},"items":[],"next_sequence":9}"#;
        let Some((address, server)) = mock_rustgrid(outage_then(18, (200, queue))) else {
            return;
        };
        let client = crate::api::RustGridClient::for_tests(&address).with_single_attempts();
        let running = AtomicBool::new(true);
        let events = retry_until_available(
            &mut test_outage(),
            Instant::now(),
            &running,
            "queue replay",
            None,
            || client.queue_events("w-1", 7),
        )
        .unwrap()
        .expect("RustGrid recovered");
        assert_eq!(events.next_sequence, 9);
        assert_eq!(server.join().unwrap(), 19);
    }

    #[test]
    fn a_revoked_credential_or_retired_worker_stops_the_watcher() {
        for (status, body) in [
            (401, r#"{"error":{"code":"worker_credential_revoked"}}"#),
            (403, r#"{"error":{"code":"worker_retired"}}"#),
        ] {
            let Some((address, server)) = mock_rustgrid(outage_then(2, (status, body))) else {
                return;
            };
            let client = crate::api::RustGridClient::for_tests(&address).with_single_attempts();
            let running = AtomicBool::new(true);
            let error = retry_until_available(
                &mut test_outage(),
                Instant::now(),
                &running,
                "heartbeat",
                None,
                || client.heartbeat("w-1"),
            )
            .unwrap_err();
            assert_eq!(server.join().unwrap(), 3);
            let rejected = error
                .downcast_ref::<crate::error::WorkerCredentialRejected>()
                .expect("a refused credential is typed");
            assert_eq!(rejected.status, status);
            let failure = crate::error::ExecutionFailure::from_anyhow(error);
            assert_eq!(
                failure.exit_code(),
                crate::error::WORKER_CREDENTIAL_REJECTED_EXIT_CODE
            );
        }
    }

    #[test]
    fn retrying_stops_when_the_watcher_stops() {
        let running = AtomicBool::new(true);
        let mut calls = 0;
        let answered: Option<()> = retry_until_available(
            &mut test_outage(),
            Instant::now(),
            &running,
            "heartbeat",
            None,
            || {
                calls += 1;
                if calls == 3 {
                    running.store(false, Ordering::SeqCst);
                }
                Err(connection_refused())
            },
        )
        .unwrap();
        assert_eq!(answered, None);
        assert_eq!(calls, 3);
    }

    fn connection_refused() -> anyhow::Error {
        anyhow::Error::new(std::io::Error::from(std::io::ErrorKind::ConnectionRefused))
    }

    #[test]
    fn a_missing_worker_or_an_unreadable_answer_ends_the_watcher() {
        for (status, body) in [
            (404, r#"{"error":{"code":"not_found"}}"#),
            (422, r#"{"error":{"code":"invalid"}}"#),
            (200, "not json"),
        ] {
            let Some((address, server)) = mock_rustgrid(vec![(status, body)]) else {
                return;
            };
            let client = crate::api::RustGridClient::for_tests(&address).with_single_attempts();
            let running = AtomicBool::new(true);
            let result = retry_until_available(
                &mut test_outage(),
                Instant::now(),
                &running,
                "queue replay",
                None,
                || client.queue_events("w-1", 0),
            );
            assert!(result.is_err(), "{status} {body} is not an outage");
            assert_eq!(server.join().unwrap(), 1, "{status} is not retried");
        }
    }

    #[test]
    fn a_503_is_retried_until_rustgrid_answers() {
        let mut responses = vec![(503, r#"{"error":"unavailable"}"#); 3];
        responses.push((200, "{}"));
        let Some((address, server)) = mock_rustgrid(responses) else {
            return;
        };
        let client = crate::api::RustGridClient::for_tests(&address).with_single_attempts();
        let running = AtomicBool::new(true);
        let answered = retry_until_available(
            &mut test_outage(),
            Instant::now(),
            &running,
            "heartbeat",
            None,
            || client.heartbeat("w-1"),
        )
        .unwrap();
        assert_eq!(answered, Some(()));
        assert_eq!(server.join().unwrap(), 4);
    }

    #[test]
    fn a_drain_during_an_outage_stops_retrying_promptly() {
        let running = AtomicBool::new(true);
        let draining = AtomicBool::new(false);
        let started = Instant::now();
        let mut calls = 0;
        // Long waits, so only the drain can end the retrying quickly.
        let mut outage =
            ControlPlaneOutage::with_delays(Duration::from_secs(30), Duration::from_secs(60));
        let answered: Option<()> = thread::scope(|scope| {
            scope.spawn(|| {
                thread::sleep(Duration::from_millis(100));
                draining.store(true, Ordering::SeqCst);
            });
            retry_with(
                &mut outage,
                Instant::now(),
                &running,
                &|| draining.load(Ordering::SeqCst),
                "heartbeat",
                None,
                || {
                    calls += 1;
                    Err(connection_refused())
                },
            )
            .unwrap()
        });
        assert_eq!(answered, None);
        assert_eq!(calls, 1);
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "{:?}",
            started.elapsed()
        );
    }

    #[test]
    fn a_drain_signalled_while_waiting_wakes_the_backoff() {
        let running = AtomicBool::new(true);
        let draining = AtomicBool::new(false);
        let started = Instant::now();
        thread::scope(|scope| {
            scope.spawn(|| {
                thread::sleep(Duration::from_millis(100));
                draining.store(true, Ordering::SeqCst);
            });
            wait_unless_stopped(
                &running,
                &|| draining.load(Ordering::SeqCst),
                Duration::from_secs(60),
            );
        });
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "{:?}",
            started.elapsed()
        );
    }

    #[test]
    fn a_bounded_caller_gives_up_on_a_long_outage() {
        let running = AtomicBool::new(true);
        let mut calls = 0;
        let error = retry_until_available::<()>(
            &mut test_outage(),
            Instant::now(),
            &running,
            "worker heartbeat",
            Some(Duration::from_millis(30)),
            || {
                calls += 1;
                Err(connection_refused())
            },
        )
        .unwrap_err();
        assert!(calls > 1);
        assert!(
            format!("{error:#}").contains("worker heartbeat gave up"),
            "{error:#}"
        );
    }
}
