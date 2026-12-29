//! Calls to the RustGrid API made with a person's own API key.
//!
//! `rustgrid-agent api-key set` stores the key in the OS keychain (or the
//! private-file fallback), apart from the worker credential `login` stores.
//! `rustgrid-agent api <METHOD> <PATH>` then signs requests with it in this
//! process, so a Claude Code session can call RustGrid without the key ever
//! being pasted into the chat, exported in the shell, or printed.

use std::{
    io::{BufRead, IsTerminal, Read, Write},
    path::Path,
    time::Duration,
};

use anyhow::{Context, Result, bail};
use reqwest::{Method, blocking::Client, redirect::Policy};
use serde_json::Value;
use zeroize::Zeroizing;

use crate::{
    config::AppContext,
    credentials::CredentialStore,
    trace::redact::{redact, redact_truncated},
};

pub const NO_KEY_STORED: &str = "no RustGrid API key is stored on this computer. Ask the person to run `rustgrid-agent api-key set` in their own terminal; never ask for the key in the chat";

/// Longest error body echoed back, after redaction.
const MAX_ERROR_BODY: usize = 2_000;

pub fn store(context: &AppContext) -> Result<CredentialStore> {
    CredentialStore::personal(&context.api_url, &context.installation_id)
}

/// Reads a key from stdin and stores it. A terminal gets a prompt and the
/// key is not echoed.
pub fn set_key(context: &AppContext) -> Result<()> {
    let stdin = std::io::stdin();
    let key = if stdin.is_terminal() {
        prompt_hidden("Paste your RustGrid API key, then press Enter: ")?
    } else {
        let mut key = Zeroizing::new(String::new());
        stdin
            .lock()
            .read_to_string(&mut key)
            .context("could not read the API key from stdin")?;
        key
    };
    save(context, validate_key(&key)?)
}

/// Whether `rustgrid-agent api` has a key to sign with. Any problem reading
/// the store counts as no key.
pub fn has_key(context: &AppContext) -> bool {
    matches!(
        store(context).and_then(|store| store.load()),
        Ok((Some(_), _))
    )
}

/// Asks for the key once during `trace install`, so linked sessions can call
/// RustGrid without a separate setup step. Skipped when a key is stored, when
/// there is no terminal to ask in, or when the person presses Enter.
pub fn offer_to_store_key(context: &AppContext) -> Result<()> {
    if has_key(context) || !std::io::stdin().is_terminal() {
        return Ok(());
    }
    println!(
        "\nClaude Code sessions call RustGrid with your API key through `rustgrid-agent api`, so it never has to be pasted into a chat."
    );
    let key = prompt_hidden("Paste your RustGrid API key (or press Enter to skip): ")?;
    if key.trim().is_empty() {
        println!("Skipped. Run `rustgrid-agent api-key set` when you want to add it.");
        return Ok(());
    }
    save(context, validate_key(&key)?)
}

fn save(context: &AppContext, key: &str) -> Result<()> {
    let source = store(context)?.save(key)?;
    println!(
        "Stored your RustGrid API key ({}). Claude Code sessions can now call RustGrid with `rustgrid-agent api`.",
        source.as_str()
    );
    Ok(())
}

fn prompt_hidden(prompt: &str) -> Result<Zeroizing<String>> {
    eprint!("{prompt}");
    std::io::stderr().flush().ok();
    let key = read_line_without_echo()?;
    eprintln!();
    Ok(key)
}

pub fn remove_key(context: &AppContext) -> Result<()> {
    store(context)?.delete()?;
    println!("Removed your RustGrid API key from this computer.");
    Ok(())
}

pub fn key_status(context: &AppContext) -> Result<()> {
    match store(context)?.load()? {
        (Some(_), source) => println!("A RustGrid API key is stored ({}).", source.as_str()),
        (None, _) => println!(
            "No RustGrid API key is stored. Run `rustgrid-agent api-key set` and paste it there, not in a Claude Code chat."
        ),
    }
    Ok(())
}

fn validate_key(raw: &str) -> Result<&str> {
    let key = raw.trim();
    if key.is_empty() {
        bail!("no API key was given");
    }
    if key.chars().any(char::is_whitespace) {
        bail!("the API key must be a single line without spaces");
    }
    Ok(key)
}

