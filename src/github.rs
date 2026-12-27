use std::time::Duration;

use anyhow::{Context, Result, bail};
use reqwest::{
    StatusCode,
    blocking::{Client, RequestBuilder, Response},
};
use serde::{Deserialize, Deserializer};
use serde_json::json;
use zeroize::Zeroizing;

use crate::{config::RepoConfig, github_retry::GitHubFailure};

pub struct GitHubClient {
    http: Client,
    poll_deadline: Option<std::time::Instant>,
    token: Zeroizing<String>,
    api_base_url: String,
}

#[derive(Debug, Deserialize)]
pub struct PullRequest {
    pub number: u64,
    pub html_url: String,
    #[serde(default)]
    pub node_id: Option<String>,
    #[serde(default)]
    pub draft: bool,
    #[serde(default)]
    pub body: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct CheckRun {
    pub id: u64,
    pub name: String,
    pub status: CheckStatus,
    pub conclusion: Option<CheckConclusion>,
    #[serde(default)]
    pub started_at: Option<String>,
    #[serde(default)]
    pub completed_at: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct WorkflowRun {
    pub id: u64,
    pub name: String,
    pub path: String,
    pub status: CheckStatus,
    pub conclusion: Option<CheckConclusion>,
    #[serde(default)]
    pub run_attempt: u64,
    #[serde(default)]
    pub created_at: Option<String>,
    #[serde(default)]
    pub updated_at: Option<String>,
    #[serde(default)]
    pub head_sha: Option<String>,
    #[serde(default)]
    pub head_branch: Option<String>,
    #[serde(default)]
    pub head_repository: Option<RepositoryRef>,
}

/// The repository a workflow run's head commit came from.
#[derive(Debug, Deserialize)]
pub struct RepositoryRef {
    pub full_name: String,
}

/// What a pull request is right now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PullRequestState {
    pub draft: bool,
    pub head_sha: String,
}

#[derive(Debug, Deserialize)]
struct PullRequestDetails {
    head: PullRequestHead,
    /// Missing means unconfirmed, so it reads as not a draft.
    #[serde(default)]
    draft: bool,
}

#[derive(Debug, Deserialize)]
struct PullRequestHead {
    sha: String,
}

#[derive(Debug, Deserialize)]
pub struct WorkflowJob {
    pub id: u64,
    pub name: String,
    pub status: CheckStatus,
    pub conclusion: Option<CheckConclusion>,
    #[serde(default)]
    pub steps: Vec<WorkflowStep>,
}

#[derive(Debug, Deserialize)]
pub struct WorkflowStep {
    pub name: String,
    pub status: CheckStatus,
    pub conclusion: Option<CheckConclusion>,
}

/// Why a required workflow did not pass, which decides what the worker does next.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CiFailureClass {
    /// The work ran and failed: the coding agent can repair it.
    Code,
    /// Cancelled, timed out, never started or failed without a log: no code
    /// change fixes it, a rerun may.
    Infrastructure,
    /// Neither: a person decides.
    Other,
}

/// A failed required workflow: diagnostics for people and the agent, and its class.
#[derive(Debug)]
pub struct WorkflowFailure {
    pub diagnostics: String,
    pub class: CiFailureClass,
}

/// A job of a failed workflow run that did not pass.
#[derive(Debug)]
pub struct FailedJob {
    pub conclusion: Option<CheckConclusion>,
    /// False when GitHub returned the job's log empty, or answered 404/410
    /// for it: the job never ran far enough to write one.
    pub has_log: bool,
}

/// Classifies a failed workflow by its jobs, or by its own conclusion when it
/// has no failed jobs (or is a plain check run). One job that really failed
/// makes it a code failure, since a repair is then needed whatever else happened.
pub fn classify_ci_failure(
    run_conclusion: Option<&CheckConclusion>,
    failed_jobs: &[FailedJob],
) -> CiFailureClass {
    if failed_jobs.is_empty() {
        return match run_conclusion {
            Some(conclusion) if conclusion.is_repairable_failure() => CiFailureClass::Code,
            Some(conclusion) if conclusion.is_infrastructure_failure() => {
                CiFailureClass::Infrastructure
            }
            _ => CiFailureClass::Other,
        };
    }
    let infrastructure = |job: &FailedJob| match &job.conclusion {
        Some(conclusion) if conclusion.is_infrastructure_failure() => true,
        Some(CheckConclusion::Failure) | None => !job.has_log,
        Some(_) => false,
    };
    if failed_jobs.iter().any(|job| {
        job.has_log
            && job
                .conclusion
                .as_ref()
                .is_some_and(CheckConclusion::is_repairable_failure)
    }) {
        CiFailureClass::Code
    } else if failed_jobs.iter().all(infrastructure) {
        CiFailureClass::Infrastructure
    } else {
        CiFailureClass::Other
    }
}

