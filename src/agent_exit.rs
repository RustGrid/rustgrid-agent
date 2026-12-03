//! How an agent process ended when it exited unsuccessfully: its exit code or
//! signal, a redacted tail of its stderr, and the recognizable cause.

use std::{error::Error, fmt, process::ExitStatus};

use serde_json::json;

use crate::{error::redact_diagnostic, trace::redact::redact};

/// How many of the agent's last stderr lines a failure keeps.
pub(crate) const STDERR_TAIL_LINES: usize = 50;
/// Bounds each kept stderr line, so one huge line cannot fill the details.
const MAX_STDERR_LINE_CHARS: usize = 2_000;

/// Why the agent process exited non-zero, where the exit or its output shows it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AgentExitCause {
    OutOfCredits,
    RateLimited,
    KilledBySandbox,
    Timeout,
    Unrecognized,
}

impl AgentExitCause {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::OutOfCredits => "out_of_credits",
            Self::RateLimited => "rate_limited",
            Self::KilledBySandbox => "killed_by_sandbox",
            Self::Timeout => "timeout",
            Self::Unrecognized => "unrecognized",
        }
    }

    pub const fn description(self) -> &'static str {
        match self {
            Self::OutOfCredits => "the model provider account is out of credits",
            Self::RateLimited => "the model provider rate limited the agent",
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
        let evidence = match &provider_error {
            Some(message) => format!("{message}\n{stderr_tail}"),
            None => stderr_tail.clone(),
        };
        Self {
            agent: agent.to_owned(),
            exit_code,
            signal,
            cause: classify(exit_code, signal, &evidence),
            stderr_tail,
            provider_error,
        }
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

/// The last `lines` lines of `stderr`, each bounded, with secrets redacted.
pub(crate) fn stderr_tail(stderr: &str, lines: usize) -> String {
    let kept = stderr
        .lines()
        .filter(|line| !line.trim().is_empty())
        .collect::<Vec<_>>();
    let start = kept.len().saturating_sub(lines);
    kept[start..]
        .iter()
        .map(|line| redact_line(line))
        .collect::<Vec<_>>()
        .join("\n")
}

fn redact_line(line: &str) -> String {
    let redacted = redact_diagnostic(redact(line));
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

/// Classifies a non-zero exit by its signal, exit code, and the agent's output.
pub(crate) fn classify(
    exit_code: Option<i32>,
    signal: Option<i32>,
    evidence: &str,
) -> AgentExitCause {
    let text = evidence.to_ascii_lowercase();
    let mentions = |needles: &[&str]| needles.iter().any(|needle| text.contains(needle));
    if mentions(&[
        "credit balance",
        "insufficient credit",
        "out of credits",
        "insufficient_quota",
        "exceeded your current quota",
        "billing_error",
        "payment required",
    ]) {
        return AgentExitCause::OutOfCredits;
    }
    if mentions(&[
        "rate limit",
        "rate_limit",
        "ratelimit",
        "too many requests",
        "status 429",
        "status: 429",
        "\"status\":429",
        "overloaded",
    ]) {
        return AgentExitCause::RateLimited;
    }
    if signal == Some(SIGKILL)
        || exit_code == Some(128 + SIGKILL)
        || mentions(&["out of memory", "oom-kill", "oom killer", "oomkilled"])
    {
        return AgentExitCause::KilledBySandbox;
    }
    if exit_code == Some(124)
        || mentions(&[
            "timed out",
            "etimedout",
            "request timeout",
            "deadline exceeded",
        ])
    {
        return AgentExitCause::Timeout;
    }
    AgentExitCause::Unrecognized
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
        let cause = |code, signal, text: &str| classify(code, signal, text);
        assert_eq!(
            cause(Some(1), None, "API Error: Credit balance is too low"),
            AgentExitCause::OutOfCredits
        );
        assert_eq!(
            cause(Some(1), None, "429 Too Many Requests: rate_limit_error"),
            AgentExitCause::RateLimited
        );
        assert_eq!(
            cause(Some(1), None, "{\"type\":\"overloaded_error\"}"),
            AgentExitCause::RateLimited
        );
        assert_eq!(cause(None, Some(9), ""), AgentExitCause::KilledBySandbox);
        assert_eq!(cause(Some(137), None, ""), AgentExitCause::KilledBySandbox);
        assert_eq!(
            cause(Some(1), None, "fatal: JavaScript heap out of memory"),
            AgentExitCause::KilledBySandbox
        );
        assert_eq!(cause(Some(124), None, ""), AgentExitCause::Timeout);
        assert_eq!(
            cause(Some(1), None, "Error: Request timed out."),
            AgentExitCause::Timeout
        );
        assert_eq!(
            cause(Some(1), None, "TypeError: undefined is not a function"),
            AgentExitCause::Unrecognized
        );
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
