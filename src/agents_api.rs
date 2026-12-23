//! Codex through the OpenAI Agents API with a self-hosted executor
//! (RUSTGRID-200).
//!
//! OpenAI runs the Codex harness; the commands it issues run here, in the
//! run's workspace, through `codex exec-server`, which connects outbound to
//! OpenAI with the workspace's Agents environment key. Every Agents API call
//! goes through RustGrid's run-scoped gateway (`/agent-gateway/openai-agents`),
//! which holds the tenant's API key, enforces one session per run and its
//! spend limit, and derives the session from the token: the worker never
//! names a session.
//!
//! The session loop runs `rustgrid-agent agents-api-session` where it would
//! run `codex exec`: the same sandbox user, timeouts, idle watchdog and kill
//! apply. That command reads the prompt on stdin, starts the exec-server,
//! drives one turn and prints Codex `--json` events, so completion, evidence
//! and usage accounting work unchanged. It exits 0 only when the root turn
//! completed; any other end prints a `turn.failed` event carrying the
//! provider's code. The worker cancels a turn it interrupted and deletes the
//! session when the run ends; RustGrid tears it down server-side as well.

use std::{
    io::{BufRead, BufReader, Read, Write},
    process::{Child, Command, Stdio},
    sync::mpsc::{self, Receiver, RecvTimeoutError, Sender},
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use reqwest::{
    StatusCode,
    blocking::{Client, RequestBuilder, Response},
};
use serde_json::{Value, json};

use crate::{
    api::{ModelGatewayToken, RustGridClient},
    manifest::CODEX_GATEWAY_TOKEN_ENV,
    trace::redact::redact,
};

/// The hidden subcommand the session loop runs in place of `codex exec`.
pub const SUBCOMMAND: &str = "agents-api-session";
/// Gateway URL (`…/api/v1/agent-gateway/openai-agents`).
pub(crate) const URL_ENV: &str = "RUSTGRID_AGENTS_API_URL";
/// The `Idempotency-Key` of this attempt's input message.
pub(crate) const INPUT_KEY_ENV: &str = "RUSTGRID_AGENTS_API_INPUT_KEY";
/// The signed exec-server command, as a JSON array.
pub(crate) const EXEC_SERVER_ENV: &str = "RUSTGRID_AGENTS_API_EXEC_SERVER";
/// The variable `codex exec-server` reads its environment key from.
const CODEX_API_KEY_ENV: &str = "CODEX_API_KEY";

/// The agent's standing instructions; the run's prompt is the input message.
pub(crate) const INSTRUCTIONS: &str = "You are Codex working on a RustGrid task inside the run's checked-out repository. Follow the task in the user message exactly. Work only inside the workspace, run the validation it asks for, and finish with a short summary of what you changed and how you validated it.";

const MAX_STREAM_RECONNECTS: u32 = 8;
const STREAM_OPEN_TIMEOUT: Duration = Duration::from_secs(30);
const INPUT_ATTEMPTS: u32 = 3;
const MAX_RETRY_AFTER: Duration = Duration::from_secs(30);
/// How long a session request waits for a concurrent one creating the
/// run's session, and how often it asks again.
const SESSION_PENDING_WAIT: Duration = Duration::from_secs(45);
const SESSION_PENDING_POLL: Duration = Duration::from_secs(1);
/// How often a quiet session reports activity, so the idle watchdog only
/// trips when OpenAI stops sending events.
const ACTIVITY_INTERVAL: Duration = Duration::from_secs(15);

/// The environment the session loop gives the subcommand. The token reaches
/// only RustGrid's gateway; the environment key is fetched by the
/// subcommand and passed to the exec-server alone.
pub(crate) fn session_environment(
    gateway_url: &str,
    token: &ModelGatewayToken,
    input_key: &str,
    exec_server_command: &[String],
) -> Vec<(String, String)> {
    vec![
        (URL_ENV.to_owned(), gateway_url.to_owned()),
        (CODEX_GATEWAY_TOKEN_ENV.to_owned(), token.token.clone()),
        (INPUT_KEY_ENV.to_owned(), input_key.to_owned()),
        (
            EXEC_SERVER_ENV.to_owned(),
            serde_json::to_string(exec_server_command).unwrap_or_default(),
        ),
    ]
}

/// The command line the session loop runs for one attempt.
pub(crate) fn session_args() -> Result<Vec<String>> {
    let program = std::env::current_exe().context("could not locate the rustgrid-agent binary")?;
    Ok(vec![
        program.to_string_lossy().into_owned(),
        SUBCOMMAND.to_owned(),
    ])
}

/// One attempt's input key: stable for the attempt, so a retried send is
/// deduplicated by OpenAI, and new for each attempt, so a follow-up turn is
/// not mistaken for a replay.
pub(crate) fn input_key(run_id: &str, step_id: &str, attempt: u32) -> String {
    let step = step_id
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect::<String>();
    format!("{run_id}-{step}-input-{attempt}")
}

/// Deletes the run's session when the run ends. Best effort, and logged:
/// RustGrid tears the session down server-side at the run's end as well, and
/// retries a failed delete.
pub(crate) fn delete_run_session(api: &RustGridClient, run_id: &str) {
    let result = api
        .issue_model_gateway_token(run_id)
        .and_then(|token| Gateway::new(&api.agents_api_gateway_url(), &token.token))
        .map_err(|error| redact(&format!("{error:#}")))
        .and_then(|gateway| gateway.delete().map_err(|error| error.to_string()));
    match result {
        Ok(()) => eprintln!("[agents-api] deleted the run's Agents API session"),
        Err(error) => eprintln!(
            "[warning] could not delete the run's Agents API session ({error}); RustGrid removes it when the run ends"
        ),
    }
}

// ---------------------------------------------------------------------------
// Gateway client
// ---------------------------------------------------------------------------

/// The session RustGrid created or found for the run.
#[derive(Clone)]
pub(crate) struct Session {
    pub session_id: String,
    pub environment_id: String,
    pub remote_url: String,
    pub environment_key: String,
}

impl std::fmt::Debug for Session {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Session")
            .field("session_id", &self.session_id)
            .field("environment_id", &self.environment_id)
            .field("remote_url", &self.remote_url)
            .field("environment_key", &"<redacted>")
            .finish()
    }
}