#[derive(Debug, Eq, PartialEq)]
pub enum CheckStatus {
    Queued,
    InProgress,
    Completed,
    Unknown(String),
}

impl CheckStatus {
    pub const fn is_completed(&self) -> bool {
        matches!(self, Self::Completed)
    }
}

impl<'de> Deserialize<'de> for CheckStatus {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        Ok(match String::deserialize(deserializer)?.as_str() {
            "queued" => Self::Queued,
            "in_progress" => Self::InProgress,
            "completed" => Self::Completed,
            value => Self::Unknown(value.to_owned()),
        })
    }
}

#[derive(Debug, Eq, PartialEq)]
pub enum CheckConclusion {
    Success,
    Failure,
    Cancelled,
    Skipped,
    Neutral,
    TimedOut,
    StartupFailure,
    Stale,
    Unknown(String),
}

impl CheckConclusion {
    pub const fn is_success(&self) -> bool {
        matches!(self, Self::Success)
    }

    /// The workflow or job finished without running its work, e.g. a job `if:` that
    /// excluded it (CI gated on a PR label). That is neither a pass nor a failure.
    pub const fn did_not_run(&self) -> bool {
        matches!(self, Self::Skipped | Self::Neutral)
    }

    /// Only a real failure is worth a coding agent's repair: the work ran and
    /// something in it failed.
    pub const fn is_repairable_failure(&self) -> bool {
        matches!(self, Self::Failure)
    }

    /// The work was cancelled, ran out of time, never started or went stale:
    /// a CI infrastructure problem that a rerun, not a code change, addresses.
    pub const fn is_infrastructure_failure(&self) -> bool {
        matches!(
            self,
            Self::Cancelled | Self::TimedOut | Self::StartupFailure | Self::Stale
        )
    }

    pub fn as_str(&self) -> &str {
        match self {
            Self::Success => "success",
            Self::Failure => "failure",
            Self::Cancelled => "cancelled",
            Self::Skipped => "skipped",
            Self::Neutral => "neutral",
            Self::TimedOut => "timed_out",
            Self::StartupFailure => "startup_failure",
            Self::Stale => "stale",
            Self::Unknown(value) => value,
        }
    }
}

impl<'de> Deserialize<'de> for CheckConclusion {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        Ok(match String::deserialize(deserializer)?.as_str() {
            "success" => Self::Success,
            "failure" => Self::Failure,
            "cancelled" => Self::Cancelled,
            "skipped" => Self::Skipped,
            "neutral" => Self::Neutral,
            "timed_out" => Self::TimedOut,
            "startup_failure" => Self::StartupFailure,
            "stale" => Self::Stale,
            value => Self::Unknown(value.to_owned()),
        })
    }
}

#[derive(Debug, Deserialize)]
struct CheckRunsResponse {
    check_runs: Vec<CheckRun>,
}

#[derive(Debug, Deserialize)]
struct WorkflowRunsResponse {
    workflow_runs: Vec<WorkflowRun>,
}

#[derive(Debug, Deserialize)]
struct WorkflowJobsResponse {
    jobs: Vec<WorkflowJob>,
}

impl GitHubClient {
    pub fn new(token: &str, web_base_url: &str) -> Result<Self> {
        let web_base_url = web_base_url.trim_end_matches('/');
        let api_base_url = if web_base_url == "https://github.com" {
            "https://api.github.com".to_owned()
        } else {
            format!("{web_base_url}/api/v3")
        };
        Ok(Self {
            poll_deadline: None,
            http: Client::builder()
                .timeout(Duration::from_secs(30))
                .user_agent(concat!("rustgrid-agent/", env!("CARGO_PKG_VERSION")))
                .build()?,
            token: Zeroizing::new(token.to_owned()),
            api_base_url,
        })
    }

    pub fn create_pull_request(
        &self,
        repo: &RepoConfig,
        title: &str,
        body: &str,
        head: &str,
        base: &str,
    ) -> Result<PullRequest> {
        self.create_pull_request_with_draft(repo, title, body, head, base, false)
    }

    pub fn create_pull_request_with_draft(
        &self,
        repo: &RepoConfig,
        title: &str,
        body: &str,
        head: &str,
        base: &str,
        draft: bool,
    ) -> Result<PullRequest> {
        let url = format!(
            "{}/repos/{}/{}/pulls",
            self.api_base_url, repo.owner, repo.name
        );
        let payload =
            json!({"title": title, "body": body, "head": head, "base": base, "draft": draft});
        let response = self.send_once("create pull request", || {
            self.http
                .post(&url)
                .bearer_auth(self.token.as_str())
                .header("Accept", "application/vnd.github+json")
                .header("X-GitHub-Api-Version", "2022-11-28")
                .json(&payload)
        })?;
        let text = read_response("create pull request", response)?;
        serde_json::from_str(&text).context("GitHub returned an invalid pull request response")
    }

