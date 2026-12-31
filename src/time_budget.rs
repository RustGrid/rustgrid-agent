//! Elastic run time budget (AGENT-51).
//!
//! A run gets a soft deadline (its `run_timeout`), bounded extensions and a
//! hard ceiling that nothing exceeds, plus an optional cost ceiling. The
//! [`BudgetHandler`] reads [`ProgressSample`]s and returns a deterministic
//! [`BudgetDecision`] for each, with the inputs that produced it so every
//! decision can be logged as a worker event and the heuristic tuned later.
//! Time is passed in as a [`Duration`] since the run started, so the rule is
//! tested with a simulated clock.
//!
//! [`DurationHistory`] keeps the last durations per repository and gate step
//! under the worker's state directory and derives elastic per-command limits
//! from them.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs, io,
    path::{Path, PathBuf},
    time::Duration,
};

use serde::{Deserialize, Serialize};

/// Hard ceiling when neither the configuration nor the manifest sets one:
/// three times the soft deadline, capped at this.
pub const DEFAULT_CEILING_CAP: Duration = Duration::from_secs(4 * 3600);
pub const DEFAULT_STEP: Duration = Duration::from_secs(15 * 60);
/// How long before the final deadline the work in progress is checkpointed.
pub const CHECKPOINT_LEAD: Duration = Duration::from_secs(10 * 60);
/// Durations kept per repository and gate step.
pub const HISTORY_LIMIT: usize = 20;
/// Multiplier on a gate step's configured limit when it has no history yet,
/// so a cold build cache is not cut off at the flat limit.
pub const COLD_CACHE_FACTOR: u32 = 3;
/// Passing runs of a gate step before its history replaces the cold-cache
/// allowance: one or two durations say little about the next run.
pub const HISTORY_MIN_SAMPLES: usize = 3;
/// Version 2 holds only passing runs. Version 1 (`duration-history.json`)
/// also held failures that ended a gate early, which made a full gate look
/// overdue, so it is not read.
pub const HISTORY_FILE: &str = "duration-history-v2.json";
/// Repositories, and gate steps per repository, the history keeps; new ones
/// past these are not recorded, so the file stays small.
pub const HISTORY_MAX_REPOSITORIES: usize = 256;
pub const HISTORY_MAX_STEPS: usize = 64;
/// Longest repository or step name kept; longer names are cut.
const HISTORY_MAX_NAME: usize = 200;

/// Line prefix the agent uses to report its own progress estimate.
pub const PROGRESS_MARKER: &str = "RUSTGRID_PROGRESS:";

/// Prompt instruction asking the agent for its progress estimate.
pub const PROGRESS_INSTRUCTION: &str = "At each milestone (plan ready, implementation done, focused validation done), report your progress on one line as `RUSTGRID_PROGRESS: {\"phase\":\"<planning|implementing|validating|repairing>\",\"done_percent\":<0-100>,\"remaining_minutes\":<number>,\"blockers\":[\"<short text>\"]}`. The worker uses it as one signal for the run's time budget.";

/// `duration × factor`, saturating instead of panicking on overflow: the
/// inputs come from the manifest, the configuration and the history file.
fn scaled(duration: Duration, factor: f64) -> Duration {
    Duration::try_from_secs_f64(duration.as_secs_f64() * factor).unwrap_or(Duration::MAX)
}