/// A refusal or failure the gateway or OpenAI reported, with its code.
#[derive(Debug)]
pub(crate) struct GatewayError {
    pub status: Option<u16>,
    pub code: String,
    pub message: String,
}

impl std::fmt::Display for GatewayError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for GatewayError {}

impl GatewayError {
    fn transient(&self) -> bool {
        match self.status {
            None => true,
            Some(status) => status == 429 && self.code == "rate_limit_exceeded" || status >= 500,
        }
    }
}

/// RustGrid's run-scoped Agents API gateway.
pub(crate) struct Gateway {
    base: String,
    token: String,
    http: Client,
    stream_http: Client,
}

impl Gateway {
    pub(crate) fn new(base: &str, token: &str) -> Result<Self> {
        let user_agent = concat!("rustgrid-agent/", env!("CARGO_PKG_VERSION"));
        Ok(Self {
            base: base.trim_end_matches('/').to_owned(),
            token: token.to_owned(),
            http: Client::builder()
                .user_agent(user_agent)
                .timeout(Duration::from_secs(60))
                .build()?,
            stream_http: Client::builder()
                .user_agent(user_agent)
                .connect_timeout(Duration::from_secs(30))
                .timeout(None)
                .build()?,
        })
    }

    fn request(&self, client: &Client, method: reqwest::Method, path: &str) -> RequestBuilder {
        client
            .request(method, format!("{}/{path}", self.base))
            .bearer_auth(&self.token)
    }

    fn send(&self, request: RequestBuilder) -> std::result::Result<Value, GatewayError> {
        let response = request.send().map_err(|error| GatewayError {
            status: None,
            code: "connection_failed".into(),
            message: redact(&error.without_url().to_string()),
        })?;
        decode(response)
    }