    pub fn find_open_pull_request(
        &self,
        repo: &RepoConfig,
        head: &str,
    ) -> Result<Option<PullRequest>> {
        let head = format!("{}:{head}", repo.owner);
        let url = format!(
            "{}/repos/{}/{}/pulls?state=open&head={}",
            self.api_base_url,
            repo.owner,
            repo.name,
            url_encode(&head)
        );
        let response = self.send_once("look up pull request", || {
            self.http
                .get(&url)
                .bearer_auth(self.token.as_str())
                .header("Accept", "application/vnd.github+json")
                .header("X-GitHub-Api-Version", "2022-11-28")
        })?;
        let text = read_response("look up pull request", response)?;
        let mut pulls: Vec<PullRequest> =
            serde_json::from_str(&text).context("GitHub returned invalid pull request results")?;
        Ok(pulls.pop())
    }

    /// Replaces the body of pull request `number`.
    pub fn update_pull_request_body(
        &self,
        repo: &RepoConfig,
        number: u64,
        body: &str,
    ) -> Result<PullRequest> {
        let url = format!(
            "{}/repos/{}/{}/pulls/{number}",
            self.api_base_url, repo.owner, repo.name
        );
        let payload = json!({"body": body});
        let response = self.send_once("update pull request", || {
            self.http
                .patch(&url)
                .bearer_auth(self.token.as_str())
                .header("Accept", "application/vnd.github+json")
                .header("X-GitHub-Api-Version", "2022-11-28")
                .json(&payload)
        })?;
        let text = read_response("update pull request", response)?;
        serde_json::from_str(&text).context("GitHub returned an invalid pull request response")
    }

    /// Turns the open pull request with GraphQL id `node_id` into a draft,
    /// which only GitHub's GraphQL API can do.
    pub fn convert_pull_request_to_draft(&self, node_id: &str) -> Result<()> {
        let url = match self.api_base_url.strip_suffix("/v3") {
            Some(server) => format!("{server}/graphql"),
            None => format!("{}/graphql", self.api_base_url),
        };
        let payload = json!({
            "query": "mutation($id: ID!) { convertPullRequestToDraft(input: {pullRequestId: $id}) { pullRequest { isDraft } } }",
            "variables": {"id": node_id},
        });
        let response = self.send_once("convert pull request to draft", || {
            self.http
                .post(&url)
                .bearer_auth(self.token.as_str())
                .header("Accept", "application/vnd.github+json")
                .json(&payload)
        })?;
        let text = read_response("convert pull request to draft", response)?;
        let answer: serde_json::Value =
            serde_json::from_str(&text).context("GitHub returned an invalid GraphQL response")?;
        // GraphQL answers a refused mutation with 200 and an `errors` list.
        if answer.pointer("/data/convertPullRequestToDraft/pullRequest/isDraft")
            != Some(&json!(true))
        {
            let reason = answer
                .pointer("/errors/0/message")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("no reason given");
            bail!("GitHub did not turn the pull request into a draft: {reason}");
        }
        Ok(())
    }

    pub fn check_runs(&self, repo: &RepoConfig, reference: &str) -> Result<Vec<CheckRun>> {
        let mut all_checks = Vec::new();
        for page in 1..=20 {
            let url = format!(
                "{}/repos/{}/{}/commits/{}/check-runs?per_page=100&page={page}",
                self.api_base_url,
                repo.owner,
                repo.name,
                url_encode(reference)
            );
            let response = self.send_with_retry("list check runs", || {
                self.http
                    .get(&url)
                    .bearer_auth(self.token.as_str())
                    .header("Accept", "application/vnd.github+json")
                    .header("X-GitHub-Api-Version", "2022-11-28")
            })?;
            let text = read_response("list check runs", response)?;
            let mut response: CheckRunsResponse =
                serde_json::from_str(&text).context("GitHub returned invalid check-run results")?;
            let page_len = response.check_runs.len();
            all_checks.append(&mut response.check_runs);
            if page_len < 100 {
                return Ok(all_checks);
            }
        }
        bail!("GitHub check-run pagination exceeded 2,000 results")
    }

