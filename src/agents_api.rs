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
/// Root usage is a cumulative, best-effort snapshot, not an individual model
/// response. Poll while the turn runs; these reads never send another input.
const USAGE_POLL_INTERVAL: Duration = Duration::from_secs(15);
const USAGE_READ_TIMEOUT: Duration = Duration::from_secs(2);
const USAGE_TERMINAL_READS: usize = 4;
#[cfg(not(test))]
const USAGE_RETRY_PAUSE: Duration = Duration::from_secs(1);
#[cfg(test)]
const USAGE_RETRY_PAUSE: Duration = Duration::from_millis(10);
/// The turn list is read 100 turns a page, at most this many pages.
const TURN_PAGE_LIMIT: u32 = 100;
const MAX_TURN_PAGES: u32 = 50;
/// How often the loop checks the exec-server and, after a drop that hid the
/// turn, looks for it.
#[cfg(not(test))]
const TICK: Duration = Duration::from_secs(1);
#[cfg(test)]
const TICK: Duration = Duration::from_millis(50);
/// After a drop that hid `turn.created`, how long the new turn may take to
/// appear in the turn list.
#[cfg(not(test))]
const ROOT_TURN_WAIT: Duration = Duration::from_secs(300);
#[cfg(test)]
const ROOT_TURN_WAIT: Duration = Duration::from_secs(2);
/// The worker's own codes for an Agents API session it could not bring to a
/// known state; each ends the run for a person.
pub(crate) const SESSION_UNRESOLVED: &str = "agents_api_session_unresolved";
pub(crate) const TURN_NOT_FOUND: &str = "agents_api_turn_not_found";
pub(crate) const TURN_AMBIGUOUS: &str = "agents_api_turn_ambiguous";
pub(crate) const TURN_BOUNDARY_UNAVAILABLE: &str = "agents_api_turn_boundary_unavailable";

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

/// The prefix of the run's input key (`<run>-input`), which the subcommand
/// completes with the input's digest; the cancel key is `<run>-input-cancel`.
pub(crate) fn input_key(run_id: &str) -> String {
    format!("{run_id}-input")
}

/// The header that carries the input's digest to RustGrid.
pub(crate) const INPUT_DIGEST_HEADER: &str = "X-RustGrid-Input-Digest";
/// The worker's code for a repair or follow-up prompt on this route.
pub(crate) const REPAIR_UNSUPPORTED: &str = "agents_api_repair_unsupported";

/// The input message's body, as sent.
fn input_body(prompt: &str) -> Value {
    json!({"events": [{
        "type": "agent.session.input.message",
        "input": [{"role": "user", "content": [{"type": "input_text", "text": prompt}]}]
    }]})
}

