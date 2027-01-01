//! The Agents API runtime against a scripted RustGrid gateway and a fake
//! `codex exec-server`. No network beyond 127.0.0.1, no OpenAI.

use std::{
    collections::VecDeque,
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant},
};

use serde_json::{Value, json};

use super::*;
use crate::agent_exit::{AgentExitCause, AgentProcessExit, provider_error_from_line};

const ENVIRONMENT_KEY: &str = "ek-proj-ENVIRONMENTKEYSECRET0123456789";
const GATEWAY_TOKEN: &str = "rgmg_testtoken0123456789abcdefghijklmnopq";

#[derive(Clone, Debug)]
struct Recorded {
    method: String,
    path: String,
    idempotency_key: Option<String>,
    input_digest: Option<String>,
    authorization: Option<String>,
    body: String,
}

/// What the scripted gateway answers.
struct Script {
    create: (u16, Value),
    /// One entry per event-stream connection: the events it sends before it
    /// closes. Connections past the script get an empty stream.
    streams: VecDeque<Vec<Value>>,
    /// Successive answers to `GET session/turns/{id}`; the last repeats.
    turns: VecDeque<Value>,
    /// Optional status override for transient read-error fixtures.
    turn_statuses: VecDeque<u16>,
    /// Successive answers to `GET session`; the last repeats.
    session: VecDeque<Value>,
    /// Successive answers to `GET session/turns` (the list); the last
    /// repeats. The first is what the session held before the input.
    turn_list: VecDeque<Value>,
    items: Value,
    /// Successive answers to the input send; past them, 202.
    input: VecDeque<(u16, Value)>,
    /// The one input key the session took (RustGrid's one-input rule): the
    /// first key sent is taken, even when its answer is lost; any other key
    /// is refused with `codex_agents_api_input_already_sent`.
    accepted_key: Option<String>,
    /// How many session requests answer 409 pending before the real answer.
    create_pending: u32,
    /// When set, event streams wait for this file (the fake exec-server's
    /// record) before sending: the environment connects before its turn runs.
    connected: Option<PathBuf>,
    deleted: bool,
}

impl Script {
    fn new(streams: Vec<Vec<Value>>) -> Self {
        Self {
            create: (
                200,
                json!({
                    "session_id": "sess_123",
                    "environment_id": "env_456",
                    "remote_url": "wss://codex-cloud-environments.example/remote",
                    "spend_limit_cents": 25,
                    "environment_key": ENVIRONMENT_KEY,
                }),
            ),
            streams: streams.into(),
            turns: VecDeque::from([json!({"status": "completed", "usage": usage()})]),
            turn_statuses: VecDeque::new(),
            session: VecDeque::from([json!({"status": "idle"})]),
            turn_list: VecDeque::from([json!({"data": []})]),
            items: json!({"data": []}),
            input: VecDeque::new(),
            accepted_key: None,
            create_pending: 0,
            connected: None,
            deleted: false,
        }
    }
}

fn usage() -> Value {
    json!({
        "input_tokens": 1200,
        "input_tokens_details": {"cached_tokens": 800},
        "output_tokens": 300,
        "output_tokens_details": {"reasoning_tokens": 120},
        "total_tokens": 1500,
    })
}

struct Mock {
    url: String,
    requests: Arc<Mutex<Vec<Recorded>>>,
}

impl Mock {
    fn start(script: Script) -> Option<Self> {
        let listener = match TcpListener::bind("127.0.0.1:0") {
            Ok(listener) => listener,
            Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => return None,
            Err(error) => panic!("could not bind the scripted gateway: {error}"),
        };
        let url = format!(
            "http://{}/api/v1/agent-gateway/openai-agents",
            listener.local_addr().unwrap()
        );
        let requests = Arc::new(Mutex::new(Vec::new()));
        let script = Arc::new(Mutex::new(script));
        let recorded = Arc::clone(&requests);
        thread::spawn(move || {
            for stream in listener.incoming().map_while(Result::ok) {
                let recorded = Arc::clone(&recorded);
                let script = Arc::clone(&script);
                thread::spawn(move || serve(stream, &recorded, &script));
            }
        });
        Some(Self { url, requests })
    }

    fn requests(&self) -> Vec<Recorded> {
        self.requests.lock().unwrap().clone()
    }

    fn count(&self, method: &str, path: &str) -> usize {
        self.requests()
            .iter()
            .filter(|request| request.method == method && request.path == path)
            .count()
    }

    fn gateway(&self) -> Gateway {
        Gateway::new(&self.url, GATEWAY_TOKEN).unwrap()
    }
}

