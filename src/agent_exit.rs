//! How an agent process ended when it exited unsuccessfully: its exit code or
//! signal, a redacted tail of its stderr, and the recognizable cause.

use std::{error::Error, fmt, process::ExitStatus};

use serde_json::json;

use crate::{error::redact_diagnostic, trace::redact::redact};

/// How many of the agent's last stderr lines a failure keeps.
pub(crate) const STDERR_TAIL_LINES: usize = 50;
/// Bounds each kept stderr line, so one huge line cannot fill the details.
const MAX_STDERR_LINE_CHARS: usize = 2_000;
/// Bounds the provider message quoted in a run's error message and comment.
const MAX_PROVIDER_MESSAGE_CHARS: usize = 600;
/// Bounds the whole kept tail in bytes. RustGrid rejects event data over
/// 256 KiB, and JSON escaping can multiply control characters several times.
const MAX_STDERR_TAIL_BYTES: usize = 16 * 1024;

/// Why the agent process exited non-zero, where the exit or its output shows it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AgentExitCause {
    OutOfCredits,
    /// An Agents API session reached the spend limit RustGrid set for it.
    SpendLimitReached,
    /// RustGrid or the worker could not verify an Agents API session's
    /// spend cap or state, and stopped it rather than spend unverified.
    AgentsApiUnverified,
    /// The worker did not send a second prompt (a repair or follow-up) on
    /// the OpenAI Agents API, which takes one prompt per run. Nothing was
    /// refused for spend or state.
    AgentsApiOnePromptOnly,
    RateLimited,
    ProviderAccountRestricted,
    KilledBySandbox,
    Timeout,
    Unrecognized,
}

impl AgentExitCause {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::OutOfCredits => "out_of_credits",
            Self::SpendLimitReached => "spend_limit_reached",
            Self::AgentsApiUnverified => "agents_api_unverified",
            Self::AgentsApiOnePromptOnly => "agents_api_one_prompt_only",
            Self::RateLimited => "rate_limited",
            Self::ProviderAccountRestricted => "provider_account_restricted",
            Self::KilledBySandbox => "killed_by_sandbox",
            Self::Timeout => "timeout",
            Self::Unrecognized => "unrecognized",
        }
    }

    pub const fn description(self) -> &'static str {
        match self {
            Self::OutOfCredits => "the model provider account is out of credits",
            Self::SpendLimitReached => {
                "the Agents API session reached the spend limit RustGrid set for this run"
            }
            Self::AgentsApiUnverified => {
                "the Agents API session's spend cap or state could not be verified, so it was stopped"
            }
            Self::AgentsApiOnePromptOnly => {
                "the run needed a second prompt to the coding agent, and an OpenAI Agents API session takes one prompt per run, so none was sent"
            }
            Self::RateLimited => "the model provider rate limited the agent",
            Self::ProviderAccountRestricted => {
                "the model provider refused this account or organization"
            }
            Self::KilledBySandbox => "the sandbox killed the agent process",
            Self::Timeout => "the agent timed out",
            Self::Unrecognized => "the agent process failed without a recognizable cause",
        }
    }
}

/// An agent process that exited unsuccessfully without completing its work.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AgentProcessExit {
    pub agent: String,
    pub exit_code: Option<i32>,
    pub signal: Option<i32>,
    /// The last [`STDERR_TAIL_LINES`] stderr lines, secrets redacted.
    pub stderr_tail: String,
    /// The error the agent reported in its event stream, secrets redacted.
    pub provider_error: Option<String>,
    pub cause: AgentExitCause,
}

impl AgentProcessExit {
    pub fn new(
        agent: &str,
        status: ExitStatus,
        stderr: &str,
        provider_error: Option<&str>,
    ) -> Self {
        Self::from_parts(
            agent,
            status.code(),
            exit_signal(status),
            stderr,
            provider_error,
        )
    }

    pub fn from_parts(
        agent: &str,
        exit_code: Option<i32>,
        signal: Option<i32>,
        stderr: &str,
        provider_error: Option<&str>,
    ) -> Self {
        let stderr_tail = stderr_tail(stderr, STDERR_TAIL_LINES);
        let provider_error = provider_error
            .map(str::trim)
            .filter(|message| !message.is_empty())
            .map(redact_line);
        Self {
            agent: agent.to_owned(),
            exit_code,
            signal,
            cause: classify(exit_code, signal, provider_error.as_deref(), &stderr_tail),
            stderr_tail,
            provider_error,
        }
    }

