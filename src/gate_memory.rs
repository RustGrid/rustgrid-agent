//! Quality gates killed for lack of memory, and build parallelism sized so
//! they are not.
//!
//! A linker or test process the kernel kills because the sandbox ran out of
//! memory is an infrastructure failure: no code change fixes it, so the agent
//! is never sent back to repair it. The gate is retried once with fewer build
//! jobs instead, and the run stops for an operator if that fails the same way.

/// Memory one build job needs to link a large Rust test binary with debug info.
pub(crate) const MEMORY_PER_BUILD_JOB: u64 = 5 * 1024 * 1024 * 1024 / 2;

/// The environment variable that bounds Cargo's parallel jobs.
pub(crate) const BUILD_JOBS_VARIABLE: &str = "CARGO_BUILD_JOBS";

/// The CPUs and memory a run's sandbox has.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SandboxResources {
    pub cpus: u16,
    pub memory_bytes: u64,
}

/// What came of the retry with fewer build jobs after a gate was killed for
/// lack of memory, when the run stops for it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OutOfMemoryRetry {
    /// No time was left to start it.
    NotRun,
    /// It ran with `build_jobs` and was killed for lack of memory too.
    KilledAgain { build_jobs: u64 },
    /// It ran with `build_jobs` and ran out of the gate's time.
    TimedOut { build_jobs: u64 },
}

impl OutOfMemoryRetry {
    /// `CARGO_BUILD_JOBS` on the retry, when one ran.
    pub fn build_jobs(self) -> Option<u64> {
        match self {
            Self::NotRun => None,
            Self::KilledAgain { build_jobs } | Self::TimedOut { build_jobs } => Some(build_jobs),
        }
    }

    /// `not_run`, `killed_again` or `timed_out`, for step details.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NotRun => "not_run",
            Self::KilledAgain { .. } => "killed_again",
            Self::TimedOut { .. } => "timed_out",
        }
    }

    /// What happened, after "quality gate `X` was killed for lack of memory".
    pub fn describe(self) -> String {
        match self {
            Self::NotRun => "; no time left to retry with fewer build jobs".to_owned(),
            Self::KilledAgain { build_jobs } => {
                format!(", again on a retry with {BUILD_JOBS_VARIABLE}={build_jobs}")
            }
            Self::TimedOut { build_jobs } => format!(
                "; the retry with {BUILD_JOBS_VARIABLE}={build_jobs} ran out of the gate's time"
            ),
        }
    }
}

const SIGKILL: i32 = 9;

/// Whether a failed gate was killed for lack of memory rather than failing on
/// its code: the gate itself exited from SIGKILL (a signal, or the shell's
/// exit code 137), or a line of its output is one of the reports a tool
/// writes when a process it ran was killed that way.
///
/// Only whole, tool-specific lines count. Test names (`cargo test` lists
/// every passing one, and this repository's own include `sigkill`), panic
/// messages and the source lines compilers quote may contain the same
/// words, and are not a kill.
pub(crate) fn killed_for_memory(signal: Option<i32>, code: Option<i32>, output: &str) -> bool {
    if signal == Some(SIGKILL) || code == Some(128 + SIGKILL) {
        return true;
    }
    let mut after_caused_by = false;
    output.lines().any(|raw_line| {
        let line = raw_line.trim();
        let killed = linker_killed(line)
            || cargo_child_killed(line, after_caused_by)
            || nextest_test_killed(line)
            || kernel_killed(line)
            || shell_killed(raw_line.trim_end());
        if !line.is_empty() {
            after_caused_by = line == "Caused by:";
        }
        killed
    })
}

/// gcc's driver, when the linker or compiler it ran was killed:
/// `collect2: fatal error: ld terminated with signal 9 [Killed]`, also as a
/// rustc `= note:` line, and `cc: fatal error: Killed signal terminated
/// program cc1`; clang's `clang: error: unable to execute command: Killed`.
fn linker_killed(line: &str) -> bool {
    let line = line.strip_prefix("= note: ").unwrap_or(line).trim_start();
    if let Some((driver, message)) = line.split_once(": fatal error: ")
        && !driver.contains(char::is_whitespace)
    {
        return (message.contains(" terminated with signal 9") && message.ends_with("[Killed]"))
            || message.starts_with("Killed signal terminated program ");
    }
    line.split_once(": error: unable to execute command: Killed")
        .is_some_and(|(driver, _)| !driver.contains(char::is_whitespace))
}