    pub fn workflow_runs(&self, repo: &RepoConfig, commit: &str) -> Result<Vec<WorkflowRun>> {
        let mut all_runs = Vec::new();
        for page in 1..=20 {
            let url = format!(
                "{}/repos/{}/{}/actions/runs?head_sha={}&per_page=100&page={page}",
                self.api_base_url,
                repo.owner,
                repo.name,
                url_encode(commit)
            );
            let response = self.send_with_retry("list workflow runs", || {
                self.http
                    .get(&url)
                    .bearer_auth(self.token.as_str())
                    .header("Accept", "application/vnd.github+json")
                    .header("X-GitHub-Api-Version", "2022-11-28")
            })?;
            let text = read_response("list workflow runs", response)?;
            let mut response: WorkflowRunsResponse = serde_json::from_str(&text)
                .context("GitHub returned invalid workflow-run results")?;
            let page_len = response.workflow_runs.len();
            all_runs.append(&mut response.workflow_runs);
            if page_len < 100 {
                return Ok(all_runs);
            }
        }
        bail!("GitHub workflow-run pagination exceeded 2,000 results")
    }

    pub fn workflow_failure_diagnostics(
        &self,
        repo: &RepoConfig,
        run: &WorkflowRun,
    ) -> Result<WorkflowFailure> {
        let jobs = self.workflow_jobs(repo, run.id)?;
        let mut diagnostics = format!(
            "Workflow {} (run {}, attempt {}) concluded as {}.",
            run.name,
            run.id,
            run.run_attempt,
            run.conclusion
                .as_ref()
                .map_or("unknown", CheckConclusion::as_str)
        );
        let mut failed_jobs = Vec::new();
        let mut truncated = false;
        for job in jobs.into_iter().filter(job_needs_diagnostics) {
            let log = self.job_log(repo, job.id);
            // A log GitHub returned empty, or has none of (404/410), shows the
            // job never ran; one it could not return says nothing either way.
            let has_log = !matches!(&log, Ok(None))
                && !matches!(&log, Ok(Some(log)) if log.trim().is_empty());
            if !truncated {
                diagnostics.push_str(&format!(
                    "\n\nJob {} concluded as {}.",
                    job.name,
                    job.conclusion
                        .as_ref()
                        .map_or("unknown", CheckConclusion::as_str)
                ));
                let failed_steps = job
                    .steps
                    .iter()
                    .filter(|step| {
                        step.status.is_completed()
                            && step.conclusion.as_ref().is_none_or(|conclusion| {
                                !conclusion.is_success() && !conclusion.did_not_run()
                            })
                    })
                    .map(|step| step.name.as_str())
                    .collect::<Vec<_>>();
                if !failed_steps.is_empty() {
                    diagnostics.push_str(&format!(" Failed steps: {}.", failed_steps.join(", ")));
                }
                match &log {
                    Ok(Some(log)) if !log.trim().is_empty() => {
                        diagnostics.push_str("\nLog tail:\n");
                        diagnostics.push_str(log_tail(log, 12_000));
                    }
                    Ok(Some(_)) => diagnostics.push_str(" It produced no log."),
                    Ok(None) => diagnostics.push_str(" GitHub has no log for it."),
                    Err(error) => diagnostics.push_str(&format!(
                        " Log retrieval was unavailable: {}.",
                        truncate(&format!("{error:#}"), 500)
                    )),
                }
                if diagnostics.len() >= 20_000 {
                    diagnostics.truncate(floor_char_boundary(&diagnostics, 20_000));
                    diagnostics.push_str("\n...[diagnostics truncated]");
                    truncated = true;
                }
            }
            failed_jobs.push(FailedJob {
                conclusion: job.conclusion,
                has_log,
            });
        }
        Ok(WorkflowFailure {
            diagnostics,
            class: classify_ci_failure(run.conclusion.as_ref(), &failed_jobs),
        })
    }

    /// The commit a pull request's head points at now.
    pub fn pull_request_head_sha(&self, repo: &RepoConfig, number: u64) -> Result<String> {
        let url = format!(
            "{}/repos/{}/{}/pulls/{number}",
            self.api_base_url, repo.owner, repo.name
        );
        let response = self.send_with_retry("read pull request", || {
            self.http
                .get(&url)
                .bearer_auth(self.token.as_str())
                .header("Accept", "application/vnd.github+json")
                .header("X-GitHub-Api-Version", "2022-11-28")
        })?;
        let text = read_response("read pull request", response)?;
        let details: PullRequestDetails =
            serde_json::from_str(&text).context("GitHub returned an invalid pull request")?;
        Ok(details.head.sha)
    }

    /// Whether the pull request is a draft, and its head commit, as GitHub
    /// reports them now.
    pub fn pull_request_state(&self, repo: &RepoConfig, number: u64) -> Result<PullRequestState> {
        let url = format!(
            "{}/repos/{}/{}/pulls/{number}",
            self.api_base_url, repo.owner, repo.name
        );
        let response = self.send_once("read pull request", || {
            self.http
                .get(&url)
                .bearer_auth(self.token.as_str())
                .header("Accept", "application/vnd.github+json")
                .header("X-GitHub-Api-Version", "2022-11-28")
        })?;
        let text = read_response("read pull request", response)?;
        let details: PullRequestDetails =
            serde_json::from_str(&text).context("GitHub returned an invalid pull request")?;
        Ok(PullRequestState {
            draft: details.draft,
            head_sha: details.head.sha,
        })
    }