    /// Creates or finds the run's session. `workspace_directory` is where
    /// the exec-server runs: the run's checkout on this machine. While
    /// another request is still creating the run's session, RustGrid answers
    /// `codex_agents_api_session_pending`; that is waited out, briefly.
    pub(crate) fn session(
        &self,
        workspace_directory: &str,
    ) -> std::result::Result<Session, GatewayError> {
        let mut waited = Duration::ZERO;
        let body = loop {
            match self.send(
                self.request(&self.http, reqwest::Method::POST, "session")
                    .json(&json!({
                        "instructions": INSTRUCTIONS,
                        "workspace_directory": workspace_directory,
                    })),
            ) {
                Err(error)
                    if error.code == "codex_agents_api_session_pending"
                        && waited < SESSION_PENDING_WAIT =>
                {
                    thread::sleep(SESSION_PENDING_POLL);
                    waited += SESSION_PENDING_POLL;
                }
                result => break result?,
            }
        };
        let text = |name: &str| {
            body[name]
                .as_str()
                .filter(|value| !value.trim().is_empty())
                .map(str::to_owned)
        };
        match (
            text("session_id"),
            text("environment_id"),
            text("remote_url"),
            text("environment_key"),
        ) {
            (Some(session_id), Some(environment_id), Some(remote_url), Some(environment_key))
                if remote_url.starts_with("https://") || remote_url.starts_with("wss://") =>
            {
                Ok(Session {
                    session_id,
                    environment_id,
                    remote_url,
                    environment_key,
                })
            }
            _ => Err(GatewayError {
                status: Some(200),
                code: "invalid_gateway_response".into(),
                message: "RustGrid returned an incomplete Agents API session".into(),
            }),
        }
    }

    /// Sends one input message; a transient failure is retried with the same
    /// key, which OpenAI deduplicates.
    pub(crate) fn send_input(
        &self,
        key: &str,
        prompt: &str,
    ) -> std::result::Result<(), GatewayError> {
        let body = json!({"events": [{
            "type": "agent.session.input.message",
            "input": [{"role": "user", "content": [{"type": "input_text", "text": prompt}]}]
        }]});
        let mut attempt = 0;
        loop {
            attempt += 1;
            let response = self
                .request(&self.http, reqwest::Method::POST, "session/events")
                .header("Idempotency-Key", key)
                .json(&body)
                .send();
            let result = match response {
                Ok(response) => {
                    let retry_after = retry_after(&response);
                    decode(response)
                        .map(drop)
                        .map_err(|error| (error, retry_after))
                }
                Err(error) => Err((
                    GatewayError {
                        status: None,
                        code: "connection_failed".into(),
                        message: redact(&error.without_url().to_string()),
                    },
                    None,
                )),
            };
            match result {
                Ok(()) => return Ok(()),
                Err((error, retry_after)) if error.transient() && attempt < INPUT_ATTEMPTS => {
                    thread::sleep(
                        retry_after
                            .unwrap_or(Duration::from_secs(2u64.pow(attempt)))
                            .min(MAX_RETRY_AFTER),
                    );
                }
                Err((error, _)) => return Err(error),
            }
        }
    }

    /// Cancels the session's active turn, if any.
    pub(crate) fn cancel(&self, key: &str) -> std::result::Result<(), GatewayError> {
        self.send(
            self.request(&self.http, reqwest::Method::POST, "session/events")
                .header("Idempotency-Key", key)
                .json(&json!({"events": [{"type": "agent.session.input.cancel"}]})),
        )
        .map(drop)
    }

    pub(crate) fn get_session(&self) -> std::result::Result<Value, GatewayError> {
        self.send(self.request(&self.http, reqwest::Method::GET, "session"))
    }

    /// The session's newest turns, newest first.
    pub(crate) fn list_turns(&self) -> std::result::Result<Value, GatewayError> {
        self.send(self.request(
            &self.http,
            reqwest::Method::GET,
            "session/turns?order=desc&limit=20",
        ))
    }

    /// The session's newest items, newest first.
    pub(crate) fn list_items(&self) -> std::result::Result<Value, GatewayError> {
        self.send(self.request(
            &self.http,
            reqwest::Method::GET,
            "session/items?order=desc&limit=100",
        ))
    }

    pub(crate) fn get_turn(&self, turn_id: &str) -> std::result::Result<Value, GatewayError> {
        if !turn_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
        {
            return Err(GatewayError {
                status: None,
                code: "invalid_turn_id".into(),
                message: "the stream named an invalid turn id".into(),
            });
        }
        self.send(self.request(
            &self.http,
            reqwest::Method::GET,
            &format!("session/turns/{turn_id}"),
        ))
    }

    /// Deletes the run's session; RustGrid cancels an active turn first.
    pub(crate) fn delete(&self) -> std::result::Result<(), GatewayError> {
        match self.send(self.request(&self.http, reqwest::Method::DELETE, "session")) {
            // A session that is already gone is deleted.
            Ok(_) => Ok(()),
            Err(error) if error.status == Some(404) => Ok(()),
            Err(error) => Err(error),
        }
    }

