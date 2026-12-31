//! The elastic time budget of a live run (AGENT-52).
//!
//! [`RunBudget`] connects the [`BudgetHandler`] from [`crate::time_budget`]
//! to a run: the reporter feeds it the run's phase, gate steps, failures,
//! token use and the agent's progress estimates; [`BudgetSampler`] samples
//! the run's diff and commits on the configured interval, and at least by
//! the handler's checkpoint time, and moves the [`RunDeadline`] the
//! supervisor stops the run at. When the handler winds the run down, the
//! sampler stops the execution and the runner checkpoints the work with
//! [`checkpoint_run`].

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::Read,
    path::PathBuf,
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use anyhow::{Result, bail};

use crate::{
    command,
    config::RepoConfig,
    git::Repo,
    github::GitHubClient,
    supervisor::RunDeadline,
    time_budget::{
        AgentEstimate, BudgetDecision, BudgetHandler, Checkpoint, CheckpointRequest,
        DecisionRecord, DurationHistory, ProgressSample, RuleConfig, RunPhase, TimeBudget,
        WindDownReason, parse_agent_estimate, parse_test_counts,
    },
};

/// Sampling interval when the configuration sets none.
pub const DEFAULT_SAMPLE_INTERVAL: Duration = Duration::from_secs(60);
/// Untracked files counted per sample, and bytes read from each.
const MAX_UNTRACKED_FILES: usize = 1_000;
const MAX_UNTRACKED_BYTES: u64 = 1024 * 1024;

/// Shortest time between two decisions, so an extension that moves the
/// checkpoint time does not call for another decision right away. Well under
/// the time a checkpoint leads the deadline.
const MIN_DECISION_GAP: Duration = Duration::from_secs(60);

/// The configured sampling interval; unset or zero is the default.
pub fn sample_interval(configured_seconds: Option<u64>) -> Duration {
    configured_seconds
        .filter(|seconds| *seconds > 0)
        .map(Duration::from_secs)
        .unwrap_or(DEFAULT_SAMPLE_INTERVAL)
}

/// Time since the run started; simulated in tests.
pub trait BudgetClock: Send + Sync {
    fn now(&self) -> Duration;
}

pub struct SystemClock {
    origin: Instant,
}

impl SystemClock {
    pub fn start() -> Self {
        Self {
            origin: Instant::now(),
        }
    }
}

impl BudgetClock for SystemClock {
    fn now(&self) -> Duration {
        self.origin.elapsed()
    }
}

/// The run's branch and clone, known once the branch is prepared: what is
/// sampled and what a checkpoint saves.
#[derive(Clone, Debug)]
pub struct WorkTarget {
    pub root: PathBuf,
    pub branch: String,
    pub base_branch: String,
    /// Paths that were dirty before the agent started.
    pub baseline: BTreeSet<String>,
    /// Remote head of the branch the run last saw, if it continues one.
    pub expected_remote: Option<String>,
}

struct RunningGate {
    step: String,
    started: Duration,
    expected: Option<Duration>,
    limit: Duration,
}

#[derive(Default)]
struct ProgressState {
    phase: Option<RunPhase>,
    phase_started: Duration,
    work: Option<WorkTarget>,
    error_signature: Option<String>,
    errors_seen: u64,
    /// Last test counts per gate step that reported any.
    tests: BTreeMap<String, (u64, u64)>,
    gate: Option<RunningGate>,
    gate_status: BTreeMap<String, String>,
    total_tokens: u64,
    agent_estimate: Option<AgentEstimate>,
}

struct History {
    path: PathBuf,
    repository: String,
}

