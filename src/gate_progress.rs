//! Best-effort gate telemetry. Only fixed labels and counts leave the readers.
//!
//! A gate's progress is written into the "running" step its start already
//! recorded, never into a step of its own. Each update names the step version
//! it replaces, so the server applies updates in order or not at all, and
//! [`LiveUpdates`] moves the version on before the gate's result is reported:
//! an update still on its way is then refused instead of following the result.
use std::{
    sync::{Arc, LazyLock, Mutex, MutexGuard, mpsc},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use serde_json::{Value, json};

use crate::api::{RunStep, RustGridClient, StepUpdate};

/// How long the end of a gate waits for the server to rule out late updates.
const FENCE_WAIT: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 5 });
const FENCE_ATTEMPTS: u32 = 3;
const FENCED: &str = "Live progress for this quality gate has ended; its result is reported next";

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
            text.push_str(&format!(
                " · {earlier}{done}/{total} tests completed, {} failed",
                self.failed
            ));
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

    /// Updates `step`, the gate's own running step, until the result is
    /// dropped. A step the server didn't return gets no live updates.
    pub(crate) fn start(
        &self,
        api: &RustGridClient,
        run: &str,
        step: Option<RunStep>,
    ) -> Option<LiveUpdates> {
        self.update_every(api, run, step?, Duration::from_secs(55))
    }

    fn update_every(
        &self,
        api: &RustGridClient,
        run: &str,
        step: RunStep,
        interval: Duration,
    ) -> Option<LiveUpdates> {
        let (stop, timer) = mpsc::channel();
        let target = Target::new(api, run, step);
        let updates = target.clone();
        let state = self.output.state.clone();
        let (started, limit) = (self.started, self.limit);
        thread::Builder::new()
            .name(format!("gate-progress-{run}"))
            .spawn(move || {
                let mut next = Instant::now() + interval;
                while let Err(mpsc::RecvTimeoutError::Timeout) =
                    timer.recv_timeout(next.saturating_duration_since(Instant::now()))
                {
                    next = Instant::now() + interval;
                    let Ok(snapshot) = state.lock().map(|s| *s) else {
                        break;
                    };
                    let now = SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .unwrap_or_default();
                    let text = snapshot.message(started.elapsed(), limit, Some(&utc_time(now)));
                    let progress = json!({
                        "attempt": snapshot.attempt,
                        "observed_at_unix": now.as_secs(),
                    });
                    if !updates.update(&text, progress) {
                        break;
                    }
                }
            })
            .ok()?;
        Some(LiveUpdates {
            stop: Some(stop),
            target,
        })
    }
}

/// The step being updated, and what is known of the updates sent to it.
struct Cursor {
    step: RunStep,
    /// An update was sent whose outcome isn't known: it may still arrive.
    unsettled: bool,
    /// The gate has ended; nothing more may be sent.
    closed: bool,
}

#[derive(Clone)]
struct Target {
    api: RustGridClient,
    run: String,
    cursor: Arc<Mutex<Cursor>>,
}

impl Target {
    fn new(api: &RustGridClient, run: &str, step: RunStep) -> Self {
        Self {
            api: api.clone().with_single_attempts(),
            run: run.to_owned(),
            cursor: Arc::new(Mutex::new(Cursor {
                step,
                unsettled: false,
                closed: false,
            })),
        }
    }

    fn cursor(&self) -> MutexGuard<'_, Cursor> {
        self.cursor.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Sends one update; false once the gate has ended. The cursor isn't
    /// locked during the request, so a stalled one can't hold up the gate.
    fn update(&self, text: &str, progress: Value) -> bool {
        let (step, unsettled_before) = {
            let mut cursor = self.cursor();
            if cursor.closed {
                return false;
            }
            let before = std::mem::replace(&mut cursor.unsettled, true);
            (cursor.step.clone(), before)
        };
        let mut metadata = step.metadata.clone();
        if let Some(fields) = metadata.as_object_mut() {
            fields.insert("progress".into(), progress);
        } else {
            metadata = json!({"progress": progress});
        }
        let result = self.api.update_step(&self.run, &step, text, &metadata);
        let mut cursor = self.cursor();
        match result {
            StepUpdate::Applied(step) => {
                cursor.step = step;
                cursor.unsettled = false;
            }
            // An earlier update without an answer did arrive, and moved the
            // step on by one: only this worker updates it.
            StepUpdate::Stale => {
                cursor.step.row_version += 1;
                cursor.unsettled = false;
            }
            StepUpdate::Refused => cursor.unsettled = unsettled_before,
            StepUpdate::Unknown => {}
        }
        true
    }

