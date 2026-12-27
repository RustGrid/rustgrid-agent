//! Best-effort gate telemetry. Only fixed labels and counts leave the readers.
//!
//! Progress is appended as steps, which RustGrid keeps out of the ticket's
//! activity (it records every later change to a step there). An append can be
//! delayed past the gate's result, so each one names its gate run
//! (`gate_invocation`) and when it was observed, and the result names the same
//! gate run. The console orders by those instead of by arrival.
use std::{
    sync::{Arc, LazyLock, Mutex, mpsc},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use serde_json::json;

use crate::{api::RustGridClient, lifecycle::StepStatus};

/// How long the end of a gate waits for an update already on its way, so that
/// it normally arrives before the result.
const LAST_UPDATE_WAIT: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 5 });

/// The stages of RustGrid's `cargo xtask ci-gate`, by their exact headers
/// (`==> Name`), and how each is shown.
const STAGES: &[(&str, &str)] = &[
    ("Migration checksums", "migration checks"),
    ("Migration safety", "migration checks"),
    ("Documentation consistency", "documentation check"),
    ("Formatting", "format"),
    ("SQLx metadata", "SQLx metadata"),
    ("Clippy", "lint"),
    ("OpenAPI drift", "OpenAPI drift"),
    ("Tests (with coverage)", TESTS_WITH_COVERAGE),
    ("Tests", TESTS),
    (
        "Cloudflare Workers tests (simulation)",
        "Cloudflare Workers tests",
    ),
    ("Dependency policy", "dependency policy"),
    ("Unused dependencies", "unused dependencies"),
];
const TESTS_WITH_COVERAGE: &str = "tests with coverage";
const TESTS: &str = "tests";

#[derive(Default, Clone, Copy)]
struct Snapshot {
    last: Option<Instant>,
    /// Which run of the gate's command this is; retries count on.
    attempt: u32,
    stage: Option<&'static str>,
    /// Tests finished and in total, kept after their stage ends.
    tests: Option<(u32, u32)>,
    failed: u32,
    /// The counts above belong to what is running now.
    testing: bool,
}

impl Snapshot {
    fn line(&mut self, line: &str) {
        static ANSI: LazyLock<regex::Regex> =
            LazyLock::new(|| regex::Regex::new(r"\x1b\[[0-9;]*m").unwrap());
        static RESULT: LazyLock<regex::Regex> = LazyLock::new(|| {
            regex::Regex::new(r"^\s*(PASS|FAIL|TIMEOUT|LEAK|FLAKY|SKIP|XFAIL|XPASS)\s+[^()]*\(\s*([0-9]+)/([0-9]+)\)").unwrap()
        });
        let clean = ANSI.replace_all(line, "");
        if let Some(header) = clean.strip_prefix("==> ") {
            self.boundary(header.trim_end());
            return;
        }
        if let Some(c) = RESULT.captures(&clean) {
            if let (Ok(done), Ok(total)) = (c[2].parse::<u32>(), c[3].parse::<u32>())
                && total > 0
                && done <= total
            {
                self.tests = Some((done, total));
                self.testing = true;
                if matches!(&c[1], "FAIL" | "TIMEOUT" | "XPASS") {
                    self.failed = self.failed.saturating_add(1);
                }
            }
            return;
        }
        if let Some(rest) = clean.trim_start().strip_prefix("Starting ")
            && let Some((count, _)) = rest.split_once(" tests")
            && let Ok(total) = count.parse()
        {
            self.tests = Some((0, total));
            self.failed = 0;
            self.testing = true;
        }
    }

    /// A `==> ` line ends the stage before it. One that isn't a known stage
    /// leaves no stage rather than the old one; its text is never kept.
    fn boundary(&mut self, header: &str) {
        self.testing = false;
        self.stage = STAGES
            .iter()
            .find(|(name, _)| *name == header)
            .map(|(_, label)| *label);
        if matches!(self.stage, Some(TESTS_WITH_COVERAGE | TESTS)) {
            self.tests = None;
            self.failed = 0;
        }
    }