/// Preserve HTTP classification without forwarding backend error text to MCP.
#[derive(Debug)]
pub(crate) struct ApiRejection(
    pub reqwest::StatusCode,
    pub String,
    pub Option<&'static str>,
);

pub(crate) const SAFE_ERROR_CODES: [&str; 14] = [
    "ticket_blocked",
    "architecture_approval_pending",
    "worker_not_yours",
    "hosted_worker_not_claimable",
    "agent_worker_not_found",
    "agent_worker_upgrade_required",
    "starting_point_not_supported",
    "starting_branch_is_default",
    "starting_branch_is_fork",
    "starting_branch_not_owned",
    "invalid_starting_patch",
    "repository_not_linked",
    "default_branch_unknown",
    "ai_provider_not_configured",
];

fn safe_error_code(text: &str) -> Option<&'static str> {
    if text.len() > 65536 {
        return None;
    }
    let body: Value = serde_json::from_str(text).ok()?;
    let code = body["error"]["code"]
        .as_str()
        .or_else(|| body["code"].as_str())?;
    // Refusal codes that `POST /tickets/{id}/agent-runs` can return (RustGrid
    // ticket-service run_starts, agents and verification_target, and the
    // route docs). Every MCP call shares this list. Only the code is shown;
    // messages and `details` can name blockers or branches.
    SAFE_ERROR_CODES.into_iter().find(|known| *known == code)
}

#[test]
fn response_codes_are_allowlisted() {
    assert_eq!(
        safe_error_code(r#"{"error":{"code":"worker_not_yours","message":"secret"}}"#),
        Some("worker_not_yours")
    );
    assert_eq!(
        safe_error_code(r#"{"code":"agent_worker_upgrade_required"}"#),
        Some("agent_worker_upgrade_required")
    );
    assert_eq!(safe_error_code(r#"{"code":"private"}"#), None);
    assert_eq!(safe_error_code("worker_not_yours"), None);
}

impl std::fmt::Display for ApiRejection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.1)
    }
}
impl std::error::Error for ApiRejection {}

pub struct ApiRequest<'a> {
    pub method: &'a str,
    pub path: &'a str,
    /// A JSON body file, or `-` for stdin.
    pub input: Option<&'a Path>,
    pub idempotency_key: Option<&'a str>,
    /// An `If-Match` value sent as given, such as an `ETag` printed by
    /// `--show-etag`.
    pub if_match: Option<&'a str>,
    /// A path read first; its `ETag` is sent as `If-Match`.
    pub if_match_from: Option<&'a str>,
    /// Print the response `ETag` on stderr.
    pub show_etag: bool,
}

/// A successful response: the redacted body and the version RustGrid
/// returned for the resource, if any.
#[derive(Debug)]
struct ApiResponse {
    body: String,
    etag: Option<String>,
}

/// A non-printing, read-only path for the local MCP adapter.
pub(crate) fn read_json(context: &AppContext, path: &str) -> Result<(Value, Option<String>)> {
    let (key, _) = store(context)?.load()?;
    let key = Zeroizing::new(key.context(NO_KEY_STORED)?);
    let request = ApiRequest {
        method: "GET",
        path,
        input: None,
        idempotency_key: None,
        if_match: None,
        if_match_from: None,
        show_etag: false,
    };
    let response = send(&context.api_url, key.trim(), &request, None)?;
    Ok((serde_json::from_str(&response.body)?, response.etag))
}

/// Internal MCP requests use the same path restrictions, redaction and redirect policy as the CLI.
pub(crate) fn mcp_request(
    api_url: &str,
    key: &str,
    method: &str,
    path: &str,
    mutation: Option<(&Value, &str, Option<&str>)>,
) -> Result<(Value, Option<String>)> {
    let (body, idempotency_key, if_match) = match mutation {
        Some((body, id, etag))
            if matches!(method, "POST" | "PATCH" | "PUT" | "DELETE") && !id.is_empty() =>
        {
            (Some(body.clone()), Some(id), etag)
        }
        None if method == "GET" => (None, None, None),
        _ => bail!("unsupported MCP request"),
    };
    let request = ApiRequest {
        method,
        path,
        input: None,
        idempotency_key,
        if_match,
        if_match_from: None,
        show_etag: false,
    };
    let response = send(api_url, validate_key(key)?, &request, body)?;
    let value = if response.body.trim().is_empty() {
        Value::Null
    } else {
        serde_json::from_str(&response.body)?
    };
    Ok((value, response.etag))
}