pub struct RunBudget {
    clock: Box<dyn BudgetClock>,
    budget: TimeBudget,
    interval: Duration,
    handler: Mutex<BudgetHandler>,
    deadline: RunDeadline,
    history: Option<History>,
    state: Mutex<ProgressState>,
    last_sample: Mutex<Option<Duration>>,
    /// Extend and wind-down decisions not yet published as worker events.
    pending: Mutex<Vec<DecisionRecord>>,
    /// Why the handler wound the run down, and whether the run was still
    /// progressing then.
    wind_down: Mutex<Option<(WindDownReason, bool)>>,
    /// Set when the run's execution returned: no later decision stops it.
    finished: AtomicBool,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl RunBudget {
    pub fn new(
        clock: Box<dyn BudgetClock>,
        budget: TimeBudget,
        rules: RuleConfig,
        interval: Duration,
    ) -> Self {
        Self {
            clock,
            budget,
            interval,
            handler: Mutex::new(BudgetHandler::new(budget, rules)),
            deadline: RunDeadline::new(budget.soft, budget.ceiling),
            history: None,
            state: Mutex::default(),
            last_sample: Mutex::default(),
            pending: Mutex::default(),
            wind_down: Mutex::default(),
            finished: AtomicBool::new(false),
        }
    }

    /// Keeps gate-step durations of `repository` in the history at `path`.
    pub fn with_history(mut self, path: PathBuf, repository: &str) -> Self {
        self.history = Some(History {
            path,
            repository: repository.to_owned(),
        });
        self
    }

    pub fn now(&self) -> Duration {
        self.clock.now()
    }

    pub fn budget(&self) -> TimeBudget {
        self.budget
    }

    /// The moving deadline the supervisor stops the run at.
    pub fn deadline(&self) -> RunDeadline {
        self.deadline.clone()
    }

    /// Applied once the worker has classified the checked-out mission.
    /// Does not move the deadline or manufacture progress.
    pub fn set_coding_stall_after(&self, grace: Duration) {
        lock(&self.handler).set_coding_stall_after(grace);
    }

    pub fn set_phase(&self, phase: RunPhase) {
        let now = self.now();
        let mut state = lock(&self.state);
        if state.phase != Some(phase) {
            state.phase = Some(phase);
            state.phase_started = now;
        }
    }

    pub fn set_work(&self, work: WorkTarget) {
        lock(&self.state).work = Some(work);
    }

    pub fn set_expected_remote(&self, head: Option<String>) {
        if let Some(work) = lock(&self.state).work.as_mut() {
            work.expected_remote = head;
        }
    }

    pub fn work(&self) -> Option<WorkTarget> {
        lock(&self.state).work.clone()
    }

    /// One more failed gate or repair attempt, with its error signature.
    pub fn record_error(&self, signature: &str) {
        let mut state = lock(&self.state);
        state.errors_seen = state.errors_seen.saturating_add(1);
        state.error_signature = Some(signature.to_owned());
    }

    /// The run is no longer failing, for example its gates passed.
    pub fn clear_error(&self) {
        lock(&self.state).error_signature = None;
    }

    pub fn record_total_tokens(&self, total: u64) {
        lock(&self.state).total_tokens = total;
    }

    /// Keeps the agent's latest `RUSTGRID_PROGRESS:` estimate in `text`.
    pub fn record_agent_text(&self, text: &str) {
        if let Some(estimate) = parse_agent_estimate(text) {
            lock(&self.state).agent_estimate = Some(estimate);
        }
    }

    /// The command limit of a gate step: elastic from its duration history.
    pub fn elastic_gate_limit(&self, step: &str, configured: Duration) -> Duration {
        match &self.history {
            Some(history) => DurationHistory::load(&history.path).elastic_limit(
                &history.repository,
                step,
                configured,
                self.budget.ceiling,
            ),
            None => configured,
        }
    }

    /// A gate step started, with the command limit that ends it.
    pub fn gate_started(&self, step: &str, limit: Duration) {
        let expected = self.history.as_ref().and_then(|history| {
            DurationHistory::load(&history.path).expected(&history.repository, step)
        });
        let started = self.now();
        lock(&self.state).gate = Some(RunningGate {
            step: step.to_owned(),
            started,
            expected,
            limit,
        });
    }

    /// Ends a gate step: records its test counts, and its duration in the
    /// history when it passed. A failing gate often stops early, so its
    /// duration says nothing about how long the full gate takes. Output with
    /// no counts, or 0/0 (a compile failure), keeps the step's last counts, so
    /// it does not read as tests improving.
    pub fn gate_finished(&self, step: &str, duration: Duration, output: &str, passed: bool) {
        {
            let mut state = lock(&self.state);
            if state.gate.as_ref().is_some_and(|gate| gate.step == step) {
                state.gate = None;
            }
            if let Some(counts) = parse_test_counts(output).filter(|counts| *counts != (0, 0)) {
                state.tests.insert(step.to_owned(), counts);
            }
            let counts = state
                .tests
                .get(step)
                .map(|(passed, failed)| format!(" ({passed} passed, {failed} failed)"))
                .unwrap_or_default();
            let status = if passed { "passed" } else { "failed" };
            state
                .gate_status
                .insert(step.to_owned(), format!("{status}{counts}"));
        }
        if passed
            && let Some(history) = &self.history
            && let Err(error) = DurationHistory::update(&history.path, |durations| {
                durations.record(&history.repository, step, duration)
            })
        {
            eprintln!("[warning] could not record the duration of gate step {step}: {error:#}");
        }
    }

    /// Clears a gate step that ended without a result.
    pub fn gate_abandoned(&self, step: &str) {
        let mut state = lock(&self.state);
        if state.gate.as_ref().is_some_and(|gate| gate.step == step) {
            state.gate = None;
        }
    }

    /// Observes the run now. Preparation and publication (waiting for CI)
    /// count as a running step with no measured duration: their own limits
    /// bound them, and the agent's work is what stalls.
    pub fn sample(&self) -> ProgressSample {
        let work = lock(&self.state).work.clone();
        let snapshot = work.as_ref().map(work_snapshot).unwrap_or_default();
        let now = self.now();
        let state = lock(&self.state);
        let (gate_elapsed, gate_expected, gate_limit) = match &state.gate {
            Some(gate) => (
                Some(now.saturating_sub(gate.started)),
                gate.expected,
                Some(gate.limit),
            ),
            None if matches!(state.phase, Some(RunPhase::Planning | RunPhase::Publishing)) => {
                (Some(now.saturating_sub(state.phase_started)), None, None)
            }
            None => (None, None, None),
        };
        let (tests_passed, tests_failed) = state
            .tests
            .values()
            .fold((0u64, 0u64), |(passed, failed), (p, f)| {
                (passed.saturating_add(*p), failed.saturating_add(*f))
            });
        ProgressSample {
            at: now,
            phase: state.phase,
            phase_started: state.phase.map(|_| state.phase_started),
            diff_lines: snapshot.diff_lines,
            changed_files: snapshot.changed_files,
            commits: snapshot.commits,
            tests_passed,
            tests_failed,
            error_signature: state.error_signature.clone(),
            errors_seen: state.errors_seen,
            gate_elapsed,
            gate_expected,
            gate_limit,
            total_tokens: state.total_tokens,
            agent_estimate: state.agent_estimate.clone(),
        }
    }

    /// Feeds a sample to the handler and moves the deadline. Extend and
    /// wind-down decisions are logged and kept for the run's activity.
    pub fn observe(&self, sample: ProgressSample) -> DecisionRecord {
        let record = lock(&self.handler).observe(sample);
        *lock(&self.last_sample) = Some(record.at);
        self.deadline.set(record.deadline);
        match &record.decision {
            BudgetDecision::Continue => {}
            BudgetDecision::Extend { reason, .. } => {
                eprintln!(
                    "[ notice] time budget: {reason}; deadline now {} min",
                    record.deadline.as_secs() / 60
                );
                lock(&self.pending).push(record.clone());
            }
            BudgetDecision::WindDown { reason } => {
                eprintln!(
                    "[warning] time budget: winding the run down ({})",
                    reason.as_str()
                );
                if !self.finished.load(Ordering::SeqCst) {
                    lock(&self.wind_down).get_or_insert((*reason, record.progressing));
                }
                lock(&self.pending).push(record.clone());
            }
        }
        record
    }

    /// Whether a sample is due: the interval passed since the last one, or
    /// the handler's checkpoint time arrived since, so a long interval
    /// cannot carry the run past its ceiling between samples. Never twice
    /// within one interval, or within a minute of a longer one.
    pub fn due(&self) -> bool {
        let now = self.now();
        let checkpoint_at = lock(&self.handler).checkpoint_at();
        match *lock(&self.last_sample) {
            None => true,
            Some(last) => {
                let since = now.saturating_sub(last);
                since >= self.interval
                    || (last < checkpoint_at && checkpoint_at <= now && since >= MIN_DECISION_GAP)
            }
        }
    }

    /// Samples and decides when a sample is due and the run is still going.
    pub fn tick(&self) -> Option<DecisionRecord> {
        if self.finished.load(Ordering::SeqCst) || self.wind_down_reason().is_some() || !self.due()
        {
            return None;
        }
        Some(self.observe(self.sample()))
    }

    /// The run's execution returned; later decisions no longer stop it.
    pub fn finish(&self) {
        self.finished.store(true, Ordering::SeqCst);
    }

    pub fn wind_down_reason(&self) -> Option<WindDownReason> {
        lock(&self.wind_down).map(|(reason, _)| reason)
    }

    /// Whether the run was still progressing when it was wound down.
    pub fn wound_down_progressing(&self) -> bool {
        lock(&self.wind_down).is_some_and(|(_, progressing)| progressing)
    }

    pub fn take_decisions(&self) -> Vec<DecisionRecord> {
        std::mem::take(&mut *lock(&self.pending))
    }

    /// What is done, what is left and the gate status, for the checkpoint's
    /// pull request.
    pub(crate) fn checkpoint_summary(&self) -> (String, String, String) {
        let sample = self.sample();
        let state = lock(&self.state);
        let estimate = state.agent_estimate.as_ref();
        let mut done = format!(
            "{} changed line(s) in {} file(s), {} commit(s) on the branch.",
            sample.diff_lines, sample.changed_files, sample.commits
        );
        if let Some(percent) = estimate.and_then(|estimate| estimate.done_percent) {
            done.push_str(&format!(" The agent estimated {percent:.0}% done."));
        }
        let mut remaining = match estimate.and_then(|estimate| estimate.remaining_minutes) {
            Some(minutes) => format!("The agent estimated {minutes:.0} more minute(s)."),
            None => "The agent gave no estimate of the remaining work.".to_owned(),
        };
        for blocker in estimate
            .map(|estimate| estimate.blockers.as_slice())
            .unwrap_or_default()
        {
            remaining.push_str(&format!("\n- {blocker}"));
        }
        let gate = if state.gate_status.is_empty() {
            "No quality gate finished before the checkpoint.".to_owned()
        } else {
            state
                .gate_status
                .iter()
                .map(|(step, status)| format!("- `{step}`: {status}"))
                .collect::<Vec<_>>()
                .join("\n")
        };
        (done, remaining, gate)
    }
}

#[derive(Default)]
struct WorkSnapshot {
    diff_lines: u64,
    changed_files: u64,
    commits: u64,
}

/// The run's diff against the base branch, including uncommitted and
/// untracked work but not the paths that were dirty before the agent
/// started, and its commits beyond the base.
fn work_snapshot(work: &WorkTarget) -> WorkSnapshot {
    let base = format!("refs/remotes/origin/{}", work.base_branch);
    let mut snapshot = WorkSnapshot::default();
    if let Ok(numstat) = command::checked(
        "git",
        [
            "diff",
            "--numstat",
            "--no-ext-diff",
            "--no-renames",
            &base,
            "--",
        ],
        &work.root,
    ) {
        for line in numstat.lines() {
            let mut fields = line.splitn(3, '\t');
            let (Some(added), Some(deleted), Some(path)) =
                (fields.next(), fields.next(), fields.next())
            else {
                continue;
            };
            if work.baseline.contains(path) {
                continue;
            }
            let count = |field: &str| field.parse::<u64>().unwrap_or(0);
            snapshot.diff_lines = snapshot
                .diff_lines
                .saturating_add(count(added).saturating_add(count(deleted)));
            snapshot.changed_files += 1;
        }
    }
    if let Ok(untracked) = command::checked(
        "git",
        ["ls-files", "--others", "--exclude-standard"],
        &work.root,
    ) {
        for path in untracked
            .lines()
            .filter(|path| !path.is_empty() && !work.baseline.contains(*path))
            .take(MAX_UNTRACKED_FILES)
        {
            snapshot.changed_files += 1;
            let mut bytes = Vec::new();
            if let Ok(file) = fs::File::open(work.root.join(path)) {
                let _ = file.take(MAX_UNTRACKED_BYTES).read_to_end(&mut bytes);
            }
            let lines = bytes.iter().filter(|byte| **byte == b'\n').count() as u64;
            snapshot.diff_lines = snapshot.diff_lines.saturating_add(lines.max(1));
        }
    }
    snapshot.commits = command::checked(
        "git",
        ["rev-list", "--count", &format!("{base}..HEAD")],
        &work.root,
    )
    .ok()
    .and_then(|count| count.parse().ok())
    .unwrap_or(0);
    snapshot
}

/// Samples a run on its interval in the background. A wind-down decision
/// stops the run's execution, so the runner can checkpoint it.
pub struct BudgetSampler {
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl BudgetSampler {
    pub fn start(budget: Arc<RunBudget>, running: Arc<AtomicBool>) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = Arc::clone(&stop);
        let handle = thread::spawn(move || {
            while !thread_stop.load(Ordering::SeqCst) {
                if let Some(record) = budget.tick()
                    && matches!(record.decision, BudgetDecision::WindDown { .. })
                    && budget.wind_down_reason().is_some()
                {
                    running.store(false, Ordering::SeqCst);
                    break;
                }
                thread::sleep(Duration::from_millis(250));
            }
        });
        Self {
            stop,
            handle: Some(handle),
        }
    }
}

impl Drop for BudgetSampler {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

/// Where a checkpoint is published.
pub struct CheckpointTarget<'a> {
    pub github: &'a GitHubClient,
    pub repo_config: &'a RepoConfig,
    pub github_token: &'a str,
    pub web_base_url: &'a str,
    pub ticket_key: &'a str,
    pub ticket_title: &'a str,
}

/// A checkpoint that was saved, with the summary its pull request carries.
#[derive(Clone, Debug)]
pub struct CheckpointOutcome {
    pub branch: String,
    pub checkpoint: Checkpoint,
    pub done: String,
    pub remaining: String,
    pub gate_status: String,
}

/// Checkpoints a run the budget wound down: a `WIP` commit without the
/// baseline-dirty paths and secrets, a push to the run's branch, and a draft
/// pull request (or the open one updated).
pub fn checkpoint_run(
    budget: &RunBudget,
    reason: WindDownReason,
    target: &CheckpointTarget<'_>,
) -> Result<CheckpointOutcome> {
    let Some(work) = budget.work() else {
        bail!("nothing to checkpoint: the run stopped before its branch was prepared");
    };
    let (done, remaining, gate_status) = budget.checkpoint_summary();
    let repo = Repo {
        root: work.root.clone(),
    };
    let checkpoint = crate::time_budget::checkpoint(
        &repo,
        target.github,
        target.repo_config,
        &CheckpointRequest {
            ticket_key: target.ticket_key,
            ticket_title: target.ticket_title,
            branch: &work.branch,
            default_branch: &work.base_branch,
            baseline: &work.baseline,
            expected_remote: work.expected_remote.as_deref(),
            reason,
            done: &done,
            remaining: &remaining,
            gate_status: &gate_status,
        },
        target.github_token,
        target.web_base_url,
    )?;
    Ok(CheckpointOutcome {
        branch: work.branch,
        checkpoint,
        done,
        remaining,
        gate_status,
    })
}

#[cfg(test)]
mod tests {
    use std::{path::Path, sync::atomic::AtomicU64};