    /// The provider's own message for an account or organization restriction:
    /// the `error.message` of its JSON error body, or the whole reported error.
    /// Already redacted; bounded so it fits a run's error message.
    pub fn provider_message(&self) -> Option<String> {
        let reported = self.provider_error.as_deref()?;
        let message = serde_json::from_str::<serde_json::Value>(reported)
            .ok()
            .and_then(|body| body["error"]["message"].as_str().map(str::to_owned))
            .unwrap_or_else(|| reported.to_owned());
        let message = message.trim();
        if message.chars().count() <= MAX_PROVIDER_MESSAGE_CHARS {
            return Some(message.to_owned());
        }
        let mut cut = message
            .chars()
            .take(MAX_PROVIDER_MESSAGE_CHARS)
            .collect::<String>();
        cut.push_str(" …[truncated]");
        Some(cut)
    }

    /// `exit code 1`, or `signal 9 (SIGKILL)`.
    pub fn exit_description(&self) -> String {
        match (self.exit_code, self.signal) {
            (Some(code), _) => format!("exit code {code}"),
            (None, Some(signal)) => match signal_name(signal) {
                Some(name) => format!("signal {signal} ({name})"),
                None => format!("signal {signal}"),
            },
            (None, None) => "unknown exit status".to_owned(),
        }
    }

    /// Structured details for the failure step and worker log.
    pub fn details(&self) -> serde_json::Value {
        json!({
            "agent": self.agent,
            "exit_code": self.exit_code,
            "signal": self.signal,
            "cause": self.cause.as_str(),
            "provider_error": self.provider_error,
            "stderr_tail": self.stderr_tail,
            "stderr_tail_max_lines": STDERR_TAIL_LINES,
        })
    }

    /// The worker log line: the exit, the cause, and the stderr tail.
    pub fn log_message(&self) -> String {
        let mut message = format!(
            "{} exited with {} (cause: {})",
            self.agent,
            self.exit_description(),
            self.cause.as_str()
        );
        if let Some(provider_error) = &self.provider_error {
            message.push_str(&format!("\nagent error: {provider_error}"));
        }
        if self.stderr_tail.is_empty() {
            message.push_str("\nstderr: (empty)");
        } else {
            message.push_str(&format!(
                "\nlast stderr lines:\n{}",
                self.stderr_tail.trim_end()
            ));
        }
        message
    }
}

impl fmt::Display for AgentProcessExit {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "{} exited unsuccessfully ({})",
            self.agent,
            self.exit_description()
        )
    }
}

impl Error for AgentProcessExit {}

/// The last `lines` lines of `stderr` with secrets redacted, each line and the
/// whole tail bounded. The whole output is redacted before it is cut into
/// lines, so a secret spanning lines (a PEM private key) is removed whole
/// rather than line by line.
pub(crate) fn stderr_tail(stderr: &str, lines: usize) -> String {
    let redacted = redact_diagnostic(redact(stderr));
    let kept = redacted
        .lines()
        .filter(|line| !line.trim().is_empty())
        .collect::<Vec<_>>();
    let start = kept.len().saturating_sub(lines);
    let tail = kept[start..]
        .iter()
        .map(|line| bound_line(line))
        .collect::<Vec<_>>()
        .join("\n");
    bound_tail(tail)
}

/// Keeps the end of `tail` within [`MAX_STDERR_TAIL_BYTES`], since the
/// details travel in a RustGrid event with its own size limit.
fn bound_tail(tail: String) -> String {
    if tail.len() <= MAX_STDERR_TAIL_BYTES {
        return tail;
    }
    let mut start = tail.len() - MAX_STDERR_TAIL_BYTES;
    while !tail.is_char_boundary(start) {
        start += 1;
    }
    format!("…[truncated] {}", &tail[start..])
}

fn redact_line(line: &str) -> String {
    bound_line(&redact_diagnostic(redact(line)))
}

fn bound_line(line: &str) -> String {
    let redacted = line.to_owned();
    if redacted.chars().count() <= MAX_STDERR_LINE_CHARS {
        return redacted;
    }
    let mut cut = redacted
        .chars()
        .take(MAX_STDERR_LINE_CHARS)
        .collect::<String>();
    cut.push_str(" …[truncated]");
    cut
}

