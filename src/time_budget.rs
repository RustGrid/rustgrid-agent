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
    collections::BTreeMap,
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
pub const HISTORY_FILE: &str = "duration-history.json";

/// Line prefix the agent uses to report its own progress estimate.
pub const PROGRESS_MARKER: &str = "RUSTGRID_PROGRESS:";

/// Prompt instruction asking the agent for its progress estimate.
pub const PROGRESS_INSTRUCTION: &str = "At each milestone (plan ready, implementation done, focused validation done), report your progress on one line as `RUSTGRID_PROGRESS: {\"phase\":\"<planning|implementing|validating|repairing>\",\"done_percent\":<0-100>,\"remaining_minutes\":<number>,\"blockers\":[\"<short text>\"]}`. The worker uses it as one signal for the run's time budget.";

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
    /// Cost ceiling: total tokens past which no extension is granted.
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
            .unwrap_or_else(|| (soft * 3).min(DEFAULT_CEILING_CAP))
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

/// Returns the last valid progress estimate in agent output, if any.
pub fn parse_agent_estimate(text: &str) -> Option<AgentEstimate> {
    text.lines().rev().find_map(|line| {
        let (_, rest) = line.split_once(PROGRESS_MARKER)?;
        serde_json::from_str::<AgentEstimate>(rest.trim().trim_matches('`')).ok()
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
    /// `git diff --stat` insertions plus deletions against the base.
    pub diff_lines: u64,
    pub changed_files: u64,
    pub commits: u64,
    pub tests_passed: u64,
    pub tests_failed: u64,
    /// Normalized signature of the latest error, if the run is failing.
    pub error_signature: Option<String>,
    /// How long the current gate step has run, and its measured usual time.
    pub gate_elapsed: Option<Duration>,
    pub gate_expected: Option<Duration>,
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
            (Some(elapsed), Some(expected)) => elapsed <= expected.mul_f64(1.5),
            _ => false,
        }
    }

    fn gate_remaining(&self) -> Option<Duration> {
        match (self.gate_elapsed, self.gate_expected) {
            (Some(elapsed), Some(expected)) => Some(expected.mul_f64(1.5).saturating_sub(elapsed)),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct RuleConfig {
    /// Window in which diff growth or test improvement counts as progress.
    pub window: Duration,
    /// No progress for this long stops the run.
    pub stall_after: Duration,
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
    estimate: Option<Duration>,
}

pub struct BudgetHandler {
    budget: TimeBudget,
    rules: RuleConfig,
    deadline: Duration,
    extensions: Vec<Extension>,
    non_shrinking_extensions: u32,
    last_work: Option<((u64, u64, u64, u64), Duration)>,
    history: Vec<ProgressSample>,
}

impl BudgetHandler {
    pub fn new(budget: TimeBudget, rules: RuleConfig) -> Self {
        Self {
            budget,
            rules,
            deadline: budget.soft,
            extensions: Vec::new(),
            non_shrinking_extensions: 0,
            last_work: None,
            history: Vec::new(),
        }
    }

    pub fn deadline(&self) -> Duration {
        self.deadline
    }

    pub fn extensions(&self) -> &[Extension] {
        &self.extensions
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
        let last_change = match self.last_work {
            Some((previous, changed_at)) if previous == work => changed_at,
            _ => now,
        };
        self.last_work = Some((work, last_change));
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
        let window_start = now.saturating_sub(self.rules.window.max(self.rules.stall_after));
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
        grew || sample.gate_within_usual()
    }

    fn remaining_estimate(sample: &ProgressSample) -> Option<Duration> {
        sample
            .gate_remaining()
            .or_else(|| sample.agent_estimate.as_ref()?.remaining())
    }

    fn repeated_error(&self, sample: &ProgressSample) -> bool {
        let Some(signature) = sample.error_signature.as_deref() else {
            return false;
        };
        let repeats = 1 + self
            .history
            .iter()
            .rev()
            .take_while(|previous| previous.error_signature.as_deref() == Some(signature))
            .count();
        repeats >= self.rules.repeat_limit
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
        if now.saturating_sub(last_change) >= self.rules.stall_after && !sample.gate_within_usual()
        {
            return wind_down(WindDownReason::Stalled);
        }
        if self.repeated_error(sample) {
            return wind_down(WindDownReason::Looping);
        }
        if now + self.rules.near_deadline < self.deadline {
            return BudgetDecision::Continue;
        }
        let room = self.budget.ceiling.saturating_sub(self.deadline);
        let final_deadline_close = now + self.rules.checkpoint_lead >= self.deadline;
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
        let shrinking = match (previous_estimate, estimate) {
            (Some(previous), Some(current)) => current < previous,
            _ => true,
        };
        let non_shrinking = if shrinking {
            0
        } else {
            self.non_shrinking_extensions + 1
        };
        if non_shrinking >= 2 {
            return wind_down(WindDownReason::EstimateGrowing);
        }
        self.non_shrinking_extensions = non_shrinking;
        let wanted = estimate
            .map(|remaining| remaining.mul_f64(1.3).min(self.budget.step))
            .unwrap_or(self.budget.step)
            .max(Duration::from_secs(60));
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
                elapsed.as_secs() * 100 / expected.as_secs().max(1)
            ));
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

    /// Writes atomically through a temporary file.
    pub fn save(&self, path: &Path) -> io::Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let temporary = path.with_extension("json.tmp");
        fs::write(&temporary, serde_json::to_vec_pretty(self)?)?;
        fs::rename(temporary, path)
    }

    pub fn record(&mut self, repository: &str, step: &str, duration: Duration) {
        let durations = self
            .repositories
            .entry(repository.into())
            .or_default()
            .entry(step.into())
            .or_default();
        durations.push(duration.as_secs());
        let excess = durations.len().saturating_sub(HISTORY_LIMIT);
        durations.drain(..excess);
    }

    fn percentile(&self, repository: &str, step: &str, percent: usize) -> Option<Duration> {
        let mut durations = self.repositories.get(repository)?.get(step)?.clone();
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

    /// The usual duration of a gate step: p90 × 1.5.
    pub fn expected(&self, repository: &str, step: &str) -> Option<Duration> {
        self.p90(repository, step).map(|p90| p90.mul_f64(1.5))
    }

    /// Elastic limit for a gate step: p90 × 1.5 from history, or the
    /// configured limit × [`COLD_CACHE_FACTOR`] on the first run. Never below
    /// the configured limit, and never above `ceiling`.
    pub fn elastic_limit(
        &self,
        repository: &str,
        step: &str,
        configured: Duration,
        ceiling: Duration,
    ) -> Duration {
        let elastic = self
            .expected(repository, step)
            .unwrap_or(configured * COLD_CACHE_FACTOR);
        elastic.min(ceiling.max(configured)).max(configured)
    }
}

/// What a checkpoint saves and says about the run.
pub struct CheckpointRequest<'a> {
    pub ticket_key: &'a str,
    pub ticket_title: &'a str,
    pub branch: &'a str,
    pub default_branch: &'a str,
    /// Remote head the run last saw, used as the push lease. `None` leases
    /// against the head observed just before pushing.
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
    pub pull_request_number: u64,
    pub pull_request_url: String,
}

impl Checkpoint {
    /// Failure message the run ends with.
    pub fn failure_message(&self, branch: &str) -> String {
        format!(
            "timed out with checkpoint: {branch}/{}",
            self.pull_request_url
        )
    }
}

fn checkpoint_body(request: &CheckpointRequest<'_>) -> String {
    format!(
        "Work-in-progress checkpoint for {key}: the run stopped ({reason}) before finishing. \
         A follow-up run can continue from branch `{branch}`.\n\n\
         ## Done\n\n{done}\n\n## Left\n\n{remaining}\n\n## Gate\n\n{gate}\n",
        key = request.ticket_key,
        reason = request.reason.as_str(),
        branch = request.branch,
        done = request.done,
        remaining = request.remaining,
        gate = request.gate_status,
    )
}

/// Commits the work in progress as `WIP: <ticket> checkpoint`, pushes it to
/// the run's branch with a lease, and opens a draft pull request or updates
/// the open one. Never pushes to the default branch.
pub fn checkpoint(
    repo: &crate::git::Repo,
    github: &crate::github::GitHubClient,
    repo_config: &crate::config::RepoConfig,
    request: &CheckpointRequest<'_>,
    github_token: &str,
    web_base_url: &str,
) -> anyhow::Result<Checkpoint> {
    use anyhow::{Context, bail};

    crate::starting_point::ensure_not_default_branch(request.branch, request.default_branch)?;
    let current = crate::command::checked("git", ["branch", "--show-current"], &repo.root)?;
    if current != request.branch {
        bail!(
            "checkpoint expected branch {} but the workspace is on {current:?}",
            request.branch
        );
    }
    let dirty: Vec<String> = repo.dirty_paths()?.into_iter().collect();
    let wip_committed = !dirty.is_empty();
    let commit = if wip_committed {
        repo.commit_paths(&dirty, &format!("WIP: {} checkpoint", request.ticket_key))?
    } else {
        crate::command::checked("git", ["rev-parse", "HEAD"], &repo.root)?
    };
    let expected_remote = match request.expected_remote {
        Some(remote) => Some(remote.to_owned()),
        None => repo.remote_branch_head(request.branch, github_token, web_base_url)?,
    };
    repo.push_with_lease(
        request.branch,
        &commit,
        expected_remote.as_deref(),
        github_token,
        web_base_url,
    )
    .context("could not push the checkpoint")?;

    let body = checkpoint_body(request);
    let pull_request = match github.find_open_pull_request(repo_config, request.branch)? {
        Some(open) => github.update_pull_request_body(repo_config, open.number, &body)?,
        None => github.create_pull_request_with_draft(
            repo_config,
            &format!("WIP: {}: {}", request.ticket_key, request.ticket_title),
            &body,
            request.branch,
            request.default_branch,
            true,
        )?,
    };
    Ok(Checkpoint {
        commit,
        wip_committed,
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
    fn extensions_are_sized_by_the_remaining_estimate() {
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
            BudgetDecision::Extend { by, .. } if by == Duration::from_secs(390)
        ));
        assert_eq!(record.deadline, minutes(60) + Duration::from_secs(390));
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
        fast.record("o/r", "fmt", Duration::from_secs(5));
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

    fn request(branch: &str) -> CheckpointRequest<'_> {
        CheckpointRequest {
            ticket_key: "RG-1",
            ticket_title: "Fix",
            branch,
            default_branch: "main",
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
            "timed out with checkpoint: agent/rg-1-fix/https://github.com/o/r/pull/9"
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
}