    /// Opens the event stream on a reader thread, which sends what it reads
    /// to `events` and ends with [`StreamMessage::Ended`].
    fn open_stream(&self, generation: u32, events: Sender<StreamMessage>) {
        let request = self
            .request(&self.stream_http, reqwest::Method::GET, "session/events")
            .header("Accept", "text/event-stream");
        thread::spawn(move || {
            let response = match request.send() {
                Ok(response) => response,
                Err(error) => {
                    let _ = events.send(StreamMessage::Ended {
                        generation,
                        fatal: None,
                        reason: redact(&error.without_url().to_string()),
                    });
                    return;
                }
            };
            if !response.status().is_success() {
                let status = response.status();
                let error = decode(response).err();
                let fatal = matches!(
                    status,
                    StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN | StatusCode::NOT_FOUND
                )
                .then(|| {
                    error.unwrap_or(GatewayError {
                        status: Some(status.as_u16()),
                        code: "stream_refused".into(),
                        message: format!("the event stream answered HTTP {status}"),
                    })
                });
                let _ = events.send(StreamMessage::Ended {
                    generation,
                    fatal,
                    reason: format!("HTTP {status}"),
                });
                return;
            }
            let _ = events.send(StreamMessage::Opened { generation });
            let reason = read_sse(response, |event| {
                events
                    .send(StreamMessage::Event { generation, event })
                    .is_ok()
            });
            let _ = events.send(StreamMessage::Ended {
                generation,
                fatal: None,
                reason,
            });
        });
    }
}

fn retry_after(response: &Response) -> Option<Duration> {
    response
        .headers()
        .get("retry-after")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<u64>().ok())
        .map(Duration::from_secs)
}

/// A JSON body, or the error RustGrid or OpenAI put in it.
fn decode(response: Response) -> std::result::Result<Value, GatewayError> {
    let status = response.status();
    let mut raw = String::new();
    let _ = response.take(1 << 20).read_to_string(&mut raw);
    let body = serde_json::from_str::<Value>(&raw).unwrap_or(Value::Null);
    if status.is_success() {
        return Ok(if body.is_null() { json!({}) } else { body });
    }
    let field = |name: &str| {
        body["error"][name]
            .as_str()
            .or_else(|| body[name].as_str())
            .map(str::to_owned)
    };
    Err(GatewayError {
        status: Some(status.as_u16()),
        code: field("code").unwrap_or_else(|| format!("http_{}", status.as_u16())),
        message: redact(
            &field("message").unwrap_or_else(|| format!("RustGrid answered HTTP {status}")),
        ),
    })
}

/// Reads server-sent events, handing each JSON `data` payload to `on_event`
/// until it returns false or the stream ends. Returns why it ended.
fn read_sse(reader: impl Read, mut on_event: impl FnMut(Value) -> bool) -> String {
    let mut data = String::new();
    for line in BufReader::new(reader).lines() {
        let line = match line {
            Ok(line) => line,
            Err(error) => return format!("stream read failed: {error}"),
        };
        if line.is_empty() {
            if !data.is_empty() {
                let payload = std::mem::take(&mut data);
                if let Ok(event) = serde_json::from_str::<Value>(&payload)
                    && !on_event(event)
                {
                    return "stopped".into();
                }
            }
            continue;
        }
        if let Some(value) = line.strip_prefix("data:") {
            if !data.is_empty() {
                data.push('\n');
            }
            data.push_str(value.strip_prefix(' ').unwrap_or(value));
        }
    }
    if !data.is_empty()
        && let Ok(event) = serde_json::from_str::<Value>(&data)
    {
        on_event(event);
    }
    "stream ended".into()
}

enum StreamMessage {
    Opened {
        generation: u32,
    },
    Event {
        generation: u32,
        event: Value,
    },
    Ended {
        generation: u32,
        fatal: Option<GatewayError>,
        reason: String,
    },
}

// ---------------------------------------------------------------------------
// Event translation
// ---------------------------------------------------------------------------

/// How the root turn ended.
#[derive(Debug, PartialEq)]
pub(crate) enum TurnEnd {
    Completed { usage: Option<Value> },
    Failed { code: String, message: String },
}

/// Turns Agents API events into Codex `--json` lines and tracks the root turn.
#[derive(Default)]
pub(crate) struct Translator {
    pub root_turn: Option<String>,
    message_count: u32,
    last_activity: Option<Instant>,
}