/// Optional `time_budget` of a run manifest. Absent fields keep the worker's
/// configured values.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
pub struct TimeBudgetSpec {
    #[serde(default)]
    pub soft_seconds: Option<u64>,
    #[serde(default)]
    pub max_seconds: Option<u64>,
    #[serde(default)]
    pub step_seconds: Option<u64>,
    /// Cost ceiling: total tokens at which the run winds down; nothing
    /// extends it past this.
    #[serde(default)]
    pub max_total_tokens: Option<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct TimeBudget {
    pub soft: Duration,
    pub ceiling: Duration,
    pub step: Duration,
    pub max_total_tokens: Option<u64>,
}

impl TimeBudget {
    /// Builds the budget from the run's timeout, the worker configuration
    /// and the manifest. Zero values are ignored; the ceiling is never below
    /// the soft deadline.
    pub fn resolve(
        run_timeout: Duration,
        configured_ceiling_seconds: Option<u64>,
        configured_step_seconds: Option<u64>,
        manifest: Option<&TimeBudgetSpec>,
    ) -> Self {
        let positive = |value: Option<u64>| value.filter(|seconds| *seconds > 0);
        let manifest = manifest.cloned().unwrap_or_default();
        let soft = positive(manifest.soft_seconds)
            .map(Duration::from_secs)
            .unwrap_or(run_timeout);
        let ceiling = positive(manifest.max_seconds)
            .or(positive(configured_ceiling_seconds))
            .map(Duration::from_secs)
            .unwrap_or_else(|| soft.saturating_mul(3).min(DEFAULT_CEILING_CAP))
            .max(soft);
        let step = positive(manifest.step_seconds)
            .or(positive(configured_step_seconds))
            .map(Duration::from_secs)
            .unwrap_or(DEFAULT_STEP);
        Self {
            soft,
            ceiling,
            step,
            max_total_tokens: positive(manifest.max_total_tokens),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunPhase {
    Planning,
    Implementing,
    Validating,
    Gate,
    Repair,
    Publishing,
}

/// The agent's own estimate. One signal only: it sizes an extension but
/// never makes a run count as progressing.
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
pub struct AgentEstimate {
    #[serde(default)]
    pub phase: Option<String>,
    #[serde(default)]
    pub done_percent: Option<f64>,
    #[serde(default)]
    pub remaining_minutes: Option<f64>,
    #[serde(default)]
    pub blockers: Vec<String>,
}

impl AgentEstimate {
    fn remaining(&self) -> Option<Duration> {
        self.remaining_minutes
            .filter(|minutes| minutes.is_finite() && *minutes >= 0.0)
            .map(|minutes| Duration::from_secs_f64(minutes.min(24.0 * 60.0) * 60.0))
    }
}

/// Longest line read as a progress estimate; longer lines are ignored.
const MAX_PROGRESS_LINE: usize = 4096;
const MAX_BLOCKERS: usize = 5;
const MAX_ESTIMATE_TEXT: usize = 200;

fn truncated(text: &str) -> String {
    text.trim().chars().take(MAX_ESTIMATE_TEXT).collect()
}

impl AgentEstimate {
    /// Reads an estimate tolerantly: numbers may be strings (`"90%"`),
    /// `blockers` may be one string, unknown fields are ignored, and text is
    /// bounded since the estimate is logged with each decision.
    fn from_value(value: &serde_json::Value) -> Option<Self> {
        use serde_json::Value;
        let object = value.as_object()?;
        let number = |key: &str| {
            match object.get(key)? {
                Value::Number(number) => number.as_f64(),
                Value::String(text) => text.trim().trim_end_matches('%').trim().parse().ok(),
                _ => None,
            }
            .filter(|value: &f64| value.is_finite())
        };
        let blockers = match object.get("blockers") {
            Some(Value::Array(items)) => items
                .iter()
                .filter_map(Value::as_str)
                .filter(|item| !item.trim().is_empty())
                .take(MAX_BLOCKERS)
                .map(truncated)
                .collect(),
            Some(Value::String(item)) if !item.trim().is_empty() => vec![truncated(item)],
            _ => Vec::new(),
        };
        let estimate = Self {
            phase: object.get("phase").and_then(Value::as_str).map(truncated),
            done_percent: number("done_percent").map(|percent| percent.clamp(0.0, 100.0)),
            remaining_minutes: number("remaining_minutes"),
            blockers,
        };
        (estimate.phase.is_some()
            || estimate.done_percent.is_some()
            || estimate.remaining_minutes.is_some())
        .then_some(estimate)
    }
}

/// Returns the last valid progress estimate in agent output, if any. The
/// JSON object may be wrapped in backticks or followed by other text.
pub fn parse_agent_estimate(text: &str) -> Option<AgentEstimate> {
    text.lines().rev().find_map(|line| {
        if line.len() > MAX_PROGRESS_LINE {
            return None;
        }
        let (_, rest) = line.split_once(PROGRESS_MARKER)?;
        let start = rest.find('{')?;
        let end = rest.rfind('}')?;
        let value = serde_json::from_str(rest.get(start..=end)?).ok()?;
        AgentEstimate::from_value(&value)
    })
}

/// Test pass and fail counts in gate output, from `test result:` lines
/// (cargo) or `Tests: N passed, M failed` (Jest).
pub fn parse_test_counts(output: &str) -> Option<(u64, u64)> {
    let mut found = false;
    let (mut passed, mut failed) = (0, 0);
    for line in output.lines() {
        let lower = line.to_ascii_lowercase();
        if !(lower.contains("test result:") || lower.trim_start().starts_with("tests:")) {
            continue;
        }
        let words: Vec<&str> = lower
            .split(|c: char| c.is_whitespace() || c == ',' || c == ';')
            .filter(|word| !word.is_empty())
            .collect();
        for pair in words.windows(2) {
            if let Ok(count) = pair[0].parse::<u64>() {
                match pair[1] {
                    "passed" => {
                        passed += count;
                        found = true;
                    }
                    "failed" => {
                        failed += count;
                        found = true;
                    }
                    _ => {}
                }
            }
        }
    }
    found.then_some((passed, failed))
}

/// One periodic observation of a run.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct ProgressSample {
    /// Time since the run started.
    pub at: Duration,
    pub phase: Option<RunPhase>,
    /// Actual worker phase entry, not an agent's self-reported phase. This
    /// makes a coding phase's grace start accurate even between samples.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub phase_started: Option<Duration>,
    /// `git diff --stat` insertions plus deletions against the base.
    pub diff_lines: u64,
    pub changed_files: u64,
    pub commits: u64,
    pub tests_passed: u64,
    pub tests_failed: u64,
    /// Normalized signature of the latest error, if the run is failing.
    pub error_signature: Option<String>,
    /// Failed gate or command attempts so far. A repeated error counts once
    /// per new attempt, not once per sample: a failure that is still the
    /// latest one while the agent repairs it is not a loop.
    pub errors_seen: u64,
    /// How long the current gate step has run (`None` when no gate is
    /// running), and its measured usual duration (p90 of its history; `None`
    /// on a cold cache with no history).
    pub gate_elapsed: Option<Duration>,
    pub gate_expected: Option<Duration>,
    /// The running gate step's own command limit, which ends it.
    pub gate_limit: Option<Duration>,
    pub total_tokens: u64,
    pub agent_estimate: Option<AgentEstimate>,
}

impl ProgressSample {
    fn work_fingerprint(&self) -> (u64, u64, u64, u64) {
        (
            self.diff_lines,
            self.changed_files,
            self.commits,
            self.tests_passed,
        )
    }

    fn gate_within_usual(&self) -> bool {
        match (self.gate_elapsed, self.gate_expected) {
            (Some(elapsed), Some(expected)) => elapsed <= scaled(expected, 1.5),
            _ => false,
        }
    }

    /// A running gate is the run's remaining work, never a stall, while it is
    /// within its own command limit. A step with no known limit counts while
    /// it is within 1.5× its usual duration or has none measured yet.
    fn gate_running_healthy(&self) -> bool {
        match (self.gate_elapsed, self.gate_limit) {
            (Some(elapsed), Some(limit)) => elapsed <= limit,
            (Some(_), None) => self.gate_expected.is_none() || self.gate_within_usual(),
            (None, _) => false,
        }
    }

    /// How long the running gate may still take: up to 1.5× its usual
    /// duration, or up to its limit once it is past that or has no history.
    fn gate_remaining(&self) -> Option<Duration> {
        let elapsed = self.gate_elapsed?;
        self.gate_expected
            .map(|expected| scaled(expected, 1.5))
            .filter(|usual| *usual > elapsed)
            .or(self.gate_limit)
            .map(|end| end.saturating_sub(elapsed))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct RuleConfig {
    /// Window in which diff growth or test improvement counts as progress.
    pub window: Duration,
    /// No progress for this long stops the run.
    pub stall_after: Duration,
    /// The coding-phase stall window, independently chosen by mission.
    pub coding_stall_after: Duration,
    /// The same error signature this many samples in a row stops the run.
    pub repeat_limit: usize,
    /// How close to the current deadline an extension is considered.
    pub near_deadline: Duration,
    pub checkpoint_lead: Duration,
}

impl Default for RuleConfig {
    fn default() -> Self {
        Self {
            window: Duration::from_secs(10 * 60),
            stall_after: Duration::from_secs(20 * 60),
            coding_stall_after: Duration::from_secs(20 * 60),
            repeat_limit: 3,
            near_deadline: Duration::from_secs(15 * 60),
            checkpoint_lead: CHECKPOINT_LEAD,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WindDownReason {
    Stalled,
    Looping,
    EstimateGrowing,
    CostCeiling,
    HardCeiling,
    DeadlineReached,
}

impl WindDownReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Stalled => "no progress",
            Self::Looping => "the same error repeated",
            Self::EstimateGrowing => "the remaining estimate kept growing",
            Self::CostCeiling => "cost ceiling reached",
            Self::HardCeiling => "hard ceiling reached",
            Self::DeadlineReached => "deadline reached without progress",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "decision", rename_all = "snake_case")]
pub enum BudgetDecision {
    Continue,
    Extend {
        by: Duration,
        reason: String,
    },
    /// Checkpoint the work in progress and end the run.
    WindDown {
        reason: WindDownReason,
    },
}

/// A decision with everything it was based on, for the worker event.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct DecisionRecord {
    pub at: Duration,
    pub decision: BudgetDecision,
    pub deadline: Duration,
    pub ceiling: Duration,
    pub extensions: usize,
    pub progressing: bool,
    pub sample: ProgressSample,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Extension {
    pub at: Duration,
    pub by: Duration,
    pub reason: String,
    /// The agent's remaining estimate then; none while a gate was running.
    estimate: Option<Duration>,
}

pub struct BudgetHandler {
    budget: TimeBudget,
    rules: RuleConfig,
    deadline: Duration,
    extensions: Vec<Extension>,
    /// Extensions in a row at which the agent's estimate had grown.
    growing_extensions: u32,
    last_work: Option<((u64, u64, u64, u64), Duration)>,
    /// Latest error signature with the attempt count it was seen at, and how
    /// many attempts in a row failed with it.
    last_error: Option<(String, u64)>,
    error_repeats: usize,
    history: Vec<ProgressSample>,
}

impl BudgetHandler {
    pub fn new(budget: TimeBudget, rules: RuleConfig) -> Self {
        Self {
            budget,
            rules,
            deadline: budget.soft,
            extensions: Vec::new(),
            growing_extensions: 0,
            last_work: None,
            last_error: None,
            error_repeats: 0,
            history: Vec::new(),
        }
    }

    pub fn set_coding_stall_after(&mut self, grace: Duration) {
        self.rules.coding_stall_after = grace.max(self.rules.stall_after);
    }

    fn stall_after(&self, phase: Option<RunPhase>) -> Duration {
        if matches!(
            phase,
            Some(RunPhase::Implementing | RunPhase::Repair | RunPhase::Validating | RunPhase::Gate)
        ) {
            self.rules.coding_stall_after
        } else {
            self.rules.stall_after
        }
    }

    pub fn deadline(&self) -> Duration {
        self.deadline
    }

    pub fn extensions(&self) -> &[Extension] {
        &self.extensions
    }

    /// When the work in progress must be checkpointed at the latest if the
    /// deadline is not extended. The run loop samples at least this often,
    /// so a sparse sampling interval cannot carry a run past its ceiling.
    pub fn checkpoint_at(&self) -> Duration {
        self.deadline.saturating_sub(self.rules.checkpoint_lead)
    }

    /// Adds time on a person's request, within the ceiling.
    pub fn add_time(&mut self, at: Duration, by: Duration, reason: &str) -> Duration {
        let granted = by.min(self.budget.ceiling.saturating_sub(self.deadline));
        if !granted.is_zero() {
            self.deadline += granted;
            self.extensions.push(Extension {
                at,
                by: granted,
                reason: reason.into(),
                estimate: None,
            });
        }
        granted
    }

    pub fn observe(&mut self, sample: ProgressSample) -> DecisionRecord {
        let now = sample.at;
        let work = sample.work_fingerprint();
        // A gate the worker runs within its usual duration is the run moving
        // on, so it restarts the stall clock: the repair session after a long
        // gate gets a full window. A gate far past its usual duration does
        // not, and still ends the run as stalled.
        let last_change = match self.last_work {
            _ if sample.gate_running_healthy() => now,
            Some((previous, changed_at)) if previous == work => changed_at,
            _ => now,
        };
        let last_change = if self.rules.coding_stall_after > self.rules.stall_after
            && matches!(
                sample.phase,
                Some(
                    RunPhase::Implementing
                        | RunPhase::Repair
                        | RunPhase::Validating
                        | RunPhase::Gate
                )
            ) {
            last_change.max(sample.phase_started.unwrap_or_default().min(now))
        } else {
            last_change
        };
        self.last_work = Some((work, last_change));
        self.note_error(&sample);
        let progressing = self.progressing(&sample);
        let decision = self.decide(&sample, last_change, progressing);
        if let BudgetDecision::Extend { by, reason } = &decision {
            self.deadline += *by;
            self.extensions.push(Extension {
                at: now,
                by: *by,
                reason: reason.clone(),
                estimate: Self::remaining_estimate(&sample),
            });
        }
        self.history.push(sample.clone());
        let window_start =
            now.saturating_sub(self.rules.window.max(self.stall_after(sample.phase)));
        self.history
            .retain(|previous| previous.at >= window_start || previous.at == now);
        DecisionRecord {
            at: now,
            decision,
            deadline: self.deadline,
            ceiling: self.budget.ceiling,
            extensions: self.extensions.len(),
            progressing,
            sample,
        }
    }

    fn progressing(&self, sample: &ProgressSample) -> bool {
        let window_start = sample.at.saturating_sub(self.rules.window);
        let baseline = self
            .history
            .iter()
            .find(|previous| previous.at >= window_start);
        let grew = baseline.is_some_and(|base| {
            sample.diff_lines != base.diff_lines
                || sample.changed_files > base.changed_files
                || sample.commits > base.commits
                || sample.tests_passed > base.tests_passed
                || sample.tests_failed < base.tests_failed
        });
        grew || sample.gate_running_healthy()
    }

    /// The agent's estimate of its remaining work. It says nothing about a
    /// gate the worker is running, which is then what remains.
    fn remaining_estimate(sample: &ProgressSample) -> Option<Duration> {
        if sample.gate_running_healthy() {
            return None;
        }
        sample.agent_estimate.as_ref()?.remaining()
    }

    /// Counts attempts in a row that failed with the same error signature.
    fn note_error(&mut self, sample: &ProgressSample) {
        let Some(signature) = sample.error_signature.as_deref() else {
            self.last_error = None;
            self.error_repeats = 0;
            return;
        };
        self.error_repeats = match &self.last_error {
            Some((last, seen)) if sample.errors_seen > *seen => {
                if last == signature {
                    self.error_repeats + 1
                } else {
                    1
                }
            }
            Some((last, _)) if last == signature => self.error_repeats,
            _ => 1,
        };
        self.last_error = Some((signature.to_owned(), sample.errors_seen));
    }

    fn repeated_error(&self) -> bool {
        self.error_repeats >= self.rules.repeat_limit
    }

    fn decide(
        &mut self,
        sample: &ProgressSample,
        last_change: Duration,
        progressing: bool,
    ) -> BudgetDecision {
        let now = sample.at;
        let wind_down = |reason| BudgetDecision::WindDown { reason };
        if self
            .budget
            .max_total_tokens
            .is_some_and(|limit| sample.total_tokens >= limit)
        {
            return wind_down(WindDownReason::CostCeiling);
        }
        if now.saturating_sub(last_change) >= self.stall_after(sample.phase)
            && !sample.gate_running_healthy()
        {
            return wind_down(WindDownReason::Stalled);
        }
        if self.repeated_error() {
            return wind_down(WindDownReason::Looping);
        }
        if now.saturating_add(self.rules.near_deadline) < self.deadline {
            return BudgetDecision::Continue;
        }
        let room = self.budget.ceiling.saturating_sub(self.deadline);
        let final_deadline_close = now.saturating_add(self.rules.checkpoint_lead) >= self.deadline;
        if room.is_zero() {
            return if final_deadline_close {
                wind_down(WindDownReason::HardCeiling)
            } else {
                BudgetDecision::Continue
            };
        }
        if !progressing {
            return if final_deadline_close {
                wind_down(WindDownReason::DeadlineReached)
            } else {
                BudgetDecision::Continue
            };
        }
        let estimate = Self::remaining_estimate(sample);
        let previous_estimate = self.extensions.last().and_then(|last| last.estimate);
        // Growing means a larger estimate than at the last extension. One
        // that stays the same, such as 0 once the agent is done, is not.
        let growing = matches!(
            (previous_estimate, estimate),
            (Some(previous), Some(current)) if current > previous
        );
        self.growing_extensions = if growing {
            self.growing_extensions + 1
        } else {
            0
        };
        if self.growing_extensions >= 2 {
            return wind_down(WindDownReason::EstimateGrowing);
        }
        // A progressing run gets at least a full step, and a running gate
        // enough to finish in, so one extension covers it.
        let wanted = sample
            .gate_remaining()
            .map(|remaining| {
                now.saturating_add(remaining)
                    .saturating_add(self.rules.near_deadline)
                    .saturating_sub(self.deadline)
            })
            .unwrap_or_default()
            .max(self.budget.step);
        let by = Duration::from_secs(wanted.min(room).as_secs());
        if by.is_zero() {
            return BudgetDecision::Continue;
        }
        BudgetDecision::Extend {
            by,
            reason: self.reason(sample, by),
        }
    }

    fn reason(&self, sample: &ProgressSample, by: Duration) -> String {
        let mut signals = Vec::new();
        if let (Some(elapsed), Some(expected)) = (sample.gate_elapsed, sample.gate_expected)
            && !expected.is_zero()
        {
            signals.push(format!(
                "gate at {}% of its usual duration",
                elapsed.as_secs().saturating_mul(100) / expected.as_secs().max(1)
            ));
        } else if sample.gate_elapsed.is_some() && sample.gate_expected.is_none() {
            signals.push("gate running with no measured duration yet".into());
        }
        let window_start = sample.at.saturating_sub(self.rules.window);
        if let Some(base) = self.history.iter().find(|p| p.at >= window_start) {
            if sample.diff_lines != base.diff_lines || sample.changed_files > base.changed_files {
                signals.push(format!(
                    "diff grew in the last {} min",
                    self.rules.window.as_secs() / 60
                ));
            }
            if sample.tests_passed > base.tests_passed || sample.tests_failed < base.tests_failed {
                signals.push("tests improved".into());
            }
        }
        if let Some(remaining) = sample.agent_estimate.as_ref().and_then(|e| e.remaining()) {
            signals.push(format!(
                "agent estimates {} min left",
                remaining.as_secs() / 60
            ));
        }
        format!("extended {} min: {}", by.as_secs() / 60, signals.join(", "))
    }
}

/// Last durations per repository and gate step, kept as JSON under the
/// worker's state directory.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
pub struct DurationHistory {
    #[serde(default)]
    repositories: BTreeMap<String, BTreeMap<String, Vec<u64>>>,
}

impl DurationHistory {
    pub fn path(state_dir: &Path) -> PathBuf {
        state_dir.join(HISTORY_FILE)
    }

    /// Loads the history; a missing or unreadable file starts empty.
    pub fn load(path: &Path) -> Self {
        fs::read(path)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default()
    }

    /// Writes atomically through a temporary file of this process's own, so
    /// concurrent writers never interleave in one temporary file. Use
    /// [`DurationHistory::update`] to change the file: it also serializes the
    /// read-modify-write across parallel runs.
    pub fn save(&self, path: &Path) -> io::Result<()> {
        use std::sync::atomic::{AtomicU64, Ordering};
        static SEQUENCE: AtomicU64 = AtomicU64::new(0);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut name = path.file_name().unwrap_or_default().to_owned();
        name.push(format!(
            ".{}.{}.tmp",
            std::process::id(),
            SEQUENCE.fetch_add(1, Ordering::Relaxed)
        ));
        let temporary = path.with_file_name(name);
        let written = fs::write(&temporary, serde_json::to_vec_pretty(self)?)
            .and_then(|()| fs::rename(&temporary, path));
        if written.is_err() {
            let _ = fs::remove_file(&temporary);
        }
        written
    }

    /// Loads the history, applies `change` and saves it, holding an exclusive
    /// lock on a sibling `.lock` file throughout so parallel runs on one
    /// worker do not lose each other's durations. A corrupt file starts
    /// empty.
    pub fn update<T>(path: &Path, change: impl FnOnce(&mut Self) -> T) -> io::Result<T> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut lock_name = path.file_name().unwrap_or_default().to_owned();
        lock_name.push(".lock");
        let lock = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(path.with_file_name(lock_name))?;
        lock.lock()?;
        let mut history = Self::load(path);
        let result = change(&mut history);
        let saved = history.save(path);
        let _ = lock.unlock();
        saved.map(|()| result)
    }

    /// Records one duration of a gate step, keeping the last
    /// [`HISTORY_LIMIT`]. A new repository or step past the size bounds is
    /// not recorded.
    pub fn record(&mut self, repository: &str, step: &str, duration: Duration) {
        let repository: String = repository.chars().take(HISTORY_MAX_NAME).collect();
        let step: String = step.chars().take(HISTORY_MAX_NAME).collect();
        if !self.repositories.contains_key(&repository)
            && self.repositories.len() >= HISTORY_MAX_REPOSITORIES
        {
            return;
        }
        let steps = self.repositories.entry(repository).or_default();
        if !steps.contains_key(&step) && steps.len() >= HISTORY_MAX_STEPS {
            return;
        }
        let durations = steps.entry(step).or_default();
        durations.push(duration.as_secs());
        let excess = durations.len().saturating_sub(HISTORY_LIMIT);
        durations.drain(..excess);
    }

    fn percentile(&self, repository: &str, step: &str, percent: usize) -> Option<Duration> {
        let repository: String = repository.chars().take(HISTORY_MAX_NAME).collect();
        let step: String = step.chars().take(HISTORY_MAX_NAME).collect();
        let mut durations = self.repositories.get(&repository)?.get(&step)?.clone();
        if durations.is_empty() {
            return None;
        }
        durations.sort_unstable();
        let index = (durations.len() * percent).div_ceil(100).saturating_sub(1);
        Some(Duration::from_secs(durations[index]))
    }

    pub fn p50(&self, repository: &str, step: &str) -> Option<Duration> {
        self.percentile(repository, step, 50)
    }

    pub fn p90(&self, repository: &str, step: &str) -> Option<Duration> {
        self.percentile(repository, step, 90)
    }

    /// Whether a step has enough durations for its history to be used.
    fn measured(&self, repository: &str, step: &str) -> bool {
        let name = |text: &str| text.chars().take(HISTORY_MAX_NAME).collect::<String>();
        self.repositories
            .get(&name(repository))
            .and_then(|steps| steps.get(&name(step)))
            .is_some_and(|durations| durations.len() >= HISTORY_MIN_SAMPLES)
    }

    /// The usual duration of a gate step, its p90, once it has
    /// [`HISTORY_MIN_SAMPLES`]: what [`ProgressSample::gate_expected`] takes.
    pub fn expected(&self, repository: &str, step: &str) -> Option<Duration> {
        self.measured(repository, step)
            .then(|| self.p90(repository, step))
            .flatten()
    }

    /// Elastic limit for a gate step: p90 × 1.5 from history, and at least
    /// the configured limit × [`COLD_CACHE_FACTOR`] until the step has
    /// [`HISTORY_MIN_SAMPLES`]. Never below the configured limit, and never
    /// above `ceiling`.
    pub fn elastic_limit(
        &self,
        repository: &str,
        step: &str,
        configured: Duration,
        ceiling: Duration,
    ) -> Duration {
        let allowance = if self.measured(repository, step) {
            Duration::ZERO
        } else {
            configured.saturating_mul(COLD_CACHE_FACTOR)
        };
        let elastic = self
            .p90(repository, step)
            .map(|p90| scaled(p90, 1.5))
            .unwrap_or_default()
            .max(allowance);
        elastic.min(ceiling.max(configured)).max(configured)
    }
}

/// What a checkpoint saves and says about the run.
pub struct CheckpointRequest<'a> {
    pub ticket_key: &'a str,
    pub ticket_title: &'a str,
    pub branch: &'a str,
    /// The default branch the manifest names. The checkpoint also checks the
    /// branch against the remote's actual default branch.
    pub default_branch: &'a str,
    /// Paths that were dirty before the agent started; never committed.
    pub baseline: &'a BTreeSet<String>,
    /// Remote head the run last saw: the push is a force-with-lease against
    /// it. `None` pushes without force, so a remote branch holding commits
    /// the run does not have is never overwritten.
    pub expected_remote: Option<&'a str>,
    pub reason: WindDownReason,
    pub done: &'a str,
    pub remaining: &'a str,
    pub gate_status: &'a str,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Checkpoint {
    pub commit: String,
    /// Whether a `WIP` commit was made for uncommitted work.
    pub wip_committed: bool,
    /// Uncommitted paths left out of the `WIP` commit because they look like
    /// secrets or build output.
    pub skipped_paths: Vec<String>,
    pub pull_request_number: u64,
    pub pull_request_url: String,
}

impl Checkpoint {
    /// Failure message the run ends with.
    pub fn failure_message(&self, branch: &str) -> String {
        format!(
            "timed out with checkpoint: {branch} {}",
            self.pull_request_url
        )
    }
}

const CHECKPOINT_SECTION_START: &str = "<!-- rustgrid-agent:checkpoint -->";
const CHECKPOINT_SECTION_END: &str = "<!-- /rustgrid-agent:checkpoint -->";

fn checkpoint_section(request: &CheckpointRequest<'_>) -> String {
    format!(
        "{CHECKPOINT_SECTION_START}\n\
         Work-in-progress checkpoint for {key}: the run stopped ({reason}) before finishing. \
         A follow-up run can continue from branch `{branch}`.\n\n\
         ## Done\n\n{done}\n\n## Left\n\n{remaining}\n\n## Gate\n\n{gate}\n\
         {CHECKPOINT_SECTION_END}\n",
        key = request.ticket_key,
        reason = request.reason.as_str(),
        branch = request.branch,
        done = request.done,
        remaining = request.remaining,
        gate = request.gate_status,
    )
}

/// `body` with its checkpoint section replaced by `section`, or with
/// `section` appended, so an open pull request keeps the rest of its body.
fn with_checkpoint_section(body: &str, section: &str) -> String {
    if let Some(start) = body.find(CHECKPOINT_SECTION_START)
        && let Some(end) = body[start..].find(CHECKPOINT_SECTION_END)
    {
        let end = start + end + CHECKPOINT_SECTION_END.len();
        let rest = body[end..].strip_prefix('\n').unwrap_or(&body[end..]);
        return format!("{}{section}{rest}", &body[..start]);
    }
    let separator = match body {
        "" => "",
        body if body.ends_with("\n\n") => "",
        body if body.ends_with('\n') => "\n",
        _ => "\n\n",
    };
    format!("{body}{separator}{section}")
}

/// Whether an uncommitted path stays out of a `WIP` commit: environment and
/// credential files, private keys, and build output (`node_modules/`, or a
/// `target/` next to a `Cargo.toml`) that `.gitignore` does not already
/// exclude.
fn excluded_from_checkpoint(root: &Path, path: &str) -> bool {
    let components: Vec<&str> = path.split('/').collect();
    let build_output = components.iter().enumerate().any(|(index, component)| {
        *component == "node_modules"
            || (*component == "target"
                && index + 1 < components.len()
                && root
                    .join(components[..index].join("/"))
                    .join("Cargo.toml")
                    .is_file())
    });
    let name = components
        .last()
        .copied()
        .unwrap_or_default()
        .to_ascii_lowercase();
    let template = [".example", ".sample", ".template", ".dist"]
        .iter()
        .any(|suffix| name.ends_with(suffix));
    let secret = (name == ".env" || name.starts_with(".env.")) && !template
        || [".pem", ".key", ".p12", ".pfx", ".keystore", ".jks"]
            .iter()
            .any(|suffix| name.ends_with(suffix))
        || ["id_rsa", "id_dsa", "id_ecdsa", "id_ed25519"]
            .iter()
            .any(|prefix| name.starts_with(prefix) && !name.ends_with(".pub"))
        || [
            ".npmrc",
            ".netrc",
            ".pypirc",
            "credentials.json",
            ".git-credentials",
        ]
        .contains(&name.as_str());
    build_output || secret
}

/// The run has nothing of its own to save.
#[derive(Debug)]
pub struct NothingToCheckpoint {
    pub detail: String,
}

impl std::fmt::Display for NothingToCheckpoint {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "nothing to checkpoint: {}", self.detail)
    }
}

impl std::error::Error for NothingToCheckpoint {}

/// The work in progress, committed locally and not yet pushed.
pub(crate) struct CommittedWork {
    pub commit: String,
    pub wip_committed: bool,
    pub skipped_paths: Vec<String>,
}

/// Commits the work in progress as `WIP: <ticket> checkpoint` on the run's
/// branch, without pushing it. Refuses the default branch, whether the
/// manifest's or the remote's, and never commits paths that were dirty before
/// the agent started or that look like secrets or build output.
pub(crate) fn commit_work(
    repo: &crate::git::Repo,
    ticket_key: &str,
    branch: &str,
    default_branch: &str,
    baseline: &BTreeSet<String>,
    github_token: &str,
    web_base_url: &str,
) -> anyhow::Result<CommittedWork> {
    use anyhow::{Context, bail};

    crate::starting_point::ensure_not_default_branch(branch, default_branch)?;
    let remote_default = repo
        .remote_default_branch(github_token, web_base_url)
        .context("could not check the checkpoint branch against the default branch")?;
    crate::starting_point::ensure_not_default_branch(branch, &remote_default)?;
    let current = crate::command::checked("git", ["branch", "--show-current"], &repo.root)?;
    if current != branch {
        bail!(
            "checkpoint expected branch {} but the workspace is on {current:?}",
            branch
        );
    }
    let (skipped_paths, paths): (Vec<String>, Vec<String>) = repo
        .new_agent_paths(baseline)?
        .into_iter()
        .partition(|path| excluded_from_checkpoint(&repo.root, path));
    let wip_committed = !paths.is_empty();
    let commit = if wip_committed {
        repo.commit_paths(&paths, &format!("WIP: {} checkpoint", ticket_key))?
    } else {
        let head = crate::command::checked("git", ["rev-parse", "HEAD"], &repo.root)?;
        let base = format!("refs/remotes/origin/{remote_default}..HEAD");
        if crate::command::checked("git", ["rev-list", "--count", &base], &repo.root)
            .is_ok_and(|count| count == "0")
        {
            return Err(NothingToCheckpoint {
                detail: format!("the run's branch has no work beyond {remote_default}"),
            }
            .into());
        }
        head
    };
    Ok(CommittedWork {
        commit,
        wip_committed,
        skipped_paths,
    })
}

/// Commits the work in progress as `WIP: <ticket> checkpoint`, pushes it to
/// the run's branch, and opens a draft pull request or updates the open one.
/// Never pushes to the default branch, whether the manifest's or the
/// remote's, and never commits paths that were dirty before the agent
/// started or that look like secrets or build output.
pub fn checkpoint(
    repo: &crate::git::Repo,
    github: &crate::github::GitHubClient,
    repo_config: &crate::config::RepoConfig,
    request: &CheckpointRequest<'_>,
    github_token: &str,
    web_base_url: &str,
) -> anyhow::Result<Checkpoint> {
    use anyhow::Context;

    let CommittedWork {
        commit,
        wip_committed,
        skipped_paths,
    } = commit_work(
        repo,
        request.ticket_key,
        request.branch,
        request.default_branch,
        request.baseline,
        github_token,
        web_base_url,
    )?;
    repo.push_with_lease(
        request.branch,
        &commit,
        request.expected_remote,
        github_token,
        web_base_url,
    )
    .context("could not push the checkpoint")?;

    let section = checkpoint_section(request);
    let pull_request = match github.find_open_pull_request(repo_config, request.branch)? {
        Some(open) => {
            let body = with_checkpoint_section(open.body.as_deref().unwrap_or_default(), &section);
            github.update_pull_request_body(repo_config, open.number, &body)?
        }
        None => github.create_pull_request_with_draft(
            repo_config,
            &format!("WIP: {}: {}", request.ticket_key, request.ticket_title),
            &section,
            request.branch,
            request.default_branch,
            true,
        )?,
    };
    Ok(Checkpoint {
        commit,
        wip_committed,
        skipped_paths,
        pull_request_number: pull_request.number,
        pull_request_url: pull_request.html_url,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIN: u64 = 60;

    fn minutes(value: u64) -> Duration {
        Duration::from_secs(value * MIN)
    }

    fn budget(soft: u64, ceiling: u64) -> TimeBudget {
        TimeBudget {
            soft: minutes(soft),
            ceiling: minutes(ceiling),
            step: minutes(15),
            max_total_tokens: None,
        }
    }

    fn sample(at: u64, diff_lines: u64) -> ProgressSample {
        ProgressSample {
            at: minutes(at),
            phase: Some(RunPhase::Implementing),
            diff_lines,
            changed_files: diff_lines / 10,
            ..ProgressSample::default()
        }
    }

    #[test]
    fn resolves_defaults_config_and_manifest() {
        let soft = minutes(60);
        let default = TimeBudget::resolve(soft, None, None, None);
        assert_eq!(default.ceiling, minutes(180));
        assert_eq!(default.step, DEFAULT_STEP);
        let capped = TimeBudget::resolve(minutes(120), None, None, None);
        assert_eq!(capped.ceiling, DEFAULT_CEILING_CAP);
        let configured = TimeBudget::resolve(soft, Some(7200), Some(600), None);
        assert_eq!(
            (configured.ceiling, configured.step),
            (minutes(120), minutes(10))
        );
        let spec: TimeBudgetSpec =
            serde_json::from_str(r#"{"soft_seconds":1800,"max_seconds":900,"step_seconds":300}"#)
                .unwrap();
        let manifest = TimeBudget::resolve(soft, Some(7200), None, Some(&spec));
        assert_eq!(manifest.soft, minutes(30));
        assert_eq!(manifest.ceiling, minutes(30), "ceiling never below soft");
        assert_eq!(manifest.step, minutes(5));
    }

    #[test]
    fn a_progressing_run_is_extended_past_its_soft_deadline_up_to_the_ceiling() {
        let mut handler = BudgetHandler::new(budget(60, 90), RuleConfig::default());
        let mut last = None;
        for at in (0..=100).step_by(5) {
            let record = handler.observe(sample(at, at * 10));
            if matches!(record.decision, BudgetDecision::WindDown { .. }) {
                last = Some((at, record));
                break;
            }
        }
        assert!(handler.deadline() > minutes(60));
        assert_eq!(handler.deadline(), minutes(90), "never past the ceiling");
        assert!(handler.extensions()[0].reason.contains("diff grew"));
        let (at, record) = last.expect("winds down at the ceiling");
        assert_eq!(
            record.decision,
            BudgetDecision::WindDown {
                reason: WindDownReason::HardCeiling
            }
        );
        assert!(minutes(at) + CHECKPOINT_LEAD >= minutes(90));
        assert!(minutes(at) < minutes(90), "checkpoint before the ceiling");
    }

    #[test]
    fn a_stalled_run_ends_early_with_the_reason() {
        let mut handler = BudgetHandler::new(budget(60, 180), RuleConfig::default());
        handler.observe(sample(0, 0));
        handler.observe(sample(5, 50));
        let mut decision = BudgetDecision::Continue;
        for at in (10..=30).step_by(5) {
            decision = handler.observe(sample(at, 50)).decision;
        }
        assert_eq!(
            decision,
            BudgetDecision::WindDown {
                reason: WindDownReason::Stalled
            }
        );
        assert_eq!(handler.deadline(), minutes(60));
    }

    #[test]
    fn a_gate_within_its_usual_duration_is_not_a_stall() {
        let mut handler = BudgetHandler::new(budget(60, 180), RuleConfig::default());
        for at in (0..=50).step_by(5) {
            let mut gate = sample(at, 100);
            gate.gate_elapsed = Some(minutes(at));
            gate.gate_expected = Some(minutes(40));
            let record = handler.observe(gate);
            assert!(
                !matches!(record.decision, BudgetDecision::WindDown { .. }),
                "{record:?}"
            );
        }
        assert!(handler.deadline() > minutes(60));
        assert!(
            handler.extensions()[0]
                .reason
                .contains("of its usual duration")
        );
    }

    #[test]
    fn a_looping_run_stops_after_the_same_error_repeats() {
        let mut handler = BudgetHandler::new(budget(60, 180), RuleConfig::default());
        let mut decisions = Vec::new();
        for at in 0..3 {
            let mut failing = sample(at, at * 10);
            failing.error_signature = Some("E0308 src/lib.rs".into());
            failing.errors_seen = at + 1;
            decisions.push(handler.observe(failing).decision);
        }
        assert_eq!(decisions[1], BudgetDecision::Continue);
        assert_eq!(
            decisions[2],
            BudgetDecision::WindDown {
                reason: WindDownReason::Looping
            }
        );
    }

    #[test]
    fn a_failure_still_being_repaired_is_not_a_loop() {
        let mut handler = BudgetHandler::new(budget(60, 180), RuleConfig::default());
        for at in (0..=30).step_by(5) {
            let mut repairing = sample(at, at * 10);
            repairing.error_signature = Some("E0308 src/lib.rs".into());
            repairing.errors_seen = 1;
            let record = handler.observe(repairing);
            assert_eq!(record.decision, BudgetDecision::Continue, "{record:?}");
        }
        // A different error on the next attempt starts the count again.
        let mut other = sample(35, 400);
        other.error_signature = Some("E0599 src/main.rs".into());
        other.errors_seen = 2;
        assert_eq!(handler.observe(other).decision, BudgetDecision::Continue);
    }

    #[test]
    fn a_long_cold_gate_without_history_is_not_a_stall() {
        let mut handler = BudgetHandler::new(budget(60, 180), RuleConfig::default());
        handler.observe(sample(0, 100));
        // A 40-minute cold `cargo test` with no diff change and no history.
        for at in (5..=45).step_by(5) {
            let mut gate = sample(at, 100);
            gate.phase = Some(RunPhase::Gate);
            gate.gate_elapsed = Some(minutes(at - 5));
            let record = handler.observe(gate);
            assert!(
                !matches!(record.decision, BudgetDecision::WindDown { .. }),
                "{record:?}"
            );
        }
        assert!(
            handler.deadline() > minutes(60),
            "extended while the gate runs"
        );
        assert!(
            handler.extensions()[0]
                .reason
                .contains("no measured duration")
        );
    }

    #[test]
    fn a_gate_far_past_its_usual_duration_with_no_change_stalls() {
        let mut handler = BudgetHandler::new(budget(60, 180), RuleConfig::default());
        let mut decision = BudgetDecision::Continue;
        for at in (0..=40).step_by(5) {
            let mut gate = sample(at, 100);
            gate.gate_elapsed = Some(minutes(at));
            gate.gate_expected = Some(minutes(10));
            decision = handler.observe(gate).decision;
            if decision != BudgetDecision::Continue {
                break;
            }
        }
        assert_eq!(
            decision,
            BudgetDecision::WindDown {
                reason: WindDownReason::Stalled
            }
        );
    }

    #[test]
    fn a_long_gate_without_history_is_not_a_stall() {
        // RUSTGRID-128: the diff stopped changing, then the worker's full
        // gate ran for 20 minutes. With no measured duration it is healthy.
        let mut handler = BudgetHandler::new(budget(120, 240), RuleConfig::default());
        handler.observe(sample(0, 0));
        handler.observe(sample(5, 300));
        for at in (10..=40).step_by(5) {
            let mut gate = sample(at, 300);
            gate.gate_elapsed = Some(minutes(at - 10));
            let decision = handler.observe(gate).decision;
            assert_eq!(decision, BudgetDecision::Continue, "at {at} min");
        }
    }

    #[test]
    fn the_session_after_a_long_gate_gets_a_full_stall_window() {
        // ADD-607: the gates ran 18 minutes with no diff change, and the
        // repair session that followed was called stalled 2 minutes in.
        let rules = RuleConfig::default();
        let mut handler = BudgetHandler::new(budget(120, 240), rules);
        handler.observe(sample(0, 100));
        for at in (1..=19).step_by(2) {
            let mut gate = sample(at, 100);
            gate.gate_elapsed = Some(minutes(at - 1));
            gate.gate_expected = Some(minutes(20));
            handler.observe(gate);
        }
        // The gate ended at 19 minutes; the repair session has changed
        // nothing yet.
        for at in [21, 25, 30, 35] {
            let decision = handler.observe(sample(at, 100)).decision;
            assert_eq!(decision, BudgetDecision::Continue, "at {at} min");
        }
        let at = 19 + rules.stall_after.as_secs() / 60;
        assert_eq!(
            handler.observe(sample(at, 100)).decision,
            BudgetDecision::WindDown {
                reason: WindDownReason::Stalled
            },
            "a full window after the gate, it is a stall again"
        );
    }

    #[test]
    fn huge_inputs_saturate_instead_of_panicking() {
        let huge = TimeBudget::resolve(Duration::from_secs(u64::MAX / 2), None, None, None);
        assert_eq!(huge.ceiling, huge.soft);
        let history = DurationHistory::default();
        let limit = history.elastic_limit("o/r", "gate", Duration::MAX, Duration::MAX);
        assert_eq!(limit, Duration::MAX);
        let mut handler = BudgetHandler::new(budget(60, 180), RuleConfig::default());
        let mut gate = sample(55, 100);
        gate.gate_elapsed = Some(minutes(1));
        gate.gate_expected = Some(Duration::MAX);
        let record = handler.observe(gate);
        assert!(record.deadline <= minutes(180));
    }

    #[test]
    fn the_checkpoint_time_leads_the_deadline() {
        let handler = BudgetHandler::new(budget(60, 90), RuleConfig::default());
        assert_eq!(handler.checkpoint_at(), minutes(50));
    }

    #[test]
    fn parses_agent_estimates_tolerantly() {
        let wrapped = parse_agent_estimate(
            "noise\n`RUSTGRID_PROGRESS: {\"phase\":\"implementing\",\"done_percent\":\"80%\",\"remaining_minutes\":\"12\",\"blockers\":\"flaky test\",\"extra\":1}` and more",
        )
        .unwrap();
        assert_eq!(wrapped.done_percent, Some(80.0));
        assert_eq!(wrapped.remaining_minutes, Some(12.0));
        assert_eq!(wrapped.blockers, ["flaky test"]);
        // The prompt's own template is not an estimate.
        assert_eq!(parse_agent_estimate(PROGRESS_INSTRUCTION), None);
        assert_eq!(parse_agent_estimate("RUSTGRID_PROGRESS: {not json}"), None);
        assert_eq!(parse_agent_estimate("RUSTGRID_PROGRESS: {}"), None);
        let bounded = parse_agent_estimate(&format!(
            "RUSTGRID_PROGRESS: {{\"done_percent\":250,\"blockers\":[{}]}}",
            vec![format!("\"{}\"", "x".repeat(300)); 8].join(",")
        ))
        .unwrap();
        assert_eq!(bounded.done_percent, Some(100.0));
        assert_eq!(bounded.blockers.len(), MAX_BLOCKERS);
        assert!(
            bounded
                .blockers
                .iter()
                .all(|b| b.len() <= MAX_ESTIMATE_TEXT)
        );
        let oversized = format!(
            "RUSTGRID_PROGRESS: {{\"remaining_minutes\":5,\"blockers\":[\"{}\"]}}",
            "x".repeat(MAX_PROGRESS_LINE)
        );
        assert_eq!(
            parse_agent_estimate(&oversized),
            None,
            "oversized lines are ignored"
        );
        let latest = parse_agent_estimate(
            "RUSTGRID_PROGRESS: {\"remaining_minutes\":30}\nRUSTGRID_PROGRESS: {\"remaining_minutes\":10}",
        )
        .unwrap();
        assert_eq!(latest.remaining_minutes, Some(10.0));
        assert!(
            PROGRESS_INSTRUCTION.len() < 500,
            "the prompt text stays small"
        );
    }

    #[test]
    fn a_growing_estimate_stops_extensions() {
        let mut handler = BudgetHandler::new(budget(60, 240), RuleConfig::default());
        let mut reasons = Vec::new();
        for at in (40..=120).step_by(5) {
            let mut growing = sample(at, at * 10);
            growing.agent_estimate = Some(AgentEstimate {
                phase: None,
                done_percent: None,
                remaining_minutes: Some(at as f64),
                blockers: Vec::new(),
            });
            if let BudgetDecision::WindDown { reason } = handler.observe(growing).decision {
                reasons.push(reason);
                break;
            }
        }
        assert_eq!(reasons, [WindDownReason::EstimateGrowing]);
        assert!(handler.extensions().len() >= 2);
    }

    #[test]
    fn the_agent_estimate_alone_never_extends() {
        let mut handler = BudgetHandler::new(budget(60, 180), RuleConfig::default());
        handler.observe(sample(40, 100));
        let mut idle = sample(52, 100);
        idle.agent_estimate = parse_agent_estimate(
            r#"RUSTGRID_PROGRESS: {"phase":"implementing","done_percent":90,"remaining_minutes":5,"blockers":[]}"#,
        );
        assert!(idle.agent_estimate.is_some());
        let record = handler.observe(idle);
        assert!(!record.progressing);
        assert_eq!(
            record.decision,
            BudgetDecision::WindDown {
                reason: WindDownReason::DeadlineReached
            }
        );
    }

    #[test]
    fn a_progressing_run_is_never_extended_by_less_than_a_step() {
        let mut handler = BudgetHandler::new(budget(60, 180), RuleConfig::default());
        handler.observe(sample(40, 100));
        let mut near = sample(46, 200);
        near.agent_estimate = Some(AgentEstimate {
            phase: None,
            done_percent: Some(90.0),
            remaining_minutes: Some(5.0),
            blockers: Vec::new(),
        });
        let record = handler.observe(near);
        assert!(matches!(
            record.decision,
            BudgetDecision::Extend { by, .. } if by == minutes(15)
        ));
        assert_eq!(record.deadline, minutes(75));
    }

    fn agent_done(mut sample: ProgressSample) -> ProgressSample {
        sample.agent_estimate = parse_agent_estimate(
            r#"RUSTGRID_PROGRESS: {"phase":"validating","done_percent":100,"remaining_minutes":0,"blockers":[]}"#,
        );
        assert!(sample.agent_estimate.is_some());
        sample
    }

    #[test]
    fn an_estimate_flat_at_zero_is_not_growing() {
        let mut handler = BudgetHandler::new(budget(60, 240), RuleConfig::default());
        for at in 40..=200 {
            let record = handler.observe(agent_done(sample(at, at * 10)));
            assert!(
                !matches!(record.decision, BudgetDecision::WindDown { .. }),
                "{record:?}"
            );
        }
        assert!(handler.extensions().len() >= 3);
        assert!(handler.extensions().iter().all(|e| e.by >= minutes(15)));
    }

    /// Observes a gate from minute `start` for `length` minutes, sampled
    /// every minute after the agent said it had nothing left to do.
    fn observe_gate(
        handler: &mut BudgetHandler,
        start: u64,
        length: u64,
        expected: Option<Duration>,
        limit: Duration,
    ) {
        for at in 0..start {
            handler.observe(sample(at, at.min(5) * 10 + at / 9));
        }
        for at in start..=start + length {
            assert!(minutes(at) < handler.deadline(), "stopped at {at} min");
            let mut gate = agent_done(sample(at, 60));
            gate.phase = Some(RunPhase::Gate);
            gate.gate_elapsed = Some(minutes(at - start));
            gate.gate_expected = expected;
            gate.gate_limit = Some(limit);
            let record = handler.observe(gate);
            assert!(
                !matches!(record.decision, BudgetDecision::WindDown { .. }),
                "{record:?}"
            );
        }
    }

    #[test]
    fn one_extension_covers_a_cold_gate_that_starts_near_the_deadline() {
        // A 35-minute cold gate from minute 55 of a 75-minute deadline.
        let mut handler = BudgetHandler::new(budget(75, 180), RuleConfig::default());
        observe_gate(&mut handler, 55, 35, None, minutes(135));
        assert_eq!(handler.extensions().len(), 1, "{:?}", handler.extensions());
        assert!(handler.deadline() <= minutes(180));
    }

    #[test]
    fn the_gate_of_run_1096101e_is_extended_instead_of_wound_down() {
        // RUSTGRID-198: the agent finished at minute 2 with 0 min left and
        // the backend gate ran from minute 5 on a server with no history. It
        // used to get two 1-minute extensions and then a wind-down.
        let mut handler = BudgetHandler::new(budget(60, 180), RuleConfig::default());
        observe_gate(&mut handler, 5, 100, None, minutes(135));
        assert_eq!(handler.extensions().len(), 1, "{:?}", handler.extensions());
    }

    #[test]
    fn the_gate_of_rustgrid_104_is_extended_instead_of_wound_down() {
        // A gate at 18 and 22 times its usual 30 seconds, but inside its own
        // limit, decided on twice within a second.
        let mut handler = BudgetHandler::new(budget(60, 180), RuleConfig::default());
        for (at, diff) in [(40, 100), (50, 200)] {
            handler.observe(sample(at, diff));
        }
        for seconds in [3_600, 3_601, 3_602, 3_660] {
            let mut gate = agent_done(sample(60, 300));
            gate.at = Duration::from_secs(seconds);
            gate.gate_elapsed = Some(Duration::from_secs(seconds - 3_062));
            gate.gate_expected = Some(Duration::from_secs(30));
            gate.gate_limit = Some(minutes(45));
            let record = handler.observe(gate);
            assert!(
                !matches!(record.decision, BudgetDecision::WindDown { .. }),
                "{record:?}"
            );
        }
        let last = handler.extensions().last().unwrap();
        assert!(last.by >= minutes(15), "{last:?}");
        assert!(handler.deadline() >= minutes(51 + 45));
    }

    #[test]
    fn a_gate_past_its_own_limit_no_longer_counts_as_progress() {
        let mut gate = sample(50, 100);
        gate.gate_elapsed = Some(minutes(46));
        gate.gate_limit = Some(minutes(45));
        assert!(!gate.gate_running_healthy());
    }

    #[test]
    fn the_cost_ceiling_stops_extensions() {
        let mut limited = budget(60, 180);
        limited.max_total_tokens = Some(1_000_000);
        let mut handler = BudgetHandler::new(limited, RuleConfig::default());
        handler.observe(sample(40, 100));
        let mut costly = sample(50, 300);
        costly.total_tokens = 1_000_000;
        assert_eq!(
            handler.observe(costly).decision,
            BudgetDecision::WindDown {
                reason: WindDownReason::CostCeiling
            }
        );
        assert_eq!(handler.deadline(), minutes(60));
    }

    #[test]
    fn a_person_adds_time_within_the_ceiling() {
        let mut handler = BudgetHandler::new(budget(60, 90), RuleConfig::default());
        assert_eq!(
            handler.add_time(minutes(10), minutes(20), "operator"),
            minutes(20)
        );
        assert_eq!(
            handler.add_time(minutes(11), minutes(20), "operator"),
            minutes(10)
        );
        assert_eq!(handler.deadline(), minutes(90));
    }

    #[test]
    fn decisions_record_their_inputs() {
        let mut handler = BudgetHandler::new(budget(60, 90), RuleConfig::default());
        let record = handler.observe(sample(1, 10));
        let json = serde_json::to_value(&record).unwrap();
        assert_eq!(json["decision"]["decision"], "continue");
        assert_eq!(json["sample"]["diff_lines"], 10);
        assert_eq!(json["ceiling"]["secs"], 5400);
    }

    #[test]
    fn parses_test_counts_from_gate_output() {
        let cargo = "test result: ok. 12 passed; 0 failed; 1 ignored\ntest result: FAILED. 3 passed; 2 failed;";
        assert_eq!(parse_test_counts(cargo), Some((15, 2)));
        assert_eq!(
            parse_test_counts("Tests:       1 failed, 41 passed, 42 total"),
            Some((41, 1))
        );
        assert_eq!(parse_test_counts("compiling"), None);
    }

    #[test]
    fn elastic_gate_limits_use_history_and_a_cold_cache_allowance() {
        let configured = Duration::from_secs(900);
        let ceiling = Duration::from_secs(4 * 3600);
        let mut history = DurationHistory::default();
        assert_eq!(
            history.elastic_limit("o/r", "cargo test", configured, ceiling),
            Duration::from_secs(2700),
            "cold cache"
        );
        for seconds in [100, 200, 300, 400, 1000] {
            history.record("o/r", "cargo test", Duration::from_secs(seconds));
        }
        assert_eq!(
            history.p50("o/r", "cargo test"),
            Some(Duration::from_secs(300))
        );
        assert_eq!(
            history.p90("o/r", "cargo test"),
            Some(Duration::from_secs(1000))
        );
        assert_eq!(
            history.elastic_limit("o/r", "cargo test", configured, ceiling),
            Duration::from_secs(1500)
        );
        let mut fast = DurationHistory::default();
        for runs in 1..=HISTORY_MIN_SAMPLES {
            assert_eq!(
                fast.elastic_limit("o/r", "fmt", configured, ceiling),
                Duration::from_secs(2700),
                "the cold-cache allowance holds until there are enough samples"
            );
            assert_eq!(fast.expected("o/r", "fmt"), None);
            fast.record("o/r", "fmt", Duration::from_secs(5));
            assert_eq!(fast.repositories["o/r"]["fmt"].len(), runs);
        }
        assert_eq!(fast.expected("o/r", "fmt"), Some(Duration::from_secs(5)));
        assert_eq!(fast.expected("other/repo", "fmt"), None);
        assert_eq!(fast.expected("o/r", "cargo test"), None);
        assert_eq!(
            fast.elastic_limit("o/r", "fmt", configured, ceiling),
            configured,
            "never below today's limit"
        );
        assert_eq!(
            history.elastic_limit("o/r", "cargo test", configured, Duration::from_secs(1200)),
            Duration::from_secs(1200)
        );
    }

    #[test]
    fn history_keeps_the_last_durations_and_round_trips() {
        let directory = tempfile::tempdir().unwrap();
        let path = DurationHistory::path(directory.path());
        let mut history = DurationHistory::load(&path);
        for seconds in 0..(HISTORY_LIMIT as u64 + 5) {
            history.record("o/r", "gate", Duration::from_secs(seconds));
        }
        history.save(&path).unwrap();
        let loaded = DurationHistory::load(&path);
        assert_eq!(loaded, history);
        assert_eq!(loaded.repositories["o/r"]["gate"].len(), HISTORY_LIMIT);
        assert_eq!(loaded.repositories["o/r"]["gate"][0], 5);
    }

    #[test]
    fn parallel_updates_keep_every_duration_and_a_corrupt_file_starts_empty() {
        let directory = tempfile::tempdir().unwrap();
        let path = DurationHistory::path(directory.path());
        fs::write(&path, b"{ not json").unwrap();
        assert_eq!(DurationHistory::load(&path), DurationHistory::default());
        let threads: Vec<_> = (0..4)
            .map(|run| {
                let path = path.clone();
                std::thread::spawn(move || {
                    for seconds in 0..5 {
                        DurationHistory::update(&path, |history| {
                            history.record(
                                "o/r",
                                &format!("step-{run}"),
                                Duration::from_secs(seconds),
                            );
                        })
                        .unwrap();
                    }
                })
            })
            .collect();
        for thread in threads {
            thread.join().unwrap();
        }
        let history = DurationHistory::load(&path);
        for run in 0..4 {
            assert_eq!(history.repositories["o/r"][&format!("step-{run}")].len(), 5);
        }
        let leftovers = fs::read_dir(directory.path())
            .unwrap()
            .filter_map(|entry| entry.ok())
            .filter(|entry| entry.file_name().to_string_lossy().ends_with(".tmp"))
            .count();
        assert_eq!(leftovers, 0);
    }

    #[test]
    fn history_size_is_bounded() {
        let mut history = DurationHistory::default();
        for step in 0..HISTORY_MAX_STEPS + 5 {
            history.record("o/r", &format!("step-{step}"), Duration::from_secs(1));
        }
        assert_eq!(history.repositories["o/r"].len(), HISTORY_MAX_STEPS);
        for repository in 0..HISTORY_MAX_REPOSITORIES + 5 {
            history.record(&format!("o/r{repository}"), "gate", Duration::from_secs(1));
        }
        assert_eq!(history.repositories.len(), HISTORY_MAX_REPOSITORIES);
        let long = "x".repeat(1000);
        let mut named = DurationHistory::default();
        named.record(&long, &long, Duration::from_secs(7));
        assert_eq!(named.p90(&long, &long), Some(Duration::from_secs(7)));
        assert!(
            named
                .repositories
                .keys()
                .all(|key| key.len() <= HISTORY_MAX_NAME)
        );
    }

    #[test]
    fn the_checkpoint_section_keeps_the_rest_of_the_body() {
        let first = format!("{CHECKPOINT_SECTION_START}\nfirst\n{CHECKPOINT_SECTION_END}\n");
        let body = with_checkpoint_section("Fixes the thing.", &first);
        assert_eq!(body, format!("Fixes the thing.\n\n{first}"));
        let second = format!("{CHECKPOINT_SECTION_START}\nsecond\n{CHECKPOINT_SECTION_END}\n");
        let updated = with_checkpoint_section(&format!("{body}Footer\n"), &second);
        assert_eq!(updated, format!("Fixes the thing.\n\n{second}Footer\n"));
        assert_eq!(with_checkpoint_section("", &first), first);
    }

    #[test]
    fn secrets_and_build_output_stay_out_of_checkpoints() {
        let directory = tempfile::tempdir().unwrap();
        fs::write(directory.path().join("Cargo.toml"), "").unwrap();
        let excluded = |path| excluded_from_checkpoint(directory.path(), path);
        for path in [
            ".env",
            "app/.env.local",
            "certs/server.pem",
            "deploy/id_ed25519",
            ".npmrc",
            "target/debug/app",
            "web/node_modules/x/index.js",
        ] {
            assert!(excluded(path), "{path}");
        }
        for path in [
            ".env.example",
            "src/target/mod.rs",
            "src/lib.rs",
            "deploy/id_ed25519.pub",
            "keys.rs",
        ] {
            assert!(!excluded(path), "{path}");
        }
    }
}

#[cfg(test)]
mod checkpoint_tests {
    use std::path::Path;

    use super::*;
    use crate::{
        command,
        config::RepoConfig,
        git::Repo,
        github::{
            GitHubClient,
            test_support::{http_response, scripted_github},
        },
    };

    fn git(root: &Path, args: &[&str]) -> String {
        command::checked("git", args, root).unwrap()
    }

    /// A bare remote with one commit on `main`, and a worker clone on the
    /// run's branch `agent/rg-1-fix`.
    fn run_clone(directory: &Path) -> (Repo, std::path::PathBuf) {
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
        (Repo { root: clone }, remote)
    }

    static NO_BASELINE: BTreeSet<String> = BTreeSet::new();

    fn request(branch: &str) -> CheckpointRequest<'_> {
        CheckpointRequest {
            ticket_key: "RG-1",
            ticket_title: "Fix",
            branch,
            default_branch: "main",
            baseline: &NO_BASELINE,
            expected_remote: None,
            reason: WindDownReason::Stalled,
            done: "parser implemented",
            remaining: "wire the CLI",
            gate_status: "cargo test: 3 failed",
        }
    }

    fn repo_config() -> RepoConfig {
        RepoConfig {
            owner: "o".into(),
            name: "r".into(),
        }
    }

    #[test]
    fn a_checkpoint_commits_pushes_and_opens_a_draft_pull_request() {
        let directory = tempfile::tempdir().unwrap();
        let (repo, remote) = run_clone(directory.path());
        fs::write(repo.root.join("file.txt"), "work in progress\n").unwrap();
        fs::write(repo.root.join("new.txt"), "new\n").unwrap();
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

        let checkpoint = checkpoint(
            &repo,
            &github,
            &repo_config(),
            &request("agent/rg-1-fix"),
            "token",
            "https://github.com",
        )
        .unwrap();

        assert!(checkpoint.wip_committed);
        assert_eq!(
            git(&repo.root, &["log", "-1", "--format=%s"]),
            "WIP: RG-1 checkpoint"
        );
        assert_eq!(
            git(&remote, &["rev-parse", "agent/rg-1-fix"]),
            checkpoint.commit
        );
        assert!(git(&repo.root, &["status", "--porcelain"]).is_empty());
        assert_eq!(git(&remote, &["show", "agent/rg-1-fix:new.txt"]), "new");
        assert_ne!(git(&remote, &["rev-parse", "main"]), checkpoint.commit);
        let requests = requests.try_iter().collect::<Vec<_>>();
        assert_eq!(requests.len(), 2);
        assert!(requests[0].starts_with("GET /api/v3/repos/o/r/pulls?state=open"));
        assert!(requests[1].starts_with("POST /api/v3/repos/o/r/pulls "));
        assert_eq!(checkpoint.pull_request_number, 9);
        assert_eq!(
            checkpoint.failure_message("agent/rg-1-fix"),
            "timed out with checkpoint: agent/rg-1-fix https://github.com/o/r/pull/9"
        );
    }

    #[test]
    fn a_checkpoint_updates_the_open_pull_request() {
        let directory = tempfile::tempdir().unwrap();
        let (repo, remote) = run_clone(directory.path());
        fs::write(repo.root.join("file.txt"), "first\n").unwrap();
        git(&repo.root, &["commit", "--quiet", "-am", "RG-1: first"]);
        git(&repo.root, &["push", "--quiet", "origin", "agent/rg-1-fix"]);
        fs::write(repo.root.join("file.txt"), "second\n").unwrap();
        let open = r#"{"number":4,"html_url":"https://github.com/o/r/pull/4","draft":true}"#;
        let Some((url, requests)) = scripted_github(vec![
            http_response("200 OK", "", &format!("[{open}]")),
            http_response("200 OK", "", open),
        ]) else {
            return;
        };
        let github = GitHubClient::new("token", &url).unwrap();

        let checkpoint = checkpoint(
            &repo,
            &github,
            &repo_config(),
            &request("agent/rg-1-fix"),
            "token",
            "https://github.com",
        )
        .unwrap();

        assert_eq!(
            git(&remote, &["rev-parse", "agent/rg-1-fix"]),
            checkpoint.commit
        );
        assert_eq!(
            git(&remote, &["log", "-1", "--format=%s", "agent/rg-1-fix~1"]),
            "RG-1: first"
        );
        let requests = requests.try_iter().collect::<Vec<_>>();
        assert!(requests[1].starts_with("PATCH /api/v3/repos/o/r/pulls/4 "));
        assert_eq!(checkpoint.pull_request_number, 4);
    }

    #[test]
    fn a_checkpoint_never_pushes_to_the_default_branch() {
        let directory = tempfile::tempdir().unwrap();
        let (repo, remote) = run_clone(directory.path());
        git(&repo.root, &["switch", "--quiet", "main"]);
        fs::write(repo.root.join("file.txt"), "changed\n").unwrap();
        let before = git(&remote, &["rev-parse", "main"]);
        let github = GitHubClient::new("token", "http://127.0.0.1:9").unwrap();

        let error = checkpoint(
            &repo,
            &github,
            &repo_config(),
            &request("main"),
            "token",
            "https://github.com",
        )
        .unwrap_err();

        assert!(format!("{error:#}").contains("default branch"), "{error:#}");
        assert_eq!(git(&remote, &["rev-parse", "main"]), before);
        assert!(!git(&repo.root, &["status", "--porcelain"]).is_empty());
    }

    #[test]
    fn a_checkpoint_checks_the_remote_default_branch_too() {
        let directory = tempfile::tempdir().unwrap();
        let (repo, remote) = run_clone(directory.path());
        git(&repo.root, &["switch", "--quiet", "main"]);
        fs::write(repo.root.join("file.txt"), "changed\n").unwrap();
        let before = git(&remote, &["rev-parse", "main"]);
        let github = GitHubClient::new("token", "http://127.0.0.1:9").unwrap();
        let mut wrong_manifest = request("main");
        wrong_manifest.default_branch = "trunk";

        let error = checkpoint(
            &repo,
            &github,
            &repo_config(),
            &wrong_manifest,
            "token",
            "https://github.com",
        )
        .unwrap_err();

        assert!(format!("{error:#}").contains("default branch"), "{error:#}");
        assert_eq!(git(&remote, &["rev-parse", "main"]), before);
        assert_eq!(
            git(&repo.root, &["log", "-1", "--format=%s"]),
            "base",
            "nothing committed"
        );
    }

    #[test]
    fn a_checkpoint_leaves_out_secrets_and_preexisting_work() {
        let directory = tempfile::tempdir().unwrap();
        let (repo, remote) = run_clone(directory.path());
        fs::write(repo.root.join("operator-notes.txt"), "mine\n").unwrap();
        let baseline = repo.dirty_paths().unwrap();
        fs::write(repo.root.join("file.txt"), "work in progress\n").unwrap();
        fs::write(repo.root.join(".env"), "TOKEN=secret\n").unwrap();
        let Some((url, _requests)) = scripted_github(vec![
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
        let mut with_baseline = request("agent/rg-1-fix");
        with_baseline.baseline = &baseline;

        let checkpoint = checkpoint(
            &repo,
            &github,
            &repo_config(),
            &with_baseline,
            "token",
            "https://github.com",
        )
        .unwrap();

        assert_eq!(checkpoint.skipped_paths, [".env"]);
        let files = git(&remote, &["ls-tree", "-r", "--name-only", "agent/rg-1-fix"]);
        assert_eq!(files, "file.txt");
        assert!(repo.root.join(".env").exists(), "left in the workspace");
    }

    #[test]
    fn a_checkpoint_without_a_lease_never_overwrites_remote_work() {
        let directory = tempfile::tempdir().unwrap();
        let (repo, remote) = run_clone(directory.path());
        // Someone else pushed to the run's branch from another clone.
        let other = directory.path().join("other");
        git(
            directory.path(),
            &[
                "clone",
                "--quiet",
                remote.to_str().unwrap(),
                other.to_str().unwrap(),
            ],
        );
        git(&other, &["config", "user.email", "person@example.com"]);
        git(&other, &["config", "user.name", "Person"]);
        git(&other, &["switch", "--quiet", "-c", "agent/rg-1-fix"]);
        fs::write(other.join("theirs.txt"), "theirs\n").unwrap();
        git(&other, &["add", "--all"]);
        git(&other, &["commit", "--quiet", "-m", "their fix"]);
        git(&other, &["push", "--quiet", "origin", "agent/rg-1-fix"]);
        let theirs = git(&remote, &["rev-parse", "agent/rg-1-fix"]);
        fs::write(repo.root.join("file.txt"), "work in progress\n").unwrap();
        let github = GitHubClient::new("token", "http://127.0.0.1:9").unwrap();

        let error = checkpoint(
            &repo,
            &github,
            &repo_config(),
            &request("agent/rg-1-fix"),
            "token",
            "https://github.com",
        )
        .unwrap_err();

        assert!(format!("{error:#}").contains("push"), "{error:#}");
        assert_eq!(git(&remote, &["rev-parse", "agent/rg-1-fix"]), theirs);
    }

    #[test]
    fn a_checkpoint_with_nothing_to_save_is_refused() {
        let directory = tempfile::tempdir().unwrap();
        let (repo, remote) = run_clone(directory.path());
        let github = GitHubClient::new("token", "http://127.0.0.1:9").unwrap();

        let error = checkpoint(
            &repo,
            &github,
            &repo_config(),
            &request("agent/rg-1-fix"),
            "token",
            "https://github.com",
        )
        .unwrap_err();

        assert!(
            format!("{error:#}").contains("nothing to checkpoint"),
            "{error:#}"
        );
        assert!(
            git(&remote, &["branch", "--list", "agent/rg-1-fix"]).is_empty(),
            "no branch pushed"
        );
    }
}