    fn workflow_jobs(&self, repo: &RepoConfig, run_id: u64) -> Result<Vec<WorkflowJob>> {
        let mut jobs = Vec::new();
        for page in 1..=20 {
            let url = format!(
                "{}/repos/{}/{}/actions/runs/{run_id}/jobs?filter=latest&per_page=100&page={page}",
                self.api_base_url, repo.owner, repo.name
            );
            let response = self.send_with_retry("list workflow jobs", || {
                self.http
                    .get(&url)
                    .bearer_auth(self.token.as_str())
                    .header("Accept", "application/vnd.github+json")
                    .header("X-GitHub-Api-Version", "2022-11-28")
            })?;
            let status = response.status();
            let text = response
                .text()
                .context("could not read GitHub workflow-jobs response")?;
            if !status.is_success() {
                bail!(
                    "GitHub workflow-jobs request returned {status}: {}",
                    truncate(&text, 2_000)
                );
            }
            let mut response: WorkflowJobsResponse = serde_json::from_str(&text)
                .context("GitHub returned invalid workflow-job results")?;
            let page_len = response.jobs.len();
            jobs.append(&mut response.jobs);
            if page_len < 100 {
                return Ok(jobs);
            }
        }
        bail!("GitHub workflow-job pagination exceeded 2,000 results")
    }

    /// The job's log, or `None` when GitHub has none (404 or 410): a job that
    /// never started has no log to download.
    fn job_log(&self, repo: &RepoConfig, job_id: u64) -> Result<Option<String>> {
        let url = format!(
            "{}/repos/{}/{}/actions/jobs/{job_id}/logs",
            self.api_base_url, repo.owner, repo.name
        );
        let response = self.send_with_retry("download workflow job log", || {
            self.http
                .get(&url)
                .bearer_auth(self.token.as_str())
                .header("Accept", "application/vnd.github+json")
                .header("X-GitHub-Api-Version", "2022-11-28")
        })?;
        let status = response.status();
        if matches!(status, StatusCode::NOT_FOUND | StatusCode::GONE) {
            return Ok(None);
        }
        let bytes = response
            .bytes()
            .context("could not read GitHub workflow-job log")?;
        if !status.is_success() {
            bail!(
                "GitHub workflow-job log returned {status}: {}",
                truncate(&String::from_utf8_lossy(&bytes), 2_000)
            );
        }
        Ok(Some(String::from_utf8_lossy(&bytes).into_owned()))
    }

    /// One attempt; the caller retries classified failures with `github_retry`.
    fn send_once<F>(&self, operation: &str, build: F) -> Result<Response>
    where
        F: FnOnce() -> RequestBuilder,
    {
        build()
            .send()
            .map_err(|error| GitHubFailure::transport(operation, &error).into())
    }

    pub(crate) fn with_poll_deadline(mut self, deadline: Option<std::time::Instant>) -> Self {
        self.poll_deadline = deadline;
        self
    }

    fn bounded_delay(&self, delay: Duration) -> Duration {
        self.poll_deadline.map_or(delay, |end| {
            delay.min(end.saturating_duration_since(std::time::Instant::now()))
        })
    }

    fn send_with_retry<F>(&self, operation: &str, mut build: F) -> Result<Response>
    where
        F: FnMut() -> RequestBuilder,
    {
        for attempt in 0..3u32 {
            let timeout = self.bounded_delay(Duration::from_secs(30));
            if timeout.is_zero() {
                bail!("GitHub polling deadline reached");
            }
            let response = match build().timeout(timeout).send() {
                Ok(response) => response,
                Err(error) if attempt < 2 => {
                    eprintln!(
                        "[warning] retrying GitHub {operation} after transport error: {error}"
                    );
                    std::thread::sleep(
                        self.bounded_delay(Duration::from_millis(300 * (1u64 << attempt))),
                    );
                    continue;
                }
                Err(error) => return Err(GitHubFailure::transport(operation, &error).into()),
            };
            let status = response.status();
            if attempt < 2 && (status == StatusCode::TOO_MANY_REQUESTS || status.is_server_error())
            {
                let delay = github_retry_delay(&response, attempt);
                eprintln!(
                    "[warning] GitHub {operation} returned {status}; retrying in {}s",
                    delay.as_secs()
                );
                std::thread::sleep(self.bounded_delay(delay));
                continue;
            }
            return Ok(response);
        }
        unreachable!("GitHub retry loop always returns")
    }
}

