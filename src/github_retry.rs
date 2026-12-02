//! Classifies GitHub-facing failures and retries the transient ones, so a GitHub
//! outage during publication is reported as an outage rather than a code failure.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use reqwest::{StatusCode, header::HeaderMap};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GitHubErrorClass {
    Transient,
    Permanent,
}

/// A failed GitHub request or Git transfer against `origin`, already classified.
#[derive(Debug)]
pub struct GitHubFailure {
    pub message: String,
    pub class: GitHubErrorClass,
    pub retry_after: Option<Duration>,
}

impl GitHubFailure {
    pub fn http(operation: &str, status: StatusCode, headers: &HeaderMap, body: &str) -> Self {
        Self {
            message: format!(
                "GitHub {operation} returned {status}: {}",
                truncate(body, 2_000)
            ),
            class: classify_http(status.as_u16(), body),
            retry_after: retry_after(headers),
        }
    }

    pub fn transport(operation: &str, error: &reqwest::Error) -> Self {
        let class = if error.is_timeout() || error.is_connect() || error.is_request() {
            GitHubErrorClass::Transient
        } else {
            classify_transport(&format!("{error:?}"))
        };
        Self {
            message: format!("GitHub {operation} failed: {error}"),
            class,
            retry_after: None,
        }
    }

    pub fn git(command: &str, status: impl std::fmt::Display, stderr: &str) -> Self {
        Self {
            message: format!("{command} exited with {status}: {}", stderr.trim()),
            class: classify_git_stderr(stderr),
            retry_after: None,
        }
    }

    pub const fn is_transient(&self) -> bool {
        matches!(self.class, GitHubErrorClass::Transient)
    }
}

impl std::fmt::Display for GitHubFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for GitHubFailure {}

/// GitHub stayed unavailable for the whole retry budget of a publication step.
#[derive(Debug)]
pub struct GitHubUnavailable {
    pub last_error: String,
}

impl std::fmt::Display for GitHubUnavailable {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "GitHub was unavailable while publishing: {}. The commits are kept; the next run publishes them.",
            self.last_error.trim().trim_end_matches('.')
        )
    }
}

impl std::error::Error for GitHubUnavailable {}

pub fn classify_http(status: u16, body: &str) -> GitHubErrorClass {
    match status {
        429 | 500..=599 => GitHubErrorClass::Transient,
        403 if body.to_ascii_lowercase().contains("rate limit") => GitHubErrorClass::Transient,
        _ => GitHubErrorClass::Permanent,
    }
}

const PERMANENT_GIT_MARKERS: &[&str] = &[
    "non-fast-forward",
    "(fetch first)",
    "stale info",
    "protected branch",
    "rule violations",
    "gh006",
    "gh013",
    "authentication failed",
    "returned error: 401",
    "returned error: 403",
    "returned error: 404",
    "repository not found",
    "permission to",
];

const TRANSIENT_GIT_MARKERS: &[&str] = &[
    "fatal error in commit_refs_rules",
    "internal server error",
    "returned error: 5",
    "rpc failed",
    "early eof",
    "the remote end hung up unexpectedly",
    "service unavailable",
    "bad gateway",
    "gateway time",
];

const TRANSIENT_TRANSPORT_MARKERS: &[&str] = &[
    "connection reset",
    "connection refused",
    "connection timed out",
    "operation timed out",
    "timed out",
    "could not resolve host",
    "temporary failure in name resolution",
    "dns error",
    "failed to lookup address",
    "failed to connect",
    "couldn't connect",
];

pub fn classify_git_stderr(stderr: &str) -> GitHubErrorClass {
    let stderr = stderr.to_ascii_lowercase();
    if PERMANENT_GIT_MARKERS
        .iter()
        .any(|marker| stderr.contains(marker))
    {
        return GitHubErrorClass::Permanent;
    }
    if TRANSIENT_GIT_MARKERS
        .iter()
        .chain(TRANSIENT_TRANSPORT_MARKERS)
        .any(|marker| stderr.contains(marker))
    {
        return GitHubErrorClass::Transient;
    }
    GitHubErrorClass::Permanent
}