/// The error message in one line of an agent's JSON event stream: a Claude
/// Code `result` with `is_error`, or a Codex `error` or `turn.failed` event.
pub(crate) fn provider_error_from_line(line: &str) -> Option<String> {
    if !line.contains("error") {
        return None;
    }
    let event = serde_json::from_str::<serde_json::Value>(line).ok()?;
    let text = |value: &serde_json::Value| value.as_str().map(str::to_owned);
    if event["is_error"] == true {
        return text(&event["result"])
            .or_else(|| text(&event["error"]))
            .or_else(|| Some(event["subtype"].as_str().unwrap_or("error").to_owned()));
    }
    match event["type"].as_str()? {
        "error" => text(&event["message"]).or_else(|| text(&event["error"]["message"])),
        "turn.failed" => text(&event["error"]["message"]),
        _ => None,
    }
}

/// Classifies a non-zero exit. The exit itself (signal, exit code) decides
/// first. Then the error the agent reported as its final event: rate limits
/// count only there, since an agent logs and retries transient 429s and
/// overload notices on stderr while it runs. Out-of-credits and
/// out-of-memory messages count wherever they appear. A "timed out" message
/// alone is not a timeout: tools and MCP servers print it for their own,
/// unrelated timeouts.
pub(crate) fn classify(
    exit_code: Option<i32>,
    signal: Option<i32>,
    provider_error: Option<&str>,
    stderr: &str,
) -> AgentExitCause {
    if signal == Some(SIGKILL) || exit_code == Some(128 + SIGKILL) {
        return AgentExitCause::KilledBySandbox;
    }
    if exit_code == Some(124) {
        return AgentExitCause::Timeout;
    }
    let reported = provider_error.unwrap_or_default().to_ascii_lowercase();
    let output = stderr.to_ascii_lowercase();
    let mentions =
        |text: &str, needles: &[&str]| needles.iter().any(|needle| text.contains(needle));
    if mentions(
        &reported,
        &[
            "session_budget_exceeded",
            "codex_agents_api_spend_cap_reached",
        ],
    ) {
        return AgentExitCause::SpendLimitReached;
    }
    if mentions(&reported, &[crate::agents_api::REPAIR_UNSUPPORTED]) {
        return AgentExitCause::AgentsApiOnePromptOnly;
    }
    if mentions(&reported, AGENTS_API_UNVERIFIED_CODES) {
        return AgentExitCause::AgentsApiUnverified;
    }
    const OUT_OF_CREDITS: &[&str] = &[
        "credit balance",
        "insufficient credit",
        "out of credits",
        "insufficient_quota",
        "exceeded your current quota",
        "billing_error",
        "payment required",
        "credit_balance_exhausted",
        "codex_agents_api_credit_exhausted",
    ];
    if mentions(&reported, OUT_OF_CREDITS) || mentions(&output, OUT_OF_CREDITS) {
        return AgentExitCause::OutOfCredits;
    }
    if provider_refused_account(provider_error.unwrap_or_default(), &reported) {
        return AgentExitCause::ProviderAccountRestricted;
    }
    if mentions(
        &reported,
        &[
            "rate limit",
            "rate_limit",
            "ratelimit",
            "too many requests",
            "status 429",
            "status: 429",
            "\"status\":429",
            "overloaded",
        ],
    ) {
        return AgentExitCause::RateLimited;
    }
    if mentions(
        &output,
        &["out of memory", "oom-kill", "oom killer", "oomkilled"],
    ) {
        return AgentExitCause::KilledBySandbox;
    }
    AgentExitCause::Unrecognized
}

/// RustGrid's and the worker's codes for an Agents API session that could
/// not be brought to a verified state (RUSTGRID-200). None is retried.
const AGENTS_API_UNVERIFIED_CODES: &[&str] = &[
    "codex_agents_api_session_unresolved",
    "codex_agents_api_spend_cap_unverified",
    "codex_agents_api_spend_ceiling_too_small",
    "codex_agents_api_raw_gateway_refused",
    crate::agents_api::SESSION_UNRESOLVED,
    "codex_agents_api_input_already_sent",
    "codex_agents_api_binding_changed",
    "codex_agents_api_session_ended",
    crate::agents_api::TURN_NOT_FOUND,
    crate::agents_api::TURN_AMBIGUOUS,
    crate::agents_api::TURN_BOUNDARY_UNAVAILABLE,
];

/// Error codes OpenAI and Anthropic use when they refuse an account or
/// organization for a configuration reason a person must change.
const ACCOUNT_RESTRICTED_CODES: &[&str] = &[
    "codex_byok_restricted_by_api_credit_promo",
    "codex_agents_api_ineligible",
    "organization_restricted",
    "organization_not_verified",
    "organization_disabled",
    "account_deactivated",
    "account_disabled",
    "access_terminated",
    "billing_not_active",
    "permission_error",
];