    fn message(self, elapsed: Duration, limit: Duration, as_of: Option<&str>) -> String {
        let mut text = "Quality gate".to_owned();
        if let Some(as_of) = as_of {
            text.push_str(&format!(" at {as_of}"));
        }
        text.push_str(&format!(
            " · {}s elapsed / {}s limit",
            elapsed.as_secs(),
            limit.as_secs()
        ));
        if self.attempt > 1 {
            text.push_str(&format!(" · attempt {}", self.attempt));
        }
        if let Some(stage) = self.stage {
            text.push_str(&format!(" · {stage}"));
        }
        if let Some((done, total)) = self.tests {
            let earlier = if self.testing { "" } else { "earlier: " };
            text.push_str(&format!(" · {earlier}{done}/{total} tests completed"));
            // Only real failures: readers look for the word.
            if self.failed > 0 {
                text.push_str(&format!(", {} failed", self.failed));
            }
        }
        match self.last {
            Some(last) => {
                text.push_str(&format!(" · last output {}s ago", last.elapsed().as_secs()))
            }
            None => text.push_str(" · no output yet"),
        }
        crate::error::redact_diagnostic(crate::trace::redact::redact(&text))
    }
}

fn utc_time(now: Duration) -> String {
    let seconds = now.as_secs() % 86_400;
    format!(
        "{:02}:{:02}:{:02} UTC",
        seconds / 3600,
        seconds / 60 % 60,
        seconds % 60
    )
}

// Each pipe gets its own bounded partial line and shares only the summary.
#[derive(Clone)]
pub(crate) struct Output {
    state: Arc<Mutex<Snapshot>>,
    ci_gate: bool,
    partial: Vec<u8>,
}

impl Output {
    pub(crate) fn observe(&mut self, bytes: &[u8]) {
        let Ok(mut state) = self.state.lock() else {
            return;
        };
        state.last = Some(Instant::now());
        if !self.ci_gate {
            return;
        }
        for part in bytes.split_inclusive(|&b| matches!(b, b'\r' | b'\n')) {
            self.partial
                .extend_from_slice(&part[..part.len().min(1024 - self.partial.len())]);
            if matches!(part.last(), Some(b'\r' | b'\n')) {
                state.line(&String::from_utf8_lossy(&self.partial));
                self.partial.clear();
            }
        }
    }
}

pub(crate) struct Progress {
    output: Output,
    started: Instant,
    limit: Duration,
}

impl Progress {
    pub(crate) fn new(command: &str, started: Instant, limit: Duration) -> Self {
        Self {
            output: Output {
                state: Default::default(),
                ci_gate: command
                    .split_whitespace()
                    .take(3)
                    .eq(crate::repository_gate::CI_GATE_COMMAND.split_whitespace()),
                partial: Vec::new(),
            },
            started,
            limit,
        }
    }

    pub(crate) fn output(&self) -> Output {
        // A retry starts a new process with its own stages and counters.
        if let Ok(mut state) = self.output.state.lock() {
            *state = Snapshot {
                last: state.last,
                attempt: state.attempt + 1,
                ..Snapshot::default()
            };
        }
        self.output.clone()
    }

    pub(crate) fn message(&self) -> String {
        let snapshot = *self.output.state.lock().unwrap_or_else(|e| e.into_inner());
        snapshot.message(self.started.elapsed(), self.limit, None)
    }

    /// Reports progress until the result is dropped.
    pub(crate) fn start(
        &self,
        api: &RustGridClient,
        run: &str,
        gate: &str,
        invocation: &str,
    ) -> LiveUpdates {
        self.report_every(api, run, gate, invocation, Duration::from_secs(55))
    }

    fn report_every(
        &self,
        api: &RustGridClient,
        run: &str,
        gate: &str,
        invocation: &str,
        interval: Duration,
    ) -> LiveUpdates {
        let (stop, timer) = mpsc::channel::<()>();
        let (running, stopped) = mpsc::channel::<()>();
        let api = api.clone().with_single_attempts();
        let (run, gate, invocation) = (run.to_owned(), gate.to_owned(), invocation.to_owned());
        let state = self.output.state.clone();
        let (started, limit) = (self.started, self.limit);
        let _ = thread::Builder::new()
            .name(format!("gate-progress-{run}"))
            .spawn(move || {
                // Dropped when this thread ends, which `LiveUpdates` waits for.
                let _running = running;
                let mut next = Instant::now() + interval;
                while let Err(mpsc::RecvTimeoutError::Timeout) =
                    timer.recv_timeout(next.saturating_duration_since(Instant::now()))
                {
                    next = Instant::now() + interval;
                    let Ok(snapshot) = state.lock().map(|s| *s) else {
                        break;
                    };
                    let elapsed = started.elapsed();
                    let now = SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .unwrap_or_default();
                    let _ = api.append_step(
                        &run,
                        elapsed.as_secs(),
                        &gate,
                        StepStatus::Running,
                        &snapshot.message(elapsed, limit, Some(&utc_time(now))),
                        Some(json!({
                            "gate_id": gate,
                            "gate_invocation": invocation,
                            "gate_progress": {
                                "attempt": snapshot.attempt,
                                "observed_at_unix_ms": now.as_millis() as u64,
                            },
                        })),
                    );
                }
            });
        LiveUpdates {
            stop: Some(stop),
            stopped,
        }
    }
}