/// The body of a successful response, or a classified [`GitHubFailure`].
fn read_response(operation: &str, response: Response) -> Result<String> {
    let status = response.status();
    let headers = response.headers().clone();
    let text = response
        .text()
        .map_err(|error| GitHubFailure::transport(operation, &error))?;
    if !status.is_success() {
        return Err(GitHubFailure::http(operation, status, &headers, &text).into());
    }
    Ok(text)
}

fn github_retry_delay(response: &Response, attempt: u32) -> Duration {
    if let Some(seconds) = response
        .headers()
        .get("retry-after")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok())
    {
        return Duration::from_secs(seconds.min(60));
    }
    if let Some(reset) = response
        .headers()
        .get("x-ratelimit-reset")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok())
    {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        return Duration::from_secs(reset.saturating_sub(now).clamp(1, 60));
    }
    Duration::from_millis(300 * (1u64 << attempt))
}

fn url_encode(value: &str) -> String {
    value
        .bytes()
        .map(|byte| match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (byte as char).to_string()
            }
            _ => format!("%{byte:02X}"),
        })
        .collect()
}

fn truncate(value: &str, max: usize) -> &str {
    if value.len() <= max {
        return value;
    }
    let mut end = max;
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    &value[..end]
}

fn floor_char_boundary(value: &str, max: usize) -> usize {
    let mut end = max.min(value.len());
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    end
}

fn log_tail(value: &str, max: usize) -> &str {
    if value.len() <= max {
        return value;
    }
    let mut start = value.len() - max;
    while !value.is_char_boundary(start) {
        start += 1;
    }
    &value[start..]
}

/// Completed jobs that did not pass. Skipped jobs never ran, so they have no log to
/// fetch (GitHub answers 404 BlobNotFound) and say nothing about the failure.
fn job_needs_diagnostics(job: &WorkflowJob) -> bool {
    job.status.is_completed()
        && job
            .conclusion
            .as_ref()
            .is_none_or(|conclusion| !conclusion.is_success() && !conclusion.did_not_run())
}