/// Whether the reported error carries one of [`ACCOUNT_RESTRICTED_CODES`]: as
/// the structured `error.code` or `error.type` when it is a JSON body, else
/// anywhere in the text, since the codes are distinctive identifiers.
fn provider_refused_account(reported: &str, reported_lowercase: &str) -> bool {
    if let Ok(body) = serde_json::from_str::<serde_json::Value>(reported) {
        let field = |name: &str| {
            body["error"][name]
                .as_str()
                .or_else(|| body[name].as_str())
                .map(str::to_ascii_lowercase)
        };
        if [field("code"), field("type")]
            .into_iter()
            .flatten()
            .any(|value| ACCOUNT_RESTRICTED_CODES.contains(&value.as_str()))
        {
            return true;
        }
    }
    ACCOUNT_RESTRICTED_CODES
        .iter()
        .any(|code| reported_lowercase.contains(code))
}

const SIGKILL: i32 = 9;

fn signal_name(signal: i32) -> Option<&'static str> {
    Some(match signal {
        1 => "SIGHUP",
        2 => "SIGINT",
        6 => "SIGABRT",
        9 => "SIGKILL",
        11 => "SIGSEGV",
        13 => "SIGPIPE",
        15 => "SIGTERM",
        _ => return None,
    })
}

#[cfg(unix)]
fn exit_signal(status: ExitStatus) -> Option<i32> {
    use std::os::unix::process::ExitStatusExt;
    status.signal()
}