    /// Moves the step past every update sent so far. Only one update can
    /// replace a given version, so once this one is applied, or refused as
    /// stale, all others are refused.
    fn fence(&self) {
        for attempt in 0..FENCE_ATTEMPTS {
            if attempt > 0 {
                thread::sleep(Duration::from_secs(1));
            }
            let step = self.cursor().step.clone();
            if matches!(
                self.api
                    .update_step(&self.run, &step, FENCED, &step.metadata),
                StepUpdate::Applied(_) | StepUpdate::Stale
            ) {
                return;
            }
        }
    }
}

/// Live updates of a running gate. Dropping this ends them: at once when
/// every update was answered, otherwise after telling the server to refuse
/// the outstanding ones, which takes at most [`FENCE_WAIT`]. If the server
/// doesn't answer in that time a late update can still arrive, but it says
/// when it was observed.
pub(crate) struct LiveUpdates {
    stop: Option<mpsc::Sender<()>>,
    target: Target,
}

impl Drop for LiveUpdates {
    fn drop(&mut self) {
        self.stop.take();
        let unsettled = {
            let mut cursor = self.target.cursor();
            cursor.closed = true;
            cursor.unsettled
        };
        if !unsettled {
            return;
        }
        let target = self.target.clone();
        let (done, finished) = mpsc::channel();
        if thread::Builder::new()
            .name(format!("gate-progress-end-{}", target.run))
            .spawn(move || {
                target.fence();
                let _ = done.send(());
            })
            .is_ok()
        {
            let _ = finished.recv_timeout(FENCE_WAIT);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        command::{self, ProcessOwner},
        lifecycle::StepStatus,
    };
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
                .contains("tests with coverage · 0/4397 tests completed, 0 failed")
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

    /// RustGrid's step table and event log, as far as these updates use them:
    /// an insert or update emits an event with the whole step
    /// (`emit_agent_run_step_event`), and an update applies only at the row
    /// version its `If-Match` names.
    #[derive(Default)]
    struct Store {
        steps: Vec<Value>,
        events: Vec<Value>,
        answers: Vec<u16>,
    }

    #[derive(Clone, Copy, PartialEq)]
    enum Behaviour {
        Answer,
        /// The first update waits before it reaches the table.
        HoldFirst,
        /// Every update waits, so ending them is not answered either.
        HoldAll,
        /// The first update is applied, but its answer is lost.
        LoseFirstAnswer,
        RefuseFirst,
    }

    struct Backend {
        api: RustGridClient,
        store: Arc<Mutex<Store>>,
        arrived: mpsc::Receiver<()>,
        release: Arc<AtomicBool>,
    }

    impl Backend {
        fn start(behaviour: Behaviour) -> Self {
            let server = TcpListener::bind("127.0.0.1:0").unwrap();
            let api =
                RustGridClient::for_tests(&format!("http://{}", server.local_addr().unwrap()));
            let store = Arc::new(Mutex::new(Store::default()));
            let release = Arc::new(AtomicBool::new(false));
            let (sent, arrived) = mpsc::channel();
            let (shared, released) = (store.clone(), release.clone());
            thread::spawn(move || {
                let mut updates = 0;
                for client in server.incoming() {
                    let mut client = client.unwrap();
                    let (head, body) = read_request(&mut client);
                    let update = head.starts_with("PATCH ");
                    updates += usize::from(update);
                    let first = update && updates == 1;
                    let (store, release, sent) = (shared.clone(), released.clone(), sent.clone());
                    thread::spawn(move || {
                        if update {
                            let _ = sent.send(());
                        }
                        if (first && behaviour == Behaviour::HoldFirst)
                            || (update && behaviour == Behaviour::HoldAll)
                        {
                            while !release.load(Ordering::SeqCst) {
                                thread::sleep(Duration::from_millis(5));
                            }
                        }
                        let (mut status, step) = if first && behaviour == Behaviour::RefuseFirst {
                            (429, json!({}))
                        } else {
                            apply(&store, &head, &body)
                        };
                        if first && behaviour == Behaviour::LoseFirstAnswer {
                            status = 503;
                        }
                        store.lock().unwrap().answers.push(status);
                        let step = step.to_string();
                        let _ = write!(
                            client,
                            "HTTP/1.1 {status} Status\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{step}",
                            step.len()
                        );
                    });
                }
            });
            Self {
                api,
                store,
                arrived,
                release,
            }
        }

        fn step(&self, sequence: u64, gate: &str, status: StepStatus, text: &str) -> RunStep {
            self.api
                .append_step(
                    "run",
                    sequence,
                    gate,
                    status,
                    text,
                    Some(json!({"gate_id": gate})),
                )
                .unwrap()
                .unwrap()
        }

        fn arrived(&self) {
            self.arrived.recv_timeout(Duration::from_secs(3)).unwrap();
        }

        fn answered(&self, count: usize) -> Vec<u16> {
            let end = Instant::now() + Duration::from_secs(3);
            loop {
                let answers = self.store.lock().unwrap().answers.clone();
                if answers.len() >= count || Instant::now() > end {
                    return answers;
                }
                thread::sleep(Duration::from_millis(5));
            }
        }

        /// What the console lists first: the event with the highest sequence,
        /// as its status and summary.
        fn newest(&self) -> (String, String) {
            let store = self.store.lock().unwrap();
            let event = store
                .events
                .iter()
                .max_by_key(|event| event["sequence"].as_u64())
                .unwrap();
            let text = |key: &str| event["data"][key].as_str().unwrap().to_owned();
            (text("status"), text("summary"))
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

    fn apply(store: &Mutex<Store>, head: &str, body: &Value) -> (u16, Value) {
        let mut store = store.lock().unwrap();
        let (status, step, kind) = if head.starts_with("POST /agent-runs/run/steps ") {
            let mut step = body.clone();
            step["id"] = json!(format!("step-{}", store.steps.len()));
            step["row_version"] = json!(1);
            store.steps.push(step.clone());
            (201, step, "step.created")
        } else {
            let matches = |step: &&mut Value| {
                let (id, version) = (step["id"].as_str().unwrap(), &step["row_version"]);
                head.starts_with(&format!("PATCH /agent-runs/run/steps/{id} "))
                    && head
                        .to_ascii_lowercase()
                        .contains(&format!("if-match: \"agent-run-steps:{id}:{version}\""))
            };
            let Some(step) = store.steps.iter_mut().find(matches) else {
                return (412, json!({}));
            };
            for (key, value) in body.as_object().unwrap() {
                step[key] = value.clone();
            }
            step["row_version"] = json!(step["row_version"].as_i64().unwrap() + 1);
            (200, step.clone(), "step.updated")
        };
        let sequence = store.events.len() + 1;
        store
            .events
            .push(json!({"sequence": sequence, "event_type": kind, "data": step}));
        (status, step)
    }

    const TICK: Duration = Duration::from_millis(25);

    #[test]
    fn updates_replace_the_running_step_in_order() {
        let backend = Backend::start(Behaviour::Answer);
        let step = backend.step(1, "gate", StepStatus::Running, "Running quality gate");
        let progress = gate();
        progress.output().observe(b"==> Clippy\n");
        let live = progress.update_every(&backend.api, "run", step, TICK);
        for _ in 0..3 {
            backend.arrived();
        }
        backend.answered(4);
        drop(live);
        let store = backend.store.lock().unwrap();
        assert_eq!(store.steps.len(), 1);
        let step = &store.steps[0];
        assert_eq!(step["status"], "running");
        assert_eq!(step["title"], "Running quality gate");
        assert_eq!(step["metadata"]["gate_id"], "gate");
        assert_eq!(step["metadata"]["progress"]["attempt"], 1);
        assert!(step["metadata"]["progress"]["observed_at_unix"].as_u64() > Some(0));
        // Ending can overtake a fourth update, which is then refused.
        assert_eq!(store.answers[..4], [201, 200, 200, 200]);
        let first = store.events[1]["data"]["summary"].as_str().unwrap();
        assert!(first.starts_with("Quality gate at "), "{first}");
        assert!(first.contains(" UTC · 0s elapsed / 5400s limit · lint"));
    }

    #[test]
    fn an_update_held_up_past_the_result_and_into_the_next_gate_is_refused() {
        let backend = Backend::start(Behaviour::HoldFirst);
        let step = backend.step(1, "gate", StepStatus::Running, "Running quality gate");
        let live = gate().update_every(&backend.api, "run", step, TICK);
        backend.arrived();
        let ended = Instant::now();
        drop(live);
        assert!(ended.elapsed() < FENCE_WAIT, "ending waited on the update");
        assert_eq!(backend.newest().1, FENCED);

        backend.step(2, "gate", StepStatus::Failed, "gate failed");
        assert_eq!(backend.newest(), ("failed".into(), "gate failed".into()));
        backend.step(3, "next", StepStatus::Running, "Running the next gate");
        backend.release.store(true, Ordering::SeqCst);
        assert_eq!(backend.answered(5), [201, 200, 201, 201, 412]);
        assert_eq!(
            backend.newest(),
            ("running".into(), "Running the next gate".into())
        );
    }

    #[test]
    fn an_update_applied_without_an_answer_stays_before_the_result() {
        let backend = Backend::start(Behaviour::LoseFirstAnswer);
        let step = backend.step(1, "gate", StepStatus::Running, "Running quality gate");
        let live = gate().update_every(&backend.api, "run", step, Duration::from_millis(300));
        backend.arrived();
        backend.answered(2);
        drop(live);
        backend.step(2, "gate", StepStatus::Completed, "gate passed");
        assert_eq!(backend.answered(4), [201, 503, 412, 201]);
        assert_eq!(backend.newest(), ("completed".into(), "gate passed".into()));
    }

    #[test]
    fn updates_go_on_after_a_lost_answer_or_a_refusal() {
        for (behaviour, expected) in [
            (Behaviour::LoseFirstAnswer, vec![201, 503, 412, 200]),
            (Behaviour::RefuseFirst, vec![201, 429, 200]),
        ] {
            let backend = Backend::start(behaviour);
            let step = backend.step(1, "gate", StepStatus::Running, "Running quality gate");
            let live = gate().update_every(&backend.api, "run", step, TICK);
            let answers = backend.answered(expected.len());
            drop(live);
            assert_eq!(answers[..expected.len()], expected);
        }
    }

    #[test]
    fn a_server_that_stops_answering_holds_the_gate_up_only_briefly() {
        let backend = Backend::start(Behaviour::HoldAll);
        let step = backend.step(1, "gate", StepStatus::Running, "Running quality gate");
        let progress = gate();
        let live = progress.update_every(&backend.api, "run", step, TICK);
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
        assert!(ended.elapsed() < FENCE_WAIT + Duration::from_secs(1));
        backend.release.store(true, Ordering::SeqCst);
    }

    #[test]
    fn ending_sends_nothing_when_every_update_was_answered() {
        let backend = Backend::start(Behaviour::Answer);
        let step = backend.step(1, "gate", StepStatus::Running, "Running quality gate");
        drop(gate().start(&backend.api, "run", Some(step)));
        assert_eq!(backend.answered(1), [201]);
        assert!(gate().start(&backend.api, "run", None).is_none());
    }

    #[test]
    fn nothing_is_sent_once_the_gate_has_ended() {
        let backend = Backend::start(Behaviour::RefuseFirst);
        let step = backend.step(1, "gate", StepStatus::Running, "Running quality gate");
        let target = Target::new(&backend.api, "run", step);
        assert!(target.update("refused, so nothing is outstanding", json!({})));
        drop(LiveUpdates {
            stop: None,
            target: target.clone(),
        });
        assert!(!target.update("too late", json!({})));
        assert_eq!(backend.answered(2), [201, 429]);
    }

    #[test]
    fn times_of_day_are_utc() {
        assert_eq!(
            utc_time(Duration::from_secs(86_400 + 3_723)),
            "01:02:03 UTC"
        );
    }
}