/// A scripted GitHub API for tests in this crate.
#[cfg(test)]
pub(crate) mod test_support {
    /// Serves the scripted responses in order, one per connection, and records each
    /// request line. `None` when the sandbox forbids binding a local port.
    pub(crate) fn scripted_github(
        responses: Vec<String>,
    ) -> Option<(String, std::sync::mpsc::Receiver<String>)> {
        use std::io::{Read, Write};
        let listener = match std::net::TcpListener::bind("127.0.0.1:0") {
            Ok(listener) => listener,
            Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => return None,
            Err(error) => panic!("could not bind scripted GitHub: {error}"),
        };
        let address = listener.local_addr().unwrap();
        let (sender, receiver) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for response in responses {
                let (mut stream, _) = listener.accept().unwrap();
                let mut bytes = Vec::new();
                let mut buffer = [0u8; 4096];
                loop {
                    let read = stream.read(&mut buffer).unwrap();
                    if read == 0 {
                        break;
                    }
                    bytes.extend_from_slice(&buffer[..read]);
                    let text = String::from_utf8_lossy(&bytes);
                    let Some(header_end) = text.find("\r\n\r\n") else {
                        continue;
                    };
                    let content_length = text[..header_end]
                        .lines()
                        .find_map(|line| {
                            line.to_ascii_lowercase()
                                .strip_prefix("content-length: ")
                                .and_then(|value| value.parse::<usize>().ok())
                        })
                        .unwrap_or(0);
                    if bytes.len() >= header_end + 4 + content_length {
                        break;
                    }
                }
                let request = String::from_utf8_lossy(&bytes);
                sender
                    .send(request.lines().next().unwrap_or_default().to_owned())
                    .unwrap();
                stream.write_all(response.as_bytes()).unwrap();
            }
        });
        Some((format!("http://{address}"), receiver))
    }

    pub(crate) fn http_response(status: &str, headers: &str, body: &str) -> String {
        format!(
            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::{http_response, scripted_github};
    use super::*;

    #[test]
    fn pull_request_creation_retries_502_and_honours_retry_after_on_429() {
        let created = r#"{"number":7,"html_url":"https://github.com/o/r/pull/7"}"#;
        let Some((url, requests)) = scripted_github(vec![
            http_response("502 Bad Gateway", "", "<html>502 Bad Gateway</html>"),
            http_response(
                "429 Too Many Requests",
                "Retry-After: 7\r\n",
                r#"{"message":"API rate limit exceeded"}"#,
            ),
            http_response("201 Created", "", created),
        ]) else {
            return;
        };
        let github = GitHubClient::new("token", &url).unwrap();
        let repo = RepoConfig {
            owner: "o".into(),
            name: "r".into(),
        };
        let mut waits = Vec::new();
        let mut notices = Vec::new();
        let pr = crate::github_retry::retry(
            &crate::github_retry::PUBLICATION_RETRY,
            |delay| {
                waits.push(delay);
                Ok(())
            },
            |notice| {
                notices.push(notice.message());
                Ok(())
            },
            || github.create_pull_request(&repo, "RG-1: Fix", "body", "agent/rg-1", "main"),
        )
        .unwrap();

        assert_eq!(pr.number, 7);
        let requests = requests.try_iter().collect::<Vec<_>>();
        assert_eq!(requests.len(), 3);
        assert!(
            requests
                .iter()
                .all(|line| line.starts_with("POST /api/v3/repos/o/r/pulls "))
        );
        assert_eq!(waits.len(), 2);
        assert!((Duration::from_secs(4)..=Duration::from_secs(5)).contains(&waits[0]));
        assert_eq!(waits[1], Duration::from_secs(7));
        assert_eq!(
            notices[1],
            "GitHub unavailable, retrying in 7 s (attempt 3)"
        );
    }

    #[test]
    fn pull_request_creation_fails_immediately_on_401() {
        let Some((url, requests)) = scripted_github(vec![http_response(
            "401 Unauthorized",
            "",
            r#"{"message":"Bad credentials"}"#,
        )]) else {
            return;
        };
        let github = GitHubClient::new("token", &url).unwrap();
        let repo = RepoConfig {
            owner: "o".into(),
            name: "r".into(),
        };
        let error = crate::github_retry::retry(
            &crate::github_retry::PUBLICATION_RETRY,
            |_| panic!("a 401 must not wait"),
            |_| panic!("a 401 must not retry"),
            || github.create_pull_request(&repo, "RG-1: Fix", "body", "agent/rg-1", "main"),
        )
        .unwrap_err();
        assert!(error.to_string().contains("401 Unauthorized"));
        assert_eq!(requests.try_iter().count(), 1);
    }

    #[test]
    fn a_job_log_github_no_longer_has_counts_as_no_log() {
        let run: WorkflowRun = serde_json::from_value(json!({
            "id": 11,
            "name": "CI",
            "path": ".github/workflows/ci.yml",
            "status": "completed",
            "conclusion": "failure",
            "run_attempt": 1
        }))
        .unwrap();
        let repo = RepoConfig {
            owner: "o".into(),
            name: "r".into(),
        };
        let jobs = json!({"jobs": [{
            "id": 21,
            "name": "test",
            "status": "completed",
            "conclusion": "failure",
            "steps": []
        }]})
        .to_string();
        for status in ["404 Not Found", "410 Gone"] {
            let Some((url, _requests)) = scripted_github(vec![
                http_response("200 OK", "", &jobs),
                http_response(status, "", r#"{"message":"Not Found"}"#),
            ]) else {
                return;
            };
            let failure = GitHubClient::new("token", &url)
                .unwrap()
                .workflow_failure_diagnostics(&repo, &run)
                .unwrap();
            assert_eq!(failure.class, CiFailureClass::Infrastructure, "{status}");
            assert!(failure.diagnostics.contains("GitHub has no log for it."));
        }
        // Any other log error says nothing about the job: it stays a code failure.
        let Some((url, _requests)) = scripted_github(vec![
            http_response("200 OK", "", &jobs),
            http_response("401 Unauthorized", "", r#"{"message":"Bad credentials"}"#),
        ]) else {
            return;
        };
        let failure = GitHubClient::new("token", &url)
            .unwrap()
            .workflow_failure_diagnostics(&repo, &run)
            .unwrap();
        assert_eq!(failure.class, CiFailureClass::Code);
        assert!(
            failure
                .diagnostics
                .contains("Log retrieval was unavailable")
        );
    }

    #[test]
    fn exhausted_poll_deadline_prevents_requests_and_retries() {
        let client = GitHubClient::new("token", "https://github.com")
            .unwrap()
            .with_poll_deadline(Some(std::time::Instant::now()));
        assert!(
            client
                .bounded_delay(std::time::Duration::from_secs(30))
                .is_zero()
        );
        assert!(
            client
                .send_with_retry("check", || panic!("unexpected request"))
                .is_err()
        );
    }

    #[test]
    fn derives_dotcom_and_enterprise_api_origins() {
        assert_eq!(
            GitHubClient::new("token", "https://github.com")
                .unwrap()
                .api_base_url,
            "https://api.github.com"
        );
        assert_eq!(
            GitHubClient::new("token", "https://github.example.com/")
                .unwrap()
                .api_base_url,
            "https://github.example.com/api/v3"
        );
    }

    #[test]
    fn log_tail_preserves_utf8_and_latest_output() {
        let value = format!("old{}latest", "é".repeat(20));
        let tail = log_tail(&value, 12);
        assert!(tail.ends_with("latest"));
        assert!(tail.len() <= 12);
    }

    #[test]
    fn only_code_failures_enter_the_repair_loop() {
        assert!(CheckConclusion::Failure.is_repairable_failure());
        assert!(!CheckConclusion::TimedOut.is_repairable_failure());
        assert!(!CheckConclusion::Cancelled.is_repairable_failure());
        assert!(!CheckConclusion::Skipped.is_repairable_failure());
    }

    #[test]
    fn cancelled_timed_out_unstarted_and_stale_conclusions_are_infrastructure() {
        for (raw, expected) in [
            ("cancelled", true),
            ("timed_out", true),
            ("startup_failure", true),
            ("stale", true),
            ("failure", false),
            ("success", false),
            ("skipped", false),
            ("action_required", false),
        ] {
            let conclusion: CheckConclusion =
                serde_json::from_value(serde_json::json!(raw)).unwrap();
            assert_eq!(conclusion.as_str(), raw);
            assert_eq!(conclusion.is_infrastructure_failure(), expected, "{raw}");
        }
    }

    #[test]
    fn classifies_failed_workflows_by_their_jobs() {
        let job = |conclusion, has_log| FailedJob {
            conclusion: Some(conclusion),
            has_log,
        };
        // AGENT-34: the macOS job was cancelled after 15 minutes with no log.
        assert_eq!(
            classify_ci_failure(
                Some(&CheckConclusion::Failure),
                &[job(CheckConclusion::Cancelled, false)]
            ),
            CiFailureClass::Infrastructure
        );
        assert_eq!(
            classify_ci_failure(
                Some(&CheckConclusion::Failure),
                &[job(CheckConclusion::TimedOut, true)]
            ),
            CiFailureClass::Infrastructure
        );
        assert_eq!(
            classify_ci_failure(
                Some(&CheckConclusion::Failure),
                &[job(CheckConclusion::Failure, false)]
            ),
            CiFailureClass::Infrastructure,
            "a failed job without a log never ran"
        );
        assert_eq!(
            classify_ci_failure(
                Some(&CheckConclusion::Failure),
                &[job(CheckConclusion::Failure, true)]
            ),
            CiFailureClass::Code
        );
        assert_eq!(
            classify_ci_failure(
                Some(&CheckConclusion::Failure),
                &[
                    job(CheckConclusion::Cancelled, false),
                    job(CheckConclusion::Failure, true)
                ]
            ),
            CiFailureClass::Code,
            "a real test failure still needs a repair"
        );
        assert_eq!(
            classify_ci_failure(
                Some(&CheckConclusion::Failure),
                &[job(
                    CheckConclusion::Unknown("action_required".into()),
                    true
                )]
            ),
            CiFailureClass::Other
        );
    }

    #[test]
    fn classifies_failed_workflows_without_jobs_by_their_conclusion() {
        assert_eq!(
            classify_ci_failure(Some(&CheckConclusion::Cancelled), &[]),
            CiFailureClass::Infrastructure
        );
        assert_eq!(
            classify_ci_failure(Some(&CheckConclusion::TimedOut), &[]),
            CiFailureClass::Infrastructure
        );
        assert_eq!(
            classify_ci_failure(Some(&CheckConclusion::Failure), &[]),
            CiFailureClass::Code
        );
        assert_eq!(classify_ci_failure(None, &[]), CiFailureClass::Other);
    }

    #[test]
    fn skipped_and_neutral_conclusions_did_not_run() {
        for (raw, expected) in [
            ("skipped", true),
            ("neutral", true),
            ("success", false),
            ("failure", false),
            ("cancelled", false),
        ] {
            let conclusion: CheckConclusion =
                serde_json::from_value(serde_json::json!(raw)).unwrap();
            assert_eq!(conclusion.as_str(), raw);
            assert_eq!(conclusion.did_not_run(), expected, "{raw}");
        }
        assert!(!CheckConclusion::Neutral.is_repairable_failure());
    }

    #[test]
    fn skipped_jobs_are_left_out_of_failure_diagnostics() {
        let job = |conclusion| WorkflowJob {
            id: 1,
            name: "Worker protocol and state machine".into(),
            status: CheckStatus::Completed,
            conclusion: Some(conclusion),
            steps: Vec::new(),
        };
        assert!(job_needs_diagnostics(&job(CheckConclusion::Failure)));
        assert!(job_needs_diagnostics(&job(CheckConclusion::Cancelled)));
        assert!(!job_needs_diagnostics(&job(CheckConclusion::Skipped)));
        assert!(!job_needs_diagnostics(&job(CheckConclusion::Success)));
    }
}