impl Translator {
    /// The Codex lines for one event, and the root turn's end if it ended.
    pub(crate) fn translate(
        &mut self,
        event: &Value,
        now: Instant,
    ) -> (Vec<String>, Option<TurnEnd>) {
        let kind = event["type"].as_str().unwrap_or_default();
        let turn = &event["turn"];
        let turn_id = turn["id"]
            .as_str()
            .or_else(|| event["turn_id"].as_str())
            .map(str::to_owned);
        let subagent = !turn["subagent_id"].is_null() || event["subagent_id"].as_str().is_some();
        let is_root = !subagent
            && match (&self.root_turn, &turn_id) {
                (Some(root), Some(id)) => root == id,
                _ => true,
            };
        let mut lines = Vec::new();
        match kind {
            "agent.session.turn.created" if !subagent && self.root_turn.is_none() => {
                self.root_turn = turn_id;
                lines.push(json!({"type": "turn.started"}).to_string());
            }
            "agent.session.turn.output_text.done" if is_root => {
                if let Some(text) = event["text"]
                    .as_str()
                    .filter(|text| !text.trim().is_empty())
                {
                    self.message_count += 1;
                    lines.push(
                        json!({"type": "item.completed", "item": {
                            "id": format!("agents-api-message-{}", self.message_count),
                            "type": "agent_message",
                            "text": text,
                        }})
                        .to_string(),
                    );
                }
            }
            // A command is reported when it starts and again, with its exit
            // code, when it is done.
            "agent.session.turn.item.added" | "agent.session.turn.item.done" => {
                if let Some(line) = command_item(&event["item"]) {
                    lines.push(line);
                }
            }
            "agent.session.turn.completed" if is_root && self.root_turn.is_some() => {
                return (
                    lines,
                    Some(TurnEnd::Completed {
                        usage: turn.get("usage").filter(|usage| !usage.is_null()).cloned(),
                    }),
                );
            }
            "agent.session.turn.failed" | "agent.session.turn.cancelled" if is_root => {
                let fallback = if kind.ends_with("cancelled") {
                    "turn_cancelled"
                } else {
                    "turn_failed"
                };
                return (lines, Some(failure(event, fallback)));
            }
            "agent.session.failed" => return (lines, Some(failure(event, "session_failed"))),
            "agent.session.budget_reached" => {
                return (
                    lines,
                    Some(TurnEnd::Failed {
                        code: "session_budget_exceeded".into(),
                        message: "the Agents API session reached the run's spend limit".into(),
                    }),
                );
            }
            "agent.session.environment.failed" => {
                return (lines, Some(failure(event, "environment_connection_failed")));
            }
            "error" => return (lines, Some(failure(event, "stream_error"))),
            _ => {}
        }
        if lines.is_empty()
            && self
                .last_activity
                .is_none_or(|last| now.duration_since(last) >= ACTIVITY_INTERVAL)
        {
            lines.push(
                json!({"type": "item.updated", "item": {
                    "id": "agents-api-activity",
                    "type": "agents_api_activity",
                    "event": kind,
                }})
                .to_string(),
            );
        }
        if !lines.is_empty() {
            self.last_activity = Some(now);
        }
        (lines, None)
    }
}

/// A finished command the harness ran through the exec-server, as Codex's
/// `command_execution` item, so focused-validation evidence and the
/// worker-owned command check see it.
fn command_item(item: &Value) -> Option<String> {
    let kind = item["type"].as_str()?;
    if !matches!(
        kind,
        "command_execution" | "local_shell_call" | "shell_call" | "exec_command"
    ) {
        return None;
    }
    let command = item["command"].as_str().map(str::to_owned).or_else(|| {
        let argv = item["command"]
            .as_array()
            .or_else(|| item["action"]["command"].as_array())?;
        let parts = argv.iter().filter_map(Value::as_str).collect::<Vec<_>>();
        (!parts.is_empty())
            .then(|| shlex::try_join(parts.iter().copied()).unwrap_or_else(|_| parts.join(" ")))
    })?;
    let exit_code = item["exit_code"]
        .as_i64()
        .or_else(|| item["output"]["exit_code"].as_i64());
    let output = item["aggregated_output"]
        .as_str()
        .or_else(|| item["output"].as_str())
        .unwrap_or_default();
    let event = match exit_code {
        Some(code) => json!({"type": "item.completed", "item": {
            "id": item["id"], "type": "command_execution", "command": command,
            "aggregated_output": output, "exit_code": code,
            "status": if code == 0 { "completed" } else { "failed" },
        }}),
        None => json!({"type": "item.started", "item": {
            "id": item["id"], "type": "command_execution", "command": command,
            "status": "in_progress",
        }}),
    };
    Some(event.to_string())
}