#[cfg(not(unix))]
fn exit_signal(_status: ExitStatus) -> Option<i32> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_the_last_fifty_stderr_lines_redacted() {
        let stderr = (1..=80)
            .map(|line| format!("line {line}"))
            .chain(["Authorization: Bearer abcdefghijklmnopqrstuvwxyz0123".to_owned()])
            .chain(["ANTHROPIC_API_KEY=sk-ant-abcdefghijklmnop".to_owned()])
            .collect::<Vec<_>>()
            .join("\n");
        let exit = AgentProcessExit::from_parts("Claude Code", Some(1), None, &stderr, None);

        let lines = exit.stderr_tail.lines().collect::<Vec<_>>();
        assert_eq!(lines.len(), STDERR_TAIL_LINES);
        assert_eq!(lines[0], "line 33");
        assert!(!exit.stderr_tail.contains("abcdefghijklmnop"));
        assert!(exit.stderr_tail.contains("[REDACTED]"));
        assert_eq!(exit.cause, AgentExitCause::Unrecognized);
        assert_eq!(
            exit.to_string(),
            "Claude Code exited unsuccessfully (exit code 1)"
        );
        let details = exit.details();
        assert_eq!(details["exit_code"], 1);
        assert_eq!(details["signal"], serde_json::Value::Null);
        assert_eq!(details["cause"], "unrecognized");
        assert_eq!(details["stderr_tail"], exit.stderr_tail.as_str());
        assert!(exit.log_message().contains("line 80"));
    }

    #[test]
    fn classifies_recognizable_causes() {
        let cause = |code, signal, reported: Option<&str>, stderr: &str| {
            classify(code, signal, reported, stderr)
        };
        assert_eq!(
            cause(Some(1), None, None, "API Error: Credit balance is too low"),
            AgentExitCause::OutOfCredits
        );
        assert_eq!(
            cause(
                Some(1),
                None,
                Some("429 Too Many Requests: rate_limit_error"),
                ""
            ),
            AgentExitCause::RateLimited
        );
        assert_eq!(
            cause(Some(1), None, Some("{\"type\":\"overloaded_error\"}"), ""),
            AgentExitCause::RateLimited
        );
        assert_eq!(
            cause(None, Some(9), None, ""),
            AgentExitCause::KilledBySandbox
        );
        assert_eq!(
            cause(Some(137), None, None, ""),
            AgentExitCause::KilledBySandbox
        );
        assert_eq!(
            cause(Some(1), None, None, "fatal: JavaScript heap out of memory"),
            AgentExitCause::KilledBySandbox
        );
        assert_eq!(cause(Some(124), None, None, ""), AgentExitCause::Timeout);
        assert_eq!(
            cause(
                Some(1),
                None,
                None,
                "TypeError: undefined is not a function"
            ),
            AgentExitCause::Unrecognized
        );
    }

    #[test]
    fn provider_account_restrictions_are_recognized() {
        let reported = r#"{"error": {"code": "codex_byok_restricted_by_api_credit_promo", "message": "This organization cannot be used for Codex usage because it is enrolled in the monthly API Credits benefit. An Organization Owner must cancel the benefit.", "type": "invalid_request_error"}}"#;
        assert_eq!(
            classify(Some(1), None, Some(reported), ""),
            AgentExitCause::ProviderAccountRestricted
        );
        let exit = AgentProcessExit::from_parts("Codex", Some(1), None, "", Some(reported));
        assert_eq!(exit.cause.as_str(), "provider_account_restricted");
        assert!(
            exit.provider_message()
                .unwrap()
                .starts_with("This organization cannot be used for Codex usage")
        );
        // A text-only report with the code still counts.
        assert_eq!(
            classify(
                Some(1),
                None,
                Some("unexpected status 400: organization_restricted"),
                ""
            ),
            AgentExitCause::ProviderAccountRestricted
        );
        // The code on stderr alone is not the final reported error.
        assert_eq!(
            classify(Some(1), None, None, "organization_restricted"),
            AgentExitCause::Unrecognized
        );
    }

    #[test]
    fn stale_or_unrelated_messages_do_not_decide_the_cause() {
        // The kill decides, whatever was retried on stderr earlier.
        assert_eq!(
            classify(None, Some(9), None, "429 Too Many Requests; retrying in 2s"),
            AgentExitCause::KilledBySandbox
        );
        // A retried 429 on stderr is not why the process failed.
        assert_eq!(
            classify(
                Some(1),
                None,
                None,
                "API error 429 rate_limit_error, retrying"
            ),
            AgentExitCause::Unrecognized
        );
        // An MCP server's startup timeout is not the agent timing out.
        assert_eq!(
            classify(Some(1), None, None, "MCP server github: startup timed out"),
            AgentExitCause::Unrecognized
        );
    }

    #[test]
    fn redacts_gateway_tokens_and_whole_private_keys() {
        let token = format!("rgmg_{}", "aB3_-x".repeat(8));
        // Same deliberately synthetic PEM body, assembled from two halves.
        let key_body = ["MIIEvQIBADANBgkq", "hkiG9w0BAQEFAASC"].concat().repeat(2);
        // Built at run time so the repository's secret scan doesn't flag the
        // test itself.
        let pem = |edge: &str| format!("-----{edge} {} KEY-----", "PRIVATE");
        let (begin, end) = (pem("BEGIN"), pem("END"));
        let stderr = format!(
            "Invalid token {token}\nx-api-key: {token}\n{{ 'x-api-key': '{token}' }}\n{begin}\n{key_body}\n{key_body}\n{end}\nexiting"
        );
        let tail = stderr_tail(&stderr, STDERR_TAIL_LINES);
        assert!(!tail.contains("aB3_"), "{tail}");
        assert!(!tail.contains("x-aB3"), "{tail}");
        assert!(!tail.contains(&key_body), "{tail}");
        assert!(tail.contains("exiting"));
    }

    #[test]
    fn the_tail_stays_within_its_byte_budget() {
        let stderr = "\u{1b}[31m\u{e9}".repeat(1_000) + "\nend of output";
        let tail = stderr_tail(&(stderr.clone() + "\n").repeat(60), STDERR_TAIL_LINES);
        assert!(tail.len() <= MAX_STDERR_TAIL_BYTES + "…[truncated] ".len());
        assert!(tail.ends_with("end of output"));
        assert!(tail.starts_with("…[truncated] "));
    }

    #[test]
    fn describes_signals() {
        let exit = AgentProcessExit::from_parts("Codex", None, Some(9), "", None);
        assert_eq!(exit.exit_description(), "signal 9 (SIGKILL)");
        assert_eq!(exit.cause, AgentExitCause::KilledBySandbox);
        assert!(exit.log_message().contains("stderr: (empty)"));
    }

    #[test]
    fn classifies_by_the_error_the_agent_reported() {
        let line = r#"{"type":"result","subtype":"success","is_error":true,"result":"Credit balance is too low"}"#;
        let reported = provider_error_from_line(line);
        assert_eq!(reported.as_deref(), Some("Credit balance is too low"));
        let exit =
            AgentProcessExit::from_parts("Claude Code", Some(1), None, "", reported.as_deref());
        assert_eq!(exit.cause, AgentExitCause::OutOfCredits);
        assert_eq!(
            exit.provider_error.as_deref(),
            Some("Credit balance is too low")
        );

        assert_eq!(
            provider_error_from_line(
                r#"{"type":"turn.failed","error":{"message":"stream error"}}"#
            )
            .as_deref(),
            Some("stream error")
        );
        assert_eq!(
            provider_error_from_line(
                r#"{"type":"result","is_error":false,"result":"error handling done"}"#
            ),
            None
        );
        assert_eq!(provider_error_from_line("not json error"), None);
    }
}
