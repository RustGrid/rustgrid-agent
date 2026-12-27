//! Best-effort gate telemetry. Only fixed labels and counts leave the readers.
use std::{
    sync::{Arc, LazyLock, Mutex, mpsc},
    thread,
    time::{Duration, Instant},
};

use crate::{api::RustGridClient, lifecycle::StepStatus};

#[derive(Default, Clone, Copy)]
struct Snapshot {
    last: Option<Instant>,
    stage: Option<&'static str>,
    tests: Option<(u32, u32)>,
    failed: u32,
}

impl Snapshot {
    fn line(&mut self, line: &str) {
        static ANSI: LazyLock<regex::Regex> =
            LazyLock::new(|| regex::Regex::new(r"\x1b\[[0-9;]*m").unwrap());
        static RESULT: LazyLock<regex::Regex> = LazyLock::new(|| {
            regex::Regex::new(r"^\s*(PASS|FAIL|TIMEOUT|LEAK|FLAKY|SKIP|XFAIL|XPASS)\s+[^()]*\(\s*([0-9]+)/([0-9]+)\)").unwrap()
        });
        let clean = ANSI.replace_all(line, "");
        if let Some(c) = RESULT.captures(&clean) {
            if let (Ok(done), Ok(total)) = (c[2].parse::<u32>(), c[3].parse::<u32>())
                && total > 0
                && done <= total
            {
                self.stage = Some("tests with coverage");
                self.tests = Some((done, total));
                if matches!(&c[1], "FAIL" | "TIMEOUT" | "XPASS") {
                    self.failed = self.failed.saturating_add(1);
                }
            }
            return;
        }
        let lower = clean.trim().to_ascii_lowercase();
        if let Some(rest) = lower.strip_prefix("starting ")
            && let Some((count, _)) = rest.split_once(" tests")
            && let Ok(total) = count.parse()
        {
            self.stage = Some("tests with coverage");
            self.tests = Some((0, total));
            self.failed = 0;
            return;
        }
        let label = lower.trim_start_matches(|c: char| !c.is_ascii_alphabetic());
        let label = label
            .strip_prefix("ci-gate")
            .unwrap_or(label)
            .trim_start_matches(|c: char| !c.is_ascii_alphabetic());
        let label = label
            .strip_prefix("running ")
            .or_else(|| label.strip_prefix("stage: "))
            .unwrap_or(label);
        let stage = match label.split([' ', ':', '.', '…']).next() {
            Some("format" | "formatting" | "fmt") => "format",
            Some("lint" | "linting" | "clippy") => "lint",
            _ if label.starts_with("tests with coverage") => "tests with coverage",
            _ if label.starts_with("cargo fmt") => "format",
            _ if label.starts_with("cargo clippy") => "lint",
            _ if label.starts_with("cargo llvm-cov") => "tests with coverage",
            _ => return,
        };
        self.stage = Some(stage);
    }