    use super::*;
    use crate::github::test_support::{http_response, scripted_github};

    const MIN: u64 = 60;

    fn minutes(value: u64) -> Duration {
        Duration::from_secs(value * MIN)
    }

    /// A simulated clock the test moves by hand.
    #[derive(Clone, Default)]
    struct ManualClock(Arc<AtomicU64>);

    impl ManualClock {
        fn set(&self, at: Duration) {
            self.0.store(at.as_secs(), Ordering::SeqCst);
        }
    }

    impl BudgetClock for ManualClock {
        fn now(&self) -> Duration {
            Duration::from_secs(self.0.load(Ordering::SeqCst))
        }
    }

    fn git(root: &Path, args: &[&str]) -> String {
        command::checked("git", args, root).unwrap()
    }

    /// A bare remote with one commit on `main`, and the run's clone on
    /// branch `agent/rg-1-fix`.
    fn run_clone(directory: &Path) -> (PathBuf, PathBuf) {
        let remote = directory.join("remote.git");
        let clone = directory.join("clone");
        git(
            directory,
            &[
                "init",
                "--quiet",
                "--bare",
                "--initial-branch=main",
                remote.to_str().unwrap(),
            ],
        );
        git(
            directory,
            &[
                "clone",
                "--quiet",
                remote.to_str().unwrap(),
                clone.to_str().unwrap(),
            ],
        );
        git(&clone, &["config", "user.email", "agent@example.com"]);
        git(&clone, &["config", "user.name", "Agent Test"]);
        git(&clone, &["switch", "--quiet", "-c", "main"]);
        fs::write(clone.join("file.txt"), "base\n").unwrap();
        git(&clone, &["add", "--all"]);
        git(&clone, &["commit", "--quiet", "-m", "base"]);
        git(&clone, &["push", "--quiet", "origin", "main"]);
        git(&clone, &["switch", "--quiet", "-c", "agent/rg-1-fix"]);
        (clone, remote)
    }