fn classify_transport(detail: &str) -> GitHubErrorClass {
    let detail = detail.to_ascii_lowercase();
    if TRANSIENT_TRANSPORT_MARKERS
        .iter()
        .any(|marker| detail.contains(marker))
    {
        GitHubErrorClass::Transient
    } else {
        GitHubErrorClass::Permanent
    }
}

/// The classified GitHub failure anywhere in the error chain.
pub fn github_failure(error: &anyhow::Error) -> Option<&GitHubFailure> {
    error.chain().find_map(|cause| cause.downcast_ref())
}

pub fn is_transient(error: &anyhow::Error) -> bool {
    github_failure(error).is_some_and(GitHubFailure::is_transient)
}

fn retry_after(headers: &HeaderMap) -> Option<Duration> {
    let header = |name: &str| {
        headers
            .get(name)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.trim().parse::<u64>().ok())
    };
    if let Some(seconds) = header("retry-after") {
        return Some(Duration::from_secs(seconds));
    }
    if headers
        .get("x-ratelimit-remaining")
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.trim() != "0")
    {
        return None;
    }
    let reset = header("x-ratelimit-reset")?;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    Some(Duration::from_secs(reset.saturating_sub(now).max(1)))
}

#[derive(Clone, Copy, Debug)]
pub struct RetryPolicy {
    pub initial: Duration,
    pub max_wait: Duration,
    pub budget: Duration,
}

/// 5 s doubling to at most 2 min per wait, and at most 10 minutes of waiting per step.
pub const PUBLICATION_RETRY: RetryPolicy = RetryPolicy {
    initial: Duration::from_secs(5),
    max_wait: Duration::from_secs(120),
    budget: Duration::from_secs(600),
};

/// One retry the caller is about to wait for.
pub struct RetryNotice<'a> {
    pub attempt: u32,
    pub delay: Duration,
    pub error: &'a anyhow::Error,
}

impl RetryNotice<'_> {
    pub fn message(&self) -> String {
        format!(
            "GitHub unavailable, retrying in {} s (attempt {})",
            self.delay.as_secs(),
            self.attempt
        )
    }
}