fn failure(event: &Value, fallback: &str) -> TurnEnd {
    let error = [
        &event["error"],
        &event["turn"]["error"],
        &event["session"]["error"],
    ]
    .into_iter()
    .find(|error| error.is_object())
    .cloned()
    .unwrap_or(Value::Null);
    TurnEnd::Failed {
        code: error["code"].as_str().unwrap_or(fallback).to_owned(),
        message: error["message"]
            .as_str()
            .or_else(|| event["message"].as_str())
            .unwrap_or("the Agents API turn did not complete")
            .to_owned(),
    }
}

/// OpenAI's turn usage as Codex's `turn.completed` usage. Cached tokens are
/// part of `input_tokens` and reasoning tokens part of `output_tokens` in
/// both. `None` stays unknown: missing usage is not zero usage.
pub(crate) fn codex_usage(usage: &Value) -> Option<Value> {
    let input = usage["input_tokens"].as_u64()?;
    let output = usage["output_tokens"].as_u64()?;
    let mut mapped = json!({
        "input_tokens": input,
        "output_tokens": output,
        "total_tokens": usage["total_tokens"].as_u64().unwrap_or(input + output),
    });
    if let Some(cached) = usage["input_tokens_details"]["cached_tokens"].as_u64() {
        mapped["cached_input_tokens"] = json!(cached);
    }
    if let Some(reasoning) = usage["output_tokens_details"]["reasoning_tokens"].as_u64() {
        mapped["reasoning_output_tokens"] = json!(reasoning);
    }
    Some(mapped)
}

fn turn_completed_line(usage: Option<&Value>) -> String {
    match usage.and_then(codex_usage) {
        Some(usage) => json!({"type": "turn.completed", "usage": usage}).to_string(),
        None => json!({"type": "turn.completed"}).to_string(),
    }
}

fn turn_failed_line(code: &str, message: &str) -> String {
    json!({"type": "turn.failed", "error": {"code": code, "message": format!("{code}: {message}")}})
        .to_string()
}

// ---------------------------------------------------------------------------
// The subcommand
// ---------------------------------------------------------------------------

/// Stops the exec-server when the session ends, however it ends.
struct ExecServer {
    child: Child,
}