    fn run_budget(clock: &ManualClock, soft: u64, ceiling: u64, interval: u64) -> RunBudget {
        RunBudget::new(
            Box::new(clock.clone()),
            TimeBudget {
                soft: minutes(soft),
                ceiling: minutes(ceiling),
                step: minutes(15),
                max_total_tokens: None,
            },
            RuleConfig::default(),
            minutes(interval),
        )
    }

    fn work(root: &Path, baseline: BTreeSet<String>) -> WorkTarget {
        WorkTarget {
            root: root.to_path_buf(),
            branch: "agent/rg-1-fix".into(),
            base_branch: "main".into(),
            baseline,
            expected_remote: None,
        }
    }

    #[test]
    fn a_progressing_run_is_extended_past_its_run_timeout_and_finishes_within_the_ceiling() {
        let directory = tempfile::tempdir().unwrap();
        let (clone, _remote) = run_clone(directory.path());
        let clock = ManualClock::default();
        let budget = run_budget(&clock, 60, 120, 5);
        budget.set_work(work(&clone, BTreeSet::new()));
        budget.set_phase(RunPhase::Implementing);
        let deadline = budget.deadline();

        // A fake agent that writes ten more lines every five minutes and
        // finishes after 80 minutes, past the 60-minute run timeout.
        let mut finished_at = None;
        for at in (0..=120).step_by(5) {
            clock.set(minutes(at));
            assert!(
                minutes(at) < deadline.current(),
                "the supervisor would have stopped the run at {at} min"
            );
            if at == 80 {
                finished_at = Some(at);
                break;
            }
            let lines = (0..(at + 1) * 10)
                .map(|line| format!("line {line}\n"))
                .collect::<String>();
            fs::write(clone.join("work.txt"), lines).unwrap();
            if at % 20 == 0 {
                git(&clone, &["add", "--all"]);
                git(&clone, &["commit", "--quiet", "-m", "progress"]);
            }
            let record = budget.tick().expect("a sample is due every interval");
            assert!(
                !matches!(record.decision, BudgetDecision::WindDown { .. }),
                "{record:?}"
            );
        }

        assert_eq!(finished_at, Some(80));
        assert!(deadline.current() > minutes(80));
        assert!(deadline.current() <= minutes(120));
        assert_eq!(budget.wind_down_reason(), None);
        let decisions = budget.take_decisions();
        assert!(decisions.len() >= 2, "{decisions:?}");
        assert!(decisions.iter().all(|record| matches!(
            &record.decision,
            BudgetDecision::Extend { reason, .. } if reason.contains("diff grew")
        )));
        assert!(decisions.iter().all(|record| record.sample.diff_lines > 0));
        assert!(budget.take_decisions().is_empty(), "published once");
    }