/// Sends one request with the stored key and prints the response body.
pub fn call(context: &AppContext, request: ApiRequest<'_>) -> Result<()> {
    let key = match store(context)?.load()? {
        (Some(key), _) => Zeroizing::new(key),
        (None, _) => bail!("{NO_KEY_STORED}"),
    };
    let body = match request.input {
        Some(path) => Some(read_body(path)?),
        None => None,
    };
    let response = send(&context.api_url, key.trim(), &request, body)?;
    if request.show_etag {
        match &response.etag {
            Some(etag) => eprintln!("ETag: {etag}"),
            None => eprintln!("ETag: (none returned)"),
        }
    }
    println!("{}", response.body);
    Ok(())
}

fn send(
    api_url: &str,
    key: &str,
    request: &ApiRequest<'_>,
    body: Option<Value>,
) -> Result<ApiResponse> {
    let method = Method::from_bytes(request.method.to_ascii_uppercase().as_bytes())
        .with_context(|| format!("unknown HTTP method {}", request.method))?;
    let http = Client::builder()
        .timeout(Duration::from_secs(30))
        // A redirect could carry the key somewhere else.
        .redirect(Policy::none())
        .user_agent(concat!("rustgrid-agent/", env!("CARGO_PKG_VERSION")))
        .build()?;
    let if_match = match (request.if_match, request.if_match_from) {
        (Some(_), Some(_)) => bail!("give either --if-match or --if-match-from, not both"),
        (Some(etag), None) => {
            if etag.trim().is_empty() {
                bail!("--if-match needs the ETag to send, such as \"ticket:<id>:3\"");
            }
            Some(etag.trim().to_owned())
        }
        (None, Some(path)) => {
            let read = execute(&http, api_url, key, &Method::GET, path, None, None, None)?;
            let Some(etag) = read.etag else {
                bail!(
                    "GET {path} returned no ETag, so there is no version to send as If-Match; read a versioned resource, such as /tickets/ADD-1, or pass --if-match"
                );
            };
            Some(etag)
        }
        (None, None) => None,
    };
    execute(
        &http,
        api_url,
        key,
        &method,
        request.path,
        request.idempotency_key,
        if_match.as_deref(),
        body,
    )
}

#[allow(clippy::too_many_arguments)]
fn execute(
    http: &Client,
    api_url: &str,
    key: &str,
    method: &Method,
    path: &str,
    idempotency_key: Option<&str>,
    if_match: Option<&str>,
    body: Option<Value>,
) -> Result<ApiResponse> {
    let url = format!("{}/{}", api_url.trim_end_matches('/'), relative_path(path)?);
    let mut builder = http
        .request(method.clone(), &url)
        .bearer_auth(key)
        .header("Accept", "application/json");
    if !matches!(*method, Method::GET | Method::HEAD | Method::OPTIONS) {
        let idempotency_key = idempotency_key
            .map(str::to_owned)
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        builder = builder.header("Idempotency-Key", idempotency_key);
    }
    if let Some(if_match) = if_match {
        builder = builder.header("If-Match", if_match);
    }
    if let Some(body) = body {
        builder = builder.json(&body);
    }
    let response = builder
        .send()
        .with_context(|| format!("could not reach RustGrid for {method} {path}"))?;
    let status = response.status();
    let etag = response
        .headers()
        .get(reqwest::header::ETAG)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    let text = response
        .text()
        .context("could not read RustGrid's response")?;
    if !status.is_success() {
        let detail = redact_truncated(text.trim(), MAX_ERROR_BODY);
        let message = if status == reqwest::StatusCode::PRECONDITION_FAILED {
            format!(
                "conflict: the resource changed since it was read, so RustGrid refused {method} {path} ({status}). Re-read it, check the change still applies, and send it again with the new ETag: {detail}"
            )
        } else {
            format!("RustGrid answered {status} for {method} {path}: {detail}")
        };
        return Err(ApiRejection(status, message, safe_error_code(&text)).into());
    }
    Ok(ApiResponse {
        body: redacted_body(&text),
        etag,
    })
}