    fn message(self, elapsed: Duration, limit: Duration) -> String {
        let mut text = format!(
            "Quality gate · {}s elapsed / {}s limit",
            elapsed.as_secs(),
            limit.as_secs()
        );
        if let Some(stage) = self.stage {
            text.push_str(&format!(" · {stage}"));
        }
        if let Some((done, total)) = self.tests {
            text.push_str(&format!(
                " · {done}/{total} tests completed, {} failed",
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
                ..Snapshot::default()
            };
        }
        self.output.clone()
    }

    pub(crate) fn message(&self) -> String {
        let snapshot = *self.output.state.lock().unwrap_or_else(|e| e.into_inner());
        snapshot.message(self.started.elapsed(), self.limit)
    }

    // Dropping the sender ends the timer without waiting for an in-flight POST.
    // No event cursor, lease retry budget, or queue of stale reports is shared.
    pub(crate) fn start(&self, api: &RustGridClient, run: &str, gate: &str) -> mpsc::Sender<()> {
        self.report_every(api, run, gate, Duration::from_secs(55))
    }

    fn report_every(
        &self,
        api: &RustGridClient,
        run: &str,
        gate: &str,
        interval: Duration,
    ) -> mpsc::Sender<()> {
        let (stop, timer) = mpsc::channel();
        let api = api.clone().with_single_attempts();
        let (run, gate) = (run.to_owned(), gate.to_owned());
        let state = self.output.state.clone();
        let (started, limit) = (self.started, self.limit);
        let _ = thread::Builder::new()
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
                    let elapsed = started.elapsed();
                    let _ = api.append_step(
                        &run,
                        elapsed.as_secs(),
                        &gate,
                        StepStatus::Running,
                        &snapshot.message(elapsed, limit),
                        Some(serde_json::json!({"gate_id": gate})),
                    );
                }
            });
        stop
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::command::{self, ProcessOwner};
    use std::{
        io::{Read, Write},
        net::TcpListener,
        sync::atomic::AtomicBool,
    };

    fn gate() -> Progress {
        Progress::new(
            "cargo xtask ci-gate",
            Instant::now(),
            Duration::from_secs(5400),
        )
    }

    #[test]
    fn tracks_stages_and_split_nextest_results_without_raw_text() {
        let progress = gate();
        let mut output = progress.output();
        output.observe(b"==> Format\n");
        assert!(progress.message().contains("format"));
        output.observe(b"[ci-gate] lint\r");
        assert!(progress.message().contains("lint"));
        output.observe(b"Tests with coverage\nStarting 4397 tests across 80 binaries\n");
        assert!(progress.message().contains("0/4397"));
        output.observe(b"FAIL [0.01s] ( 875/4397) private-name\n\x1b[32mPASS\x1b[0m [0.02s] ( 87");
        output.observe(b"6/4397) private-name\n");
        let text = progress.message();
        assert!(text.contains("tests with coverage"));
        assert!(text.contains("876/4397 tests completed, 1 failed"));
        assert!(!text.contains("private-name"));
    }

    #[test]
    fn silent_and_unknown_output_only_report_timing() {
        let progress = gate();
        assert!(progress.message().contains("5400s limit · no output yet"));
        progress.output().observe(b"Compiling private-name 12/34\n");
        assert!(progress.message().contains("5400s limit · last output"));
        let other = Progress::new("make", Instant::now(), Duration::from_secs(60));
        other.output().observe(b"lint\nPASS [0.01s] (1/2)\n");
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
            "sh -c 'echo \"FAIL [1s] (2/3) case\" >&2; sleep 5'",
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

    #[test]
    fn failed_and_stalled_reports_do_not_hold_up_capture() {
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        let api = RustGridClient::for_tests(&format!("http://{}", server.local_addr().unwrap()));
        let progress = gate();
        let (sent, received) = mpsc::channel();
        thread::spawn(move || {
            for attempt in 0..2 {
                let (mut client, _) = server.accept().unwrap();
                let mut buf = [0; 4096];
                let n = client.read(&mut buf).unwrap();
                assert!(
                    String::from_utf8_lossy(&buf[..n]).starts_with("POST /agent-runs/run/steps")
                );
                if attempt == 0 {
                    client
                        .write_all(b"HTTP/1.1 500 Error\r\nContent-Length: 0\r\n\r\n")
                        .unwrap();
                } else {
                    sent.send(client).unwrap();
                }
            }
        });
        let timer = progress.report_every(&api, "run", "gate", Duration::from_millis(25));
        let stalled = received.recv_timeout(Duration::from_secs(3)).unwrap();
        let started = Instant::now();
        let result = capture(
            &progress,
            "sh -c 'echo original; exit 7'",
            Duration::from_secs(2),
        )
        .unwrap();
        drop(timer);
        assert!(started.elapsed() < Duration::from_secs(2));
        assert_eq!(result.status.code(), Some(7));
        assert_eq!(result.stdout.trim(), "original");
        drop(stalled);
    }
}