/// Cargo, when a process it ran (rustc, a build script, or a test binary,
/// which the kernel kills when the sandbox runs out of memory) died from
/// SIGKILL: `error: process didn't exit successfully: `…` (signal: 9,
/// SIGKILL: kill)`, or the same after a `Caused by:` line. rustc's
/// `error: linking with `cc` failed: signal: 9 (SIGKILL)` is the linker's.
/// A test whose own child was killed prints `signal: 9 (SIGKILL)` in its
/// panic message, on no such line.
fn cargo_child_killed(line: &str, after_caused_by: bool) -> bool {
    let process = line
        .strip_prefix("error: ")
        .or(after_caused_by.then_some(line))
        .and_then(|rest| rest.strip_prefix("process didn't exit successfully: `"));
    if process.is_some_and(|rest| rest.ends_with("` (signal: 9, SIGKILL: kill)")) {
        return true;
    }
    line.strip_prefix("error: linking with `")
        .is_some_and(|rest| {
            rest.contains("` failed: ")
                && (rest.ends_with("failed: signal: 9 (SIGKILL)")
                    || rest.ends_with("failed: signal: 9"))
        })
}

/// The kernel's OOM killer, as `dmesg` or the journal print it:
/// `Memory cgroup out of memory: Killed process 4242 (ld)`, alone or after a
/// `[ 12.345678]` timestamp or a journal `… kernel: ` prefix.
fn kernel_killed(line: &str) -> bool {
    [
        "Memory cgroup out of memory: Killed process ",
        "Out of memory: Killed process ",
    ]
    .iter()
    .any(|report| {
        line.find(report).is_some_and(|at| {
            let prefix = line[..at].trim_end();
            prefix.is_empty()
                || prefix.ends_with(" kernel:")
                || (prefix.starts_with('[') && prefix.ends_with(']') && !prefix[1..].contains('['))
        })
    })
}

/// cargo-nextest, which runs each test in its own process, when that process
/// died from SIGKILL: the status line `     SIGKILL [   0.007s] (2/2) crate::it
/// test_name` (also repeated in the summary) and, under its captured output,
/// `(test aborted with signal 9: SIGKILL)`. nextest's own timeouts show as
/// `TIMEOUT [...]` and are not a kill for memory.
fn nextest_test_killed(line: &str) -> bool {
    if line == "(test aborted with signal 9: SIGKILL)" {
        return true;
    }
    line.strip_prefix("SIGKILL [")
        .and_then(|rest| rest.split_once("s]"))
        .is_some_and(|(duration, _)| duration.trim().parse::<f64>().is_ok())
}

/// A shell reporting a killed child: `Killed` alone, or
/// `bash: line 1: 4242 Killed  cargo test` (a script's
/// `./gate.sh: line 3: 4242 Killed …`, or `4242 Killed …` from an interactive
/// shell). The word elsewhere (a test named `process_killed`, "the job was
/// Killed by the user") is not it. The shell writes at the start of the line:
/// an indented `Killed`, as in a test's captured output, is not it either.
fn shell_killed(line: &str) -> bool {
    if line.starts_with(char::is_whitespace) {
        return false;
    }
    let words: Vec<&str> = line.split_whitespace().collect();
    if words == ["Killed"] {
        return true;
    }
    let is_number = |word: &str| !word.is_empty() && word.chars().all(|c| c.is_ascii_digit());
    let Some(at) = words
        .windows(2)
        .position(|pair| pair[1] == "Killed" && is_number(pair[0]))
    else {
        return false;
    };
    match &words[..at] {
        [] => true,
        [.., shell, line_word, line_number] => {
            shell.ends_with(':')
                && *line_word == "line"
                && line_number.strip_suffix(':').is_some_and(is_number)
        }
        _ => false,
    }
}

/// Cargo build jobs whose links fit in the sandbox's memory: about
/// [`MEMORY_PER_BUILD_JOB`] each, at least one and no more than its CPUs.
pub(crate) fn build_jobs(resources: SandboxResources) -> u64 {
    (resources.memory_bytes / MEMORY_PER_BUILD_JOB).clamp(1, u64::from(resources.cpus.max(1)))
}