impl ExecServer {
    fn start(command: &[String], session: &Session, redactions: Vec<String>) -> Result<Self> {
        let (program, args) = command
            .split_first()
            .context("the exec-server command is empty")?;
        let mut process = Command::new(program);
        process
            .args(args)
            .args([
                "--remote",
                session.remote_url.as_str(),
                "--environment-id",
                session.environment_id.as_str(),
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        // The exec-server, and every command the harness runs through it, sees
        // none of RustGrid's variables, only its own environment key.
        for (name, _) in std::env::vars_os() {
            let upper = name.to_string_lossy().to_ascii_uppercase();
            if ["RUSTGRID_", "OPENAI_", "CODEX_"]
                .iter()
                .any(|prefix| upper.starts_with(prefix))
            {
                process.env_remove(name);
            }
        }
        process.env(CODEX_API_KEY_ENV, &session.environment_key);
        let mut child = process
            .spawn()
            .with_context(|| format!("could not start {program} exec-server"))?;
        if let Some(stderr) = child.stderr.take() {
            thread::spawn(move || {
                let mut sink = std::io::stderr();
                for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                    let _ = writeln!(sink, "[exec-server] {}", redact_values(&line, &redactions));
                }
            });
        }
        Ok(Self { child })
    }

    fn exited(&mut self) -> Option<std::process::ExitStatus> {
        self.child.try_wait().ok().flatten()
    }
}

impl Drop for ExecServer {
    fn drop(&mut self) {
        if self.exited().is_none() {
            let _ = self.child.kill();
        }
        let _ = self.child.wait();
    }
}

pub(crate) fn redact_values(line: &str, secrets: &[String]) -> String {
    let mut line = line.to_owned();
    for secret in secrets.iter().filter(|secret| secret.len() >= 8) {
        line = line.replace(secret.as_str(), "[REDACTED]");
    }
    redact(&line)
}

/// Runs `rustgrid-agent agents-api-session`: the exit code the session loop
/// reads. Output goes to stdout as Codex `--json` events.
pub fn run_subcommand() -> i32 {
    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    match run_from_environment(&mut out) {
        Ok(()) => 0,
        Err(error) => {
            let (code, message) = match error.downcast_ref::<GatewayError>() {
                Some(error) => (error.code.clone(), error.message.clone()),
                None => ("agents_api_session_failed".to_owned(), format!("{error:#}")),
            };
            let _ = writeln!(out, "{}", turn_failed_line(&code, &redact(&message)));
            let _ = out.flush();
            1
        }
    }
}

fn run_from_environment(out: &mut dyn Write) -> Result<()> {
    let variable = |name: &str| {
        std::env::var(name)
            .ok()
            .filter(|value| !value.trim().is_empty())
            .with_context(|| format!("{name} is not set; this command is run by the worker"))
    };
    let url = variable(URL_ENV)?;
    let token = variable(CODEX_GATEWAY_TOKEN_ENV)?;
    let input_key = variable(INPUT_KEY_ENV)?;
    let exec_server: Vec<String> = serde_json::from_str(&variable(EXEC_SERVER_ENV)?)
        .context("the exec-server command is not a JSON array")?;
    let mut prompt = String::new();
    std::io::stdin()
        .read_to_string(&mut prompt)
        .context("could not read the prompt")?;
    if prompt.trim().is_empty() {
        bail!("the prompt is empty");
    }
    let gateway = Gateway::new(&url, &token)?;
    drive(&gateway, &exec_server, &input_key, &prompt, out)
}

/// Drives one turn of the run's session to its end.
pub(crate) fn drive(
    gateway: &Gateway,
    exec_server_command: &[String],
    input_key: &str,
    prompt: &str,
    out: &mut dyn Write,
) -> Result<()> {
    let workspace = std::env::current_dir()
        .and_then(std::fs::canonicalize)
        .context("could not read the workspace directory")?;
    let workspace = workspace
        .to_str()
        .context("the workspace directory is not valid UTF-8")?;
    let session = gateway.session(workspace)?;
    let mut server = ExecServer::start(
        exec_server_command,
        &session,
        vec![session.environment_key.clone(), gateway.token.clone()],
    )?;
    writeln!(
        out,
        "{}",
        json!({"type": "thread.started", "thread_id": session.session_id})
    )?;
    out.flush()?;

    let (sender, events) = mpsc::channel();
    let mut generation = 0u32;
    gateway.open_stream(generation, sender.clone());
    wait_for_open(&events, generation)?;
    gateway.send_input(input_key, prompt)?;

    let mut translator = Translator::default();
    let mut reconnects = 0u32;
    let end = loop {
        if let Some(status) = server.exited() {
            let _ = gateway.cancel(&format!("{input_key}-cancel"));
            break TurnEnd::Failed {
                code: "environment_connection_failed".into(),
                message: format!("codex exec-server exited ({status}) before the turn ended"),
            };
        }
        let message = match events.recv_timeout(Duration::from_secs(1)) {
            Ok(message) => message,
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => bail!("the event stream reader stopped"),
        };
        match message {
            StreamMessage::Opened { .. } => {}
            StreamMessage::Event {
                generation: from,
                event,
            } if from == generation => {
                let (lines, ended) = translator.translate(&event, Instant::now());
                for line in lines {
                    writeln!(out, "{line}")?;
                }
                out.flush()?;
                if let Some(end) = ended {
                    break end;
                }
            }
            StreamMessage::Event { .. } => {}
            StreamMessage::Ended {
                generation: from, ..
            } if from != generation => {}
            StreamMessage::Ended {
                fatal: Some(error), ..
            } => return Err(error.into()),
            StreamMessage::Ended { reason, .. } => {
                reconnects += 1;
                if reconnects > MAX_STREAM_RECONNECTS {
                    break TurnEnd::Failed {
                        code: "stream_lost".into(),
                        message: format!("the event stream dropped {reconnects} times ({reason})"),
                    };
                }
                eprintln!("[agents-api] event stream ended ({reason}); reconnecting");
                thread::sleep(Duration::from_millis(250 * u64::from(reconnects.min(8))));
                // Streams do not replay: reopen first, then read the state
                // the drop may have hidden. The input is never sent again.
                generation += 1;
                gateway.open_stream(generation, sender.clone());
                wait_for_open(&events, generation)?;
                if let Some(end) = recovered_end(gateway, &mut translator)? {
                    if matches!(end, TurnEnd::Completed { .. }) {
                        // The final message may have streamed while the
                        // stream was down; the completion check needs it.
                        if let Some(line) = recovered_message(gateway, &translator) {
                            writeln!(out, "{line}")?;
                        }
                    }
                    break end;
                }
            }
        }
    };
    match end {
        TurnEnd::Completed { usage } => {
            // The turn resource carries the settled usage; the event's is a
            // fallback.
            let usage = translator
                .root_turn
                .as_deref()
                .and_then(|turn| gateway.get_turn(turn).ok())
                .and_then(|turn| turn.get("usage").filter(|usage| !usage.is_null()).cloned())
                .or(usage);
            writeln!(out, "{}", turn_completed_line(usage.as_ref()))?;
            out.flush()?;
            Ok(())
        }
        TurnEnd::Failed { code, message } => Err(GatewayError {
            status: None,
            code,
            message,
        }
        .into()),
    }
}

fn wait_for_open(events: &Receiver<StreamMessage>, generation: u32) -> Result<()> {
    let deadline = Instant::now() + STREAM_OPEN_TIMEOUT;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match events.recv_timeout(left) {
            Ok(StreamMessage::Opened { generation: from }) if from == generation => return Ok(()),
            Ok(StreamMessage::Ended {
                generation: from,
                fatal,
                reason,
            }) if from == generation => {
                return Err(match fatal {
                    Some(error) => error.into(),
                    None => anyhow::Error::new(GatewayError {
                        status: None,
                        code: "stream_unavailable".into(),
                        message: format!("could not open the event stream ({reason})"),
                    }),
                });
            }
            Ok(_) => {}
            Err(_) => bail!("the event stream did not open within {STREAM_OPEN_TIMEOUT:?}"),
        }
    }
}