/// Runs `operation` until it succeeds, fails with anything but a transient GitHub
/// failure, or the policy's waiting budget runs out, which yields
/// [`GitHubUnavailable`]. `notify` sees every retry before `sleep` waits for it.
pub fn retry<T>(
    policy: &RetryPolicy,
    mut sleep: impl FnMut(Duration) -> anyhow::Result<()>,
    mut notify: impl FnMut(&RetryNotice<'_>) -> anyhow::Result<()>,
    mut operation: impl FnMut() -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    let mut waited = Duration::ZERO;
    let mut backoff = policy.initial;
    let mut attempt = 1u32;
    loop {
        let error = match operation() {
            Ok(value) => return Ok(value),
            Err(error) => error,
        };
        let Some(failure) = github_failure(&error).filter(|failure| failure.is_transient()) else {
            return Err(error);
        };
        let delay = failure
            .retry_after
            .unwrap_or_else(|| jittered(backoff))
            .min(policy.max_wait);
        if waited + delay > policy.budget {
            return Err(GitHubUnavailable {
                last_error: failure.to_string(),
            }
            .into());
        }
        attempt += 1;
        notify(&RetryNotice {
            attempt,
            delay,
            error: &error,
        })?;
        sleep(delay)?;
        waited += delay;
        backoff = (backoff * 2).min(policy.max_wait);
    }
}

/// Up to 20% shorter than `backoff`, so concurrent workers do not retry in lockstep.
fn jittered(backoff: Duration) -> Duration {
    let entropy = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .subsec_nanos();
    let millis = backoff.as_millis() as u64;
    Duration::from_millis(millis - millis * u64::from(entropy % 201) / 1000)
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    use GitHubErrorClass::{Permanent, Transient};

    const COMMIT_REFS_RULES: &str = "remote: fatal error in commit_refs_rules\nTo https://github.com/RustGrid/rustgrid-agent.git\n ! [remote rejected] agent/agent-28 -> agent/agent-28 (failure)\nerror: failed to push some refs to 'https://github.com/RustGrid/rustgrid-agent.git'\n";

    #[test]
    fn classifies_git_stderr_samples() {
        for (stderr, expected) in [
            (COMMIT_REFS_RULES, Transient),
            (
                "remote: Internal Server Error\nTo https://github.com/o/r.git\n ! [remote rejected] main -> main (Internal Server Error)",
                Transient,
            ),
            (
                "error: RPC failed; HTTP 500 curl 22 The requested URL returned error: 500\nsend-pack: unexpected disconnect while reading sideband packet\nfatal: the remote end hung up unexpectedly",
                Transient,
            ),
            (
                "fatal: unable to access 'https://github.com/o/r.git/': The requested URL returned error: 502",
                Transient,
            ),
            (
                "error: RPC failed; curl 92 HTTP/2 stream 0 was not closed cleanly: CANCEL (err 8)\nfatal: early EOF",
                Transient,
            ),
            (
                "fatal: unable to access 'https://github.com/o/r.git/': Could not resolve host: github.com",
                Transient,
            ),
            (
                "fatal: unable to access 'https://github.com/o/r.git/': Recv failure: Connection reset by peer",
                Transient,
            ),
            (
                "fatal: unable to access 'https://github.com/o/r.git/': Failed to connect to github.com port 443 after 130000 ms: Connection timed out",
                Transient,
            ),
            (
                "To https://github.com/o/r.git\n ! [rejected]        main -> main (non-fast-forward)\nerror: failed to push some refs to 'https://github.com/o/r.git'\nhint: Updates were rejected because the tip of your current branch is behind",
                Permanent,
            ),
            (
                " ! [rejected]        main -> main (fetch first)\nerror: failed to push some refs",
                Permanent,
            ),
            (
                "remote: error: GH006: Protected branch update failed for refs/heads/main.\nremote: error: Changes must be made through a pull request.\n ! [remote rejected] main -> main (protected branch hook declined)",
                Permanent,
            ),
            (
                "remote: error: GH013: Repository rule violations found for refs/heads/main.\nremote: - Cannot update this protected ref.\n ! [remote rejected] main -> main (push declined due to repository rule violations)",
                Permanent,
            ),
            (
                "remote: Invalid username or token. Password authentication is not supported for Git operations.\nfatal: Authentication failed for 'https://github.com/o/r.git/'",
                Permanent,
            ),
            (
                "fatal: unable to access 'https://github.com/o/r.git/': The requested URL returned error: 401",
                Permanent,
            ),
            (
                "remote: Permission to o/r.git denied to rustgrid[bot].\nfatal: unable to access 'https://github.com/o/r.git/': The requested URL returned error: 403",
                Permanent,
            ),
            (
                "remote: Repository not found.\nfatal: repository 'https://github.com/o/r.git/' not found",
                Permanent,
            ),
        ] {
            assert_eq!(classify_git_stderr(stderr), expected, "{stderr}");
        }
    }

    #[test]
    fn classifies_http_response_samples() {
        for (status, body, expected) in [
            (500, r#"{"message":"Server Error"}"#, Transient),
            (
                502,
                "<html><title>502 Bad Gateway</title></html>",
                Transient,
            ),
            (503, r#"{"message":"Service Unavailable"}"#, Transient),
            (504, "", Transient),
            (
                429,
                r#"{"message":"API rate limit exceeded for installation ID 1."}"#,
                Transient,
            ),
            (
                403,
                r#"{"message":"You have exceeded a secondary rate limit. Please wait a few minutes before you try again.","documentation_url":"https://docs.github.com/rest/overview/rate-limits-for-the-rest-api#about-secondary-rate-limits"}"#,
                Transient,
            ),
            (
                401,
                r#"{"message":"Bad credentials","documentation_url":"https://docs.github.com/rest"}"#,
                Permanent,
            ),
            (
                403,
                r#"{"message":"Resource not accessible by integration","documentation_url":"https://docs.github.com/rest/pulls/pulls#create-a-pull-request"}"#,
                Permanent,
            ),
            (404, r#"{"message":"Not Found"}"#, Permanent),
            (
                422,
                r#"{"message":"Validation Failed","errors":[{"resource":"PullRequest","code":"custom","message":"A pull request already exists for o:agent/x."}]}"#,
                Permanent,
            ),
        ] {
            assert_eq!(classify_http(status, body), expected, "{status} {body}");
        }
    }

    #[test]
    fn classifies_transport_failures() {
        assert_eq!(
            classify_transport("error sending request: connection reset by peer (os error 104)"),
            Transient
        );
        assert_eq!(
            classify_transport("dns error: failed to lookup address information"),
            Transient
        );
        assert_eq!(classify_transport("builder error: invalid URL"), Permanent);
    }

    #[test]
    fn honours_retry_after_and_rate_limit_reset() {
        let mut headers = HeaderMap::new();
        headers.insert("retry-after", "17".parse().unwrap());
        assert_eq!(retry_after(&headers), Some(Duration::from_secs(17)));

        let reset = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs()
            + 30;
        let mut headers = HeaderMap::new();
        headers.insert("x-ratelimit-remaining", "0".parse().unwrap());
        headers.insert("x-ratelimit-reset", reset.to_string().parse().unwrap());
        let wait = retry_after(&headers).unwrap();
        assert!((Duration::from_secs(29)..=Duration::from_secs(30)).contains(&wait));
    }

    fn transient() -> anyhow::Error {
        GitHubFailure::git("git push", "exit status: 1", COMMIT_REFS_RULES).into()
    }

    #[test]
    fn backs_off_exponentially_with_jitter_and_stops_at_the_budget() {
        let sleeps = RefCell::new(Vec::new());
        let notices = RefCell::new(Vec::new());
        let error = retry(
            &PUBLICATION_RETRY,
            |delay| {
                sleeps.borrow_mut().push(delay);
                Ok(())
            },
            |notice| {
                notices.borrow_mut().push(notice.message());
                Ok(())
            },
            || -> anyhow::Result<()> { Err(transient()) },
        )
        .unwrap_err();

        let sleeps = sleeps.into_inner();
        let nominal = [5u64, 10, 20, 40, 80, 120, 120, 120, 120, 120];
        assert!((8..=nominal.len()).contains(&sleeps.len()), "{sleeps:?}");
        for (delay, nominal) in sleeps.iter().zip(nominal) {
            let nominal = Duration::from_secs(nominal);
            assert!(*delay <= nominal && *delay >= nominal * 8 / 10, "{delay:?}");
        }
        assert!(sleeps.iter().sum::<Duration>() <= PUBLICATION_RETRY.budget);
        assert!(notices.borrow()[1].starts_with("GitHub unavailable, retrying in "));
        assert!(notices.borrow()[1].ends_with(" s (attempt 3)"));
        let unavailable = error.downcast_ref::<GitHubUnavailable>().unwrap();
        assert!(unavailable.last_error.contains("commit_refs_rules"));
        assert!(error.to_string().starts_with(
            "GitHub was unavailable while publishing: git push exited with exit status: 1: remote: fatal error in commit_refs_rules"
        ));
        assert!(
            error
                .to_string()
                .ends_with(". The commits are kept; the next run publishes them.")
        );
    }

    #[test]
    fn permanent_and_foreign_errors_fail_without_retrying() {
        for error in [
            GitHubFailure::git(
                "git push",
                "exit status: 1",
                " ! [rejected] main -> main (non-fast-forward)",
            )
            .into(),
            GitHubFailure {
                message: "GitHub create pull request returned 401 Unauthorized".into(),
                class: classify_http(401, "Bad credentials"),
                retry_after: None,
            }
            .into(),
            anyhow::anyhow!("local failure"),
        ] {
            let calls = RefCell::new(0);
            let mut pending = Some(error);
            let result = retry(
                &PUBLICATION_RETRY,
                |_| panic!("permanent errors must not wait"),
                |_| panic!("permanent errors must not retry"),
                || -> anyhow::Result<()> {
                    *calls.borrow_mut() += 1;
                    Err(pending.take().unwrap())
                },
            );
            assert!(
                result
                    .unwrap_err()
                    .downcast_ref::<GitHubUnavailable>()
                    .is_none()
            );
            assert_eq!(*calls.borrow(), 1);
        }
    }
}