fn serve(mut stream: TcpStream, recorded: &Mutex<Vec<Recorded>>, script: &Mutex<Script>) {
    let Some(request) = read_request(&mut stream) else {
        return;
    };
    let path = request
        .path
        .trim_start_matches("/api/v1/agent-gateway/openai-agents/")
        .to_owned();
    recorded.lock().unwrap().push(Recorded {
        path: path.clone(),
        ..request.clone()
    });
    let mut script = script.lock().unwrap();
    let (status, body) = match (request.method.as_str(), path.as_str()) {
        ("POST", "session") if script.create_pending > 0 => {
            script.create_pending -= 1;
            (
                409,
                json!({"code": "codex_agents_api_session_pending", "message": "being created"}),
            )
        }
        ("POST", "session") => script.create.clone(),
        ("GET", "session/events") => {
            let events = script.streams.pop_front().unwrap_or_default();
            let connected = script.connected.clone();
            drop(script);
            if let Some(path) = connected {
                let deadline = Instant::now() + Duration::from_secs(5);
                while !std::fs::read_to_string(&path)
                    .is_ok_and(|text| text.contains("rustgrid_vars="))
                    && Instant::now() < deadline
                {
                    thread::sleep(Duration::from_millis(10));
                }
            }
            let mut response = String::from(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
            );
            for event in events {
                response.push_str(&format!("event: {}\ndata: {event}\n\n", event["type"]));
            }
            let _ = stream.write_all(response.as_bytes());
            return;
        }
        ("POST", "session/events") if request.body.contains("agent.session.input.message") => {
            let key = request.idempotency_key.clone();
            match &script.accepted_key {
                Some(accepted) if Some(accepted) != key.as_ref() => (
                    409,
                    json!({"code": "codex_agents_api_input_already_sent",
                           "message": "the session already has its input"}),
                ),
                _ => {
                    script.accepted_key = key;
                    script.input.pop_front().unwrap_or((202, Value::Null))
                }
            }
        }
        ("POST", "session/events") => (202, Value::Null),
        ("GET", "session") => (200, next(&mut script.session)),
        ("DELETE", "session") if script.deleted => {
            (404, json!({"code": "not_found_error", "message": "gone"}))
        }
        ("DELETE", "session") => {
            script.deleted = true;
            (200, json!({"deleted": true}))
        }
        ("GET", "session/turns") => (200, next(&mut script.turn_list)),
        ("GET", "session/items") => (200, script.items.clone()),
        ("GET", turn) if turn.starts_with("session/turns/") => {
            let answer = if script.turns.len() > 1 {
                script.turns.pop_front().unwrap()
            } else {
                script.turns.front().cloned().unwrap_or(Value::Null)
            };
            (script.turn_statuses.pop_front().unwrap_or(200), answer)
        }
        _ => (404, json!({"code": "not_found", "message": "not routed"})),
    };
    let body = if body.is_null() {
        String::new()
    } else {
        body.to_string()
    };
    let reason = if status < 300 { "OK" } else { "Error" };
    let _ = stream.write_all(
        format!(
            "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nRetry-After: 0\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .as_bytes(),
    );
}

/// The front answer, which the last one repeats.
fn next(answers: &mut VecDeque<Value>) -> Value {
    if answers.len() > 1 {
        answers.pop_front().unwrap()
    } else {
        answers.front().cloned().unwrap_or(Value::Null)
    }
}

fn read_request(stream: &mut TcpStream) -> Option<Recorded> {
    let mut bytes = Vec::new();
    let mut buffer = [0u8; 8192];
    let header_end = loop {
        let read = stream.read(&mut buffer).ok()?;
        if read == 0 {
            return None;
        }
        bytes.extend_from_slice(&buffer[..read]);
        if let Some(end) = find(&bytes, b"\r\n\r\n") {
            break end;
        }
    };
    let head = String::from_utf8_lossy(&bytes[..header_end]).into_owned();
    let header = |name: &str| {
        head.lines().find_map(|line| {
            let (key, value) = line.split_once(':')?;
            key.eq_ignore_ascii_case(name)
                .then(|| value.trim().to_owned())
        })
    };
    let length = header("content-length")
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(0);
    while bytes.len() < header_end + 4 + length {
        let read = stream.read(&mut buffer).ok()?;
        if read == 0 {
            break;
        }
        bytes.extend_from_slice(&buffer[..read]);
    }
    let mut first = head.lines().next()?.split_whitespace();
    let method = first.next()?.to_owned();
    let path = first.next()?.split('?').next()?.to_owned();
    Some(Recorded {
        method,
        path,
        idempotency_key: header("idempotency-key"),
        input_digest: header("x-rustgrid-input-digest"),
        authorization: header("authorization"),
        body: String::from_utf8_lossy(&bytes[header_end + 4..]).into_owned(),
    })
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

/// A fake `codex exec-server`: records its arguments, whether it received
/// the environment key and any RustGrid variable, its pid, then waits (or
/// exits at once with `exit_now`). It prints the key on stderr, which must
/// never surface unredacted.
struct FakeExecServer {
    _dir: tempfile::TempDir,
    bin: PathBuf,
    record: PathBuf,
}

impl FakeExecServer {
    fn new(exit_now: bool) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("codex");
        let record = dir.path().join("record");
        let tail = if exit_now { "exit 3" } else { "exec sleep 300" };
        std::fs::write(
            &bin,
            format!(
                "#!/bin/sh\n\
                 {{ echo \"pid=$$\"; echo \"args=$*\"; \
                 if [ \"$CODEX_API_KEY\" = '{ENVIRONMENT_KEY}' ]; then echo key=yes; else echo key=no; fi; \
                 env | grep -c '^RUSTGRID_' | sed 's/^/rustgrid_vars=/'; }} > '{record}'\n\
                 echo \"connecting with $CODEX_API_KEY\" >&2\n\
                 {tail}\n",
                record = record.display()
            ),
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        Self {
            _dir: dir,
            bin,
            record,
        }
    }

    fn command(&self) -> Vec<String> {
        vec![self.bin.display().to_string(), "exec-server".into()]
    }

    fn record(&self) -> String {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Ok(text) = std::fs::read_to_string(&self.record)
                && text.contains("rustgrid_vars=")
            {
                return text;
            }
            if Instant::now() > deadline {
                return String::new();
            }
            thread::sleep(Duration::from_millis(20));
        }
    }

    fn started(&self) -> bool {
        Path::new(&self.record).exists()
    }

    fn pid(&self) -> i32 {
        self.record()
            .lines()
            .find_map(|line| line.strip_prefix("pid="))
            .and_then(|pid| pid.parse().ok())
            .expect("the fake exec-server recorded its pid")
    }
}

#[cfg(unix)]
fn alive(pid: i32) -> bool {
    // Signal 0 checks for the process without touching it.
    unsafe { libc::kill(pid, 0) == 0 }
}

fn root_turn_created() -> Value {
    json!({"type": "agent.session.turn.created", "turn": {"id": "turn_root", "subagent_id": null}})
}

fn run_drive(mock: &Mock, server: &FakeExecServer, key: &str) -> (Result<()>, String) {
    let mut out = Vec::new();
    let result = drive(
        &mock.gateway(),
        &server.command(),
        key,
        "Do the task.",
        &mut out,
    );
    (result, String::from_utf8(out).unwrap())
}

/// The key an input of "Do the task." goes out under.
fn sent_key(prefix: &str) -> String {
    keyed_input(prefix, "Do the task.").0
}

fn run_drive_with(
    mock: &Mock,
    server: &FakeExecServer,
    key: &str,
    prompt: &str,
) -> (Result<()>, String) {
    let mut out = Vec::new();
    let result = drive(&mock.gateway(), &server.command(), key, prompt, &mut out);
    (result, String::from_utf8(out).unwrap())
}

fn failure_code(result: &Result<()>) -> String {
    result
        .as_ref()
        .unwrap_err()
        .downcast_ref::<GatewayError>()
        .map(|error| error.code.clone())
        .unwrap_or_else(|| format!("{:#}", result.as_ref().unwrap_err()))
}

#[test]
fn a_completed_root_turn_is_the_only_success_and_reports_exact_output_and_usage() {
    let script = Script::new(vec![vec![
        json!({"type": "agent.session.created"}),
        json!({"type": "agent.session.environment.connected"}),
        root_turn_created(),
        json!({"type": "agent.session.turn.created", "turn": {"id": "turn_sub", "subagent_id": "sub_1"}}),
        json!({"type": "agent.session.turn.item.added", "turn": {"id": "turn_root", "subagent_id": null}, "item": {"id": "item_1", "type": "command_execution", "command": "cargo test --all-features", "exit_code": 0, "aggregated_output": "ok"}}),
        json!({"type": "agent.session.turn.output_text.done", "turn": {"id": "turn_sub", "subagent_id": "sub_1"}, "text": "subagent text"}),
        json!({"type": "agent.session.turn.completed", "turn": {"id": "turn_sub", "subagent_id": "sub_1"}}),
        json!({"type": "agent.session.turn.output_text.done", "turn": {"id": "turn_root", "subagent_id": null}, "text": "rustgrid-200 probe ok"}),
        json!({"type": "agent.session.turn.completed", "turn": {"id": "turn_root", "subagent_id": null, "usage": null}}),
    ]]);
    let server = FakeExecServer::new(false);
    let mut script = script;
    script.connected = Some(server.record.clone());
    let Some(mock) = Mock::start(script) else {
        return;
    };
    let (result, output) = run_drive(&mock, &server, "run-1-implement-input-1");
    result.unwrap();

    let lines = output
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .collect::<Vec<_>>();
    let messages = lines
        .iter()
        .filter(|line| line["type"] == "item.completed" && line["item"]["type"] == "agent_message")
        .map(|line| line["item"]["text"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(
        messages,
        ["rustgrid-200 probe ok"],
        "only the root turn's text"
    );
    assert!(
        lines
            .iter()
            .any(|line| line["item"]["type"] == "command_execution"
                && line["item"]["command"] == "cargo test --all-features"
                && line["item"]["exit_code"] == 0)
    );
    let completed = lines.last().unwrap();
    assert_eq!(completed["type"], "turn.completed");
    assert_eq!(
        completed["usage"],
        json!({"input_tokens": 1200, "cached_input_tokens": 800, "output_tokens": 300,
               "reasoning_output_tokens": 120, "total_tokens": 1500})
    );

    let inputs = mock
        .requests()
        .into_iter()
        .filter(|request| request.method == "POST" && request.path == "session/events")
        .collect::<Vec<_>>();
    assert_eq!(inputs.len(), 1);
    assert_eq!(
        inputs[0].idempotency_key.as_deref(),
        Some(sent_key("run-1-implement-input-1").as_str())
    );
    assert_eq!(
        inputs[0].input_digest.as_deref(),
        Some(input_digest("Do the task.").as_str()),
        "the digest travels with the input"
    );
    assert!(inputs[0].body.contains("agent.session.input.message"));
    assert!(inputs[0].body.contains("Do the task."));
    assert_eq!(mock.count("POST", "session"), 1);
    assert!(
        mock.requests()
            .iter()
            .all(|request| request.authorization.as_deref()
                == Some(&format!("Bearer {GATEWAY_TOKEN}"))),
        "every call carries only the run-scoped gateway token"
    );

    let record = server.record();
    assert!(record.contains("args=exec-server --remote wss://codex-cloud-environments.example/remote --environment-id env_456"));
    assert!(
        record.contains("key=yes"),
        "the exec-server gets the environment key"
    );
    assert!(
        record.contains("rustgrid_vars=0"),
        "and none of RustGrid's variables"
    );
    assert!(
        !output.contains(ENVIRONMENT_KEY),
        "the key never reaches the event output"
    );
    assert!(!output.contains(GATEWAY_TOKEN));
    #[cfg(unix)]
    {
        let pid = server.pid();
        let deadline = Instant::now() + Duration::from_secs(5);
        while alive(pid) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
        }
        assert!(!alive(pid), "the exec-server stops when the session ends");
    }
}

#[test]
fn a_failed_root_turn_fails_with_the_provider_code() {
    let script = Script::new(vec![vec![
        root_turn_created(),
        json!({"type": "agent.session.turn.failed", "turn": {"id": "turn_root", "subagent_id": null},
               "error": {"code": "sandbox_error", "message": "the sandbox could not start"}}),
    ]]);
    let Some(mock) = Mock::start(script) else {
        return;
    };
    let server = FakeExecServer::new(false);
    let (result, output) = run_drive(&mock, &server, "k");
    assert_eq!(failure_code(&result), "sandbox_error");
    assert!(!output.contains("turn.completed"), "no pretend success");
}

#[test]
fn a_reached_budget_and_an_exhausted_credit_balance_need_a_person() {
    let script = Script::new(vec![vec![
        root_turn_created(),
        json!({"type": "agent.session.budget_reached"}),
    ]]);
    let Some(mock) = Mock::start(script) else {
        return;
    };
    let server = FakeExecServer::new(false);
    let (result, _) = run_drive(&mock, &server, "k");
    assert_eq!(failure_code(&result), "session_budget_exceeded");

    let script = Script::new(vec![vec![
        root_turn_created(),
        json!({"type": "agent.session.turn.failed", "turn": {"id": "turn_root", "subagent_id": null},
               "error": {"code": "credit_balance_exhausted", "message": "no credits remain"}}),
    ]]);
    let Some(mock) = Mock::start(script) else {
        return;
    };
    let (result, _) = run_drive(&mock, &server, "k");
    assert_eq!(failure_code(&result), "credit_balance_exhausted");

    for (code, cause) in [
        ("session_budget_exceeded", AgentExitCause::SpendLimitReached),
        ("credit_balance_exhausted", AgentExitCause::OutOfCredits),
        (
            "codex_agents_api_credit_exhausted",
            AgentExitCause::OutOfCredits,
        ),
        (
            "codex_agents_api_ineligible",
            AgentExitCause::ProviderAccountRestricted,
        ),
    ] {
        let line = turn_failed_line(code, "provider said no");
        let reported = provider_error_from_line(&line).unwrap();
        let exit = AgentProcessExit::from_parts("Codex", Some(1), None, "", Some(&reported));
        assert_eq!(exit.cause, cause, "{code}");
        let failure = crate::error::ExecutionFailure::agent_process_exit(&exit, "Codex stopped");
        assert_eq!(
            failure.failure_kind(),
            crate::error::FailureKind::HumanIntervention,
            "{code} is never retried automatically"
        );
    }
}

#[test]
fn an_ineligible_project_is_refused_before_any_executor_or_input() {
    let mut script = Script::new(vec![]);
    script.create = (
        403,
        json!({"code": "codex_agents_api_ineligible",
               "message": "OpenAI refused the Agents API for this organization (API Credits benefit). Do not cancel the benefit."}),
    );
    let Some(mock) = Mock::start(script) else {
        return;
    };
    let server = FakeExecServer::new(false);
    let (result, _) = run_drive(&mock, &server, "k");
    assert_eq!(failure_code(&result), "codex_agents_api_ineligible");
    assert!(!server.started(), "no exec-server started");
    assert_eq!(mock.count("POST", "session/events"), 0, "no input sent");
    assert_eq!(mock.count("GET", "session/events"), 0);
}

#[test]
fn a_dropped_stream_reconnects_without_sending_the_input_again() {
    let mut script = Script::new(vec![
        vec![root_turn_created()],
        vec![
            json!({"type": "agent.session.turn.output_text.done", "turn": {"id": "turn_root", "subagent_id": null}, "text": "done"}),
            json!({"type": "agent.session.turn.completed", "turn": {"id": "turn_root", "subagent_id": null}}),
        ],
    ]);
    script.turns = VecDeque::from([
        json!({"status": "in_progress"}),
        json!({"status": "completed", "usage": usage()}),
    ]);
    let Some(mock) = Mock::start(script) else {
        return;
    };
    let server = FakeExecServer::new(false);
    let (result, output) = run_drive(&mock, &server, "run-1-input-1");
    result.unwrap();
    assert!(output.contains("\"text\":\"done\""));
    assert_eq!(
        mock.count("GET", "session/events"),
        2,
        "the stream reopened once"
    );
    assert_eq!(
        mock.count("POST", "session/events"),
        1,
        "the input was sent once"
    );
    assert_eq!(mock.count("POST", "session"), 1, "the same session");
}

#[test]
fn a_turn_that_ended_while_the_stream_was_down_is_read_from_its_resource() {
    let mut script = Script::new(vec![vec![root_turn_created()], vec![]]);
    script.turns = VecDeque::from([
        json!({"status": "failed", "error": {"code": "context_length_exceeded", "message": "too long"}}),
    ]);
    let Some(mock) = Mock::start(script) else {
        return;
    };
    let server = FakeExecServer::new(false);
    let (result, _) = run_drive(&mock, &server, "k");
    assert_eq!(failure_code(&result), "context_length_exceeded");
}

#[test]
fn a_drop_that_hid_the_turn_finds_it_and_recovers_its_final_message() {
    // The first stream closes before `turn.created` reaches the worker; the
    // turn completes while the stream is down.
    let mut script = Script::new(vec![vec![], vec![]]);
    // Before the input the session has no turns; after the drop, the new
    // root turn (and a subagent's) are listed.
    script.turn_list = VecDeque::from([
        json!({"data": []}),
        json!({"data": [
            {"id": "turn_sub", "subagent_id": "sub_1", "status": "completed"},
            {"id": "turn_root", "subagent_id": null, "status": "completed"},
        ]}),
    ]);
    script.items = json!({"data": [
        {"id": "item_other", "turn_id": "turn_earlier", "type": "message", "role": "assistant",
         "content": [{"type": "output_text", "text": "from another turn"}]},
        {"id": "item_tool", "turn_id": "turn_root", "type": "function_call"},
        {"id": "item_final", "turn_id": "turn_root", "type": "message", "role": "assistant",
         "content": [{"type": "output_text", "text": "Changed one file; "},
                     {"type": "output_text", "text": "tests pass."}]},
    ]});
    let Some(mock) = Mock::start(script) else {
        return;
    };
    let server = FakeExecServer::new(false);
    let (result, output) = run_drive(&mock, &server, "k");
    assert!(result.is_ok(), "{result:?}");
    assert!(
        output.contains(r#""text":"Changed one file; tests pass.""#),
        "{output}"
    );
    assert!(!output.contains("from another turn"), "{output}");
    assert!(output.contains(r#""type":"turn.completed""#), "{output}");
    assert_eq!(
        mock.count("POST", "session/events"),
        1,
        "the input is sent once"
    );
    assert_eq!(
        mock.count("GET", "session/turns/turn_root"),
        2,
        "status, then usage"
    );
}

#[test]
fn a_recovered_completion_without_a_readable_message_invents_none() {
    let mut script = Script::new(vec![vec![root_turn_created()], vec![]]);
    script.items = json!({"data": [{"id": "item_tool", "type": "function_call"}]});
    let Some(mock) = Mock::start(script) else {
        return;
    };
    let server = FakeExecServer::new(false);
    let (result, output) = run_drive(&mock, &server, "k");
    assert!(result.is_ok(), "{result:?}");
    assert!(!output.contains("agents-api-message-recovered"), "{output}");
}

#[test]
fn a_failed_session_stops_reconnecting() {
    let mut script = Script::new(vec![vec![root_turn_created()]]);
    script.session = VecDeque::from([
        json!({"status": "failed", "error": {"code": "environment_connection_timeout", "message": "no executor"}}),
    ]);
    let Some(mock) = Mock::start(script) else {
        return;
    };
    let server = FakeExecServer::new(false);
    let (result, _) = run_drive(&mock, &server, "k");
    assert_eq!(failure_code(&result), "environment_connection_timeout");
    assert_eq!(mock.count("GET", "session/events"), 2);
}

#[test]
fn a_repeated_session_request_gets_the_runs_one_session() {
    let script = Script::new(vec![
        vec![
            root_turn_created(),
            json!({"type": "agent.session.turn.completed", "turn": {"id": "turn_root", "subagent_id": null}}),
        ],
        vec![
            root_turn_created(),
            json!({"type": "agent.session.turn.completed", "turn": {"id": "turn_root", "subagent_id": null}}),
        ],
    ]);
    let Some(mock) = Mock::start(script) else {
        return;
    };
    let server = FakeExecServer::new(false);
    let (first, first_output) = run_drive(&mock, &server, &input_key("run-1"));
    let (second, second_output) = run_drive(&mock, &server, &input_key("run-1"));
    first.unwrap();
    second.unwrap();
    for output in [first_output, second_output] {
        assert!(output.starts_with(r#"{"thread_id":"sess_123","type":"thread.started"}"#));
    }
    let keys = mock
        .requests()
        .into_iter()
        .filter(|request| request.method == "POST" && request.path == "session/events")
        .filter_map(|request| request.idempotency_key)
        .collect::<Vec<_>>();
    assert_eq!(
        keys,
        [sent_key("run-1-input"), sent_key("run-1-input")],
        "the run's one key for this prompt, again"
    );
}

#[test]
fn an_exec_server_that_exits_cancels_the_turn_and_fails_the_attempt() {
    // The stream stays quiet, so only the exec-server's exit ends the attempt.
    let mut script = Script::new(vec![vec![root_turn_created()]]);
    script.turns = VecDeque::from([json!({"status": "in_progress"})]);
    let Some(mock) = Mock::start(script) else {
        return;
    };
    let server = FakeExecServer::new(true);
    let started = Instant::now();
    let (result, _) = run_drive(&mock, &server, "run-1-input-1");
    let code = failure_code(&result);
    // The quiet stream may close first; either way the attempt fails and
    // nothing claims success.
    assert!(
        code == "environment_connection_failed" || code == "stream_lost",
        "{code}"
    );
    assert!(started.elapsed() < Duration::from_secs(30));
    if code == "environment_connection_failed" {
        let cancel = mock
            .requests()
            .into_iter()
            .find(|request| request.body.contains("agent.session.input.cancel"))
            .expect("the active turn was cancelled");
        assert_eq!(
            cancel.idempotency_key.as_deref(),
            Some("run-1-input-1-cancel")
        );
    }
}

#[test]
fn cancel_and_delete_reach_the_runs_session_and_dropping_stops_the_exec_server() {
    let Some(mock) = Mock::start(Script::new(vec![])) else {
        return;
    };
    let gateway = mock.gateway();
    gateway.cancel("run-1-input-1-cancel").unwrap();
    gateway.delete().unwrap();
    gateway.delete().unwrap();
    let requests = mock.requests();
    assert!(requests[0].body.contains("agent.session.input.cancel"));
    assert_eq!(
        requests[0].idempotency_key.as_deref(),
        Some("run-1-input-1-cancel")
    );
    assert_eq!(
        mock.count("DELETE", "session"),
        2,
        "delete is safe to repeat"
    );

    let server = FakeExecServer::new(false);
    let session = gateway.session("/srv/run/workspace").unwrap();
    let process =
        ExecServer::start(&server.command(), &session, vec![ENVIRONMENT_KEY.into()]).unwrap();
    #[cfg(unix)]
    {
        let pid = server.pid();
        assert!(alive(pid));
        drop(process);
        assert!(!alive(pid), "dropping the handle stops the exec-server");
    }
    #[cfg(not(unix))]
    drop(process);
}

#[test]
fn the_environment_key_and_token_are_redacted_from_exec_server_output() {
    let line = format!("connecting with {ENVIRONMENT_KEY} via {GATEWAY_TOKEN}");
    let redacted = redact_values(&line, &[ENVIRONMENT_KEY.into(), GATEWAY_TOKEN.into()]);
    assert!(!redacted.contains(ENVIRONMENT_KEY));
    assert!(!redacted.contains(GATEWAY_TOKEN));
    let session = Session {
        session_id: "s".into(),
        environment_id: "e".into(),
        remote_url: "wss://x".into(),
        environment_key: ENVIRONMENT_KEY.into(),
    };
    assert!(!format!("{session:?}").contains(ENVIRONMENT_KEY));
}

#[test]
fn an_incomplete_or_insecure_session_answer_is_refused() {
    let mut script = Script::new(vec![]);
    script.create.1["remote_url"] = json!("http://plain.example");
    let Some(mock) = Mock::start(script) else {
        return;
    };
    let error = mock.gateway().session("/srv/run/workspace").unwrap_err();
    assert_eq!(error.code, "invalid_gateway_response");
}

#[test]
fn a_session_request_names_the_workspace_and_waits_out_a_concurrent_create() {
    let mut script = Script::new(vec![]);
    script.create_pending = 2;
    let Some(mock) = Mock::start(script) else {
        return;
    };
    let session = mock.gateway().session("/srv/run/workspace").unwrap();
    assert_eq!(session.session_id, "sess_123");
    let creates = mock
        .requests()
        .into_iter()
        .filter(|request| request.method == "POST" && request.path == "session")
        .collect::<Vec<_>>();
    assert_eq!(creates.len(), 3, "two pending answers, then the session");
    let body: Value = serde_json::from_str(&creates[0].body).unwrap();
    assert_eq!(body["workspace_directory"], "/srv/run/workspace");
    assert_eq!(body["instructions"], INSTRUCTIONS);
}

#[test]
fn missing_usage_stays_unknown() {
    assert_eq!(turn_completed_line(None), r#"{"type":"turn.completed"}"#);
    assert_eq!(codex_usage(&json!({"input_tokens": 3})), None);
    assert_eq!(
        codex_usage(&json!({"input_tokens": 3, "output_tokens": 2})),
        Some(json!({"input_tokens": 3, "output_tokens": 2, "total_tokens": 5}))
    );
}

#[test]
fn quiet_events_report_throttled_activity() {
    let mut translator = Translator::default();
    let start = Instant::now();
    let event = json!({"type": "agent.session.turn.in_progress"});
    assert_eq!(translator.translate(&event, start).0.len(), 1);
    assert!(
        translator
            .translate(&event, start + Duration::from_secs(1))
            .0
            .is_empty()
    );
    assert_eq!(
        translator
            .translate(&event, start + ACTIVITY_INTERVAL + Duration::from_secs(1))
            .0
            .len(),
        1
    );
    let line = &translator
        .translate(&event, start + ACTIVITY_INTERVAL * 3)
        .0[0];
    assert!(crate::agent::codex_output_is_meaningful_activity(line));
}

#[test]
fn server_sent_events_parse_multi_line_data_and_ignore_comments() {
    let stream = ": keep-alive\n\nevent: x\ndata: {\"type\":\ndata: \"a\"}\n\ndata: not json\n\ndata: {\"type\":\"b\"}\n";
    let mut seen = Vec::new();
    read_sse(stream.as_bytes(), |event| {
        seen.push(event["type"].as_str().unwrap().to_owned());
        true
    });
    assert_eq!(seen, ["a", "b"]);
}

#[test]
fn the_input_key_is_the_runs_alone() {
    assert_eq!(input_key("run-1"), input_key("run-1"));
    assert_ne!(input_key("run-1"), input_key("run-2"));
    assert_eq!(input_key("r"), "r-input");
}

/// The order a live probe against OpenAI observed (RUSTGRID-200,
/// 2026-12-23): the environment connection (`requires_action`, `connected`)
/// and `idle` come before the turn and end nothing; the session resource's
/// usage is null while the root turn's is set; the input send answers 202.
#[test]
fn the_event_order_openai_sends_completes_with_the_root_turns_usage() {
    let root = json!({"id": "turn_root", "subagent_id": null});
    let mut script = Script::new(vec![vec![
        json!({"type": "agent.session.requires_action", "required_action": {"type": "environment_connection"}}),
        json!({"type": "agent.session.environment.connected"}),
        json!({"type": "agent.session.idle"}),
        json!({"type": "agent.session.turn.created", "turn": root}),
        json!({"type": "agent.session.turn.item.added", "turn": root, "item": {"id": "i1", "type": "message", "role": "user"}}),
        json!({"type": "agent.session.in_progress"}),
        json!({"type": "agent.session.turn.in_progress", "turn": root}),
        json!({"type": "agent.session.turn.item.added", "turn": root, "item": {"id": "i2", "type": "command_execution", "command": "cat probe.txt"}}),
        json!({"type": "agent.session.turn.item.done", "turn": root, "item": {"id": "i2", "type": "command_execution", "command": "cat probe.txt", "exit_code": 0, "aggregated_output": "rustgrid-200 probe ok"}}),
        json!({"type": "agent.session.turn.item.added", "turn": root, "item": {"id": "i3", "type": "message", "role": "assistant"}}),
        json!({"type": "agent.session.turn.content_part.added", "turn": root}),
        json!({"type": "agent.session.turn.output_text.delta", "turn": root, "delta": "rustgrid-200 probe ok"}),
        json!({"type": "agent.session.turn.output_text.done", "turn": root, "text": "rustgrid-200 probe ok"}),
        json!({"type": "agent.session.turn.content_part.done", "turn": root}),
        json!({"type": "agent.session.turn.item.done", "turn": root, "item": {"id": "i3", "type": "message", "role": "assistant"}}),
        json!({"type": "agent.session.turn.completed", "turn": root}),
    ]]);
    script.session = VecDeque::from([
        json!({"status": "idle", "usage": null, "spend_control": {"limit": 5, "consumed": 2}}),
    ]);
    script.turns = VecDeque::from([json!({"status": "completed", "usage": {
        "input_tokens": 25056, "input_tokens_details": {"cached_tokens": 16527},
        "output_tokens": 125, "output_tokens_details": {"reasoning_tokens": 0},
        "total_tokens": 25181,
    }})]);
    let server = FakeExecServer::new(false);
    script.connected = Some(server.record.clone());
    let Some(mock) = Mock::start(script) else {
        return;
    };
    let (result, output) = run_drive(&mock, &server, "k");
    result.unwrap();
    let lines = output
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .collect::<Vec<_>>();
    assert!(
        lines
            .iter()
            .any(|line| line["type"] == "agents_api.input_accepted")
    );
    let root_marker = lines
        .iter()
        .find(|line| line["type"] == "turn.started")
        .unwrap();
    assert_eq!(
        root_marker["root_turn_sha256"],
        root_turn_binding("turn_root").unwrap()
    );
    assert!(!root_marker.to_string().contains("turn_root"));
    let messages = lines
        .iter()
        .filter(|line| line["item"]["type"] == "agent_message")
        .count();
    assert_eq!(messages, 1, "one message, from output_text.done");
    assert!(
        lines.iter().any(
            |line| line["type"] == "item.started" && line["item"]["command"] == "cat probe.txt"
        )
    );
    assert!(lines.iter().any(|line| line["type"] == "item.completed"
        && line["item"]["command"] == "cat probe.txt"
        && line["item"]["exit_code"] == 0));
    assert_eq!(
        lines.last().unwrap()["usage"],
        json!({"input_tokens": 25056, "cached_input_tokens": 16527, "output_tokens": 125,
               "reasoning_output_tokens": 0, "total_tokens": 25181})
    );
    assert_eq!(
        mock.count("GET", "session/events"),
        1,
        "no terminal event before the turn"
    );
}

fn root(id: &str) -> Value {
    json!({"id": id, "subagent_id": null})
}

fn input_sends(mock: &Mock) -> Vec<Recorded> {
    mock.requests()
        .into_iter()
        .filter(|request| {
            request.method == "POST"
                && request.path == "session/events"
                && request.body.contains("agent.session.input.message")
        })
        .collect()
}

fn needs_a_person(code: &str) -> AgentExitCause {
    let line = turn_failed_line(code, "stopped");
    let reported = provider_error_from_line(&line).unwrap();
    let exit = AgentProcessExit::from_parts("Codex", Some(1), None, "", Some(&reported));
    let failure = crate::error::ExecutionFailure::agent_process_exit(&exit, "Codex stopped");
    assert_eq!(
        failure.failure_kind(),
        crate::error::FailureKind::HumanIntervention,
        "{code} is never retried automatically"
    );
    exit.cause
}

fn commands(output: &str) -> Vec<String> {
    output
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|line| line["item"]["type"] == "command_execution")
        .map(|line| {
            line["item"]["command"]
                .as_str()
                .unwrap_or_default()
                .to_owned()
        })
        .collect()
}

/// June's review: once the root turn is known, an older turn's command and
/// an unbound `turn.completed` count for nothing; the attempt ends on the
/// real root's completion, with its own message and usage.
#[test]
fn only_events_naming_the_root_turn_count() {
    let root_turn = root("turn_root");
    let old = root("turn_old");
    let mut script = Script::new(vec![vec![
        json!({"type": "agent.session.turn.created", "turn": root_turn}),
        json!({"type": "agent.session.turn.item.done", "turn": old, "item": {"id": "c_old", "type": "command_execution", "command": "cargo test old", "exit_code": 0}}),
        json!({"type": "agent.session.turn.item.done", "item": {"id": "c_unbound", "type": "command_execution", "command": "cargo test unbound", "exit_code": 0}}),
        json!({"type": "agent.session.turn.output_text.done", "turn": old, "text": "old text"}),
        json!({"type": "agent.session.turn.output_text.done", "text": "stray text"}),
        json!({"type": "agent.session.turn.completed"}),
        json!({"type": "agent.session.turn.completed", "turn": old}),
        json!({"type": "agent.session.turn.output_text.done", "turn": root_turn, "text": "real answer"}),
        json!({"type": "agent.session.turn.completed", "turn": root_turn}),
    ]]);
    let real_usage = json!({"input_tokens": 9, "output_tokens": 1, "total_tokens": 10});
    script.turns = VecDeque::from([
        json!({"status": "in_progress"}),
        json!({"status": "completed", "usage": real_usage}),
    ]);
    let Some(mock) = Mock::start(script) else {
        return;
    };
    let server = FakeExecServer::new(false);
    let (result, output) = run_drive(&mock, &server, "k");
    assert!(result.is_ok(), "{result:?} {output}");
    assert!(commands(&output).is_empty(), "{output}");
    assert!(
        !output.contains("old text") && !output.contains("stray text"),
        "{output}"
    );
    assert!(output.contains(r#""text":"real answer""#), "{output}");
    assert_eq!(
        output.lines().last().unwrap(),
        r#"{"type":"turn.completed","usage":{"input_tokens":9,"output_tokens":1,"total_tokens":10}}"#
    );
    assert_eq!(
        mock.count("GET", "session/turns/turn_root"),
        1 + USAGE_TERMINAL_READS,
        "the unbound completion is checked against the root turn, then missing cache details get bounded rereads"
    );
    assert_eq!(mock.count("GET", "session/turns/turn_old"), 0);
}

#[test]
fn an_unbound_turn_end_ends_the_attempt_only_through_the_root_turns_resource() {
    let mut script = Script::new(vec![vec![
        root_turn_created(),
        json!({"type": "agent.session.turn.completed"}),
    ]]);
    script.items = json!({"data": [
        {"id": "m", "turn_id": "turn_root", "type": "message", "role": "assistant",
         "content": [{"type": "output_text", "text": "read back"}]},
    ]});
    let Some(mock) = Mock::start(script) else {
        return;
    };
    let server = FakeExecServer::new(false);
    let (result, output) = run_drive(&mock, &server, "k");
    assert!(result.is_ok(), "{result:?}");
    assert!(output.contains(r#""text":"read back""#), "{output}");
    assert!(output.contains(r#""type":"turn.completed""#));
}

/// The regression June asked for. The first attempt's input is taken but
/// its answer is lost, and its turn stays hidden past that attempt and past
/// the second attempt's look at the session. The second attempt sends no
/// input under a new key; the old turn then appears, then another root
/// turn: nothing is reported as success or evidence, and the run stops for
/// a person.
#[test]
fn a_hidden_first_input_is_never_followed_by_a_second() {
    let old = root("turn_old");
    let new = root("turn_new");
    let mut script = Script::new(vec![
        vec![],
        vec![
            json!({"type": "agent.session.turn.created", "turn": old}),
            json!({"type": "agent.session.turn.created", "turn": new}),
            json!({"type": "agent.session.turn.item.done", "turn": new, "item": {"id": "c", "type": "command_execution", "command": "cargo test", "exit_code": 0}}),
            json!({"type": "agent.session.turn.output_text.done", "turn": new, "text": "new text"}),
            json!({"type": "agent.session.turn.completed", "turn": new}),
        ],
    ]);
    script.input = VecDeque::from(vec![
        (
            503,
            json!({"code": "server_error", "message": "lost"})
        );
        3
    ]);
    let Some(mock) = Mock::start(script) else {
        return;
    };
    let server = FakeExecServer::new(false);
    let key = input_key("run-1");

    let (first, first_output) = run_drive(&mock, &server, &key);
    assert_eq!(failure_code(&first), SESSION_UNRESOLVED);
    assert!(!first_output.contains("turn.completed"));
    assert_eq!(
        needs_a_person(SESSION_UNRESOLVED),
        AgentExitCause::AgentsApiUnverified
    );

    let (second, second_output) = run_drive(&mock, &server, &key);
    assert_eq!(failure_code(&second), TURN_AMBIGUOUS);
    assert!(!second_output.contains("turn.completed"), "{second_output}");
    assert!(!second_output.contains("new text"), "{second_output}");
    assert!(commands(&second_output).is_empty(), "{second_output}");
    assert_eq!(
        needs_a_person(TURN_AMBIGUOUS),
        AgentExitCause::AgentsApiUnverified
    );

    let keys = input_sends(&mock)
        .into_iter()
        .filter_map(|send| send.idempotency_key)
        .collect::<std::collections::BTreeSet<_>>();
    assert_eq!(
        keys.into_iter().collect::<Vec<_>>(),
        std::slice::from_ref(&sent_key(&key)),
        "never an input under another key"
    );
    let cancels = mock
        .requests()
        .into_iter()
        .filter(|request| request.body.contains("agent.session.input.cancel"))
        .count();
    assert_eq!(cancels, 2, "each attempt cancels before it stops");
}

#[test]
fn a_restarted_worker_adopts_the_sessions_one_root_turn() {
    let root_turn = root("turn_root");
    let mut script = Script::new(vec![vec![
        json!({"type": "agent.session.turn.output_text.done", "turn": root_turn, "text": "resumed"}),
        json!({"type": "agent.session.turn.completed", "turn": root_turn}),
    ]]);
    script.turn_list = VecDeque::from([json!({"data": [
        {"id": "turn_root", "subagent_id": null, "status": "in_progress"},
        {"id": "turn_sub", "subagent_id": "sub_1", "status": "completed"},
    ]})]);
    script.turns = VecDeque::from([
        json!({"status": "in_progress"}),
        json!({"status": "completed", "usage": usage()}),
    ]);
    script.accepted_key = Some(sent_key(&input_key("run-1")));
    let Some(mock) = Mock::start(script) else {
        return;
    };
    let server = FakeExecServer::new(false);
    let (result, output) = run_drive(&mock, &server, &input_key("run-1"));
    assert!(result.is_ok(), "{result:?} {output}");
    assert!(output.contains(r#""text":"resumed""#), "{output}");
    assert!(
        output
            .lines()
            .last()
            .unwrap()
            .contains(r#""total_tokens":1500"#)
    );
    let sends = input_sends(&mock);
    assert_eq!(sends.len(), 1, "the same input, sent again");
    assert_eq!(
        sends[0].idempotency_key.as_deref(),
        Some(sent_key("run-1-input").as_str())
    );
}

#[test]
fn another_keys_input_is_refused_and_ends_the_run_for_a_person() {
    let mut script = Script::new(vec![]);
    script.accepted_key = Some("run-1-implement-input-1".into());
    let Some(mock) = Mock::start(script) else {
        return;
    };
    let server = FakeExecServer::new(false);
    let (result, output) = run_drive(&mock, &server, &input_key("run-1"));
    let code = failure_code(&result);
    assert_eq!(code, "codex_agents_api_input_already_sent");
    assert_eq!(needs_a_person(&code), AgentExitCause::AgentsApiUnverified);
    assert!(!output.contains("turn.completed"));
    assert_eq!(input_sends(&mock).len(), 1, "no further input");

    let line = turn_failed_line("codex_agents_api_input_already_sent (conflict)", "?");
    assert!(line.contains(INPUT_ALREADY_SENT));
}

#[test]
fn an_uncertain_send_is_cancelled_and_stops_without_another_input() {
    let mut script = Script::new(vec![]);
    script.input = VecDeque::from(vec![
        (
            503,
            json!({"code": "server_error", "message": "try later"})
        );
        3
    ]);
    let Some(mock) = Mock::start(script) else {
        return;
    };
    let server = FakeExecServer::new(false);
    let (result, output) = run_drive(&mock, &server, "k");
    assert_eq!(failure_code(&result), SESSION_UNRESOLVED);
    assert!(!output.contains("turn.completed"));
    let requests = mock.requests();
    let sends = input_sends(&mock);
    assert_eq!(sends.len(), 3, "the same input, retried");
    assert!(
        sends
            .iter()
            .all(|send| send.idempotency_key.as_deref() == Some(sent_key("k").as_str()))
    );
    let cancel = requests
        .iter()
        .position(|request| request.body.contains("agent.session.input.cancel"))
        .expect("the input's work is cancelled");
    assert_eq!(
        requests[cancel].idempotency_key.as_deref(),
        Some("k-cancel")
    );
    assert!(
        requests[cancel + 1..]
            .iter()
            .all(|request| !request.body.contains("agent.session.input.message")),
        "no input after the cancel"
    );
}

#[test]
fn an_unconfirmed_send_never_reports_the_sessions_turn() {
    // The send fails without an answer; the session shows a completed root
    // turn. Nothing confirms it is this prompt's: it is not reported.
    let mut script = Script::new(vec![]);
    script.input = VecDeque::from(vec![(503, json!({"code": "server_error"})); 3]);
    script.turn_list = VecDeque::from([
        json!({"data": []}),
        json!({"data": [{"id": "turn_root", "subagent_id": null, "status": "completed"}]}),
    ]);
    script.items = json!({"data": [
        {"id": "m", "turn_id": "turn_root", "type": "message", "role": "assistant",
         "content": [{"type": "output_text", "text": "it finished"}]},
    ]});
    let Some(mock) = Mock::start(script) else {
        return;
    };
    let server = FakeExecServer::new(false);
    let (result, output) = run_drive(&mock, &server, "k");
    assert_eq!(failure_code(&result), SESSION_UNRESOLVED);
    assert!(!output.contains("it finished"), "{output}");
    assert!(!output.contains("turn.completed"));
    assert_eq!(mock.count("GET", "session/turns/turn_root"), 0);
}

#[test]
fn a_turn_that_appears_late_after_a_drop_is_adopted_with_its_own_message_and_usage() {
    let mut script = Script::new(vec![vec![], vec![]]);
    script.turn_list = VecDeque::from([
        json!({"data": []}),
        json!({"data": []}),
        json!({"data": []}),
        json!({"data": [{"id": "turn_new", "subagent_id": null, "status": "in_progress"}]}),
    ]);
    let new_usage = json!({"input_tokens": 40, "output_tokens": 2, "total_tokens": 42});
    script.turns = VecDeque::from([
        json!({"status": "in_progress"}),
        json!({"status": "completed", "usage": new_usage}),
    ]);
    script.items = json!({"data": [
        {"id": "m_other", "turn_id": "turn_other", "type": "message", "role": "assistant",
         "content": [{"type": "output_text", "text": "other answer"}]},
        {"id": "m_new", "turn_id": "turn_new", "type": "message", "role": "assistant",
         "content": [{"type": "output_text", "text": "new answer"}]},
    ]});
    let Some(mock) = Mock::start(script) else {
        return;
    };
    let server = FakeExecServer::new(false);
    let (result, output) = run_drive(&mock, &server, "k");
    assert!(result.is_ok(), "{result:?} {output}");
    assert!(output.contains(r#""text":"new answer""#), "{output}");
    assert!(!output.contains("other answer"), "{output}");
    assert_eq!(
        output.lines().last().unwrap(),
        r#"{"type":"turn.completed","usage":{"input_tokens":40,"output_tokens":2,"total_tokens":42}}"#
    );
    assert_eq!(input_sends(&mock).len(), 1, "the input is sent once");
}

#[test]
fn a_turn_that_never_appears_after_a_drop_stops_for_a_person() {
    let script = Script::new(vec![vec![]]);
    let Some(mock) = Mock::start(script) else {
        return;
    };
    let server = FakeExecServer::new(false);
    let (result, output) = run_drive(&mock, &server, "k");
    assert_eq!(failure_code(&result), SESSION_UNRESOLVED);
    assert!(!output.contains("turn.completed"));
    assert_eq!(input_sends(&mock).len(), 1);
}

#[test]
fn a_recovered_message_must_name_the_root_turn() {
    let mut script = Script::new(vec![vec![root_turn_created()], vec![]]);
    script.items = json!({"data": [
        {"id": "m_unbound", "type": "message", "role": "assistant",
         "content": [{"type": "output_text", "text": "unbound text"}]},
        {"id": "m_other", "turn_id": "turn_other", "type": "message", "role": "assistant",
         "content": [{"type": "output_text", "text": "other turn"}]},
    ]});
    let Some(mock) = Mock::start(script) else {
        return;
    };
    let server = FakeExecServer::new(false);
    let (result, output) = run_drive(&mock, &server, "k");
    assert!(result.is_ok(), "{result:?}");
    assert!(!output.contains("unbound text"), "{output}");
    assert!(!output.contains("other turn"), "{output}");
    assert!(!output.contains("agents-api-message-recovered"), "{output}");
}

#[test]
fn turns_without_ids_are_never_adopted() {
    let mut script = Script::new(vec![vec![
        json!({"type": "agent.session.turn.created", "turn": {"subagent_id": null}}),
        json!({"type": "agent.session.turn.completed", "turn": {"subagent_id": null}}),
    ]]);
    script.turn_list = VecDeque::from([
        json!({"data": []}),
        json!({"data": [{"subagent_id": null, "status": "completed"}]}),
    ]);
    let Some(mock) = Mock::start(script) else {
        return;
    };
    let server = FakeExecServer::new(false);
    let (result, output) = run_drive(&mock, &server, "k");
    assert_eq!(failure_code(&result), TURN_AMBIGUOUS);
    assert!(!output.contains("turn.started"), "{output}");
    assert!(!output.contains("turn.completed"), "{output}");
}

#[test]
fn two_root_turns_on_any_page_stop_before_any_input() {
    let mut script = Script::new(vec![vec![]]);
    script.turn_list = VecDeque::from([
        json!({"data": [{"id": "turn_a", "subagent_id": null, "status": "completed"}],
               "has_more": true, "last_id": "turn_a"}),
        json!({"data": [{"id": "turn_b", "subagent_id": null, "status": "completed"}],
               "has_more": false}),
    ]);
    let Some(mock) = Mock::start(script) else {
        return;
    };
    let server = FakeExecServer::new(false);
    let (result, output) = run_drive(&mock, &server, "k");
    assert_eq!(failure_code(&result), TURN_AMBIGUOUS);
    assert_eq!(input_sends(&mock).len(), 0, "no input");
    assert!(!output.contains("turn.completed"));
}

#[test]
fn rustgrids_agents_api_stops_end_the_run_for_a_person() {
    for (code, cause) in [
        (
            "codex_agents_api_session_unresolved",
            AgentExitCause::AgentsApiUnverified,
        ),
        (
            "codex_agents_api_spend_cap_unverified",
            AgentExitCause::AgentsApiUnverified,
        ),
        (
            "codex_agents_api_spend_ceiling_too_small",
            AgentExitCause::AgentsApiUnverified,
        ),
        (
            "codex_agents_api_raw_gateway_refused",
            AgentExitCause::AgentsApiUnverified,
        ),
        (
            "codex_agents_api_input_already_sent",
            AgentExitCause::AgentsApiUnverified,
        ),
        (
            "codex_agents_api_binding_changed",
            AgentExitCause::AgentsApiUnverified,
        ),
        (
            "codex_agents_api_session_ended",
            AgentExitCause::AgentsApiUnverified,
        ),
        (
            "codex_agents_api_spend_cap_reached",
            AgentExitCause::SpendLimitReached,
        ),
        (SESSION_UNRESOLVED, AgentExitCause::AgentsApiUnverified),
        (TURN_NOT_FOUND, AgentExitCause::AgentsApiUnverified),
        (TURN_AMBIGUOUS, AgentExitCause::AgentsApiUnverified),
        (
            TURN_BOUNDARY_UNAVAILABLE,
            AgentExitCause::AgentsApiUnverified,
        ),
    ] {
        assert_eq!(needs_a_person(code), cause, "{code}");
    }

    let mut script = Script::new(vec![]);
    script.create = (
        403,
        json!({"code": "codex_agents_api_spend_cap_unverified",
               "message": "OpenAI did not confirm the session's spend limit"}),
    );
    let Some(mock) = Mock::start(script) else {
        return;
    };
    let server = FakeExecServer::new(false);
    let (result, _) = run_drive(&mock, &server, "k");
    assert_eq!(
        failure_code(&result),
        "codex_agents_api_spend_cap_unverified"
    );
    assert!(!server.started(), "no exec-server started");
    assert_eq!(input_sends(&mock).len(), 0, "no input sent");
}

#[test]
fn an_unknown_consumed_spend_is_never_reported_as_zero() {
    let mut script = Script::new(vec![vec![
        root_turn_created(),
        json!({"type": "agent.session.turn.completed", "turn": {"id": "turn_root", "subagent_id": null}}),
    ]]);
    script.session = VecDeque::from([
        json!({"status": "idle", "spend_control": {"limit": 25, "consumed": null}}),
    ]);
    let Some(mock) = Mock::start(script) else {
        return;
    };
    let server = FakeExecServer::new(false);
    let (result, output) = run_drive(&mock, &server, "k");
    result.unwrap();
    assert!(!output.contains("consumed"), "{output}");
    assert!(!output.contains("spend"), "{output}");
    assert_eq!(
        serde_json::from_str::<Value>(output.lines().last().unwrap()).unwrap()["usage"],
        json!({"input_tokens": 1200, "cached_input_tokens": 800, "output_tokens": 300,
               "reasoning_output_tokens": 120, "total_tokens": 1500}),
        "usage comes from the root turn alone"
    );
}

fn agent_messages(output: &str) -> Vec<String> {
    output
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|line| line["item"]["type"] == "agent_message")
        .map(|line| line["item"]["text"].as_str().unwrap_or_default().to_owned())
        .collect()
}

/// Prompt A completes; a different prompt B then reaches the same session
/// (directly, or as a restarted worker would send it). RustGrid refuses B's
/// digest: nothing of A's turn is reported as B's.
#[test]
fn a_different_prompt_after_a_completed_one_never_reports_its_turn() {
    let root_turn = root("turn_root");
    let mut script = Script::new(vec![
        vec![
            json!({"type": "agent.session.turn.created", "turn": root_turn}),
            json!({"type": "agent.session.turn.item.done", "turn": root_turn, "item": {"id": "c", "type": "command_execution", "command": "cargo test", "exit_code": 0}}),
            json!({"type": "agent.session.turn.output_text.done", "turn": root_turn, "text": "A done"}),
            json!({"type": "agent.session.turn.completed", "turn": root_turn}),
        ],
        vec![],
    ]);
    script.turn_list = VecDeque::from([
        json!({"data": []}),
        json!({"data": [{"id": "turn_root", "subagent_id": null, "status": "completed"}]}),
    ]);
    script.items = json!({"data": [
        {"id": "m", "turn_id": "turn_root", "type": "message", "role": "assistant",
         "content": [{"type": "output_text", "text": "A done"}]},
    ]});
    let Some(mock) = Mock::start(script) else {
        return;
    };
    let server = FakeExecServer::new(false);
    let prefix = input_key("run-1");
    let (a, a_output) = run_drive_with(&mock, &server, &prefix, "Prompt A.");
    assert!(a.is_ok(), "{a:?}");
    assert_eq!(agent_messages(&a_output), ["A done"]);

    let (b, b_output) = run_drive_with(&mock, &server, &prefix, "Prompt B: repair it.");
    let code = failure_code(&b);
    assert_eq!(code, "codex_agents_api_input_already_sent");
    assert_eq!(needs_a_person(&code), AgentExitCause::AgentsApiUnverified);
    assert!(agent_messages(&b_output).is_empty(), "{b_output}");
    assert!(commands(&b_output).is_empty(), "{b_output}");
    assert!(!b_output.contains("turn.completed"), "{b_output}");
    assert!(
        !b_output.contains("agents_api.input_accepted"),
        "{b_output}"
    );
    let keys = input_sends(&mock)
        .into_iter()
        .filter_map(|send| send.idempotency_key)
        .collect::<Vec<_>>();
    assert_eq!(
        keys,
        [
            keyed_input(&prefix, "Prompt A.").0,
            keyed_input(&prefix, "Prompt B: repair it.").0
        ],
        "B goes out under its own digest and is refused"
    );
}

#[test]
fn a_different_prompt_whose_send_fails_never_reports_the_sessions_turn() {
    // B's send gets only 5xx answers while the session holds A's completed
    // turn: B is stopped, and A's turn is never read as B's.
    let mut script = Script::new(vec![vec![]]);
    script.turn_list = VecDeque::from([json!({"data": [
        {"id": "turn_root", "subagent_id": null, "status": "completed"},
    ]})]);
    script.input = VecDeque::from(vec![(503, json!({"code": "server_error"})); 3]);
    script.items = json!({"data": [
        {"id": "m", "turn_id": "turn_root", "type": "message", "role": "assistant",
         "content": [{"type": "output_text", "text": "A done"}]},
    ]});
    let Some(mock) = Mock::start(script) else {
        return;
    };
    let server = FakeExecServer::new(false);
    let (b, b_output) = run_drive_with(&mock, &server, &input_key("run-1"), "Prompt B.");
    assert_eq!(failure_code(&b), SESSION_UNRESOLVED);
    assert!(agent_messages(&b_output).is_empty(), "{b_output}");
    assert!(!b_output.contains("turn.completed"), "{b_output}");
    assert!(
        !b_output.contains("agents_api.input_accepted"),
        "{b_output}"
    );
    assert_eq!(
        mock.count("GET", "session/turns/turn_root"),
        0,
        "A's turn is never read for B"
    );
}

#[test]
fn the_input_digest_is_the_canonical_bodys_and_names_the_key() {
    let digest = input_digest("Do the task.");
    assert_eq!(digest.len(), 32);
    assert!(digest.bytes().all(|byte| byte.is_ascii_hexdigit()));
    assert_eq!(digest, input_digest("Do the task."), "stable");
    assert_ne!(digest, input_digest("Do the task. "), "byte-exact");
    let (key, same) = keyed_input("run-1-input", "Do the task.");
    assert_eq!(key, format!("run-1-input-{digest}"));
    assert_eq!(same, digest);
    // The digest is of the exact body sent.
    use sha2::{Digest, Sha256};
    let body = r#"{"events":[{"input":[{"content":[{"text":"Do the task.","type":"input_text"}],"role":"user"}],"type":"agent.session.input.message"}]}"#;
    let expected = Sha256::digest(body.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    assert_eq!(digest, expected[..32]);
}

fn reported_completion_usage(resource_usage: Value, event_usage: Value) -> Option<Value> {
    let mut script = Script::new(vec![vec![
        json!({"type": "agent.session.created"}),
        json!({"type": "agent.session.environment.connected"}),
        root_turn_created(),
        json!({"type": "agent.session.turn.completed", "turn": {
            "id": "turn_root", "subagent_id": null, "usage": event_usage
        }}),
    ]]);
    script.turns = VecDeque::from([json!({"status": "completed", "usage": resource_usage})]);
    let server = FakeExecServer::new(false);
    script.connected = Some(server.record.clone());
    let mock = Mock::start(script).expect("isolated loopback mock must bind");
    let (result, output) = run_drive(&mock, &server, "run-1-implement-input-1");
    result.unwrap();
    let completed = serde_json::from_str::<Value>(output.lines().last().unwrap()).unwrap();
    assert_eq!(completed["type"], "turn.completed");
    completed.get("usage").cloned()
}

#[test]
fn completion_usage_survives_incomplete_turn_resource() {
    let expected = json!({"input_tokens": 1200, "cached_input_tokens": 800,
        "output_tokens": 300, "reasoning_output_tokens": 120, "total_tokens": 1500});
    for incomplete in [Value::Null, json!({}), json!({"input_tokens": 1200})] {
        assert_eq!(
            reported_completion_usage(incomplete, usage()),
            Some(expected.clone())
        );
    }
}

#[test]
fn valid_turn_resource_usage_precedes_event_usage() {
    let resource = json!({"input_tokens": 9, "output_tokens": 3});
    assert_eq!(
        reported_completion_usage(resource, usage()),
        Some(json!({
            "input_tokens": 9, "output_tokens": 3, "total_tokens": 12
        }))
    );
}

#[test]
fn incomplete_resource_and_event_usage_remain_unknown() {
    assert_eq!(
        reported_completion_usage(json!({"input_tokens": 5}), json!({"output_tokens": 2})),
        None
    );
}

fn usage_counts(input: u64, cached: u64, output: u64) -> Value {
    json!({"input_tokens": input, "input_tokens_details": {"cached_tokens": cached},
           "output_tokens": output, "total_tokens": input + output})
}

fn usage_completion_script(events: Vec<Value>, turns: Vec<Value>) -> (Mock, FakeExecServer) {
    let mut stream = vec![
        json!({"type": "agent.session.created"}),
        json!({"type": "agent.session.environment.connected"}),
        root_turn_created(),
    ];
    stream.extend(events);
    let mut script = Script::new(vec![stream]);
    script.turns = turns.into();
    let server = FakeExecServer::new(false);
    script.connected = Some(server.record.clone());
    (
        Mock::start(script).expect("isolated loopback mock must bind"),
        server,
    )
}

fn root_usage_event(kind: &str, usage: Value) -> Value {
    json!({"type": kind, "turn": {"id": "turn_root", "subagent_id": null, "usage": usage}})
}

#[test]
fn delayed_root_accounting_revises_one_live_aggregate_then_finalizes_once() {
    let first = usage_counts(100, 40, 20);
    let later = usage_counts(200, 80, 30);
    let final_usage = usage_counts(300, 90, 50);
    let (mock, server) = usage_completion_script(
        vec![
            root_usage_event("agent.session.turn.in_progress", first.clone()),
            root_usage_event("agent.session.turn.in_progress", first.clone()),
            // Root aggregates include delegated work: do not add it again.
            json!({"type": "agent.session.turn.in_progress", "turn": {"id": "sub", "subagent_id": "sub", "usage": usage_counts(99, 0, 5)}}),
            root_usage_event("agent.session.turn.in_progress", later),
            root_usage_event("agent.session.turn.completed", Value::Null),
        ],
        vec![
            json!({"status":"completed","usage":null}),
            json!({"status":"completed","usage":final_usage}),
        ],
    );
    let (result, lines) = run_drive(&mock, &server, "root-input");
    result.unwrap();
    let (snapshots, delta) = crate::telemetry::agents_api_usage_fixture(&lines);
    assert_eq!(
        snapshots.len(),
        4,
        "started, two changed observations, final"
    );
    assert_eq!(
        snapshots.iter().map(|(r, _)| *r).collect::<Vec<_>>(),
        [1, 2, 3, 4]
    );
    let id = snapshots[0].1.id;
    assert!(snapshots.iter().all(|(_, row)| row.id == id));
    assert_eq!(snapshots[1].1.total_tokens, Some(120));
    assert_eq!(snapshots[2].1.total_tokens, Some(230));
    assert_eq!(snapshots[2].1.cumulative_input_tokens, 200);
    assert!(matches!(
        snapshots[2].1.status,
        crate::telemetry::ModelCallStatus::InProgress
    ));
    assert!(matches!(
        snapshots[3].1.status,
        crate::telemetry::ModelCallStatus::Success
    ));
    assert_eq!(snapshots[3].1.model, "gpt-6.3-astra");
    assert_eq!(snapshots[3].1.total_tokens, Some(350));
    assert_eq!(snapshots[3].1.cumulative_input_tokens, 300);
    assert_eq!(delta.input_tokens, 300);
    assert_eq!(delta.cached_input_tokens, 90);
    assert_eq!(delta.output_tokens, 50);
    assert_eq!(mock.count("GET", "session/turns/turn_root"), 2);
    assert_eq!(mock.count("POST", "session/events"), 1);
}

#[test]
fn absent_terminal_usage_keeps_known_progress_incomplete_not_a_free_run() {
    let (mock, server) = usage_completion_script(
        vec![
            root_usage_event("agent.session.turn.in_progress", usage_counts(100, 40, 20)),
            root_usage_event("agent.session.turn.completed", Value::Null),
        ],
        vec![json!({"status":"completed","usage":null})],
    );
    let (result, lines) = run_drive(&mock, &server, "root-input");
    result.unwrap();
    let (snapshots, delta) = crate::telemetry::agents_api_usage_fixture(&lines);
    let row = &snapshots.last().unwrap().1;
    assert_eq!(row.total_tokens, Some(120));
    assert!(matches!(
        row.usage_source,
        crate::telemetry::UsageSource::Unavailable
    ));
    assert_eq!(
        row.provider_usage_payload.as_ref().unwrap()["agents_api_terminal_observation"],
        false
    );
    assert_eq!(delta.input_tokens, 100, "only the known observed counts");
    assert_eq!(
        mock.count("GET", "session/turns/turn_root"),
        USAGE_TERMINAL_READS
    );
}

#[test]
fn missing_and_explicit_zero_have_distinct_cost_payloads() {
    for (usage, expected) in [(Value::Null, None), (usage_counts(0, 0, 0), Some(0))] {
        let (mock, server) = usage_completion_script(
            vec![root_usage_event(
                "agent.session.turn.completed",
                Value::Null,
            )],
            vec![json!({"status":"completed","usage":usage})],
        );
        let (result, lines) = run_drive(&mock, &server, "root-input");
        result.unwrap();
        let (snapshots, _) = crate::telemetry::agents_api_usage_fixture(&lines);
        let row = &snapshots.last().unwrap().1;
        assert_eq!(row.total_tokens, expected);
        assert_eq!(row.cached_input_tokens, expected);
        assert_eq!(
            matches!(row.usage_source, crate::telemetry::UsageSource::Unavailable),
            expected.is_none()
        );
        assert_eq!(
            mock.count("GET", "session/turns/turn_root"),
            if expected.is_none() {
                USAGE_TERMINAL_READS
            } else {
                1
            }
        );
    }
}

#[test]
fn partial_token_details_are_never_invented_for_cost() {
    let (mock, server) = usage_completion_script(
        vec![root_usage_event(
            "agent.session.turn.completed",
            Value::Null,
        )],
        vec![json!({"status":"completed","usage":{"input_tokens":70,"output_tokens":4}})],
    );
    let (result, lines) = run_drive(&mock, &server, "root-input");
    result.unwrap();
    let (snapshots, delta) = crate::telemetry::agents_api_usage_fixture(&lines);
    let row = &snapshots.last().unwrap().1;
    assert_eq!(row.total_tokens, Some(74));
    assert_eq!(row.input_tokens, Some(70));
    assert_eq!(row.cached_input_tokens, None);
    assert_eq!(row.uncached_input_tokens, None);
    assert_eq!(row.output_tokens, Some(4));
    assert_eq!(delta, crate::token_consumption::TokenConsumption::default());
}

#[test]
fn periodic_read_uses_only_the_known_root_and_never_resends_input() {
    let mut script = Script::new(vec![]);
    script.turns = vec![
        json!({"status":"in_progress","usage":usage_counts(100,40,20)}),
        json!({"status":"in_progress","usage":null}),
        json!({"status":"in_progress","usage":usage_counts(100,40,20)}),
        json!({"status":"in_progress","usage":usage_counts(80,30,10)}),
    ]
    .into();
    let mock = Mock::start(script).expect("isolated loopback mock must bind");
    let gateway = mock.gateway();
    let mut translator = Translator::default();
    let mut out = Vec::new();
    report_usage_progress(&gateway, &mut translator, &mut out).unwrap();
    translator.root_turn = Some("turn_root".into());
    for _ in 0..4 {
        report_usage_progress(&gateway, &mut translator, &mut out).unwrap();
    }
    let lines: Vec<Value> = String::from_utf8(out)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(lines.len(), 2);
    assert_eq!(lines[0]["usage"]["input_tokens"], 100);
    assert_eq!(
        lines[1]["usage"]["input_tokens"], 80,
        "accounting corrections replace, not sum"
    );
    assert_eq!(mock.count("GET", "session/turns/turn_root"), 4);
    assert_eq!(mock.count("POST", "session/events"), 0);
}

#[test]
fn failure_retains_observed_terminal_spend_without_changing_the_verdict() {
    let (mock, server) = usage_completion_script(
        vec![root_usage_event(
            "agent.session.turn.failed",
            usage_counts(40, 5, 6),
        )],
        vec![json!({"status":"failed","usage":usage_counts(50,10,7)})],
    );
    let (result, mut lines) = run_drive(&mock, &server, "root-input");
    assert!(result.is_err());
    lines.push_str(&turn_failed_line("turn_failed", "failed"));
    let (snapshots, delta) = crate::telemetry::agents_api_usage_fixture(&lines);
    let row = &snapshots.last().unwrap().1;
    assert!(matches!(
        row.status,
        crate::telemetry::ModelCallStatus::Error
    ));
    assert_eq!(row.total_tokens, Some(57));
    assert_eq!(delta.input_tokens, 50);
    assert!(!lines.contains(r#""type":"turn.completed""#));
}

#[test]
fn transient_usage_read_error_is_bounded_and_then_recovers() {
    let mut script = Script::new(vec![vec![
        root_turn_created(),
        root_usage_event("agent.session.turn.completed", Value::Null),
    ]]);
    script.turn_statuses = [503, 200].into();
    script.turns = [
        json!({"code":"temporarily_unavailable"}),
        json!({"status":"completed","usage":usage_counts(12,2,3)}),
    ]
    .into();
    let server = FakeExecServer::new(false);
    script.connected = Some(server.record.clone());
    let mock = Mock::start(script).expect("isolated loopback mock must bind");
    let (result, lines) = run_drive(&mock, &server, "root-input");
    result.unwrap();
    let (snapshots, delta) = crate::telemetry::agents_api_usage_fixture(&lines);
    assert_eq!(snapshots.last().unwrap().1.total_tokens, Some(15));
    assert_eq!(delta.input_tokens, 12);
    assert_eq!(mock.count("GET", "session/turns/turn_root"), 2);
}

#[test]
fn contradictory_root_read_and_late_usage_do_not_create_other_cost_rows() {
    let (mock, server) = usage_completion_script(
        vec![root_usage_event(
            "agent.session.turn.completed",
            Value::Null,
        )],
        vec![
            json!({"id":"other","status":"completed","usage":usage_counts(9999,0,1)}),
            json!({"id":"turn_root","subagent_id":"child","status":"completed","usage":usage_counts(9999,0,2)}),
            json!({"id":"turn_root","subagent_id":null,"status":"completed","usage":usage_counts(10,0,3)}),
        ],
    );
    let (result, mut lines) = run_drive(&mock, &server, "root-input");
    result.unwrap();
    lines.push_str(&json!({"type":"agents_api.turn_usage","usage":{"input_tokens":99999,"cached_input_tokens":0,"output_tokens":5}}).to_string());
    lines.push('\n');
    lines.push_str(&json!({"type":"turn.completed","usage":{"input_tokens":99999,"cached_input_tokens":0,"output_tokens":5}}).to_string());
    let (snapshots, delta) = crate::telemetry::agents_api_usage_fixture(&lines);
    assert_eq!(snapshots.len(), 2);
    assert_eq!(snapshots.last().unwrap().1.total_tokens, Some(13));
    assert_eq!(delta.input_tokens, 10);
    assert_eq!(mock.count("GET", "session/turns/turn_root"), 3);
}

#[test]
fn malformed_counts_do_not_overflow_or_manufacture_a_cache_split() {
    assert!(codex_usage(&json!({"input_tokens":u64::MAX,"output_tokens":1})).is_none());
    assert!(codex_usage(&json!({"input_tokens":1,"output_tokens":2,"total_tokens":900})).is_none());
    let partial = codex_usage(&usage_counts(1, 2, 3)).expect("the valid components remain");
    assert_eq!(partial["total_tokens"], 4);
    assert!(partial.get("cached_input_tokens").is_none());
}

#[test]
fn killed_adapter_cancels_then_recovers_terminal_usage_without_changing_timeout() {
    use crate::telemetry::{
        ModelCallStatus, SessionOutcome, UsageSource, interrupted_agents_api_usage_fixture,
    };
    let mut script = Script::new(vec![]);
    script.turn_list = [json!({"has_more": false, "data": [
        {"id":"turn_sub", "subagent_id":"sub", "status":"completed", "usage":usage_counts(800, 700, 500)},
        {"id":"turn_root", "subagent_id":null, "status":"in_progress", "usage":null},
    ]})].into();
    script.turns = [json!({"id":"turn_root", "subagent_id":null, "status":"cancelled", "usage":usage_counts(140, 50, 25), "private_payload":"DO_NOT_REPORT"})].into();
    let mock = Mock::start(script).expect("isolated loopback mock must bind");
    let lines = concat!(
        r#"{"type":"agents_api.input_accepted"}"#,
        "\n",
        r#"{"type":"turn.started"}"#,
        "\n",
        r#"{"type":"agents_api.turn_usage","usage":{"input_tokens":100,"cached_input_tokens":30,"output_tokens":20}}"#
    );
    let (rows, legacy) =
        interrupted_agents_api_usage_fixture(&mock.gateway(), lines, SessionOutcome::Timeout);
    let last = &rows.last().unwrap().1;
    assert!(matches!(last.status, ModelCallStatus::Timeout));
    assert!(matches!(
        last.usage_source,
        UsageSource::ProviderReported | UsageSource::WorkerCalculated
    ));
    assert_eq!(last.model, "gpt-6.3-astra");
    assert_eq!(last.total_tokens, Some(165));
    assert_eq!(last.cached_input_tokens, Some(50));
    assert_eq!(legacy.unwrap().input_tokens, 140);
    assert_eq!(
        last.provider_usage_payload.as_ref().unwrap()["agents_api_interrupt_readback"],
        true
    );
    assert!(
        !serde_json::to_string(last)
            .unwrap()
            .contains("DO_NOT_REPORT")
    );
    assert!(
        rows.windows(2)
            .all(|pair| pair[0].0 < pair[1].0 && pair[0].1.id == pair[1].1.id)
    );
    let requests = mock.requests();
    assert_eq!(
        requests
            .iter()
            .map(|r| (r.method.as_str(), r.path.as_str()))
            .collect::<Vec<_>>(),
        [
            ("POST", "session/events"),
            ("GET", "session/turns"),
            ("GET", "session/turns/turn_root")
        ]
    );
    assert!(requests[0].body.contains("agent.session.input.cancel"));
    assert_eq!(input_sends(&mock).len(), 0);
}

#[test]
fn interrupted_usage_does_not_invent_final_counts_or_cache_splits() {
    use crate::telemetry::{
        ModelCallStatus, SessionOutcome, UsageSource, interrupted_agents_api_usage_fixture,
    };
    for (status, usage, expected_total, expected_cached, terminal) in [
        (
            "in_progress",
            usage_counts(25, 4, 7),
            Some(32),
            Some(4),
            false,
        ),
        (
            "cancelled",
            json!({"input_tokens":25,"output_tokens":7}),
            Some(32),
            None,
            true,
        ),
        ("cancelled", usage_counts(0, 0, 0), Some(0), Some(0), true),
        ("cancelled", Value::Null, None, None, false),
    ] {
        let mut script = Script::new(vec![]);
        script.turn_list = [json!({"has_more":false,"data":[{"id":"turn_root","subagent_id":null,"status":"in_progress"}]})].into();
        script.turns = [json!({"id":"turn_root","status":status,"usage":usage})].into();
        let mock = Mock::start(script).expect("isolated loopback mock must bind");
        let (rows, legacy) = interrupted_agents_api_usage_fixture(
            &mock.gateway(),
            r#"{"type":"agents_api.input_accepted"}"#,
            SessionOutcome::Cancelled,
        );
        let row = &rows.last().unwrap().1;
        assert!(matches!(row.status, ModelCallStatus::Cancelled));
        assert_eq!(row.total_tokens, expected_total);
        assert_eq!(row.cached_input_tokens, expected_cached);
        assert_eq!(legacy.is_some(), terminal && expected_cached.is_some());
        if !terminal {
            assert!(matches!(row.usage_source, UsageSource::Unavailable));
            if expected_total.is_some() {
                assert_eq!(
                    row.provider_usage_payload.as_ref().unwrap()["agents_api_terminal_observation"],
                    false
                );
            }
        }
        assert_eq!(input_sends(&mock).len(), 0);
    }
}

#[test]
fn interrupted_readback_requires_confirmed_input_and_an_unambiguous_root() {
    use crate::telemetry::{SessionOutcome, UsageSource, interrupted_agents_api_usage_fixture};
    for (lines, page, reads) in [
        ("", json!({"has_more":false,"data":[root("turn_root")]}), 0),
        (
            r#"{"type":"agents_api.input_accepted"}"#,
            json!({"has_more":true,"data":[root("turn_root")]}),
            1,
        ),
        (
            r#"{"type":"agents_api.input_accepted"}"#,
            json!({"has_more":false,"data":[root("one"),root("two")]}),
            1,
        ),
        (
            r#"{"type":"agents_api.input_accepted"}"#,
            json!({"has_more":false,"data":[{"subagent_id":null}]}),
            1,
        ),
    ] {
        let mut script = Script::new(vec![]);
        script.turn_list = [page].into();
        let mock = Mock::start(script).expect("isolated loopback mock must bind");
        let (rows, legacy) =
            interrupted_agents_api_usage_fixture(&mock.gateway(), lines, SessionOutcome::Timeout);
        assert!(legacy.is_none());
        assert!(matches!(
            rows.last().unwrap().1.usage_source,
            UsageSource::Unavailable
        ));
        assert_eq!(mock.requests().len(), reads + 1);
        assert_eq!(input_sends(&mock).len(), 0);
    }
}

#[test]
fn missing_or_conflicting_readback_retains_prior_progress_as_unconfirmed() {
    use crate::telemetry::{SessionOutcome, UsageSource, interrupted_agents_api_usage_fixture};
    for (status, turn) in [
        (404, json!({"error":"deleted"})),
        (
            200,
            json!({"id":"other_root","status":"cancelled","usage":usage_counts(99,0,1)}),
        ),
    ] {
        let mut script = Script::new(vec![]);
        script.turn_list = [json!({"has_more":false,"data":[root("turn_root")]})].into();
        script.turn_statuses = [status].into();
        script.turns = [turn].into();
        let mock = Mock::start(script).expect("isolated loopback mock must bind");
        let lines = concat!(
            r#"{"type":"agents_api.input_accepted"}"#,
            "\n",
            r#"{"type":"turn.started"}"#,
            "\n",
            r#"{"type":"agents_api.turn_usage","usage":{"input_tokens":11,"cached_input_tokens":2,"output_tokens":3}}"#
        );
        let (rows, legacy) =
            interrupted_agents_api_usage_fixture(&mock.gateway(), lines, SessionOutcome::Timeout);
        let row = &rows.last().unwrap().1;
        assert_eq!(row.total_tokens, Some(14));
        assert!(matches!(row.usage_source, UsageSource::Unavailable));
        assert_eq!(
            row.provider_usage_payload.as_ref().unwrap()["agents_api_terminal_observation"],
            false
        );
        assert!(legacy.is_none());
    }
}

#[test]
fn interruption_binds_the_confirmed_root_without_exposing_its_id() {
    use crate::telemetry::{SessionOutcome, UsageSource, interrupted_agents_api_usage_fixture};
    let input = root_binding_line("agents_api.input_accepted", None);
    let root_marker = root_binding_line("turn.started", Some("turn_original"));
    assert!(!root_marker.contains("turn_original"));
    assert_eq!(
        serde_json::from_str::<Value>(&root_marker).unwrap()["root_turn_sha256"],
        root_turn_binding("turn_original").unwrap()
    );
    let lines = format!(
        "{input}\n{root_marker}\n{{\"type\":\"agents_api.turn_usage\",\"usage\":{{\"input_tokens\":10,\"cached_input_tokens\":2,\"output_tokens\":3}}}}"
    );
    for (listed, expected_reads, valid) in
        [("turn_original", 3, true), ("turn_replacement", 2, false)]
    {
        let mut script = Script::new(vec![]);
        script.turn_list = [json!({"has_more":false,"data":[root(listed)]})].into();
        script.turns =
            [json!({"id":listed,"status":"cancelled","usage":usage_counts(20,4,5)})].into();
        let mock = Mock::start(script).expect("isolated loopback mock must bind");
        let (rows, legacy) =
            interrupted_agents_api_usage_fixture(&mock.gateway(), &lines, SessionOutcome::Timeout);
        let row = &rows.last().unwrap().1;
        assert_eq!(mock.requests().len(), expected_reads);
        assert_eq!(input_sends(&mock).len(), 0);
        assert_eq!(row.total_tokens, Some(if valid { 25 } else { 13 }));
        assert_eq!(legacy.is_some(), valid);
        if !valid {
            assert!(matches!(row.usage_source, UsageSource::Unavailable));
            assert_eq!(
                row.provider_usage_payload.as_ref().unwrap()["agents_api_terminal_observation"],
                false
            );
        }
        assert!(
            !serde_json::to_string(row)
                .unwrap()
                .contains("root_turn_sha256"),
            "opaque binding is worker-local"
        );
    }
}