/// The request path relative to the API root. Only paths on the configured
/// RustGrid instance are accepted, so the key never leaves it.
fn relative_path(path: &str) -> Result<String> {
    let path = path.trim();
    if path.contains("://") || path.starts_with("//") || path.contains('\\') {
        bail!("give a path on the RustGrid API, such as /tickets/ADD-1, not a URL");
    }
    let path = path.trim_start_matches('/');
    let path = path.strip_prefix("api/v1/").unwrap_or(path);
    if path.is_empty() {
        bail!("give a path on the RustGrid API, such as /tickets/ADD-1");
    }
    let route = path.split(['?', '#']).next().unwrap_or_default();
    if route
        .split('/')
        .any(|segment| segment == ".." || segment == "." || segment.eq_ignore_ascii_case("%2e%2e"))
    {
        bail!("the API path must not contain . or .. segments");
    }
    Ok(path.to_owned())
}

fn read_body(path: &Path) -> Result<Value> {
    let text = if path == Path::new("-") {
        let mut text = String::new();
        std::io::stdin()
            .read_to_string(&mut text)
            .context("could not read the request body from stdin")?;
        text
    } else {
        std::fs::read_to_string(path)
            .with_context(|| format!("could not read {}", path.display()))?
    };
    serde_json::from_str(&text).context("the request body must be JSON")
}

/// The response body to print, redacted. A JSON body is redacted value by
/// value and printed again, so it stays valid JSON: redacting its text could
/// replace part of a string together with an escaped quote, such as a
/// `…_URL: \"…` in a comment. Every string goes through [`redact`], and the
/// rule keyed to a member's name (a `"password"` or `"access_token"`
/// member, see [`crate::trace::redact::is_secret_member_name`]) redacts
/// that member's value whole. Any other body is redacted as text.
fn redacted_body(text: &str) -> String {
    match serde_json::from_str::<Value>(text) {
        Ok(mut value) => {
            redact_value(&mut value);
            serde_json::to_string_pretty(&value).unwrap_or_else(|_| redact(text.trim_end()))
        }
        Err(_) => redact(text.trim_end()),
    }
}

fn redact_value(value: &mut Value) {
    match value {
        Value::String(text) => *text = redact(text),
        Value::Array(items) => items.iter_mut().for_each(redact_value),
        Value::Object(entries) => {
            let taken = std::mem::take(entries);
            for (key, mut item) in taken {
                // The quoted-pair rule, for members: a credential-named
                // member's string value goes whole, as `"name": "value"` does
                // in text. Numbers and booleans keep their type and value, as
                // the text rule leaves them: usage counts such as
                // `input_tokens` are telemetry, not credentials.
                if crate::trace::redact::is_secret_member_name(&key) && item.is_string() {
                    item = Value::String(crate::trace::redact::REDACTED.to_owned());
                } else {
                    redact_value(&mut item);
                }
                let name = unique_member_name(entries, redact(&key));
                entries.insert(name, item);
            }
        }
        Value::Null | Value::Bool(_) | Value::Number(_) => {}
    }
}

/// A redacted member name that does not replace a member already printed:
/// two names that redact to the same text keep both values, the later one
/// as `<name> (2)`, `<name> (3)` and so on.
fn unique_member_name(entries: &serde_json::Map<String, Value>, name: String) -> String {
    if !entries.contains_key(&name) {
        return name;
    }
    (2..)
        .map(|n| format!("{name} ({n})"))
        .find(|candidate| !entries.contains_key(candidate))
        .expect("an unused member name exists")
}