    #[test]
    fn small_mission_phase_transition_preserves_original_stall_window() {
        let clock = ManualClock::default();
        let budget = run_budget(&clock, 210, 210, 1);
        budget.set_phase(RunPhase::Implementing);
        budget.observe(budget.sample());
        clock.set(minutes(19));
        budget.set_phase(RunPhase::Repair);
        assert_eq!(
            budget.observe(budget.sample()).decision,
            BudgetDecision::Continue
        );
        clock.set(minutes(20));
        assert_eq!(
            budget.observe(budget.sample()).decision,
            BudgetDecision::WindDown {
                reason: WindDownReason::Stalled
            }
        );
    }

    #[test]
    fn substantive_coding_has_a_full_hour_from_worker_phase_entry_without_fake_progress() {
        let clock = ManualClock::default();
        let budget = run_budget(&clock, 210, 210, 1);
        budget.set_phase(RunPhase::Planning);
        budget.observe(budget.sample());
        budget.set_coding_stall_after(crate::mission::LONG_CODING_GRACE);
        // The observed run planned for 6m23s and was stopped at 26m23s.
        let started = Duration::from_secs(6 * 60 + 23);
        clock.set(started);
        budget.set_phase(RunPhase::Implementing);
        for elapsed in [
            Duration::from_secs(20 * 60),
            Duration::from_secs(60 * 60 - 1),
        ] {
            clock.set(started + elapsed);
            // Agent percentages, token activity and repeated phase reports
            // are not worker-observed repository or test progress.
            budget.record_agent_text(r#"RUSTGRID_PROGRESS: {"phase":"implementing","done_percent":90,"remaining_minutes":5}"#);
            budget.record_total_tokens(elapsed.as_secs());
            budget.set_phase(RunPhase::Implementing);
            let record = budget.observe(budget.sample());
            assert_eq!(record.decision, BudgetDecision::Continue);
            assert!(!record.progressing);
        }
        clock.set(started + crate::mission::LONG_CODING_GRACE);
        assert_eq!(
            budget.observe(budget.sample()).decision,
            BudgetDecision::WindDown {
                reason: WindDownReason::Stalled
            }
        );
        assert_eq!(budget.deadline().current(), minutes(210));
    }

    #[test]
    fn substantive_repair_gets_its_own_hour_after_a_cold_long_gate() {
        let clock = ManualClock::default();
        let budget = run_budget(&clock, 210, 210, 1);
        budget.set_coding_stall_after(crate::mission::LONG_CODING_GRACE);
        budget.set_phase(RunPhase::Implementing);
        budget.observe(budget.sample());
        clock.set(minutes(10));
        budget.set_phase(RunPhase::Gate);
        // Cold tool/database preparation can precede gate_started. It gets
        // a bounded phase grace too, not the old 20-minute coding stall.
        clock.set(minutes(40));
        let preparing = budget.observe(budget.sample());
        assert_eq!(preparing.decision, BudgetDecision::Continue);
        assert!(!preparing.progressing);
        budget.gate_started("backend", minutes(90));
        clock.set(minutes(80));
        let record = budget.observe(budget.sample());
        assert!(record.progressing, "cold build within signed gate limit");
        assert_eq!(record.decision, BudgetDecision::Continue);
        // No sample between the last gate poll and repair entry.
        clock.set(minutes(90));
        budget.gate_finished("backend", minutes(50), "", false);
        budget.set_phase(RunPhase::Repair);
        clock.set(minutes(149));
        assert_eq!(
            budget.observe(budget.sample()).decision,
            BudgetDecision::Continue
        );
        clock.set(minutes(150));
        assert_eq!(
            budget.observe(budget.sample()).decision,
            BudgetDecision::WindDown {
                reason: WindDownReason::Stalled
            }
        );
    }

    #[test]
    fn coding_grace_never_overrides_short_deadlines_token_caps_or_looping() {
        let clock = ManualClock::default();
        let short = run_budget(&clock, 30, 30, 1);
        short.set_coding_stall_after(crate::mission::LONG_CODING_GRACE);
        short.set_phase(RunPhase::Implementing);
        short.observe(short.sample());
        clock.set(minutes(21));
        assert_eq!(
            short.observe(short.sample()).decision,
            BudgetDecision::WindDown {
                reason: WindDownReason::HardCeiling
            }
        );

        let clock = ManualClock::default();
        let capped = RunBudget::new(
            Box::new(clock.clone()),
            TimeBudget {
                soft: minutes(210),
                ceiling: minutes(210),
                step: minutes(15),
                max_total_tokens: Some(100),
            },
            RuleConfig::default(),
            minutes(1),
        );
        capped.set_coding_stall_after(crate::mission::LONG_CODING_GRACE);
        capped.set_phase(RunPhase::Implementing);
        capped.record_total_tokens(100);
        assert_eq!(
            capped.observe(capped.sample()).decision,
            BudgetDecision::WindDown {
                reason: WindDownReason::CostCeiling
            }
        );

        let clock = ManualClock::default();
        let looping = run_budget(&clock, 210, 210, 1);
        looping.set_coding_stall_after(crate::mission::LONG_CODING_GRACE);
        looping.set_phase(RunPhase::Repair);
        for at in 0..3 {
            clock.set(minutes(at));
            looping.record_error("same-error");
            let decision = looping.observe(looping.sample()).decision;
            if at < 2 {
                assert_eq!(decision, BudgetDecision::Continue);
            } else {
                assert_eq!(
                    decision,
                    BudgetDecision::WindDown {
                        reason: WindDownReason::Looping
                    }
                );
            }
        }
    }

    #[test]
    fn a_stalled_run_stops_early_with_a_checkpoint_and_a_draft_pull_request() {
        let directory = tempfile::tempdir().unwrap();
        let (clone, remote) = run_clone(directory.path());
        fs::write(clone.join("operator-notes.txt"), "mine\n").unwrap();
        let baseline = Repo {
            root: clone.clone(),
        }
        .dirty_paths()
        .unwrap();
        let clock = ManualClock::default();
        let budget = Arc::new(run_budget(&clock, 60, 180, 5));
        budget.set_work(work(&clone, baseline));
        budget.set_phase(RunPhase::Implementing);
        fs::write(clone.join("file.txt"), "half done\n").unwrap();
        fs::write(clone.join(".env"), "TOKEN=secret\n").unwrap();
        let running = Arc::new(AtomicBool::new(true));
        let sampler = BudgetSampler::start(Arc::clone(&budget), Arc::clone(&running));
        wait_for(|| lock(&budget.last_sample).is_some());

        // Nothing changes for 25 minutes, well before the 60-minute timeout.
        clock.set(minutes(25));
        wait_for(|| !running.load(Ordering::SeqCst));
        drop(sampler);
        assert_eq!(budget.wind_down_reason(), Some(WindDownReason::Stalled));
        assert!(!budget.wound_down_progressing());
        assert!(budget.deadline().current() <= minutes(60));
        let decisions = budget.take_decisions();
        assert!(matches!(
            decisions.last().map(|record| &record.decision),
            Some(BudgetDecision::WindDown {
                reason: WindDownReason::Stalled
            })
        ));

        let Some((url, requests)) = scripted_github(vec![
            http_response("200 OK", "", "[]"),
            http_response(
                "201 Created",
                "",
                r#"{"number":9,"html_url":"https://github.com/o/r/pull/9","draft":true}"#,
            ),
        ]) else {
            return;
        };
        let github = GitHubClient::new("token", &url).unwrap();
        let CheckpointOutcome {
            branch, checkpoint, ..
        } = checkpoint_run(
            &budget,
            WindDownReason::Stalled,
            &CheckpointTarget {
                github: &github,
                repo_config: &RepoConfig {
                    owner: "o".into(),
                    name: "r".into(),
                },
                github_token: "token",
                web_base_url: "https://github.com",
                ticket_key: "RG-1",
                ticket_title: "Fix",
            },
        )
        .unwrap();

        assert_eq!(
            checkpoint.failure_message(&branch),
            "timed out with checkpoint: agent/rg-1-fix https://github.com/o/r/pull/9"
        );
        assert_eq!(
            git(&remote, &["log", "-1", "--format=%s", "agent/rg-1-fix"]),
            "WIP: RG-1 checkpoint"
        );
        let files = git(&remote, &["ls-tree", "-r", "--name-only", "agent/rg-1-fix"]);
        assert_eq!(files, "file.txt", "no baseline-dirty path or secret");
        let requests = requests.try_iter().collect::<Vec<_>>();
        assert!(requests[1].starts_with("POST /api/v3/repos/o/r/pulls "));
    }

    #[test]
    fn a_run_progressing_at_its_ceiling_winds_down_as_progressing_and_may_continue() {
        let directory = tempfile::tempdir().unwrap();
        let (clone, _remote) = run_clone(directory.path());
        let clock = ManualClock::default();
        let budget = run_budget(&clock, 60, 60, 5);
        budget.set_work(work(&clone, BTreeSet::new()));
        budget.set_phase(RunPhase::Implementing);

        let mut wound_down_at = None;
        for at in (0..=60).step_by(5) {
            clock.set(minutes(at));
            let lines = (0..(at + 1) * 10)
                .map(|line| format!("line {line}\n"))
                .collect::<String>();
            fs::write(clone.join("work.txt"), lines).unwrap();
            if let Some(record) = budget.tick()
                && matches!(record.decision, BudgetDecision::WindDown { .. })
            {
                wound_down_at = Some(at);
                break;
            }
        }

        let at = wound_down_at.expect("the run winds down before its ceiling");
        assert!(minutes(at) < minutes(60));
        assert_eq!(budget.wind_down_reason(), Some(WindDownReason::HardCeiling));
        assert!(budget.wound_down_progressing());
        let decision = crate::continuation::decide(&crate::continuation::ContinuationInputs {
            reason: WindDownReason::HardCeiling,
            progressing: budget.wound_down_progressing(),
            checkpointed: true,
            lease_lost: false,
            stopping: false,
            policy_stop: false,
            single_run: false,
            lineage_index: 0,
            max_continuations: 3,
        });
        assert_eq!(
            decision,
            crate::continuation::ContinuationDecision::Continue { index: 1 }
        );
    }

    #[test]
    fn a_compile_failure_carries_the_last_test_counts_forward() {
        let clock = ManualClock::default();
        let budget = run_budget(&clock, 60, 180, 5);
        budget.gate_started("test", minutes(30));
        budget.gate_finished(
            "test",
            minutes(2),
            "test result: FAILED. 5 passed; 2 failed;",
            false,
        );
        budget.gate_finished("test", minutes(1), "error[E0308]: mismatched types", false);
        budget.gate_finished(
            "test",
            minutes(1),
            "test result: ok. 0 passed; 0 failed;",
            false,
        );
        let sample = budget.sample();
        assert_eq!((sample.tests_passed, sample.tests_failed), (5, 2));
        assert_eq!(sample.gate_elapsed, None);
    }

    #[test]
    fn gate_steps_use_elastic_limits_and_record_their_durations() {
        let directory = tempfile::tempdir().unwrap();
        let path = DurationHistory::path(directory.path());
        let clock = ManualClock::default();
        let budget = run_budget(&clock, 60, 240, 5).with_history(path.clone(), "o/r");
        let configured = minutes(10);
        assert_eq!(
            budget.elastic_gate_limit("test", configured),
            minutes(30),
            "cold cache"
        );
        budget.gate_started("test", minutes(30));
        clock.set(minutes(3));
        let running = budget.sample();
        assert_eq!(running.gate_elapsed, Some(minutes(3)));
        assert_eq!(running.gate_expected, None);
        assert_eq!(running.gate_limit, Some(minutes(30)));
        budget.gate_finished("test", minutes(30), "", true);
        assert_eq!(
            DurationHistory::load(&path).p90("o/r", "test"),
            Some(minutes(30))
        );
        assert_eq!(budget.sample().gate_limit, None, "the gate ended");
        for _ in 1..crate::time_budget::HISTORY_MIN_SAMPLES {
            budget.gate_finished("test", minutes(30), "", true);
        }
        assert_eq!(budget.elastic_gate_limit("test", configured), minutes(45));
        budget.gate_started("test", minutes(30));
        assert_eq!(budget.sample().gate_expected, Some(minutes(30)));
    }

    #[test]
    fn only_passing_gates_are_recorded_in_the_duration_history() {
        let directory = tempfile::tempdir().unwrap();
        let path = DurationHistory::path(directory.path());
        let clock = ManualClock::default();
        let budget = run_budget(&clock, 60, 240, 5).with_history(path.clone(), "o/r");
        // Failures that stop the gate early say nothing about a full gate.
        for seconds in [15, 0, 17] {
            budget.gate_started("repository_gate", minutes(30));
            budget.gate_finished(
                "repository_gate",
                Duration::from_secs(seconds),
                "docs-check failed",
                false,
            );
        }
        assert_eq!(
            DurationHistory::load(&path).p90("o/r", "repository_gate"),
            None
        );
        budget.gate_started("repository_gate", minutes(30));
        budget.gate_finished("repository_gate", minutes(20), "", true);
        assert_eq!(
            DurationHistory::load(&path).p90("o/r", "repository_gate"),
            Some(minutes(20))
        );
    }

    #[test]
    fn sampling_reaches_the_checkpoint_time_between_long_intervals() {
        let clock = ManualClock::default();
        let budget = run_budget(&clock, 60, 60, 55);
        // Waiting for CI: bounded by its own limit, not a stall.
        budget.set_phase(RunPhase::Publishing);
        assert!(budget.tick().is_some());
        clock.set(minutes(45));
        assert!(budget.tick().is_none(), "not due yet");
        clock.set(minutes(50));
        let record = budget.tick().expect("due at the checkpoint time");
        assert_eq!(
            record.decision,
            BudgetDecision::WindDown {
                reason: WindDownReason::HardCeiling
            }
        );
        assert!(budget.tick().is_none(), "nothing after a wind-down");
    }

    #[test]
    fn decisions_within_a_sample_window_are_coalesced() {
        let clock = ManualClock::default();
        let budget = run_budget(&clock, 60, 180, 5);
        budget.set_phase(RunPhase::Publishing);
        clock.set(Duration::from_secs(50 * MIN - 1));
        assert!(budget.tick().is_some(), "just before the checkpoint time");
        // The checkpoint time passes a second later: the last decision still
        // stands, and the interval brings the next one.
        for seconds in [50 * MIN, 50 * MIN + 1, 50 * MIN + 58] {
            clock.set(Duration::from_secs(seconds));
            assert!(budget.tick().is_none(), "at {seconds}s");
        }
        clock.set(minutes(55));
        assert!(budget.tick().is_some());
    }

    #[test]
    fn a_long_gate_after_a_finished_agent_is_not_wound_down() {
        // Run 1096101e on a simulated clock, sampled every 15 seconds.
        let clock = ManualClock::default();
        let budget = RunBudget::new(
            Box::new(clock.clone()),
            TimeBudget {
                soft: minutes(60),
                ceiling: minutes(180),
                step: minutes(15),
                max_total_tokens: None,
            },
            RuleConfig::default(),
            minutes(1),
        );
        budget.set_phase(RunPhase::Implementing);
        budget.tick();
        budget.record_agent_text(
            r#"RUSTGRID_PROGRESS: {"phase":"validating","done_percent":100,"remaining_minutes":0,"blockers":[]}"#,
        );
        let deadline = budget.deadline();
        clock.set(minutes(5));
        budget.gate_started("repository_gate", minutes(135));
        for seconds in (5 * MIN..=95 * MIN).step_by(15) {
            clock.set(Duration::from_secs(seconds));
            assert!(
                Duration::from_secs(seconds) < deadline.current(),
                "stopped at {seconds}s"
            );
            budget.tick();
            assert_eq!(budget.wind_down_reason(), None, "at {seconds}s");
        }
        assert_eq!(budget.take_decisions().len(), 1, "one extension covers it");
        assert!(deadline.current() <= minutes(180));
    }

    #[test]
    fn a_finished_run_is_not_wound_down_and_estimates_feed_the_samples() {
        let clock = ManualClock::default();
        let budget = run_budget(&clock, 60, 60, 5);
        budget.record_agent_text(
            r#"RUSTGRID_PROGRESS: {"phase":"implementing","done_percent":80,"remaining_minutes":5}"#,
        );
        budget.record_error("abc");
        budget.record_total_tokens(1_234);
        let sample = budget.sample();
        assert_eq!(
            sample.agent_estimate.and_then(|e| e.remaining_minutes),
            Some(5.0)
        );
        assert_eq!(sample.errors_seen, 1);
        assert_eq!(sample.total_tokens, 1_234);
        budget.finish();
        clock.set(minutes(55));
        assert!(budget.tick().is_none());
        let late = budget.observe(budget.sample());
        assert!(matches!(late.decision, BudgetDecision::WindDown { .. }));
        assert_eq!(budget.wind_down_reason(), None);
    }

    fn wait_for(condition: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(20);
        while !condition() {
            assert!(Instant::now() < deadline, "the sampler did not advance");
            thread::sleep(Duration::from_millis(5));
        }
    }
}