/// Build jobs for the retry after a gate was killed for lack of memory: half
/// the sandbox's CPUs, fewer than the jobs that ran out of memory when that
/// is possible, and at least one.
pub(crate) fn reduced_build_jobs(cpus: u16, previous_jobs: Option<u64>) -> u64 {
    let half = u64::from(cpus / 2);
    previous_jobs
        .map_or(half, |previous| half.min(previous.saturating_sub(1)))
        .max(1)
}

/// `8 GiB`, `1.5 GiB`, `512 MiB`.
pub(crate) fn format_memory(bytes: u64) -> String {
    const MIB: u64 = 1024 * 1024;
    const GIB: u64 = 1024 * MIB;
    if bytes >= GIB {
        let tenths = (bytes * 10 + GIB / 2) / GIB;
        if tenths.is_multiple_of(10) {
            format!("{} GiB", tenths / 10)
        } else {
            format!("{}.{} GiB", tenths / 10, tenths % 10)
        }
    } else {
        format!("{} MiB", bytes.div_ceil(MIB))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GIB: u64 = 1024 * 1024 * 1024;

    #[test]
    fn a_linker_killed_by_signal_9_is_out_of_memory() {
        let output = "error: linking with `cc` failed: exit status: 1\n  = note: collect2: fatal error: ld terminated with signal 9 [Killed]\n          compilation terminated.\nerror: could not compile `ticket-cmd` (test \"github_webhook_it\") due to 1 previous error\n";
        assert!(killed_for_memory(None, Some(101), output));
        assert!(killed_for_memory(
            None,
            Some(1),
            "collect2: fatal error: ld terminated with signal 9 [Killed]\ncompilation terminated.\n"
        ));
        assert!(killed_for_memory(
            None,
            Some(1),
            "cc: fatal error: Killed signal terminated program cc1\n"
        ));
        assert!(killed_for_memory(
            None,
            Some(1),
            "clang: error: unable to execute command: Killed\n"
        ));
        assert!(killed_for_memory(
            None,
            Some(101),
            "error: linking with `cc` failed: signal: 9 (SIGKILL)\n"
        ));
    }

    #[test]
    fn a_cargo_child_killed_by_sigkill_is_out_of_memory() {
        // rustc killed while compiling.
        let output = "   Compiling ticket-cmd v0.1.0\nerror: could not compile `ticket-cmd` (lib)\n\nCaused by:\n  process didn't exit successfully: `/home/agent/.rustup/toolchains/stable/bin/rustc --crate-name ticket_cmd` (signal: 9, SIGKILL: kill)\n";
        assert!(killed_for_memory(None, Some(101), output));
        // The test binary itself, killed by the kernel while it ran.
        let output = "running 12 tests\ntest a ... ok\nerror: test failed, to rerun pass `--lib`\n\nCaused by:\n  process didn't exit successfully: `/work/target/debug/deps/ticket_cmd-1a2b3c` (signal: 9, SIGKILL: kill)\n";
        assert!(killed_for_memory(None, Some(101), output));
        assert!(killed_for_memory(
            None,
            Some(101),
            "error: process didn't exit successfully: `/work/target/debug/build/foo-1/build-script-build` (signal: 9, SIGKILL: kill)\n"
        ));
    }

    #[test]
    fn a_kernel_or_shell_kill_report_is_out_of_memory() {
        assert!(killed_for_memory(
            None,
            Some(1),
            "Memory cgroup out of memory: Killed process 4242 (ld) total-vm:9000000kB"
        ));
        assert!(killed_for_memory(
            None,
            Some(1),
            "[ 1234.567890] Memory cgroup out of memory: Killed process 4242 (ld)"
        ));
        assert!(killed_for_memory(
            None,
            Some(1),
            "Dec 04 09:00:00 host kernel: Out of memory: Killed process 4242 (rustc)"
        ));
        assert!(killed_for_memory(
            None,
            Some(1),
            "bash: line 1:  4242 Killed                  cargo test"
        ));
        assert!(killed_for_memory(
            None,
            Some(1),
            "./scripts/gate.sh: line 3: 4242 Killed cargo test"
        ));
        assert!(killed_for_memory(None, Some(1), "4242 Killed cargo test"));
        assert!(killed_for_memory(None, Some(1), "Compiling foo\nKilled\n"));
    }

    /// Captured from cargo-nextest 0.9.120 (`--color never`) on a crate whose
    /// test SIGKILLs its own process; nextest exits with 100.
    const NEXTEST_SIGKILL: &str =
        "    Finished `test` profile [unoptimized + debuginfo] target(s) in 0.21s
────────────
 Nextest run ID a4e27011-593f-43ea-afa1-7317f090a0eb with nextest profile: default
    Starting 2 tests across 2 binaries
        PASS [   0.006s] (1/2) victim::it passes
     SIGKILL [   0.007s] (2/2) victim::it dies_by_sigkill
  stdout ───

    running 1 test

    (test aborted with signal 9: SIGKILL)

  Cancelling due to test failure:\x20
────────────
     Summary [   0.008s] 2 tests run: 1 passed, 1 failed, 0 skipped
     SIGKILL [   0.007s] (2/2) victim::it dies_by_sigkill
error: test run failed
";

    #[test]
    fn a_nextest_test_killed_by_sigkill_is_out_of_memory() {
        assert!(killed_for_memory(None, Some(100), NEXTEST_SIGKILL));
        // Either line alone is enough.
        let status_only: String = NEXTEST_SIGKILL
            .lines()
            .filter(|line| !line.contains("test aborted"))
            .map(|line| format!("{line}\n"))
            .collect();
        assert!(killed_for_memory(None, Some(100), &status_only));
        assert!(killed_for_memory(
            None,
            Some(100),
            "    (test aborted with signal 9: SIGKILL)\n"
        ));
        assert!(killed_for_memory(
            None,
            Some(100),
            "     SIGKILL [1234.567s] (9/9) backend::it a_slow_test\n"
        ));
    }

    #[test]
    fn nextest_failures_and_timeouts_are_not_out_of_memory() {
        let output = "    Starting 3 tests across 1 binary
        PASS [   0.006s] (1/3) gate::it a_gate_killed_by_sigkill_is_out_of_memory
     TIMEOUT [  60.003s] (2/3) gate::it hangs_forever
        FAIL [   0.010s] (3/3) gate::it asserts
  stdout ───

    running 1 test
    child exited with signal: 9 (SIGKILL)
    Killed
    test asserts ... FAILED

────────────
     Summary [  60.012s] 3 tests run: 1 passed, 2 failed, 0 skipped
error: test run failed
";
        assert!(!killed_for_memory(None, Some(100), output));
    }

    #[test]
    fn a_gate_process_killed_by_sigkill_is_out_of_memory() {
        assert!(killed_for_memory(Some(9), None, ""));
        // The sandbox's shell reports the same kill as exit code 137.
        assert!(killed_for_memory(None, Some(137), "running 12 tests\n"));
    }

    #[test]
    fn a_normal_test_failure_is_not_out_of_memory() {
        let output = "running 2 tests\ntest worker::process_killed_is_reported ... FAILED\ntest killed_jobs_are_retried ... ok\n\nfailures:\n---- worker::process_killed_is_reported stdout ----\nthread 'worker::process_killed_is_reported' panicked at src/worker.rs:10:5:\nassertion `left == right` failed: the job was Killed by the user\n\ntest result: FAILED. 1 passed; 1 failed\nerror: test failed, to rerun pass `--lib`\n";
        assert!(!killed_for_memory(None, Some(101), output));
        assert!(!killed_for_memory(Some(15), None, "terminated"));
        assert!(!killed_for_memory(
            None,
            Some(1),
            "error[E0308]: mismatched types"
        ));
    }

    /// The bug this guards against: this repository's own test names contain
    /// `sigkill` and `out_of_memory`, so every failing gate here looked killed.
    #[test]
    fn passing_test_names_about_kills_are_not_out_of_memory() {
        let output = "running 6 tests\n\
test gate_memory::tests::a_gate_process_killed_by_sigkill_is_out_of_memory ... ok\n\
test execution::tests::a_gate_killed_by_sigkill_or_a_linker_kill_is_out_of_memory ... ok\n\
test worker::oom_kill_is_reported ... ok\n\
test worker::oomkilled_pods_restart ... ok\n\
test worker::signal_9_is_handled ... ok\n\
test foo ... FAILED\n\
\n\
failures:\n\
\n\
---- foo stdout ----\n\
thread 'foo' panicked at src/lib.rs:3:5:\n\
assertion `left == right` failed\n  left: 1\n right: 2\n\
\n\
failures:\n    foo\n\
\n\
test result: FAILED. 5 passed; 1 failed; 0 ignored\n\
\n\
error: test failed, to rerun pass `--lib`\n";
        assert!(!killed_for_memory(None, Some(101), output));
    }

    #[test]
    fn a_test_that_kills_its_own_child_is_not_out_of_memory() {
        let output = "running 1 test\ntest supervisor::kills_a_stuck_child ... FAILED\n\nfailures:\n\n---- supervisor::kills_a_stuck_child stdout ----\nthread 'supervisor::kills_a_stuck_child' panicked at src/supervisor.rs:40:9:\nchild exited with signal: 9 (SIGKILL)\n\nfailures:\n    supervisor::kills_a_stuck_child\n\ntest result: FAILED. 0 passed; 1 failed\n\nerror: test failed, to rerun pass `--lib`\n";
        assert!(!killed_for_memory(None, Some(101), output));
        let output = "---- alloc::reports_enomem stdout ----\nthread 'alloc::reports_enomem' panicked at src/alloc.rs:12:5:\ncalled `Result::unwrap()` on an `Err` value: Os { code: 12, kind: OutOfMemory, message: \"Cannot allocate memory\" }\nCannot allocate memory (os error 12)\n[killed]\nout of memory\noom_kill\n";
        assert!(!killed_for_memory(None, Some(101), output));
    }

    #[test]
    fn compiler_snippets_quoting_kills_are_not_out_of_memory() {
        let output = "error[E0425]: cannot find value `SIGKIL` in module `Signal`\n  --> src/supervisor.rs:12:30\n   |\n12 |         kill(child, Signal::SIGKILL)?;\n   |                     ^^^^^^^^^^^^^^^\n13 |         bail!(\"out of memory\");\n14 |         \"ld terminated with signal 9 [Killed]\",\n15 |         \"Memory cgroup out of memory: Killed process 4242 (ld)\",\n16 |         \"  process didn't exit successfully: `x` (signal: 9, SIGKILL: kill)\",\n17 | 4242 Killed\n   |\nerror: could not compile `worker` (lib) due to 1 previous error\n";
        assert!(!killed_for_memory(None, Some(101), output));
        let output = "warning: unused variable: `oom_kill`\n --> src/lib.rs:2:9\n  |\n2 |     let oom_kill = \"Cannot allocate memory\";\n  |         ^^^^^^^^ help: if this is intentional, prefix it with an underscore: `_oom_kill`\nerror: process didn't exit successfully: `clippy-driver` (exit status: 101)\n";
        assert!(!killed_for_memory(None, Some(101), output));
        // A panic quoting cargo's line is not cargo's line.
        assert!(!killed_for_memory(
            None,
            Some(101),
            "thread 't' panicked at src/lib.rs:1:1:\nunexpected: process didn't exit successfully: `x` (signal: 9, SIGKILL: kill)\n"
        ));
    }

    #[test]
    fn build_jobs_fit_the_sandbox_memory() {
        let resources = |cpus, gib| SandboxResources {
            cpus,
            memory_bytes: gib * GIB,
        };
        assert_eq!(build_jobs(resources(4, 8)), 3);
        assert_eq!(build_jobs(resources(4, 16)), 4);
        assert_eq!(build_jobs(resources(8, 2)), 1);
        assert_eq!(build_jobs(resources(16, 20)), 8);
    }

    #[test]
    fn the_retry_uses_half_the_cpus_and_fewer_jobs() {
        assert_eq!(reduced_build_jobs(4, Some(3)), 2);
        assert_eq!(reduced_build_jobs(4, Some(2)), 1);
        assert_eq!(reduced_build_jobs(4, None), 2);
        assert_eq!(reduced_build_jobs(1, Some(1)), 1);
        assert_eq!(reduced_build_jobs(16, Some(8)), 7);
    }

    #[test]
    fn formats_memory_in_binary_units() {
        assert_eq!(format_memory(8 * GIB), "8 GiB");
        assert_eq!(format_memory(3 * GIB / 2), "1.5 GiB");
        assert_eq!(format_memory(512 * 1024 * 1024), "512 MiB");
    }
}