/// Live updates of a running gate. Dropping this ends them, waiting at most
/// [`LAST_UPDATE_WAIT`] for one that is still being sent.
pub(crate) struct LiveUpdates {
    stop: Option<mpsc::Sender<()>>,
    stopped: mpsc::Receiver<()>,
}

impl Drop for LiveUpdates {
    fn drop(&mut self) {
        self.stop.take();
        // Nothing is ever sent: this returns once the thread has ended.
        let _ = self.stopped.recv_timeout(LAST_UPDATE_WAIT);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::command::{self, ProcessOwner};
    use serde_json::Value;
    use std::{
        io::{Read, Write},
        net::TcpListener,
        sync::atomic::{AtomicBool, Ordering},
    };

    fn gate() -> Progress {
        Progress::new(
            "cargo xtask ci-gate",
            Instant::now(),
            Duration::from_secs(5400),
        )
    }

    /// The headers and status lines of a real `cargo xtask ci-gate` run, in
    /// its order, with what each leaves as the current stage.
    #[test]
    fn follows_the_real_gate_headers_in_order() {
        let progress = gate();
        let mut output = progress.output();
        let stage = |progress: &Progress| progress.output.state.lock().unwrap().stage;
        for (line, expected) in [
            ("==> Migration checksums", Some("migration checks")),
            ("==> Migration safety", Some("migration checks")),
            ("==> Documentation consistency", Some("documentation check")),
            ("==> Architecture ratchet: ok", None),
            (
                "==> Dependency-policy exceptions: every ignore has a review date ahead",
                None,
            ),
            (
                "==> Deprecated proto fields: 104 remain, removal on 2027-03-01",
                None,
            ),
            (
                "==> Pending schema contract steps: 4 remain, first removal on 2027-03-01",
                None,
            ),
            ("==> Formatting", Some("format")),
            ("    cargo fmt --all -- --check", Some("format")),
            ("step passed: Formatting", Some("format")),
            ("==> SQLx metadata", Some("SQLx metadata")),
            ("==> Clippy", Some("lint")),
            ("==> OpenAPI drift", Some("OpenAPI drift")),
            ("running 1 test", Some("OpenAPI drift")),
            ("==> Tests (with coverage)", Some("tests with coverage")),
        ] {
            output.observe(format!("{line}\n").as_bytes());
            assert_eq!(stage(&progress), expected, "{line}");
            assert!(!progress.message().contains("tests completed"), "{line}");
        }
        output.observe(b"\x1b[32;1m    Starting\x1b[0m \x1b[1m4397\x1b[0m tests across \x1b[1m38\x1b[0m binaries (\x1b[1m8\x1b[0m tests \x1b[33;1mskipped\x1b[0m)\n");
        assert!(
            progress
                .message()
                .contains("tests with coverage · 0/4397 tests completed · last output")
        );
        output.observe(b"\x1b[31;1m        FAIL\x1b[0m [   0.013s] (4396/4397) \x1b[35;1mprivate-name\x1b[0m\n\x1b[32;1m        PASS\x1b[0m [   0.014s] (43");
        output.observe(b"97/4397) private-name\n");
        assert!(
            progress
                .message()
                .contains("tests with coverage · 4397/4397 tests completed, 1 failed")
        );
        for (line, expected) in [
            (
                "==> Coverage: 86.57% of lines (floor 84.9%), private-name",
                "limit · earlier: 4397/4397 tests completed, 1 failed",
            ),
            (
                "==> Cloudflare Workers tests (simulation)",
                "limit · Cloudflare Workers tests · earlier: 4397/4397 tests completed, 1 failed",
            ),
            (
                "==> Dependency policy",
                "limit · dependency policy · earlier: 4397/4397 tests completed, 1 failed",
            ),
            (
                "==> Unused dependencies",
                "limit · unused dependencies · earlier: 4397/4397 tests completed, 1 failed",
            ),
        ] {
            output.observe(format!("{line}\n").as_bytes());
            let text = progress.message();
            assert!(text.contains(expected), "{line}: {text}");
            assert!(!text.contains("private-name"));
        }
    }

    #[test]
    fn an_unknown_header_clears_the_stage_and_is_not_repeated() {
        let progress = gate();
        let mut output = progress.output();
        output.observe(b"==> Clippy\n==> private-name\n");
        assert!(progress.message().contains("5400s limit · last output"));
        output.observe(b"==> Tests\nPASS [1s] (1/2) a\n==> Tests\n");
        let text = progress.message();
        assert!(text.contains("5400s limit · tests · last output"), "{text}");
    }

    #[test]
    fn a_retry_starts_over_and_says_which_attempt_it_is() {
        let progress = gate();
        progress.output().observe(b"==> Tests\nFAIL [1s] (1/2) a\n");
        assert!(!progress.message().contains("attempt"));
        progress.output();
        assert!(
            progress
                .message()
                .contains("5400s limit · attempt 2 · last output")
        );
    }

    #[test]
    fn silent_and_unknown_output_only_report_timing() {
        let progress = gate();
        assert!(progress.message().contains("5400s limit · no output yet"));
        progress.output().observe(b"Compiling private-name 12/34\n");
        assert!(progress.message().contains("5400s limit · last output"));
        let other = Progress::new("make", Instant::now(), Duration::from_secs(60));
        other.output().observe(b"==> Clippy\nPASS [0.01s] (1/2)\n");
        assert!(other.message().contains("60s limit · last output"));
    }

    fn capture(
        progress: &Progress,
        script: &str,
        timeout: Duration,
    ) -> anyhow::Result<command::CommandOutput> {
        command::capture_cancellable_observed(
            script,
            std::path::Path::new("."),
            &AtomicBool::new(true),
            timeout,
            4096,
            None,
            &[],
            None,
            ProcessOwner::Worker,
            None,
            &mut |_| {},
            None,
            Some(progress.output()),
        )
    }

    #[test]
    fn timeout_keeps_stderr_progress() {
        let progress = gate();
        let error = capture(
            &progress,
            "sh -c 'echo \"==> Tests (with coverage)\" >&2; echo \"FAIL [1s] (2/3) case\" >&2; sleep 5'",
            Duration::from_millis(500),
        )
        .unwrap_err();
        assert!(command::is_timeout(&error));
        assert!(
            progress
                .message()
                .contains("tests with coverage · 2/3 tests completed, 1 failed · last output")
        );
    }

    /// Records appended steps as RustGrid's events, in the order they reach
    /// its table. An update reporting progress first waits for `release` if
    /// `hold` is set.
    struct Backend {
        api: RustGridClient,
        events: Arc<Mutex<Vec<Value>>>,
        arrived: mpsc::Receiver<()>,
        release: Arc<AtomicBool>,
    }

    impl Backend {
        fn start(hold: bool) -> Self {
            let server = TcpListener::bind("127.0.0.1:0").unwrap();
            let api =
                RustGridClient::for_tests(&format!("http://{}", server.local_addr().unwrap()));
            let events = Arc::new(Mutex::new(Vec::new()));
            let release = Arc::new(AtomicBool::new(!hold));
            let (sent, arrived) = mpsc::channel();
            let (shared, released) = (events.clone(), release.clone());
            thread::spawn(move || {
                for client in server.incoming() {
                    let mut client = client.unwrap();
                    let (head, step) = read_request(&mut client);
                    assert!(head.starts_with("POST /agent-runs/run/steps "), "{head}");
                    let (events, release, sent) = (shared.clone(), released.clone(), sent.clone());
                    thread::spawn(move || {
                        if step["metadata"].get("gate_progress").is_some() {
                            let _ = sent.send(());
                            while !release.load(Ordering::SeqCst) {
                                thread::sleep(Duration::from_millis(5));
                            }
                        }
                        let mut events = events.lock().unwrap();
                        let sequence = events.len() + 1;
                        events.push(json!({
                            "sequence": sequence, "event_type": "step.created", "data": step,
                        }));
                        let _ = client.write_all(
                            b"HTTP/1.1 201 Created\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
                        );
                    });
                }
            });
            Self {
                api,
                events,
                arrived,
                release,
            }
        }

        fn step(&self, sequence: u64, gate: &str, status: StepStatus, invocation: &str) {
            let metadata = json!({"gate_id": gate, "gate_invocation": invocation});
            let text = format!("{gate} {}", status.as_str());
            self.api
                .append_step("run", sequence, gate, status, &text, Some(metadata))
                .unwrap();
        }

        fn arrived(&self) {
            self.arrived.recv_timeout(Duration::from_secs(3)).unwrap();
        }

        fn events(&self, count: usize) -> Vec<Value> {
            let end = Instant::now() + Duration::from_secs(3);
            loop {
                let events = self.events.lock().unwrap().clone();
                if events.len() >= count || Instant::now() > end {
                    return events;
                }
                thread::sleep(Duration::from_millis(5));
            }
        }
    }

    fn read_request(client: &mut std::net::TcpStream) -> (String, Value) {
        let mut bytes = Vec::new();
        let mut buffer = [0; 4096];
        loop {
            let read = client.read(&mut buffer).unwrap();
            assert!(read > 0, "request ended early");
            bytes.extend_from_slice(&buffer[..read]);
            let text = String::from_utf8_lossy(&bytes);
            let Some((head, body)) = text.split_once("\r\n\r\n") else {
                continue;
            };
            if let Ok(body) = serde_json::from_str(body) {
                return (head.to_owned(), body);
            }
        }
    }

    const TICK: Duration = Duration::from_millis(25);

    #[test]
    fn updates_name_their_gate_run_attempt_and_time() {
        let backend = Backend::start(false);
        let progress = gate();
        progress.output().observe(b"==> Clippy\n");
        let live = progress.report_every(&backend.api, "run", "gate", "gate-run-1", TICK);
        let step = backend.events(1)[0]["data"].clone();
        drop(live);
        assert_eq!(step["step_key"], "gate-running");
        assert_eq!(step["status"], "running");
        assert_eq!(step["metadata"]["gate_id"], "gate");
        assert_eq!(step["metadata"]["gate_invocation"], "gate-run-1");
        assert_eq!(step["metadata"]["gate_progress"]["attempt"], 1);
        assert!(step["metadata"]["gate_progress"]["observed_at_unix_ms"].as_u64() > Some(0));
        let text = step["summary"].as_str().unwrap();
        assert!(text.starts_with("Quality gate at "), "{text}");
        assert!(text.contains(" UTC · 0s elapsed / 5400s limit · lint"));
    }

    #[test]
    fn ending_waits_for_an_update_on_its_way_and_sends_no_more() {
        let backend = Backend::start(true);
        let live = gate().report_every(&backend.api, "run", "gate", "gate-run-1", TICK);
        backend.arrived();
        let release = backend.release.clone();
        thread::spawn(move || {
            thread::sleep(Duration::from_millis(100));
            release.store(true, Ordering::SeqCst);
        });
        drop(live);
        backend.step(1, "gate", StepStatus::Failed, "gate-run-1");
        thread::sleep(TICK * 4);
        let statuses: Vec<_> = backend
            .events(2)
            .iter()
            .map(|event| event["data"]["status"].as_str().unwrap().to_owned())
            .collect();
        assert_eq!(statuses, ["running", "failed"]);
    }

    /// The order the console has to sort out; its own test
    /// (`gate-progress-order.test.ts`) uses these events.
    #[test]
    fn an_update_held_past_the_result_still_names_the_gate_run_that_ended() {
        let backend = Backend::start(true);
        let progress = gate();
        progress.output();
        backend.step(1, "gate", StepStatus::Running, "gate-run-1");
        let live = progress.report_every(&backend.api, "run", "gate", "gate-run-1", TICK);
        backend.arrived();
        let started = Instant::now();
        let result = capture(
            &progress,
            "sh -c 'echo original; exit 7'",
            Duration::from_secs(2),
        )
        .unwrap();
        assert!(started.elapsed() < Duration::from_secs(2));
        assert_eq!(result.status.code(), Some(7));
        assert_eq!(result.stdout.trim(), "original");
        let ended = Instant::now();
        drop(live);
        assert!(ended.elapsed() < LAST_UPDATE_WAIT + Duration::from_secs(1));
        backend.step(2, "gate", StepStatus::Failed, "gate-run-1");
        backend.step(3, "next", StepStatus::Running, "gate-run-2");
        backend.release.store(true, Ordering::SeqCst);
        let events = backend.events(4);
        let seen: Vec<_> = events
            .iter()
            .map(|event| {
                let metadata = &event["data"]["metadata"];
                (
                    event["data"]["status"].as_str().unwrap(),
                    metadata["gate_invocation"].as_str().unwrap(),
                    metadata.get("gate_progress").is_some(),
                )
            })
            .collect();
        assert_eq!(
            seen,
            [
                ("running", "gate-run-1", false),
                ("failed", "gate-run-1", false),
                ("running", "gate-run-2", false),
                ("running", "gate-run-1", true),
            ]
        );
    }

    #[test]
    fn times_of_day_are_utc() {
        assert_eq!(
            utc_time(Duration::from_secs(86_400 + 3_723)),
            "01:02:03 UTC"
        );
    }
}