/// The input's identity: the SHA-256 of its canonical body (serde_json's
/// compact form, keys sorted), hex, first 32 characters. A session takes
/// exactly one input, ever: RustGrid records its digest, forwards the same
/// key and digest again (a retry, a restarted worker), which OpenAI
/// deduplicates, and refuses any other with
/// `codex_agents_api_input_already_sent`. Only a byte-equivalent replay can
/// so reach the session's turn.
pub(crate) fn input_digest(prompt: &str) -> String {
    use sha2::{Digest, Sha256};
    let body = serde_json::to_string(&input_body(prompt)).unwrap_or_default();
    let hex = Sha256::digest(body.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    hex[..32].to_owned()
}

/// The run's input key for this prompt, `<run>-input-<digest>`, and the
/// digest.
pub(crate) fn keyed_input(input_key: &str, prompt: &str) -> (String, String) {
    let digest = input_digest(prompt);
    (format!("{input_key}-{digest}"), digest)
}

/// Ends the run for a person, before anything reaches RustGrid's gateway or
/// OpenAI: a repair or follow-up prompt on this route, whose session takes
/// the run's one prompt. Nothing of an earlier turn is reported for it.
pub(crate) fn repair_unsupported(reason: &str) -> anyhow::Error {
    anyhow::Error::new(crate::agent_exit::AgentProcessExit::from_parts(
        "Codex",
        None,
        None,
        "",
        Some(&format!(
            "{REPAIR_UNSUPPORTED}: {reason}; an OpenAI Agents API session takes one prompt per run"
        )),
    ))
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
    fn new(code: &str, message: impl Into<String>) -> Self {
        Self {
            status: None,
            code: code.to_owned(),
            message: message.into(),
        }
    }

    /// Whether a failed input send may still have been accepted: no answer,
    /// or one that says nothing about the input.
    fn uncertain(&self) -> bool {
        match self.status {
            None => true,
            Some(status) => status == 429 || status >= 500,
        }
    }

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

    /// Sends one input message under its key and digest; a transient
    /// failure is retried with the same key, which OpenAI deduplicates.
    pub(crate) fn send_input(
        &self,
        key: &str,
        digest: &str,
        prompt: &str,
    ) -> std::result::Result<(), GatewayError> {
        let body = input_body(prompt);
        let mut attempt = 0;
        loop {
            attempt += 1;
            let response = self
                .request(&self.http, reqwest::Method::POST, "session/events")
                .header("Idempotency-Key", key)
                .header(INPUT_DIGEST_HEADER, digest)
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

    /// Stop the existing input first, then make at most two short reads of
    /// its existing root. This is safe even if cancellation was uncertain:
    /// the provider may already have ended the turn. No session creation,
    /// input, reconnect or retry is permitted on this path.
    pub(crate) fn cancel_and_observe_usage(
        &self,
        key: &str,
        observe: bool,
        expected_root_binding: Option<&str>,
    ) -> (std::result::Result<(), GatewayError>, Option<String>) {
        let cancelled = self.cancel(key);
        let usage = observe
            .then(|| self.interrupted_usage(expected_root_binding))
            .flatten();
        (cancelled, usage)
    }

    fn interrupted_usage(&self, expected_root_binding: Option<&str>) -> Option<String> {
        // Unlike admission, teardown is bounded. An incomplete list cannot
        // establish one root, so don't guess or walk an unbounded page chain.
        let path = format!("session/turns?order=desc&limit={TURN_PAGE_LIMIT}");
        let page = self
            .send(
                self.request(&self.http, reqwest::Method::GET, &path)
                    .timeout(USAGE_READ_TIMEOUT),
            )
            .ok()?;
        if page["has_more"] != false {
            return None;
        }
        let mut roots = page["data"]
            .as_array()?
            .iter()
            .filter(|turn| turn["subagent_id"].is_null());
        let root = roots.next()?;
        if roots.next().is_some() {
            return None;
        }
        let id = root["id"].as_str()?;
        let binding = root_turn_binding(id)?;
        if expected_root_binding.is_some_and(|expected| expected != binding) {
            return None;
        }
        let listed = interrupt_observation(root, id);
        let latest = match self.get_turn_usage(id) {
            Ok(turn) if !usage_matches_root(&turn, id) => return None,
            Ok(turn) => interrupt_observation(&turn, id),
            Err(_) => None,
        };
        // A stale active read cannot displace a confirmed terminal snapshot.
        // Prefer a complete whole snapshot if equal totals and terminal state
        // are observed; never mix the token splits of different observations.
        let (usage, terminal) = match (listed, latest) {
            (Some(listed), Some(latest)) if listed.1 && !latest.1 => listed,
            (Some(listed), Some(latest))
                if listed.1 == latest.1
                    && listed.0.get("cached_input_tokens").is_some()
                    && latest.0.get("cached_input_tokens").is_none()
                    && listed.0["input_tokens"] == latest.0["input_tokens"]
                    && listed.0["output_tokens"] == latest.0["output_tokens"] =>
            {
                listed
            }
            (_, Some(latest)) => latest,
            (Some(listed), None) => listed,
            (None, None) => return None,
        };
        let mut usage = usage;
        usage["agents_api_interrupt_readback"] = json!(true);
        Some(
            json!({"type": "agents_api.turn_usage", "usage": usage, "terminal": terminal})
                .to_string(),
        )
    }

    pub(crate) fn get_session(&self) -> std::result::Result<Value, GatewayError> {
        self.send(self.request(&self.http, reqwest::Method::GET, "session"))
    }

    /// One page of the session's turns, newest first, after `after`.
    pub(crate) fn list_turns(
        &self,
        after: Option<&str>,
    ) -> std::result::Result<Value, GatewayError> {
        let mut path = format!("session/turns?order=desc&limit={TURN_PAGE_LIMIT}");
        if let Some(after) = after {
            check_id(after)?;
            path.push_str("&after=");
            path.push_str(after);
        }
        self.send(self.request(&self.http, reqwest::Method::GET, &path))
    }

    /// Every turn in the session, from all pages.
    pub(crate) fn all_turns(&self) -> std::result::Result<Vec<Value>, GatewayError> {
        let mut turns = Vec::new();
        let mut after: Option<String> = None;
        for _ in 0..MAX_TURN_PAGES {
            let page = self.list_turns(after.as_deref())?;
            let data = page["data"].as_array().cloned().unwrap_or_default();
            let next = page["last_id"]
                .as_str()
                .or_else(|| data.last().and_then(|turn| turn["id"].as_str()))
                .map(str::to_owned);
            turns.extend(data);
            if page["has_more"] != true {
                return Ok(turns);
            }
            match next {
                Some(next) if after.as_deref() != Some(next.as_str()) => after = Some(next),
                _ => break,
            }
        }
        Err(GatewayError::new(
            TURN_BOUNDARY_UNAVAILABLE,
            "could not read every turn of the session before sending the input",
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
        check_id(turn_id)?;
        self.send(self.request(
            &self.http,
            reqwest::Method::GET,
            &format!("session/turns/{turn_id}"),
        ))
    }

    /// Short, best-effort usage reads must not hold up the stream or teardown
    /// for the ordinary 60-second gateway timeout each time accounting lags.
    fn get_turn_usage(&self, turn_id: &str) -> std::result::Result<Value, GatewayError> {
        check_id(turn_id)?;
        self.send(
            self.request(
                &self.http,
                reqwest::Method::GET,
                &format!("session/turns/{turn_id}"),
            )
            .timeout(USAGE_READ_TIMEOUT),
        )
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

fn check_id(id: &str) -> std::result::Result<(), GatewayError> {
    if id.is_empty()
        || !id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
    {
        return Err(GatewayError::new(
            "invalid_turn_id",
            "the session named an invalid turn id",
        ));
    }
    Ok(())
}

/// A private, opaque binding for supervisor accounting continuity. Never
/// send the provider's raw turn identifier in a normalized event.
pub(crate) fn root_turn_binding(id: &str) -> Option<String> {
    use sha2::{Digest, Sha256};
    check_id(id).ok()?;
    Some(hex::encode(Sha256::digest(id.as_bytes())))
}

fn root_binding_line(kind: &str, id: Option<&str>) -> String {
    let mut event = json!({"type":kind});
    if let Some(binding) = id.and_then(root_turn_binding) {
        event["root_turn_sha256"] = json!(binding);
    }
    event.to_string()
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
///
/// A session takes one input, so it has one root turn. Text, commands,
/// usage and the turn's end count only from an event that names that turn
/// exactly. An event with no turn id is never attributed: an unbound turn
/// end only sets `check_root`, so the loop reads the root turn itself, and
/// unbound text and items are dropped.
#[derive(Default)]
pub(crate) struct Translator {
    pub root_turn: Option<String>,
    /// Set by an unbound turn end: read the root turn's resource.
    pub check_root: bool,
    message_count: u32,
    last_activity: Option<Instant>,
    /// A snapshot of this root only. Never sum successive reads or subagents:
    /// the provider may revise the root's cumulative accounting.
    last_usage: Option<Value>,
    failed_event_usage: Option<Value>,
    root_terminal_seen: bool,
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
            && matches!((&self.root_turn, &turn_id), (Some(root), Some(id)) if root == id);
        let unbound = !subagent && turn_id.is_none();
        let mut lines = Vec::new();
        let mut usage_line = None;
        match kind {
            "agent.session.turn.created" if !subagent => match (&self.root_turn, turn_id) {
                (None, Some(id)) => {
                    lines.push(root_binding_line("turn.started", Some(&id)));
                    self.root_turn = Some(id);
                }
                (Some(root), Some(id)) if *root != id => {
                    return (
                        lines,
                        Some(TurnEnd::Failed {
                            code: TURN_AMBIGUOUS.into(),
                            message:
                                "a second root turn appeared in a session that takes one input"
                                    .into(),
                        }),
                    );
                }
                _ => {}
            },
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
            // code, when it is done: only the root turn's.
            "agent.session.turn.item.added" | "agent.session.turn.item.done" if is_root => {
                if let Some(line) = command_item(&event["item"]) {
                    lines.push(line);
                }
            }
            "agent.session.turn.in_progress" if is_root => {
                usage_line = self.usage_progress(turn.get("usage"));
            }
            "agent.session.turn.completed" if is_root => {
                self.root_terminal_seen = true;
                return (
                    lines,
                    Some(TurnEnd::Completed {
                        usage: turn.get("usage").filter(|usage| !usage.is_null()).cloned(),
                    }),
                );
            }
            "agent.session.turn.failed" | "agent.session.turn.cancelled" if is_root => {
                self.root_terminal_seen = true;
                self.failed_event_usage = turn.get("usage").and_then(codex_usage);
                let fallback = if kind.ends_with("cancelled") {
                    "turn_cancelled"
                } else {
                    "turn_failed"
                };
                return (lines, Some(failure(event, fallback)));
            }
            "agent.session.turn.completed"
            | "agent.session.turn.failed"
            | "agent.session.turn.cancelled"
                if unbound && self.root_turn.is_some() =>
            {
                self.check_root = true;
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
        // Accounting does not stand in for the existing activity heartbeat:
        // repeated or absent usage must not alter watchdog behavior.
        lines.extend(usage_line);
        (lines, None)
    }

    fn usage_progress(&mut self, usage: Option<&Value>) -> Option<String> {
        let usage = codex_usage(usage?)?;
        if self.last_usage.as_ref() == Some(&usage) {
            return None;
        }
        self.last_usage = Some(usage.clone());
        Some(json!({"type": "agents_api.turn_usage", "usage": usage}).to_string())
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
    // Counters enter an i64 telemetry contract; malformed values cannot
    // poison its batch or wrap the total. Do not invent missing cache splits.
    let total = input.checked_add(output)?;
    if total > i64::MAX as u64
        || usage
            .get("total_tokens")
            .filter(|value| !value.is_null())
            .is_some_and(|value| value.as_u64() != Some(total))
    {
        return None;
    }
    let mut mapped = json!({
        "input_tokens": input,
        "output_tokens": output,
        "total_tokens": total,
    });
    if let Some(cached) = usage["input_tokens_details"]["cached_tokens"]
        .as_u64()
        .filter(|count| *count <= input)
    {
        mapped["cached_input_tokens"] = json!(cached);
    }
    if let Some(reasoning) = usage["output_tokens_details"]["reasoning_tokens"]
        .as_u64()
        .filter(|count| *count <= output)
    {
        mapped["reasoning_output_tokens"] = json!(reasoning);
    }
    for key in ["service_tier", "inference_geo", "speed"] {
        if let Some(value) = usage[key].as_str().filter(|value| {
            value.len() <= 40
                && value
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        }) {
            mapped[key] = json!(value);
        }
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
    gateway.open_stream(0, sender.clone());
    wait_for_open(&events, 0)?;

    // The session's one root turn, if an earlier attempt or a restarted
    // worker already sent the input; more than one is never resolved here.
    let mut translator = Translator::default();
    match session_root(gateway).map_err(unverified)? {
        Root::None => {}
        Root::One(id) => translator.root_turn = Some(id),
        Root::Ambiguous(message) => {
            return Err(stop(gateway, input_key, TURN_AMBIGUOUS, &message));
        }
    }
    // The run's key for exactly this prompt: a session that already took it
    // deduplicates it, and RustGrid refuses any other prompt.
    let (key, digest) = keyed_input(input_key, prompt);
    if let Err(error) = gateway.send_input(&key, &digest, prompt) {
        if error.status == Some(409) || error.code == INPUT_ALREADY_SENT {
            // Another key's input is the session's: nothing more is sent.
            return Err(GatewayError {
                code: if error.code == INPUT_ALREADY_SENT {
                    error.code
                } else {
                    format!("{INPUT_ALREADY_SENT} ({})", error.code)
                },
                ..error
            }
            .into());
        }
        if translator.root_turn.is_none() && !error.uncertain() {
            return Err(error.into());
        }
        // Without a confirmed send nothing shows the session's turn is this
        // prompt's: it is never reported, only stopped.
        return Err(stop(
            gateway,
            input_key,
            SESSION_UNRESOLVED,
            &format!("the input was not confirmed ({error})"),
        ));
    }

    // Only the confirmed, keyed input authorizes supervisor accounting
    // readback. A refused/ambiguous or different prompt never emits this.
    writeln!(
        out,
        "{}",
        root_binding_line("agents_api.input_accepted", translator.root_turn.as_deref())
    )?;
    out.flush()?;

    let end = match follow_turn(
        gateway,
        &mut server,
        &events,
        &sender,
        &mut translator,
        input_key,
        out,
    ) {
        Ok(TurnEnd::Failed { code, message }) if code == TURN_AMBIGUOUS => {
            return Err(stop(gateway, input_key, TURN_AMBIGUOUS, &message));
        }
        Ok(TurnEnd::Failed { code, message })
            if [STREAM_LOST, TURN_NOT_FOUND].contains(&code.as_str()) =>
        {
            return resolve_or_stop(
                gateway,
                &mut translator,
                input_key,
                &format!("{code}: {message}"),
                out,
            );
        }
        Ok(end) => end,
        Err(error) => {
            return resolve_or_stop(
                gateway,
                &mut translator,
                input_key,
                &format!("{error:#}"),
                out,
            );
        }
    };
    report(gateway, &translator, end, out)
}

const STREAM_LOST: &str = "stream_lost";
const INPUT_ALREADY_SENT: &str = "codex_agents_api_input_already_sent";

/// Writes the root turn's end: `turn.completed` with the turn resource's
/// usage (the event's is a fallback), or the failure.
fn report(
    gateway: &Gateway,
    translator: &Translator,
    end: TurnEnd,
    out: &mut dyn Write,
) -> Result<()> {
    match end {
        TurnEnd::Completed { usage } => {
            let usage = terminal_usage(gateway, translator, usage.as_ref(), USAGE_TERMINAL_READS);
            let line = match usage {
                Some(usage) => json!({"type": "turn.completed", "usage": usage}).to_string(),
                None => turn_completed_line(None),
            };
            writeln!(out, "{line}")?;
            out.flush()?;
            Ok(())
        }
        TurnEnd::Failed { code, message } => {
            // Failure does not erase spend. Record the last root observation
            // before the ordinary failure line; never convert it into success.
            // An executor/session failure can leave a root running. Do not
            // hold its cancellation path up waiting for eventual accounting.
            let reads = if translator.root_terminal_seen {
                USAGE_TERMINAL_READS
            } else {
                1
            };
            if let Some(usage) = terminal_usage(gateway, translator, None, reads) {
                writeln!(
                    out,
                    "{}",
                    json!({"type": "agents_api.turn_usage", "usage": usage, "terminal": true})
                )?;
                out.flush()?;
            }
            Err(GatewayError::new(&code, message).into())
        }
    }
}

/// Accounting can arrive after the terminal event. Four short GETs, at
/// most three pauses, preserve cleanup even when no counters ever arrive.
/// Prefer a fresh valid terminal snapshot (including explicit zero) over
/// the event; never combine counts from differently sized snapshots.
fn terminal_usage(
    gateway: &Gateway,
    translator: &Translator,
    event: Option<&Value>,
    reads: usize,
) -> Option<Value> {
    let event = event
        .and_then(codex_usage)
        .or_else(|| translator.failed_event_usage.clone());
    let mut latest = None;
    if let Some(id) = translator.root_turn.as_deref() {
        for attempt in 0..reads {
            match gateway.get_turn_usage(id) {
                Ok(turn) => {
                    // A nonterminal read can be stale during the transition;
                    // it must not replace a confirmed terminal event.
                    if matches!(
                        turn["status"].as_str(),
                        Some("completed" | "failed" | "cancelled")
                    ) && usage_matches_root(&turn, id)
                        && let Some(mapped) = codex_usage(&turn["usage"])
                    {
                        let priced = mapped.get("cached_input_tokens").is_some();
                        latest = Some(mapped);
                        if priced {
                            break;
                        }
                    }
                }
                Err(error) if !error.transient() => break,
                Err(_) => {}
            }
            // A complete event already supplies usage; the first resource
            // read was a chance to obtain a newer observation.
            if latest.is_none()
                && event
                    .as_ref()
                    .is_some_and(|usage| usage.get("cached_input_tokens").is_some())
            {
                break;
            }
            if attempt + 1 < reads {
                thread::sleep(USAGE_RETRY_PAUSE);
            }
        }
    }
    if let Some(resource) = latest {
        // If the terminal event's fully observed counts are identical to the
        // latest resource's totals, retain that single event observation
        // rather than manufacturing a mixed cache split across snapshots.
        if resource.get("cached_input_tokens").is_none()
            && let Some(event) = event.as_ref().filter(|event| {
                event.get("cached_input_tokens").is_some()
                    && event["input_tokens"] == resource["input_tokens"]
                    && event["output_tokens"] == resource["output_tokens"]
            })
        {
            return Some(event.clone());
        }
        return Some(resource);
    }
    if event.is_some() {
        return event;
    }
    // Keep an observed partial total instead of making it vanish, but it
    // was NOT a terminal observation. The detailed API flags it incomplete.
    translator.last_usage.clone().map(|mut usage| {
        usage["agents_api_terminal_observation"] = json!(false);
        usage
    })
}

/// The attempt cannot follow its turn any further. If the session's one
/// root turn is seen, from its resource, to have ended, that end is
/// reported; otherwise the turn is cancelled and the run stops for a person
/// ([`SESSION_UNRESOLVED`]). No other input is ever sent.
fn resolve_or_stop(
    gateway: &Gateway,
    translator: &mut Translator,
    input_key: &str,
    why: &str,
    out: &mut dyn Write,
) -> Result<()> {
    if translator.root_turn.is_none()
        && let Ok(Root::One(id)) = session_root(gateway)
    {
        writeln!(
            out,
            "{}",
            root_binding_line("agents_api.root_observed", Some(&id))
        )?;
        out.flush()?;
        translator.root_turn = Some(id);
    }
    if let Some(end) = root_end(gateway, translator).ok().flatten() {
        let end = finish_recovered(gateway, translator, end, out)?;
        return report(gateway, translator, end, out);
    }
    // This path is reached only after the input was confirmed. Cancel first,
    // then retain an accessible root's usage before the failure verdict.
    let binding = translator.root_turn.as_deref().and_then(root_turn_binding);
    let (cancelled, observation) =
        gateway.cancel_and_observe_usage(&format!("{input_key}-cancel"), true, binding.as_deref());
    if let Err(error) = cancelled {
        eprintln!("[agents-api] cancel failed ({error})");
    }
    if let Some(line) = observation {
        writeln!(out, "{line}")?;
        out.flush()?;
    }
    Err(GatewayError::new(
        SESSION_UNRESOLVED,
        format!("{why}; the Agents API turn was cancelled and no further input is sent"),
    )
    .into())
}

/// Cancels the session's work, keyed, and ends the run for a person.
fn stop(gateway: &Gateway, input_key: &str, code: &str, why: &str) -> anyhow::Error {
    if let Err(error) = gateway.cancel(&format!("{input_key}-cancel")) {
        eprintln!("[agents-api] cancel failed ({error})");
    }
    GatewayError::new(
        code,
        format!("{why}; the Agents API turn was cancelled and no further input is sent"),
    )
    .into()
}

fn unverified(error: GatewayError) -> GatewayError {
    if error.code == TURN_BOUNDARY_UNAVAILABLE {
        error
    } else {
        GatewayError::new(
            TURN_BOUNDARY_UNAVAILABLE,
            format!("could not read the session's turns before the input ({error})"),
        )
    }
}

/// Follows the stream until the root turn, or the session, ends.
fn follow_turn(
    gateway: &Gateway,
    server: &mut ExecServer,
    events: &Receiver<StreamMessage>,
    sender: &Sender<StreamMessage>,
    translator: &mut Translator,
    input_key: &str,
    out: &mut dyn Write,
) -> Result<TurnEnd> {
    let mut generation = 0u32;
    let mut reconnects = 0u32;
    let sent = Instant::now();
    // A root turn adopted from the session (a restart) may already have
    // ended: its resource says so.
    if translator.root_turn.is_some()
        && let Some(end) = root_end(gateway, translator)?
    {
        return finish_recovered(gateway, translator, end, out);
    }
    // Set once a drop may have hidden `turn.created`: the turn is then
    // looked for in the turn list until it appears.
    let mut searching = false;
    let mut last_search = Instant::now();
    let mut last_usage_poll = Instant::now();
    loop {
        if let Some(status) = server.exited() {
            let _ = gateway.cancel(&format!("{input_key}-cancel"));
            return Ok(TurnEnd::Failed {
                code: "environment_connection_failed".into(),
                message: format!("codex exec-server exited ({status}) before the turn ended"),
            });
        }
        if std::mem::take(&mut translator.check_root)
            && let Some(end) = root_end(gateway, translator)?
        {
            return finish_recovered(gateway, translator, end, out);
        }
        if searching && translator.root_turn.is_none() && last_search.elapsed() >= TICK {
            last_search = Instant::now();
            if let Some(end) = recovered_end(gateway, translator, out)? {
                return finish_recovered(gateway, translator, end, out);
            }
            if let Some(end) = turn_overdue(translator, sent) {
                return Ok(end);
            }
        }
        if last_usage_poll.elapsed() >= USAGE_POLL_INTERVAL {
            last_usage_poll = Instant::now();
            report_usage_progress(gateway, translator, out)?;
        }
        let message = match events.recv_timeout(TICK) {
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
                    return Ok(end);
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
                    return Ok(TurnEnd::Failed {
                        code: STREAM_LOST.into(),
                        message: format!("the event stream dropped {reconnects} times ({reason})"),
                    });
                }
                eprintln!("[agents-api] event stream ended ({reason}); reconnecting");
                thread::sleep(Duration::from_millis(250 * u64::from(reconnects.min(8))));
                // Streams do not replay: reopen first, then read the state
                // the drop may have hidden. The input is never sent again.
                generation += 1;
                gateway.open_stream(generation, sender.clone());
                wait_for_open(events, generation)?;
                searching = true;
                last_search = Instant::now();
                if let Some(end) = recovered_end(gateway, translator, out)? {
                    return finish_recovered(gateway, translator, end, out);
                }
                if let Some(end) = turn_overdue(translator, sent) {
                    return Ok(end);
                }
            }
        }
    }
}

/// Only the confirmed root's accounting. A missing or failed read is not a
/// zero-progress update, and cannot change the run's verdict.
fn report_usage_progress(
    gateway: &Gateway,
    translator: &mut Translator,
    out: &mut dyn Write,
) -> Result<()> {
    if let Some(id) = translator.root_turn.as_deref()
        && let Ok(turn) = gateway.get_turn_usage(id)
        && usage_matches_root(&turn, id)
        && let Some(line) = translator.usage_progress(turn.get("usage"))
    {
        writeln!(out, "{line}")?;
        out.flush()?;
    }
    Ok(())
}

// The endpoint itself names the root. Be conservative if a gateway
// returns explicit contradictory identity fields.
/// A complete token pair from the root resource, with its actual lifecycle
/// state. Unknown/nonterminal status is never promoted into terminal usage.
fn interrupt_observation(turn: &Value, id: &str) -> Option<(Value, bool)> {
    if !usage_matches_root(turn, id) {
        return None;
    }
    let terminal = matches!(
        turn["status"].as_str(),
        Some("completed" | "failed" | "cancelled")
    );
    Some((codex_usage(&turn["usage"])?, terminal))
}

fn usage_matches_root(turn: &Value, id: &str) -> bool {
    turn.get("id")
        .is_none_or(|value| value.as_str() == Some(id))
        && turn["subagent_id"].is_null()
}

/// After a drop hid `turn.created`: [`TURN_NOT_FOUND`] once the input's
/// turn has not appeared within [`ROOT_TURN_WAIT`] of the send.
fn turn_overdue(translator: &Translator, sent: Instant) -> Option<TurnEnd> {
    (translator.root_turn.is_none() && sent.elapsed() > ROOT_TURN_WAIT).then(|| TurnEnd::Failed {
        code: TURN_NOT_FOUND.into(),
        message: format!(
            "the turn for this input did not appear within {ROOT_TURN_WAIT:?} after the event stream dropped"
        ),
    })
}

/// A turn end read back from the API. A completion gets the root turn's
/// final message, which may have streamed while the stream was down: the
/// completion check needs it.
fn finish_recovered(
    gateway: &Gateway,
    translator: &Translator,
    end: TurnEnd,
    out: &mut dyn Write,
) -> Result<TurnEnd> {
    if matches!(end, TurnEnd::Completed { .. })
        && let Some(line) = recovered_message(gateway, translator)
    {
        writeln!(out, "{line}")?;
        out.flush()?;
    }
    Ok(end)
}

/// The session's root turns, from every page.
enum Root {
    None,
    One(String),
    Ambiguous(String),
}

fn session_root(gateway: &Gateway) -> std::result::Result<Root, GatewayError> {
    let turns = gateway.all_turns()?;
    let roots = turns
        .iter()
        .filter(|turn| turn["subagent_id"].is_null())
        .collect::<Vec<_>>();
    let ids = roots
        .iter()
        .filter_map(|turn| turn["id"].as_str())
        .map(str::to_owned)
        .collect::<Vec<_>>();
    Ok(match (roots.len(), ids.as_slice()) {
        (0, _) => Root::None,
        (1, [only]) => Root::One(only.clone()),
        (count, _) if ids.len() < count => Root::Ambiguous(format!(
            "the session lists a root turn without an id ({count} root turns)"
        )),
        (count, _) => Root::Ambiguous(format!("the session has {count} root turns for one input")),
    })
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
fn recovered_end(
    gateway: &Gateway,
    translator: &mut Translator,
    out: &mut dyn Write,
) -> Result<Option<TurnEnd>> {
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
    // The drop may have hidden `turn.created`: the session's one root turn
    // is the input's. None yet means it has not appeared; it is looked for
    // again.
    if translator.root_turn.is_none() {
        match session_root(gateway)? {
            Root::None => return Ok(None),
            Root::One(id) => {
                writeln!(
                    out,
                    "{}",
                    root_binding_line("agents_api.root_observed", Some(&id))
                )?;
                out.flush()?;
                translator.root_turn = Some(id);
            }
            Root::Ambiguous(message) => {
                return Ok(Some(TurnEnd::Failed {
                    code: TURN_AMBIGUOUS.into(),
                    message,
                }));
            }
        }
    }
    root_end(gateway, translator)
}

/// The root turn's end, from its resource; `None` while it runs.
fn root_end(gateway: &Gateway, translator: &Translator) -> Result<Option<TurnEnd>> {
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
/// a Codex `agent_message` line. Only an item that names the root turn
/// counts. `None` when none can be read: the run then ends as if the turn
/// gave no final message, never with invented text.
fn recovered_message(gateway: &Gateway, translator: &Translator) -> Option<String> {
    let root = translator.root_turn.as_deref()?;
    let items = gateway.list_items().ok()?;
    let text = items["data"].as_array()?.iter().find_map(|item| {
        let same_turn = item["turn_id"].as_str() == Some(root);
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