/// After a reconnect: whether the root turn, or the session, ended while
/// the stream was down.
fn recovered_end(gateway: &Gateway, translator: &mut Translator) -> Result<Option<TurnEnd>> {
    let session = gateway.get_session()?;
    if session["status"] == "failed" {
        return Ok(Some(failure(
            &json!({"error": session["error"]}),
            "session_failed",
        )));
    }
    if session["status"] == "budget_reached" {
        return Ok(Some(TurnEnd::Failed {
            code: "session_budget_exceeded".into(),
            message: "the Agents API session reached the run's spend limit".into(),
        }));
    }
    // The drop may have hidden `turn.created`: the one input this
    // subcommand sent makes the session's newest root turn its turn.
    if translator.root_turn.is_none() {
        translator.root_turn = gateway.list_turns()?["data"]
            .as_array()
            .and_then(|turns| turns.iter().find(|turn| turn["subagent_id"].is_null()))
            .and_then(|turn| turn["id"].as_str())
            .map(str::to_owned);
    }
    let Some(turn_id) = translator.root_turn.as_deref() else {
        return Ok(None);
    };
    let turn = gateway.get_turn(turn_id)?;
    Ok(match turn["status"].as_str() {
        Some("completed") => Some(TurnEnd::Completed {
            usage: turn.get("usage").filter(|usage| !usage.is_null()).cloned(),
        }),
        Some("failed") => Some(failure(&json!({"error": turn["error"]}), "turn_failed")),
        Some("cancelled") => Some(failure(&json!({"error": turn["error"]}), "turn_cancelled")),
        _ => None,
    })
}

/// The root turn's last assistant message, read back after a reconnect, as
/// a Codex `agent_message` line. `None` when it cannot be read: the run then
/// ends as if the turn gave no final message, never with invented text.
fn recovered_message(gateway: &Gateway, translator: &Translator) -> Option<String> {
    let items = gateway.list_items().ok()?;
    let root = translator.root_turn.as_deref();
    let text = items["data"].as_array()?.iter().find_map(|item| {
        let same_turn = match (root, item["turn_id"].as_str()) {
            (Some(root), Some(turn)) => root == turn,
            _ => true,
        };
        (same_turn && item["type"] == "message" && item["role"] == "assistant").then_some(())?;
        let text = item["content"]
            .as_array()?
            .iter()
            .filter(|part| part["type"] == "output_text")
            .filter_map(|part| part["text"].as_str())
            .collect::<Vec<_>>()
            .join("");
        (!text.trim().is_empty()).then_some(text)
    })?;
    Some(
        json!({"type": "item.completed", "item": {
            "id": "agents-api-message-recovered",
            "type": "agent_message",
            "text": text,
        }})
        .to_string(),
    )
}

#[cfg(test)]
#[path = "agents_api_tests.rs"]
mod tests;