#[cfg(unix)]
fn read_line_without_echo() -> Result<Zeroizing<String>> {
    use std::os::fd::AsRawFd;
    let fd = std::io::stdin().as_raw_fd();
    // SAFETY: termios is plain data, filled by tcgetattr before it is used.
    let mut original: libc::termios = unsafe { std::mem::zeroed() };
    let echo_off = unsafe { libc::tcgetattr(fd, &mut original) } == 0 && {
        let mut silent = original;
        silent.c_lflag &= !libc::ECHO;
        silent.c_lflag |= libc::ECHONL;
        unsafe { libc::tcsetattr(fd, libc::TCSANOW, &silent) == 0 }
    };
    let mut line = Zeroizing::new(String::new());
    let read = std::io::stdin().lock().read_line(&mut line);
    if echo_off {
        unsafe { libc::tcsetattr(fd, libc::TCSANOW, &original) };
    }
    read.context("could not read the API key")?;
    Ok(line)
}

#[cfg(not(unix))]
fn read_line_without_echo() -> Result<Zeroizing<String>> {
    let mut line = Zeroizing::new(String::new());
    std::io::stdin()
        .lock()
        .read_line(&mut line)
        .context("could not read the API key")?;
    Ok(line)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::io::BufReader;
    use std::sync::mpsc;

    #[test]
    fn paths_stay_on_the_configured_api() {
        assert_eq!(relative_path("/tickets/ADD-1").unwrap(), "tickets/ADD-1");
        assert_eq!(relative_path("tickets/ADD-1").unwrap(), "tickets/ADD-1");
        assert_eq!(
            relative_path("/api/v1/tickets?status=open").unwrap(),
            "tickets?status=open"
        );
        for rejected in [
            "https://evil.example/tickets",
            "//evil.example/tickets",
            "/tickets/../../admin",
            "/tickets/%2E%2E/admin",
            "/",
            "",
        ] {
            assert!(relative_path(rejected).is_err(), "{rejected} was accepted");
        }
    }

    #[test]
    fn keys_must_be_one_token() {
        assert_eq!(validate_key("  rgk_abc\n").unwrap(), "rgk_abc");
        assert!(validate_key("\n").is_err());
        assert!(validate_key("rgk abc").is_err());
    }

    /// Answers one request with `(status, body)` and sends back the raw
    /// request head and body.
    pub(crate) fn server(status: u16, body: impl Into<String>) -> (String, mpsc::Receiver<String>) {
        replies(vec![(status, body.into(), None)])
    }

    /// Answers one request per `(status, body, etag)` reply, in order, and
    /// sends back each raw request head and body.
    pub(crate) fn replies(
        replies: Vec<(u16, String, Option<&'static str>)>,
    ) -> (String, mpsc::Receiver<String>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/api/v1", listener.local_addr().unwrap());
        let (sender, receiver) = mpsc::channel();
        std::thread::spawn(move || {
            for (status, body, etag) in replies {
                let (mut stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut head = String::new();
                let mut length = 0;
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        length = value.trim().parse().unwrap();
                    }
                    if line.trim().is_empty() {
                        break;
                    }
                    head.push_str(&line);
                }
                let mut request_body = vec![0; length];
                reader.read_exact(&mut request_body).unwrap();
                head.push_str(&String::from_utf8_lossy(&request_body));
                sender.send(head).unwrap();
                let etag = etag
                    .map(|etag| format!("ETag: {etag}\r\n"))
                    .unwrap_or_default();
                let reply = format!(
                    "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\n{etag}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream.write_all(reply.as_bytes()).unwrap();
            }
        });
        (url, receiver)
    }

    fn api_request<'a>(method: &'a str, path: &'a str) -> ApiRequest<'a> {
        ApiRequest {
            method,
            path,
            input: None,
            idempotency_key: None,
            if_match: None,
            if_match_from: None,
            show_etag: false,
        }
    }

    #[test]
    fn requests_are_signed_with_the_stored_key_and_mutations_get_an_idempotency_key() {
        let (url, requests) = server(201, r#"{"id":"c-1"}"#);
        let request = ApiRequest {
            idempotency_key: Some("retry-1"),
            ..api_request("post", "/tickets/ADD-1/comments")
        };
        let output = send(
            &url,
            "rgk_personal",
            &request,
            Some(serde_json::json!({"body": "hi"})),
        )
        .unwrap();
        let seen = requests.recv().unwrap().to_ascii_lowercase();
        assert!(
            seen.starts_with("post /api/v1/tickets/add-1/comments "),
            "{seen}"
        );
        assert!(seen.contains("authorization: bearer rgk_personal"));
        assert!(seen.contains("idempotency-key: retry-1"));
        assert!(seen.contains(r#"{"body":"hi"}"#));
        assert!(output.body.contains("\"id\": \"c-1\""));
    }

    #[test]
    fn reads_carry_no_idempotency_key() {
        let (url, requests) = server(200, "{}");
        let request = api_request("GET", "tickets/ADD-1");
        send(&url, "rgk_personal", &request, None).unwrap();
        let seen = requests.recv().unwrap().to_ascii_lowercase();
        assert!(!seen.contains("idempotency-key"), "{seen}");
        assert!(!seen.contains("if-match"), "{seen}");
    }

    #[test]
    fn responses_and_errors_are_redacted() {
        // Built at run time, like redaction_cases.json, so the repository's
        // secret scan never sees a credential-shaped literal.
        let leaked = format!("rgk_{}", "e".repeat(32));
        let (url, _requests) = server(
            200,
            format!(r#"{{"note":"rotate {leaked} soon","name":"ok"}}"#),
        );
        let request = api_request("GET", "/me");
        let output = send(&url, "k", &request, None).unwrap().body;
        assert!(!output.contains(&leaked), "{output}");
        assert!(output.contains("[REDACTED]"), "{output}");
        assert!(output.contains("\"name\": \"ok\""));

        let (url, _requests) = server(403, r#"{"error":"forbidden"}"#);
        let error = send(&url, "k", &request, None).unwrap_err().to_string();
        assert!(error.contains("403"), "{error}");
        assert!(error.contains("forbidden"), "{error}");
    }

    /// Redaction inside one JSON string never takes the string's closing or
    /// escaped quote with it: the printed body is still valid JSON.
    #[test]
    fn a_redacted_json_response_stays_valid_json() {
        let leaked = format!("rgk_{}", "e".repeat(32));
        let body = serde_json::json!({
            "items": [
                {"body": "the gate got no DATABASE_URL: \"migrations failed\". Fixed by setting it."},
                {"body": format!("rotate {leaked} soon"), "id": "c-2"}
            ]
        })
        .to_string();
        let (url, _requests) = server(200, body);
        let output = send(
            &url,
            "k",
            &api_request("GET", "/tickets/t-1/comments"),
            None,
        )
        .unwrap()
        .body;
        let printed: Value = serde_json::from_str(&output)
            .unwrap_or_else(|error| panic!("the printed body is not JSON ({error}): {output}"));
        assert!(!output.contains(&leaked), "{output}");
        assert_eq!(printed["items"][1]["id"], "c-2");
        assert!(
            printed["items"][1]["body"]
                .as_str()
                .unwrap()
                .contains("[REDACTED]"),
            "{output}"
        );
        assert!(
            printed["items"][0]["body"]
                .as_str()
                .unwrap()
                .ends_with("Fixed by setting it."),
            "{output}"
        );
    }

    /// API-shaped usage telemetry keeps its JSON types: counts and flags
    /// whose names contain "token" stay numbers and booleans, while a string
    /// credential beside them is still redacted.
    #[test]
    fn usage_counts_keep_their_types_beside_redacted_credentials() {
        let body = serde_json::json!({
            "items": [{
                "agent_run_id": "run-1",
                "model": "gpt-sol",
                "input_tokens": 1200,
                "cached_input_tokens": 300,
                "output_tokens": 450,
                "total_tokens": 1650,
                "cost_usd": 0.0421,
                "tokens_estimated": false,
                "secret_rotated": true,
                "access_token": "plain-credential"
            }],
            "totals": {"input_tokens": 1200, "total_tokens": 1650, "max_tokens": null}
        })
        .to_string();
        let printed: Value = serde_json::from_str(&redacted_body(&body)).unwrap();
        let usage = &printed["items"][0];
        for (field, count) in [
            ("input_tokens", 1200),
            ("cached_input_tokens", 300),
            ("output_tokens", 450),
            ("total_tokens", 1650),
        ] {
            assert!(usage[field].is_u64(), "{field} is not a number: {printed}");
            assert_eq!(usage[field], count, "{field}");
        }
        assert_eq!(usage["cost_usd"], 0.0421);
        assert_eq!(usage["tokens_estimated"], false);
        assert_eq!(usage["secret_rotated"], true);
        assert_eq!(usage["model"], "gpt-sol");
        assert_eq!(usage["access_token"], "[REDACTED]");
        assert_eq!(printed["totals"]["input_tokens"], 1200);
        assert_eq!(printed["totals"]["total_tokens"], 1650);
        assert!(printed["totals"]["max_tokens"].is_null());
        assert!(!printed.to_string().contains("plain-credential"));
    }

    /// Rules keyed to a member's name still apply to structured members,
    /// nested in objects and arrays, while ordinary fields stay intact.
    #[test]
    fn credential_named_members_are_redacted_wherever_they_sit() {
        // This is a deliberately synthetic test credential, not an account secret.
        let fixture = ["hunter", "2-plain"].concat();
        let body = serde_json::json!({
            "name": "ok",
            "password": fixture.as_str(),
            "count": 3,
            "settings": {"api_key": "plainvalue", "region": "lon1", "nested": {"client_secret": "12345"}},
            "items": [
                {"access_token": "abc", "id": "i-1"},
                {"private-key": "xyz", "id": "i-2", "tags": ["a", "b"]}
            ]
        })
        .to_string();
        let printed: Value = serde_json::from_str(&redacted_body(&body)).unwrap();
        for secret in [
            &printed["password"],
            &printed["settings"]["api_key"],
            &printed["settings"]["nested"]["client_secret"],
            &printed["items"][0]["access_token"],
            &printed["items"][1]["private-key"],
        ] {
            assert_eq!(secret, "[REDACTED]", "{printed}");
        }
        assert_eq!(printed["name"], "ok");
        assert_eq!(printed["count"], 3);
        assert_eq!(printed["settings"]["region"], "lon1");
        assert_eq!(printed["items"][0]["id"], "i-1");
        assert_eq!(printed["items"][1]["tags"], serde_json::json!(["a", "b"]));
        let rendered = printed.to_string();
        for leaked in [fixture.as_str(), "plainvalue", "12345", "\"abc\"", "xyz"] {
            assert!(!rendered.contains(leaked), "{leaked} in {rendered}");
        }
    }

    /// Two member names that redact to the same text both survive, in a
    /// fixed order, instead of one silently replacing the other.
    #[test]
    fn member_names_that_redact_alike_never_overwrite_each_other() {
        let first = format!("rgk_{}", "a".repeat(32));
        let second = format!("rgk_{}", "b".repeat(32));
        let body = format!(r#"{{"{first}": "one", "{second}": "two", "[REDACTED] (2)": "three"}}"#);
        let output = redacted_body(&body);
        let printed: serde_json::Map<String, Value> = serde_json::from_str(&output).unwrap();
        assert!(
            !output.contains(&first) && !output.contains(&second),
            "{output}"
        );
        assert_eq!(printed.len(), 3, "{output}");
        let mut values = printed
            .values()
            .map(|v| v.as_str().unwrap())
            .collect::<Vec<_>>();
        values.sort_unstable();
        assert_eq!(values, ["one", "three", "two"], "{output}");
        assert_eq!(redacted_body(&body), output, "deterministic");
    }

    #[test]
    fn if_match_is_sent_unchanged_and_the_etag_is_returned() {
        let (url, requests) = replies(vec![(200, "{}".to_owned(), Some(r#""ticket:t-1:4""#))]);
        let request = ApiRequest {
            if_match: Some(r#""ticket:t-1:3""#),
            ..api_request("PATCH", "/tickets/t-1")
        };
        let response = send(&url, "k", &request, Some(serde_json::json!({}))).unwrap();
        let seen = requests.recv().unwrap();
        assert!(seen.contains("if-match: \"ticket:t-1:3\"\r\n"), "{seen}");
        assert_eq!(response.etag.as_deref(), Some(r#""ticket:t-1:4""#));
    }

    #[test]
    fn if_match_from_reads_the_resource_first_and_sends_its_etag() {
        let (url, requests) = replies(vec![
            (200, r#"{"id":"t-1"}"#.to_owned(), Some(r#""ticket:t-1:7""#)),
            (
                200,
                r#"{"assignee":"me"}"#.to_owned(),
                Some(r#""ticket:t-1:8""#),
            ),
        ]);
        let request = ApiRequest {
            if_match_from: Some("/api/v1/tickets/t-1"),
            ..api_request("POST", "/tickets/t-1/assign")
        };
        let response = send(
            &url,
            "rgk_personal",
            &request,
            Some(serde_json::json!({"assignee_id": "me"})),
        )
        .unwrap();
        let read = requests.recv().unwrap();
        assert!(read.starts_with("GET /api/v1/tickets/t-1 "), "{read}");
        assert!(
            read.contains("authorization: Bearer rgk_personal"),
            "{read}"
        );
        assert!(!read.to_ascii_lowercase().contains("if-match"), "{read}");
        let update = requests.recv().unwrap();
        assert!(
            update.starts_with("POST /api/v1/tickets/t-1/assign "),
            "{update}"
        );
        assert!(
            update.contains("if-match: \"ticket:t-1:7\"\r\n"),
            "{update}"
        );
        assert!(
            update.contains("authorization: Bearer rgk_personal"),
            "{update}"
        );
        assert!(update.contains("idempotency-key: "), "{update}");
        assert_eq!(response.etag.as_deref(), Some(r#""ticket:t-1:8""#));
        assert!(response.body.contains("\"assignee\": \"me\""));
    }

    #[test]
    fn if_match_from_without_an_etag_stops_before_the_update() {
        let (url, requests) = replies(vec![(200, "{}".to_owned(), None)]);
        let request = ApiRequest {
            if_match_from: Some("/tickets/t-1"),
            ..api_request("PATCH", "/tickets/t-1")
        };
        let error = send(&url, "k", &request, None).unwrap_err().to_string();
        assert!(error.contains("returned no ETag"), "{error}");
        assert!(requests.recv().unwrap().starts_with("GET "));
        assert!(
            requests.recv_timeout(Duration::from_millis(200)).is_err(),
            "the update was sent"
        );
    }

    #[test]
    fn if_match_from_stays_on_the_configured_api_and_excludes_if_match() {
        let request = ApiRequest {
            if_match_from: Some("https://evil.example/tickets/t-1"),
            ..api_request("PATCH", "/tickets/t-1")
        };
        let error = send("http://127.0.0.1:9/api/v1", "k", &request, None)
            .unwrap_err()
            .to_string();
        assert!(error.contains("not a URL"), "{error}");

        let request = ApiRequest {
            if_match: Some("\"ticket:t-1:1\""),
            if_match_from: Some("/tickets/t-1"),
            ..api_request("PATCH", "/tickets/t-1")
        };
        let error = send("http://127.0.0.1:9/api/v1", "k", &request, None)
            .unwrap_err()
            .to_string();
        assert!(error.contains("not both"), "{error}");
    }

    #[test]
    fn a_stale_version_is_reported_as_a_conflict_and_stays_redacted() {
        let leaked = format!("rgk_{}", "f".repeat(32));
        let (url, requests) = replies(vec![(
            412,
            format!(r#"{{"code":"precondition_failed","hint":"{leaked}"}}"#),
            None,
        )]);
        let request = ApiRequest {
            if_match: Some("\"ticket:t-1:2\""),
            ..api_request("PATCH", "/tickets/t-1")
        };
        let error = send(&url, "k", &request, Some(serde_json::json!({})))
            .unwrap_err()
            .to_string();
        assert!(error.starts_with("conflict: "), "{error}");
        assert!(error.contains("changed since it was read"), "{error}");
        assert!(error.contains("Re-read it"), "{error}");
        assert!(!error.contains(&leaked), "{error}");
        requests.recv().unwrap();
        assert!(
            requests.recv_timeout(Duration::from_millis(200)).is_err(),
            "the conflict was retried"
        );
    }
}
