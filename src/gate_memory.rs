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

const SIGKILL: i32 = 9;

/// Whether a failed gate was killed for lack of memory rather than failing on
/// its code: the gate itself exited from SIGKILL (a signal, or the shell's
/// exit code 137), or its output shows a process killed that way, such as
/// `ld terminated with signal 9 [Killed]`, or an out-of-memory report.
pub(crate) fn killed_for_memory(signal: Option<i32>, code: Option<i32>, output: &str) -> bool {
    if signal == Some(SIGKILL) || code == Some(128 + SIGKILL) {
        return true;
    }
    let lowered = output.to_ascii_lowercase();
    const SIGNATURES: &[&str] = &[
        "signal 9",
        "signal: 9",
        "sigkill",
        "[killed]",
        "out of memory",
        "cannot allocate memory",
        "oom-kill",
        "oom_kill",
        "oom killer",
        "oomkilled",
    ];
    if SIGNATURES
        .iter()
        .any(|signature| lowered.contains(signature))
    {
        return true;
    }
    // A shell reports a killed child as `Killed` alone, or as
    // `bash: line 1: 1234 Killed  cargo test`. The word elsewhere (a test
    // named `process_killed`, "the job was killed by the user") is not it.
    output.lines().any(|line| {
        let words: Vec<&str> = line.split_whitespace().collect();
        words == ["Killed"]
            || words
                .windows(2)
                .any(|pair| pair[1] == "Killed" && pair[0].chars().all(|c| c.is_ascii_digit()))
    })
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
            Some(101),
            "process didn't exit successfully: `rustc ...` (signal: 9, SIGKILL: kill)"
        ));
        assert!(killed_for_memory(
            None,
            Some(1),
            "Memory cgroup out of memory: Killed process 4242 (ld)"
        ));
        assert!(killed_for_memory(
            None,
            Some(1),
            "bash: line 1:  4242 Killed                  cargo test"
        ));
        assert!(killed_for_memory(None, Some(1), "Compiling foo\nKilled\n"));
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
