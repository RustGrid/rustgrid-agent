//! Traces Claude Code sessions run in a person's IDE onto RustGrid tickets.
//!
//! Claude Code hooks, installed through managed settings, call
//! `rustgrid-agent trace hook <event>` with the hook's JSON on stdin. A hook
//! only records what it was told and returns at once; a detached
//! `rustgrid-agent trace flush` then reads the session transcript from where it
//! last stopped, redacts it, and reports it to the session's interactive run.
//!
//! A session must be linked to a ticket with `/rustgrid-link ADD-354` before
//! Claude sees a prompt; until then `UserPromptSubmit` blocks the prompt. Every
//! new conversation (`SessionStart` from startup or `/clear`) starts unlinked,
//! even on a branch that names a ticket; a resumed or compacted one keeps its
//! link.
//! RustGrid being unreachable never blocks: data waits on disk and is retried.
//! In a project at autonomy level L1, a prompt takes up the cycle a person
//! opened on the run, and the flush reports its turn on it; see [`cycle`].
//! There it fails closed instead: a level that cannot be read holds the
//! prompt of a session not known to be below L1, and while a cycle's turn
//! runs, `PreToolUse` holds writes outside the declared action.

pub mod architecture;
pub mod cycle;
pub mod install;
pub mod redact;
pub mod ticket;
pub mod transcript;
pub mod updates;

use std::{
    fs::{self, File, OpenOptions},
    io::{Read, Seek, SeekFrom, Write},
    os::unix::{fs::OpenOptionsExt, io::AsRawFd, process::CommandExt},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::LazyLock,
    time::Duration,
};

use anyhow::{Context, Result, bail};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{
    api::{self, InteractiveRun, RustGridClient},
    config::AppContext,
    lifecycle::StepStatus,
    telemetry::{
        CaptureGranularity, ExecutionSnapshot, ExecutionStatus, ModelCallSnapshot, ModelCallStatus,
        TelemetryBatch, TelemetryEvent, TelemetryPayload, UsageSource, now_rfc3339, stable_uuid,
    },
};
use transcript::{TraceItem, TranslatorState};

const AGENT_NAME: &str = "Claude Code (IDE)";
/// How long a person waits for `/rustgrid-link` to answer.
const LINK_TIMEOUT: Duration = Duration::from_secs(8);
/// The prompt hook has 15 seconds. Linking and loading the ticket's content
/// share 12 of them; each content request gets at most this long.
const LINK_CONTENT_BUDGET: Duration = Duration::from_secs(12);
const LINK_CONTENT_TIMEOUT: Duration = Duration::from_secs(3);
/// Lines read per flush pass before saving progress.
const LINES_PER_SAVE: usize = 25;
/// A waiting session in the same folder as a session that just started is
/// treated as left behind after this long: the IDE's "new conversation"
/// button starts a session without ending the previous one.
const LEFT_IN_SAME_FOLDER: Duration = Duration::from_secs(30);
/// Any other session counts as left behind after this long without activity,
/// even if a turn looks unfinished (an interrupted turn never reports Stop).
const LEFT_ANYWHERE: Duration = Duration::from_secs(30 * 60);
/// Ended sessions whose run never closed are retried for this long.
const GIVE_UP_RETRYING: Duration = Duration::from_secs(7 * 24 * 60 * 60);

static LINK_COMMAND: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^\s*/?rustgrid-link\s+([a-z][a-z0-9]{1,9}-[0-9]+)\s*$")
        .expect("link command regex must compile")
});
/// Context an IDE adds around what the person typed, such as
/// `<ide_opened_file>…</ide_opened_file>` or `<ide_selection>…</ide_selection>`.
static IDE_CONTEXT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?s)<ide_[a-z_]+>.*?</ide_[a-z_]+>").expect("IDE context regex must compile")
});
static BRANCH_TICKET: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:^|[/_-])([a-z][a-z0-9]{1,9}-[0-9]+)(?:$|[/_-])")
        .expect("branch ticket regex must compile")
});

/// What Claude Code passes every hook on stdin.
#[derive(Debug, Default, Deserialize)]
pub struct HookInput {
    pub session_id: String,
    #[serde(default)]
    pub transcript_path: Option<PathBuf>,
    #[serde(default)]
    pub cwd: Option<PathBuf>,
    #[serde(default)]
    pub prompt: Option<String>,
    /// Why `SessionStart` fired: `startup`, `resume`, `clear` or `compact`.
    #[serde(default)]
    pub source: Option<String>,
    /// `PreToolUse`: the tool Claude is about to run.
    #[serde(default)]
    pub tool_name: Option<String>,
    /// `PreToolUse`: the arguments of the tool Claude is about to run.
    #[serde(default)]
    pub tool_input: Option<Value>,
}

/// What a hook tells Claude Code.
#[derive(Debug, PartialEq, Eq)]
pub enum HookOutcome {
    Continue,
    /// Exit code 0 with this text on stdout, which Claude Code adds to the
    /// prompt's context, so Claude can tell the person what happened.
    Context(String),
    /// Exit code 2: the prompt is not sent and the reason is shown.
    Block(String),
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
struct LinkedTicket {
    key: String,
    id: Option<String>,
    title: Option<String>,
    /// Taken from the branch name and not yet confirmed by RustGrid. Only
    /// session state written by older versions has such a ticket.
    #[serde(default)]
    unconfirmed: bool,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
struct Session {
    session_id: String,
    transcript_path: Option<PathBuf>,
    cwd: Option<PathBuf>,
    repository: Option<String>,
    branch: Option<String>,
    /// The branch the run records in RustGrid, as a link or flush last saw
    /// it. A session on another branch reports it to the run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reported_branch: Option<String>,
    start_sha: Option<String>,
    claude_code_version: Option<String>,
    ticket: Option<LinkedTicket>,
    /// Why the branch did not link, shown when a prompt is blocked.
    link_problem: Option<String>,
    run_id: Option<String>,
    /// A run to end once the transcript up to the relink is reported.
    #[serde(default)]
    previous_run: Option<PreviousRun>,
    #[serde(default)]
    offset: u64,
    #[serde(default)]
    translator: TranslatorState,
    #[serde(default)]
    turn: u32,
    #[serde(default)]
    calls: u32,
    #[serde(default)]
    totals: Totals,
    #[serde(default)]
    execution_reported: bool,
    #[serde(default)]
    pull_requests: Vec<String>,
    #[serde(default)]
    ended: bool,
    #[serde(default)]
    finalized: bool,
    /// Turns Claude Code reported ending (Stop and SessionEnd hooks), and how
    /// many of them a flush has closed with their final reply.
    #[serde(default)]
    stops: u64,
    #[serde(default)]
    stops_handled: u64,
    /// Prompts sent to Claude. More prompts than stops means a turn is running.
    #[serde(default)]
    prompts: u64,
    /// How many times the run was reopened after it ended, so the reopened
    /// execution gets its own telemetry.
    #[serde(default)]
    generation: u32,
    /// Pull requests the run had when a pull request last ended it. A reopened
    /// run ends again only when it opens another one.
    #[serde(default)]
    pull_requests_ended: usize,
    /// A run RustGrid refused this worker's writes to, because a different
    /// sign-in started it. Its uploads stop; `trace status` explains why.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    refused_run: Option<String>,
    /// A run whose telemetry RustGrid refused. Its prompts, replies and
    /// summary are still uploaded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    telemetry_refused_run: Option<String>,
    /// Where the last check of the run's updates stopped.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    updates_cursor: Option<String>,
    /// The project's architecture version the person was last told about.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    announced_architecture_version: Option<i32>,
    /// The last check could not reach RustGrid, and the person was told.
    #[serde(default)]
    updates_unreachable: bool,
    /// Changes `trace check` found, which Claude hears about with the next
    /// prompt.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pending_updates: Vec<String>,
    /// Escalation id to the status this session was given or told about;
    /// `None` until the link (or, for older links, the first check) sets it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    known_escalations: Option<std::collections::BTreeMap<String, String>>,
    /// When the link was given only the newest decided escalations: the
    /// oldest decision time among them. Earlier decisions are not news.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    decided_before: Option<String>,
    /// Linked by an earlier version with a full list of decisions that carry
    /// no times: the cutoff is taken from RustGrid's times for the decisions
    /// the link had, on the first check.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    decided_before_pending: bool,
    /// Comment id to the `updated_at` this session last saw it with; `None`
    /// until the link (or, for older links, the first check) sets it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    known_comments: Option<std::collections::BTreeMap<String, String>>,
    /// When the session linked: comments last written before then are the
    /// ticket's history, not steering, and are not told.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    comments_since: Option<String>,
    /// L1 cycles a person opened on the run whose action a prompt declared,
    /// until they are handed back (see [`cycle`]).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    cycles: Vec<cycle::Cycle>,
    /// The project of the linked ticket, read once to check its autonomy
    /// level on each prompt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    project_id: Option<String>,
    /// The signed-in person's user id, read once; an L1 cycle is taken up
    /// only when this person instructed it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    person_id: Option<String>,
    /// Whether the project's autonomy level was last read as L1; `None`
    /// until it was read. A level that cannot be read holds the prompt of a
    /// session not known to be below L1, instead of letting it through.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    l1: Option<bool>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
struct PreviousRun {
    run_id: String,
    start_sha: Option<String>,
    pull_requests: Vec<String>,
    /// Transcript bytes before the relink belong to this run.
    until_offset: u64,
    /// The run's reopen count when the session relinked away from it.
    #[serde(default)]
    generation: u32,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
struct Totals {
    input: u64,
    cached: u64,
    uncached: u64,
    output: u64,
}

/// `~/.rustgrid/trace`, private to the person.
fn trace_dir() -> Result<PathBuf> {
    let home = std::env::var_os("HOME").context("HOME is not set")?;
    let dir = PathBuf::from(home).join(".rustgrid").join("trace");
    fs::create_dir_all(&dir)?;
    let mut permissions = fs::metadata(&dir)?.permissions();
    std::os::unix::fs::PermissionsExt::set_mode(&mut permissions, 0o700);
    fs::set_permissions(&dir, permissions)?;
    Ok(dir)
}

fn valid_session_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
}

impl Session {
    fn path(dir: &Path, session_id: &str) -> PathBuf {
        dir.join(format!("{session_id}.json"))
    }

    fn load(dir: &Path, session_id: &str) -> Result<Self> {
        match fs::read_to_string(Self::path(dir, session_id)) {
            Ok(text) => Ok(serde_json::from_str(&text)?),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Self {
                session_id: session_id.to_owned(),
                ..Self::default()
            }),
            Err(error) => Err(error.into()),
        }
    }

    /// Marks that an L1 cycle's turn is being carried out, for the
    /// `PreToolUse` gate to hold calls when the session file cannot be read.
    fn gate_marker(dir: &Path, session_id: &str) -> PathBuf {
        dir.join(format!("{session_id}.l1-turn"))
    }

    fn save(&self, dir: &Path) -> Result<()> {
        // The marker is written before a gating session and removed after
        // one that no longer gates, so it is never missing while one is.
        let marker = Self::gate_marker(dir, &self.session_id);
        let gating = cycle::gating(&self.cycles);
        if gating {
            fs::write(&marker, b"")?;
        }
        let path = Self::path(dir, &self.session_id);
        let temporary = path.with_extension("json.tmp");
        let mut file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .mode(0o600)
            .open(&temporary)?;
        file.write_all(&serde_json::to_vec(self)?)?;
        file.sync_all()?;
        fs::rename(temporary, path)?;
        if !gating {
            match fs::remove_file(&marker) {
                Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                    return Err(error.into());
                }
                _ => {}
            }
        }
        Ok(())
    }
}

/// An exclusive lock on one session's state, held while it is changed and
/// released when the file closes.
struct SessionLock {
    _file: File,
}

impl SessionLock {
    fn acquire(dir: &Path, session_id: &str, name: &str, wait: bool) -> Result<Option<Self>> {
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .mode(0o600)
            .open(dir.join(format!("{session_id}.{name}.lock")))?;
        let mut flags = libc::LOCK_EX;
        if !wait {
            flags |= libc::LOCK_NB;
        }
        // SAFETY: flock on a file descriptor this struct owns.
        if unsafe { libc::flock(file.as_raw_fd(), flags) } == 0 {
            Ok(Some(Self { _file: file }))
        } else {
            Ok(None)
        }
    }
}

fn git(cwd: &Path, args: &[&str]) -> Option<String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8(output.stdout).ok()?.trim().to_owned();
    (!text.is_empty()).then_some(text)
}

/// `PreToolUse`: blocks an edit to a protected path of the linked session's
/// architecture contract, and, while an L1 cycle's turn is carried out, a
/// write outside the class the cycle declared or a ticket comment other than
/// the one its instruction quotes ([`cycle::gate`]). It reads only local files,
/// takes no session lock and records nothing. Outside an L1 cycle's turn any
/// problem lets the call through, because tracing never holds up work;
/// during one, a session file that cannot be read holds every call.
fn guard_tool_use(dir: &Path, input: &HookInput) -> HookOutcome {
    let in_l1_turn = Session::gate_marker(dir, &input.session_id).exists();
    let session = Session::load(dir, &input.session_id)
        .ok()
        .filter(|_| !in_l1_turn || Session::path(dir, &input.session_id).exists());
    let Some(session) = session else {
        return if in_l1_turn {
            HookOutcome::Block(UNREADABLE_L1_SESSION.to_owned())
        } else {
            HookOutcome::Continue
        };
    };
    let protected_path = || -> Option<String> {
        let key = &session.ticket.as_ref()?.key;
        let cwd = input.cwd.as_deref().or(session.cwd.as_deref())?;
        let tool_input = input.tool_input.as_ref()?;
        let file = tool_input
            .get("file_path")
            .or_else(|| tool_input.get("notebook_path"))
            .and_then(Value::as_str)?;
        let path = repository_path(cwd, Path::new(file))?;
        let ticket_dir = ticket::context_dir(Some(cwd), key).ok()?;
        architecture::guard_edit(&ticket_dir, &path)
    };
    let held = || -> Option<String> {
        let cwd = input.cwd.as_deref().or(session.cwd.as_deref());
        let tree = |path: &str| repository_path(cwd?, Path::new(path));
        cycle::gate(
            &session.cycles,
            session.ticket.as_ref().map(|ticket| cycle::Ticket {
                id: ticket.id.as_deref(),
                key: &ticket.key,
            }),
            input.tool_name.as_deref().unwrap_or_default(),
            input.tool_input.as_ref(),
            &tree,
        )
    };
    protected_path()
        .or_else(held)
        .map_or(HookOutcome::Continue, HookOutcome::Block)
}

/// Why a tool call is held when an L1 cycle's turn is carried out and the
/// session file cannot be read.
const UNREADABLE_L1_SESSION: &str = "An L1 cycle's turn is being carried out in this session, and rustgrid-agent could not read the session's tracing state, so it cannot tell whether this call is within the declared action. It was held before it ran: do not retry it or work around it. Tell the user so plainly.";

/// `file` relative to the root of the repository `cwd` is in, with `/`
/// separators and `.` and `..` resolved; `None` outside the repository.
fn repository_path(cwd: &Path, file: &Path) -> Option<String> {
    use std::path::Component;
    let root = PathBuf::from(git(cwd, &["rev-parse", "--show-toplevel"])?);
    let absolute = if file.is_absolute() {
        file.to_path_buf()
    } else {
        cwd.join(file)
    };
    let mut normalized = PathBuf::new();
    for component in absolute.components() {
        match component {
            Component::ParentDir => {
                normalized.pop();
            }
            Component::CurDir => {}
            other => normalized.push(other),
        }
    }
    let relative = normalized
        .strip_prefix(&root)
        .map(Path::to_path_buf)
        .ok()
        .or_else(|| {
            // Git reports the resolved root (macOS `/tmp` is `/private/tmp`).
            // The file and its folders may not exist yet, so resolve the
            // nearest folder that does and keep the rest as written.
            let existing = normalized
                .ancestors()
                .find_map(|ancestor| Some((ancestor, ancestor.canonicalize().ok()?)))?;
            let rest = normalized.strip_prefix(existing.0).ok()?;
            existing
                .1
                .join(rest)
                .strip_prefix(root.canonicalize().ok()?)
                .map(Path::to_path_buf)
                .ok()
        })?;
    let parts = relative
        .components()
        .map(|component| component.as_os_str().to_str())
        .collect::<Option<Vec<_>>>()?;
    (!parts.is_empty()).then(|| parts.join("/"))
}

/// `owner/repo` from a GitHub-style remote URL.
fn repository_from_remote(remote: &str) -> Option<String> {
    let path = remote
        .trim_end_matches('/')
        .trim_end_matches(".git")
        .rsplit_once([':', '/'])
        .map(|(rest, name)| {
            let owner = rest.rsplit(['/', ':']).next().unwrap_or_default();
            format!("{owner}/{name}")
        })?;
    (!path.starts_with('/')).then_some(path)
}

/// What a prompt asks of `/rustgrid-link`, once IDE context is set aside.
#[derive(Debug, PartialEq, Eq)]
enum LinkRequest {
    Key(String),
    /// `/rustgrid-link` without a ticket key it can read.
    Unreadable,
}

fn link_request(prompt: &str) -> Option<LinkRequest> {
    let typed = IDE_CONTEXT.replace_all(prompt, "");
    if let Some(found) = LINK_COMMAND.captures(&typed) {
        return Some(LinkRequest::Key(found[1].to_ascii_uppercase()));
    }
    let typed = typed.trim_start();
    let command = typed.strip_prefix('/').unwrap_or(typed);
    command
        .strip_prefix("rustgrid-link")
        .is_some_and(|rest| rest.is_empty() || rest.starts_with(char::is_whitespace))
        .then_some(LinkRequest::Unreadable)
}

/// Ticket keys a branch name may carry, most specific first.
pub fn ticket_keys_in_branch(branch: &str) -> Vec<String> {
    let mut keys = Vec::new();
    let mut start = 0;
    while let Some(found) = BRANCH_TICKET.captures_at(branch, start) {
        let key = found[1].to_ascii_uppercase();
        if !keys.contains(&key) {
            keys.push(key);
        }
        start = found.get(1).map_or(branch.len(), |key| key.end());
    }
    keys
}

fn is_logged_in(config_path: &Path) -> bool {
    fs::read_to_string(config_path)
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .and_then(|config| {
            config
                .get("worker_id")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .is_some_and(|id| !id.is_empty())
}

fn start_body(session: &Session, key: &str) -> Value {
    json!({
        "ticket_key": key,
        "claude_session_id": session.session_id,
        "repository": session.repository,
        "branch": session.branch,
        "head_sha": session.start_sha,
        "claude_code_version": session.claude_code_version,
        "agent_version": env!("CARGO_PKG_VERSION"),
    })
}

/// Handles one Claude Code hook. Never fails the hook for a tracing problem:
/// only a missing ticket link or login, an L1 action RustGrid holds for a
/// person's confirmation, or an autonomy level that cannot be read for a
/// session that may be at L1, blocks a prompt.
pub fn hook(config_path: &Path, event: &str, input: HookInput) -> Result<HookOutcome> {
    hook_in(&trace_dir()?, config_path, event, input, true)
}

fn hook_in(
    dir: &Path,
    config_path: &Path,
    event: &str,
    input: HookInput,
    spawn: bool,
) -> Result<HookOutcome> {
    if !valid_session_id(&input.session_id) {
        bail!("Claude Code sent an invalid session id");
    }
    if event == "PreToolUse" {
        return Ok(guard_tool_use(dir, &input));
    }
    let dir = dir.to_path_buf();
    let _guard = SessionLock::acquire(&dir, &input.session_id, "state", true)?;
    let mut session = Session::load(&dir, &input.session_id)?;
    session.cycles.retain(|cycle| !cycle.closed);
    if input.transcript_path.is_some() {
        session.transcript_path = input.transcript_path.clone();
    }
    if input.cwd.is_some() {
        session.cwd = input.cwd.clone();
    }
    if session.start_sha.is_none()
        && let Some(cwd) = session.cwd.clone()
    {
        session.start_sha = git(&cwd, &["rev-parse", "HEAD"]);
        session.branch = git(&cwd, &["rev-parse", "--abbrev-ref", "HEAD"]);
        session.repository = git(&cwd, &["remote", "get-url", "origin"])
            .as_deref()
            .and_then(repository_from_remote);
    } else if let Some(cwd) = session.cwd.clone()
        && let Some(branch) = git(&cwd, &["rev-parse", "--abbrev-ref", "HEAD"])
    {
        // A checkout during the session reaches the run with the next flush.
        session.branch = Some(branch);
    }
    // A session that was ended (by the "new conversation" button heuristic,
    // or a resumed conversation) and is used again picks its run back up.
    if session.ended && matches!(event, "UserPromptSubmit" | "PostToolUse" | "Stop") {
        session.reopen();
    }

    let mut left_behind = Vec::new();
    let outcome = match event {
        "UserPromptSubmit" => {
            let prompt = input.prompt.as_deref().unwrap_or_default();
            let request = link_request(prompt);
            if request == Some(LinkRequest::Unreadable) {
                HookOutcome::Block(
                    "RustGrid did not find a ticket key to link. Use /rustgrid-link ADD-123."
                        .to_owned(),
                )
            } else if let Some(LinkRequest::Key(key)) = request {
                match link(config_path, &mut session, &key) {
                    Ok(linked) => {
                        if spawn && linked.attachments {
                            spawn_attachment_download(config_path, &linked.ticket_dir);
                        }
                        HookOutcome::Context(linked.context)
                    }
                    Err(problem) => HookOutcome::Block(problem),
                }
            } else if !is_logged_in(config_path) {
                HookOutcome::Block(
                    "RustGrid traces this session, but this computer is not signed in. Run `rustgrid-agent login`, then send your prompt again.".to_owned(),
                )
            } else if session.ticket.is_none() {
                HookOutcome::Block(match session.link_problem.as_deref() {
                    Some(problem) => format!("{problem} Link the ticket you are working on: /rustgrid-link ADD-123"),
                    None => "Link this session to the RustGrid ticket you are working on: /rustgrid-link ADD-123".to_owned(),
                })
            } else {
                match spawn
                    .then(|| prompt_cycle(config_path, &mut session))
                    .flatten()
                {
                    // The prompt waits for a person to decide in RustGrid.
                    Some(HookOutcome::Block(reason)) => HookOutcome::Block(reason),
                    cycle => {
                        session.prompts += 1;
                        // What the prompt declared on its cycle is kept even
                        // if checking for updates outlasts the hook.
                        session.save(&dir)?;
                        let texts: Vec<String> = [
                            match cycle {
                                Some(HookOutcome::Context(text)) => Some(text),
                                _ => None,
                            },
                            spawn
                                .then(|| prompt_updates(config_path, &mut session))
                                .flatten(),
                        ]
                        .into_iter()
                        .flatten()
                        .collect();
                        if texts.is_empty() {
                            HookOutcome::Continue
                        } else {
                            HookOutcome::Context(texts.join("\n\n"))
                        }
                    }
                }
            }
        }
        "SessionStart" => {
            if starts_new_conversation(input.source.as_deref()) {
                session.unlink();
            }
            if spawn {
                let _ = install::ensure_link_command();
            }
            left_behind = end_left_behind(&dir, &session);
            HookOutcome::Continue
        }
        "Stop" => {
            session.stops += 1;
            session.end_cycle_turns(false);
            HookOutcome::Continue
        }
        "SessionEnd" => {
            session.ended = true;
            session.stops += 1;
            session.end_cycle_turns(true);
            HookOutcome::Continue
        }
        _ => HookOutcome::Continue,
    };
    session.save(&dir)?;
    fs::write(dir.join(format!("{}.dirty", session.session_id)), b"")?;
    if spawn {
        spawn_flush(config_path, &session.session_id);
        for session_id in &left_behind {
            spawn_flush(config_path, session_id);
        }
    }
    Ok(outcome)
}

/// Checks the linked ticket for architect decisions, ticket changes and
/// steering comments before
/// the prompt reaches Claude; see [`updates`].
fn prompt_updates(config_path: &Path, session: &mut Session) -> Option<String> {
    let key = session.ticket.as_ref()?.key.clone();
    let dir = ticket::context_dir(session.cwd.as_deref(), &key).ok()?;
    let client = AppContext::load(config_path)
        .and_then(|context| RustGridClient::with_timeout(&context, updates::POLL_TIMEOUT));
    updates::on_prompt(client, session, &dir)
}

/// Takes up the L1 cycle a person opened on the run before the prompt
/// reaches Claude; see [`cycle::on_prompt`]. `None` outside L1. When this
/// computer cannot build its RustGrid client, the prompt of a session with a
/// run not known to be below L1 is held, as for a level that cannot be read.
fn prompt_cycle(config_path: &Path, session: &mut Session) -> Option<HookOutcome> {
    session.ticket.as_ref()?;
    let client = match AppContext::load(config_path)
        .and_then(|context| RustGridClient::with_timeout(&context, updates::POLL_TIMEOUT))
    {
        Ok(client) => client.with_single_attempts(),
        Err(error) => return cycle::level_unread(session, &error),
    };
    let transcript_len = session
        .transcript_path
        .as_deref()
        .and_then(|path| fs::metadata(path).ok())
        .map_or(0, |metadata| metadata.len());
    cycle::on_prompt(&client, session, transcript_len)
}

/// Whether `SessionStart` began a new conversation rather than continuing one.
/// Claude Code versions that send no source are treated as continuing, so a
/// resumed session is never unlinked by mistake.
fn starts_new_conversation(source: Option<&str>) -> bool {
    matches!(source, Some("startup" | "clear"))
}

impl Session {
    /// Ends the link to the session's ticket. Its open run is closed with the
    /// transcript written so far, as on a relink; the next prompt is blocked
    /// until `/rustgrid-link` links a ticket again.
    fn unlink(&mut self) {
        self.end_cycle_turns(true);
        match self.run_id.take() {
            Some(run_id) if !self.finalized => self.retire_run(run_id),
            _ => {}
        }
        if self.ticket.take().is_some() || self.link_problem.is_some() {
            // A flush still running for the old link must not restore it.
            self.generation += 1;
        }
        self.link_problem = None;
        self.reported_branch = None;
        self.execution_reported = false;
        self.ended = false;
        self.finalized = false;
        self.forget_updates();
    }

    /// Starts checking for updates afresh, as for a newly linked run.
    fn forget_updates(&mut self) {
        self.updates_cursor = None;
        self.announced_architecture_version = None;
        self.updates_unreachable = false;
        self.pending_updates.clear();
        self.known_escalations = None;
        self.decided_before = None;
        self.decided_before_pending = false;
        self.known_comments = None;
        self.comments_since = None;
        self.project_id = None;
        self.person_id = None;
        self.l1 = None;
    }

    /// Hands the session's run over to the flush to end once the transcript
    /// written so far is reported. Later changes are counted from HEAD.
    fn retire_run(&mut self, run_id: String) {
        // A held action has no turn in this session any more; RustGrid ends
        // its cycle with the run.
        self.cycles.retain(|cycle| !cycle.held);
        let until_offset = self
            .transcript_path
            .as_deref()
            .and_then(|path| fs::metadata(path).ok())
            .map_or(0, |metadata| metadata.len());
        self.previous_run = Some(PreviousRun {
            run_id,
            start_sha: self.start_sha.clone(),
            pull_requests: std::mem::take(&mut self.pull_requests),
            until_offset,
            generation: self.generation,
        });
        self.start_sha = self
            .cwd
            .as_deref()
            .and_then(|cwd| git(cwd, &["rev-parse", "HEAD"]))
            .or(self.start_sha.take());
    }

    /// Picks an ended session's run back up. If the run was already closed on
    /// RustGrid, the next flush starts it again, which reopens the same run.
    fn reopen(&mut self) {
        self.ended = false;
        if self.finalized {
            self.finalized = false;
            self.run_id = None;
            self.execution_reported = false;
            self.generation += 1;
        }
    }

    /// Whether this session was left without Claude Code reporting its end.
    fn left_behind(&self, started: &Session, idle: Duration) -> bool {
        if self.ended || self.run_id.is_none() {
            return false;
        }
        if idle >= LEFT_ANYWHERE {
            return true;
        }
        let turn_running = self.prompts > self.stops;
        let same_folder = self.cwd.is_some() && self.cwd == started.cwd;
        same_folder && !turn_running && idle >= LEFT_IN_SAME_FOLDER
    }

    /// Time since the session last did anything.
    fn idle(&self, dir: &Path) -> Duration {
        let modified = |path: &Path| fs::metadata(path).and_then(|meta| meta.modified()).ok();
        let last = [
            modified(&Self::path(dir, &self.session_id)),
            self.transcript_path.as_deref().and_then(modified),
        ]
        .into_iter()
        .flatten()
        .max();
        last.and_then(|time| time.elapsed().ok())
            .unwrap_or(Duration::ZERO)
    }
}

/// Ends the sessions a newly started one left behind, and returns them along
/// with ended sessions whose run never closed, so their flushes can run again.
fn end_left_behind(dir: &Path, started: &Session) -> Vec<String> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut pending = Vec::new();
    for entry in entries.filter_map(Result::ok) {
        let path = entry.path();
        if path.extension().is_none_or(|extension| extension != "json") {
            continue;
        }
        let Some(session_id) = path.file_stem().and_then(|stem| stem.to_str()) else {
            continue;
        };
        if session_id == started.session_id || !valid_session_id(session_id) {
            continue;
        }
        let Ok(Some(_guard)) = SessionLock::acquire(dir, session_id, "state", true) else {
            continue;
        };
        let Ok(mut session) = Session::load(dir, session_id) else {
            continue;
        };
        let idle = session.idle(dir);
        if session.ended && !session.finalized && session.run_id.is_some() {
            // RustGrid closes runs idle for two hours itself; stop retrying old ones.
            if idle < GIVE_UP_RETRYING {
                pending.push(session.session_id);
            }
        } else if session.left_behind(started, idle) {
            session.ended = true;
            session.stops += 1;
            session.end_cycle_turns(true);
            if session.save(dir).is_ok()
                && fs::write(dir.join(format!("{session_id}.dirty")), b"").is_ok()
            {
                pending.push(session.session_id);
            }
        }
    }
    pending
}

/// A linked ticket: the context Claude gets, and where its content is.
struct Linked {
    context: String,
    ticket_dir: PathBuf,
    /// Whether attachments are waiting to be downloaded.
    attachments: bool,
}

/// Links the session to a ticket now, while the person waits. On success,
/// returns the ticket's content as context for Claude; otherwise, why it
/// failed.
fn link(config_path: &Path, session: &mut Session, key: &str) -> Result<Linked, String> {
    let context = AppContext::load(config_path).map_err(|_| {
        "This computer is not signed in to RustGrid. Run `rustgrid-agent login`, then link again."
            .to_owned()
    })?;
    let client = RustGridClient::with_timeout(&context, LINK_TIMEOUT)
        .map_err(|error| format!("Could not reach RustGrid to link {key}: {error}"))?;
    let started_at = std::time::Instant::now();
    match client.start_interactive_run(start_body(session, key), true) {
        Ok(started) => {
            if let Some(run_id) = session.run_id.take()
                && run_id != started.run.id
            {
                session.retire_run(run_id);
            }
            let (ticket_id, ticket_key) = (started.ticket.id.clone(), started.ticket.key.clone());
            // The contract is written before the ticket's content, so it
            // reaches Claude even when the content cannot be loaded.
            let architecture = ticket::context_dir(session.cwd.as_deref(), &ticket_key)
                .ok()
                .and_then(|dir| {
                    architecture::prepare(&dir, &started.run.id, started.architecture.as_ref())
                });
            session.run_id = Some(started.run.id.clone());
            session.reported_branch = recorded_branch(&started.run);
            session.ticket = Some(LinkedTicket {
                key: started.ticket.key.clone(),
                id: Some(started.ticket.id),
                title: Some(started.ticket.title.clone()),
                unconfirmed: false,
            });
            session.link_problem = None;
            session.forget_updates();
            updates::seed(session, started.architecture.as_ref());
            session.execution_reported = false;
            session.ended = false;
            session.finalized = false;
            let branch_note = move_to_ticket_branch(
                &client,
                session,
                &started.run,
                &ticket_key,
                &started.ticket.title,
            );
            let linked = format!(
                "RustGrid linked this Claude Code session to ticket {} ({}). From now on the session is traced on that ticket.",
                started.ticket.key, started.ticket.title
            );
            // The link stands even when the ticket's content can't be loaded,
            // and loading it never pushes the hook past Claude Code's limit.
            let remaining = LINK_CONTENT_BUDGET.saturating_sub(started_at.elapsed());
            let loaded = if remaining < Duration::from_secs(1) {
                Err(anyhow::anyhow!("linking took too long to also load it"))
            } else {
                RustGridClient::with_timeout(&context, (remaining / 2).min(LINK_CONTENT_TIMEOUT))
                    .and_then(|client| {
                        let dir = ticket::context_dir(session.cwd.as_deref(), &ticket_key)?;
                        ticket::prepare(
                            &client,
                            &ticket_id,
                            &ticket_key,
                            &dir,
                            architecture.as_deref(),
                        )
                        .map(|(context, plan)| (dir, context, plan))
                    })
            };
            let mut linked = match loaded {
                Ok((ticket_dir, context, plan)) => Linked {
                    context,
                    ticket_dir,
                    attachments: !plan.is_empty(),
                },
                Err(error) => Linked {
                    context: format!(
                        "{linked} RustGrid did not return the ticket's description and attachments ({error:#}).\n\n{}Confirm the link to the user in one short sentence, naming the ticket key and title, say that its description could not be loaded, and do nothing else.",
                        architecture.as_deref().unwrap_or_default()
                    ),
                    ticket_dir: PathBuf::new(),
                    attachments: false,
                },
            };
            linked.context.push_str("\n\n");
            linked
                .context
                .push_str(&ticket::api_access_note(crate::personal_api::has_key(
                    &context,
                )));
            if let Some(note) = branch_note {
                linked.context.push_str("\n\n");
                linked.context.push_str(&note);
            }
            Ok(linked)
        }
        Err(error) if api::http_status(&error) == Some(404) => Err(format!(
            "{key} is not a RustGrid ticket you can open. Check the key and link again."
        )),
        Err(error) => Err(format!("Could not link {key}: {error}")),
    }
}

/// Puts the session on the ticket's branch, then has the run record that
/// branch: RustGrid merges a run's pull request only from the branch the run
/// records, and the run was started on the branch the session was on. A failed
/// update leaves the link standing; the flush retries it. Returns what Claude
/// should tell the person about the branch.
fn move_to_ticket_branch(
    client: &RustGridClient,
    session: &mut Session,
    run: &InteractiveRun,
    key: &str,
    title: &str,
) -> Option<String> {
    let switch = session
        .cwd
        .clone()
        .map(|cwd| switch_to_ticket_branch(&cwd, key, title))?;
    if let BranchSwitch::Switched { to, .. } = &switch {
        session.branch = Some(to.clone());
    }
    if let Err(error) = report_branch(client, session, run, true) {
        eprintln!("[warning] {error:#}; RustGrid retries it with the next prompt");
    }
    switch.note()
}

/// The branch the session works on; none on a detached HEAD.
fn working_branch(session: &Session) -> Option<&str> {
    session.branch.as_deref().filter(|branch| *branch != "HEAD")
}

/// The branch the run's metadata records.
fn recorded_branch(run: &InteractiveRun) -> Option<String> {
    run.metadata
        .get("branch")
        .and_then(Value::as_str)
        .map(str::to_owned)
}

/// Whether the run may record another branch than the session works on. Once
/// the run opened a pull request, its branch is the pull request's and stays.
fn branch_unreported(session: &Session) -> bool {
    session.run_id.is_some()
        && !session.ended
        && !session.finalized
        && session.pull_requests.is_empty()
        && working_branch(session)
            .is_some_and(|branch| session.reported_branch.as_deref() != Some(branch))
}

/// Has `run`, as RustGrid just returned it, record the session's branch and
/// head. Sends nothing when the run already records the branch. On success
/// the branch is remembered as reported.
fn report_branch(
    client: &RustGridClient,
    session: &mut Session,
    run: &InteractiveRun,
    quick: bool,
) -> Result<()> {
    let Some(branch) = working_branch(session).map(str::to_owned) else {
        return Ok(());
    };
    if recorded_branch(run).as_deref() != Some(branch.as_str()) {
        let (Value::Object(_), Some(row_version)) = (&run.metadata, run.row_version) else {
            bail!(
                "RustGrid did not return run {}'s metadata to record branch {branch} in",
                run.id
            );
        };
        let mut metadata = run.metadata.clone();
        metadata["branch"] = json!(branch);
        if let Some(head) = session
            .cwd
            .as_deref()
            .and_then(|cwd| git(cwd, &["rev-parse", "HEAD"]))
        {
            metadata["head_sha"] = json!(head);
        }
        client
            .update_interactive_run_branch(&run.id, row_version, metadata, quick)
            .with_context(|| format!("could not record branch {branch} on run {}", run.id))?;
    }
    session.reported_branch = Some(branch);
    Ok(())
}

/// Reports the session's branch to its run, read fresh from RustGrid so the
/// update starts from its current metadata and row version.
fn sync_branch(client: &RustGridClient, dir: &Path, session: &mut Session) -> Result<()> {
    let Some(key) = session.ticket.as_ref().map(|ticket| ticket.key.clone()) else {
        return Ok(());
    };
    let started = client.start_interactive_run(start_body(session, &key), false)?;
    if session.run_id.as_deref() != Some(started.run.id.as_str()) {
        return Ok(());
    }
    report_branch(client, session, &started.run, false)?;
    save_merged(dir, session)
}

/// What linking a ticket did to the repository's working branch.
#[derive(Debug, PartialEq, Eq)]
enum BranchSwitch {
    /// Not a git repository, or the branch already names the ticket.
    Unchanged,
    Switched {
        from: String,
        to: String,
        created: bool,
    },
    Failed {
        from: String,
        to: String,
        reason: String,
    },
}

impl BranchSwitch {
    /// What Claude should tell the person about the branch, if anything.
    fn note(&self) -> Option<String> {
        match self {
            Self::Unchanged => None,
            Self::Switched { from, to, created } => Some(format!(
                "RustGrid also moved the working branch from {from} to {} {to}, so the session's work lands on this ticket's branch; uncommitted changes came along. Mention the branch in the same sentence.",
                if *created {
                    "the new branch"
                } else {
                    "the existing branch"
                }
            )),
            Self::Failed { from, to, reason } => Some(format!(
                "RustGrid could not move the working branch from {from} to {to} ({reason}), so the session is still on {from}. Tell the user in the same sentence, and suggest committing or stashing their changes and running `git switch {to}`."
            )),
        }
    }
}

/// Puts the repository at `cwd` on a branch named after the linked ticket,
/// unless its branch already names that ticket. An existing branch of that
/// name is reused; otherwise it is created from the current commit, so
/// nothing in progress is lost.
fn switch_to_ticket_branch(cwd: &Path, key: &str, title: &str) -> BranchSwitch {
    let Some(from) = git(cwd, &["rev-parse", "--abbrev-ref", "HEAD"]) else {
        return BranchSwitch::Unchanged;
    };
    if ticket_keys_in_branch(&from)
        .iter()
        .any(|found| found == key)
    {
        return BranchSwitch::Unchanged;
    }
    let to = crate::git::branch_name(&crate::git::branch_prefix(cwd), key, title);
    let exists = git_status(
        cwd,
        &[
            "show-ref",
            "--verify",
            "--quiet",
            &format!("refs/heads/{to}"),
        ],
    )
    .is_ok();
    let switch: &[&str] = if exists {
        &["switch", &to]
    } else {
        &["switch", "--create", &to]
    };
    let mut args = vec!["-c", "core.hooksPath=/dev/null"];
    args.extend_from_slice(switch);
    match git_status(cwd, &args) {
        Ok(()) => BranchSwitch::Switched {
            from,
            to,
            created: !exists,
        },
        Err(reason) => BranchSwitch::Failed { from, to, reason },
    }
}

/// Runs git for its effect; on failure, returns the first line it printed.
fn git_status(cwd: &Path, args: &[&str]) -> Result<(), String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .map_err(|error| format!("could not run git: {error}"))?;
    if output.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    Err(stderr
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("git failed")
        .to_owned())
}

fn spawn_flush(config_path: &Path, session_id: &str) {
    spawn_detached(config_path, &["trace", "flush", "--session", session_id]);
}

/// Downloads a linked ticket's attachments after the hook returns.
fn spawn_attachment_download(config_path: &Path, ticket_dir: &Path) {
    let Some(dir) = ticket_dir.to_str() else {
        return;
    };
    spawn_detached(config_path, &["trace", "attachments", "--dir", dir]);
}

fn spawn_detached(config_path: &Path, args: &[&str]) {
    let Ok(executable) = std::env::current_exe() else {
        return;
    };
    let mut command = Command::new(executable);
    command
        .arg("--config")
        .arg(config_path)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // SAFETY: setsid only detaches the child from Claude Code's process group,
    // so the work outlives the hook.
    unsafe {
        command.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    let _ = command.spawn();
}

/// Reports everything new in the session transcript. Only one flush runs per
/// session; it repeats while hooks keep marking the session dirty.
pub fn flush(config_path: &Path, session_id: &str) -> Result<()> {
    if !valid_session_id(session_id) {
        bail!("invalid session id");
    }
    let dir = trace_dir()?;
    let Some(_flusher) = SessionLock::acquire(&dir, session_id, "flush", false)? else {
        return Ok(());
    };
    let result = flush_session(config_path, &dir, session_id);
    record_problem(&dir, session_id, result.as_ref().err());
    result
}

fn flush_session(config_path: &Path, dir: &Path, session_id: &str) -> Result<()> {
    let context = AppContext::load(config_path)?;
    let client = RustGridClient::new(&context)?;
    let dirty = dir.join(format!("{session_id}.dirty"));
    for _ in 0..20 {
        let _ = fs::remove_file(&dirty);
        match flush_pass(&client, dir, session_id) {
            Ok(()) => {}
            // A run another sign-in owns is dropped, so the rest still uploads.
            Err(error) => match api::refused_run(&error) {
                Some(refused) if refuse_run(dir, session_id, &refused.run_id)? => continue,
                _ => return Err(error),
            },
        }
        if !dirty.exists() {
            break;
        }
    }
    Ok(())
}

/// Stops uploading to a run RustGrid refused this worker's writes to. Returns
/// whether the session had that run.
fn refuse_run(dir: &Path, session_id: &str, run_id: &str) -> Result<bool> {
    let _guard = SessionLock::acquire(dir, session_id, "state", true)?;
    let mut session = Session::load(dir, session_id)?;
    let refused = if session
        .previous_run
        .as_ref()
        .is_some_and(|previous| previous.run_id == run_id)
    {
        session.previous_run = None;
        true
    } else if session.run_id.as_deref() == Some(run_id) {
        session.refused_run = Some(run_id.to_owned());
        true
    } else {
        false
    };
    if refused {
        session.save(dir)?;
    }
    Ok(refused)
}

/// What `trace status` says about a run RustGrid refused.
pub(crate) const REFUSED_RUN_PROBLEM: &str = "RustGrid refuses uploads to this session's run because a different sign-in on this computer started it (for example before `rustgrid-agent login` ran again). Its remaining prompts and replies are not traced.";

/// The flush runs detached with no output, so its last problem is kept in
/// `<session-id>.error` for `trace status`, and cleared once a flush succeeds.
fn record_problem(dir: &Path, session_id: &str, problem: Option<&anyhow::Error>) {
    let path = problem_path(dir, session_id);
    match problem {
        Some(error) => {
            let _ = OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .mode(0o600)
                .open(&path)
                .and_then(|mut file| writeln!(file, "{} {error:#}", now_rfc3339()));
        }
        None => {
            let _ = fs::remove_file(path);
        }
    }
}

pub(crate) fn problem_path(dir: &Path, session_id: &str) -> PathBuf {
    dir.join(format!("{session_id}.error"))
}

fn flush_pass(client: &RustGridClient, dir: &Path, session_id: &str) -> Result<()> {
    let snapshot = {
        let _guard = SessionLock::acquire(dir, session_id, "state", true)?;
        Session::load(dir, session_id)?
    };
    let mut session = snapshot;

    // Confirm a ticket an older version took from the branch name.
    if session.run_id.is_none()
        && let Some(ticket) = session.ticket.clone()
    {
        match client.start_interactive_run(start_body(&session, &ticket.key), false) {
            Ok(started) => {
                session.reported_branch = recorded_branch(&started.run);
                session.run_id = Some(started.run.id);
                session.ticket = Some(LinkedTicket {
                    key: started.ticket.key,
                    id: Some(started.ticket.id),
                    title: Some(started.ticket.title),
                    unconfirmed: false,
                });
            }
            Err(error) if matches!(api::http_status(&error), Some(403 | 404)) => {
                session.link_problem = Some(format!(
                    "The branch names {}, which is not a RustGrid ticket you can open.",
                    ticket.key
                ));
                session.ticket = None;
                return save_merged(dir, &session);
            }
            Err(error) => return Err(error),
        }
        save_merged(dir, &session)?;
    }
    let Some(run_id) = session.run_id.clone() else {
        return flush_retired_run(client, dir, session);
    };
    if session.refused_run.as_deref() == Some(run_id.as_str()) {
        return Ok(());
    }
    let ticket_id = session.ticket.as_ref().and_then(|ticket| ticket.id.clone());
    // L1 cycles RustGrid holds or refused: told once, after the transcript.
    let mut cycle_problems: Vec<String> = Vec::new();
    // A branch RustGrid has not recorded is retried on every flush. Its
    // failure does not hold up the transcript; it is reported after it.
    let branch_problem = branch_unreported(&session)
        .then(|| sync_branch(client, dir, &mut session).err())
        .flatten();

    if !session.execution_reported {
        report_execution(client, &mut session, &run_id, ExecutionStatus::Running)?;
        session.execution_reported = true;
    }

    if let Some(path) = session.transcript_path.clone()
        && let Ok(mut file) = File::open(&path)
    {
        let length = file.metadata()?.len();
        if session.offset > length {
            session.offset = 0;
        }
        file.seek(SeekFrom::Start(session.offset))?;
        let mut buffer = Vec::new();
        file.take(length - session.offset)
            .read_to_end(&mut buffer)?;
        let mut consumed = 0usize;
        let mut since_save = 0usize;
        while let Some(newline) = buffer[consumed..].iter().position(|byte| *byte == b'\n') {
            let line_end = consumed + newline + 1;
            let line = String::from_utf8_lossy(&buffer[consumed..line_end - 1]).into_owned();
            // Lines written before a relink still belong to the earlier ticket.
            if let Some(previous) = session.previous_run.clone()
                && session.offset >= previous.until_offset
            {
                if let Some(reply) = transcript::finish_turn(&mut session.translator) {
                    report_and_collect(client, &mut session, &previous.run_id, None, &reply)?;
                }
                let unreported =
                    cycle::report_finished(client, &mut session, Some(previous.run_id.as_str()))?;
                cycle_problems.extend(unreported);
                end_run(
                    client,
                    &session,
                    &previous.run_id,
                    previous.generation,
                    previous.start_sha.as_deref(),
                    &previous.pull_requests,
                )?;
                session.previous_run = None;
            }
            let (run, ticket) = match &session.previous_run {
                Some(previous) => (previous.run_id.clone(), None),
                None => (run_id.clone(), ticket_id.clone()),
            };
            let line_start = session.offset;
            let mut translator = session.translator.clone();
            let items = transcript::translate(&mut translator, &line);
            for item in &items {
                if matches!(item, TraceItem::Prompt { .. }) {
                    cycle::bind_prompt(&mut session.cycles, &run, line_start);
                }
                report_and_collect(client, &mut session, &run, ticket.as_deref(), item)?;
            }
            let reads = transcript::take_reads(&mut translator);
            cycle::record_reads(&mut session.cycles, &run, reads);
            session.translator = translator;
            consumed = line_end;
            session.offset += (newline + 1) as u64;
            since_save += 1;
            if since_save >= LINES_PER_SAVE {
                save_merged(dir, &session)?;
                since_save = 0;
            }
        }
        save_merged(dir, &session)?;
    }

    // A turn Claude Code reported ending is closed with its final reply.
    if session.stops > session.stops_handled {
        if let Some(reply) = transcript::finish_turn(&mut session.translator) {
            let (run, ticket) = match &session.previous_run {
                Some(previous) => (previous.run_id.clone(), None),
                None => (run_id.clone(), ticket_id.clone()),
            };
            report_and_collect(client, &mut session, &run, ticket.as_deref(), &reply)?;
            // A reply that asks for an architecture escalation raises it.
            if session.previous_run.is_none()
                && let TraceItem::AgentMessage { text, .. } = &reply
                && let Some(key) = session.ticket.as_ref().map(|ticket| ticket.key.clone())
                && let Ok(dir) = ticket::context_dir(session.cwd.as_deref(), &key)
            {
                architecture::escalate_from_reply(client, &dir, &run, text);
            }
        }
        session.stops_handled = session.stops;
        save_merged(dir, &session)?;
        cycle_problems.extend(report_cycles(client, dir, &mut session)?);
        // A pull request is the session's deliverable: the turn that opened
        // it closes the run, with its summary. Another prompt reopens it.
        if session.previous_run.is_none()
            && session.pull_requests.len() > session.pull_requests_ended
        {
            end_on_pull_request(dir, &mut session)?;
        }
    }

    // A turn that ended without a Stop (the next prompt, an unlink).
    cycle_problems.extend(report_cycles(client, dir, &mut session)?);
    if let Some(previous) = session.previous_run.clone()
        && (session.offset >= previous.until_offset || session.ended)
    {
        end_run(
            client,
            &session,
            &previous.run_id,
            previous.generation,
            previous.start_sha.as_deref(),
            &previous.pull_requests,
        )?;
        session.previous_run = None;
        save_merged(dir, &session)?;
    }
    if session.ended && !session.finalized {
        report_execution(client, &mut session, &run_id, ExecutionStatus::Succeeded)?;
        end_run(
            client,
            &session,
            &run_id,
            session.generation,
            session.start_sha.as_deref(),
            &session.pull_requests,
        )?;
        session.finalized = true;
        save_merged(dir, &session)?;
    }
    branch_problem.map_or(Ok(()), Err)?;
    if cycle_problems.is_empty() {
        Ok(())
    } else {
        Err(anyhow::anyhow!(cycle_problems.join("; ")))
    }
}

/// Reports the L1 cycles whose turn is over with what their turn did.
/// Returns what a person should know about cycles that were not handed back.
fn report_cycles(
    client: &RustGridClient,
    dir: &Path,
    session: &mut Session,
) -> Result<Vec<String>> {
    if !session
        .cycles
        .iter()
        .any(|cycle| cycle.turn_ended && !cycle.closed)
    {
        return Ok(Vec::new());
    }
    let problems = cycle::report_finished(client, session, None)?;
    save_merged(dir, session)?;
    Ok(problems)
}

/// Ends the session because a turn opened a pull request, unless a hook
/// relinked or reopened it, or a new turn started, while this flush ran.
fn end_on_pull_request(dir: &Path, flushed: &mut Session) -> Result<()> {
    let _guard = SessionLock::acquire(dir, &flushed.session_id, "state", true)?;
    let mut current = Session::load(dir, &flushed.session_id)?;
    let turn_running = current.prompts > current.stops;
    if current.ended
        || turn_running
        || current.run_id != flushed.run_id
        || current.generation != flushed.generation
    {
        return Ok(());
    }
    current.ended = true;
    current.pull_requests_ended = flushed.pull_requests.len();
    current.save(dir)?;
    flushed.ended = true;
    flushed.pull_requests_ended = current.pull_requests_ended;
    Ok(())
}

/// Closes the run an unlinked session left: reports the transcript written
/// before the unlink to it and ends it. Lines after the unlink wait for the
/// next link, as they do in a session that was never linked.
fn flush_retired_run(client: &RustGridClient, dir: &Path, mut session: Session) -> Result<()> {
    let Some(previous) = session.previous_run.clone() else {
        return Ok(());
    };
    if let Some(path) = session.transcript_path.clone()
        && let Ok(mut file) = File::open(&path)
    {
        let length = file.metadata()?.len().min(previous.until_offset);
        if session.offset < length {
            file.seek(SeekFrom::Start(session.offset))?;
            let mut buffer = Vec::new();
            file.take(length - session.offset)
                .read_to_end(&mut buffer)?;
            let mut consumed = 0usize;
            while let Some(newline) = buffer[consumed..].iter().position(|byte| *byte == b'\n') {
                let line_end = consumed + newline + 1;
                let line = String::from_utf8_lossy(&buffer[consumed..line_end - 1]).into_owned();
                let line_start = session.offset;
                let mut translator = session.translator.clone();
                for item in &transcript::translate(&mut translator, &line) {
                    if matches!(item, TraceItem::Prompt { .. }) {
                        cycle::bind_prompt(&mut session.cycles, &previous.run_id, line_start);
                    }
                    report_and_collect(client, &mut session, &previous.run_id, None, item)?;
                }
                let reads = transcript::take_reads(&mut translator);
                cycle::record_reads(&mut session.cycles, &previous.run_id, reads);
                session.translator = translator;
                consumed = line_end;
                session.offset += (newline + 1) as u64;
            }
            save_merged(dir, &session)?;
        }
    }
    if let Some(reply) = transcript::finish_turn(&mut session.translator) {
        report_and_collect(client, &mut session, &previous.run_id, None, &reply)?;
    }
    session.stops_handled = session.stops;
    // What RustGrid holds or refused of a retired run's cycles is final.
    cycle::report_finished(client, &mut session, Some(previous.run_id.as_str()))?;
    end_run(
        client,
        &session,
        &previous.run_id,
        previous.generation,
        previous.start_sha.as_deref(),
        &previous.pull_requests,
    )?;
    session.previous_run = None;
    save_merged(dir, &session)
}

/// Saves flush progress without losing link changes a hook made meanwhile.
fn save_merged(dir: &Path, flushed: &Session) -> Result<()> {
    let _guard = SessionLock::acquire(dir, &flushed.session_id, "state", true)?;
    let mut current = Session::load(dir, &flushed.session_id)?;
    // A relink or a reopen while this flush ran: keep the hook's run.
    let relinked = (current.run_id.is_some() && current.run_id != flushed.run_id)
        || current.generation != flushed.generation;
    if !relinked {
        current.run_id = flushed.run_id.clone();
        current.ticket = flushed.ticket.clone();
        current.link_problem = flushed.link_problem.clone();
        current.pull_requests = flushed.pull_requests.clone();
        current.finalized = flushed.finalized;
        current.pull_requests_ended = flushed.pull_requests_ended;
        current.telemetry_refused_run = flushed.telemetry_refused_run.clone();
        current.reported_branch = flushed.reported_branch.clone();
    }
    current.previous_run = match current.previous_run.take() {
        // A hook retired the run this flush was reporting to: the flush has
        // not ended it, so it stays for the next flush.
        Some(retired) if flushed.run_id.as_deref() == Some(retired.run_id.as_str()) => {
            Some(retired)
        }
        Some(_) => flushed.previous_run.clone(),
        None => None,
    };
    current.offset = flushed.offset;
    current.stops_handled = flushed.stops_handled;
    current.translator = flushed.translator.clone();
    current.turn = flushed.turn;
    current.calls = flushed.calls;
    current.totals = flushed.totals.clone();
    current.cycles = cycle::merge(&current.cycles, &flushed.cycles);
    current.execution_reported = flushed.execution_reported && !relinked;
    current.save(dir)
}

/// The idempotency key of the event an item with `id` is reported as, which
/// an L1 cycle's evidence refers to.
fn event_key(run_id: &str, id: &str) -> String {
    format!("ide-{}", stable_uuid(&format!("{run_id}:{id}")))
}

/// Reports an item and adds it to the L1 cycle collecting its run's turn.
fn report_and_collect(
    client: &RustGridClient,
    session: &mut Session,
    run_id: &str,
    ticket_id: Option<&str>,
    item: &TraceItem,
) -> Result<()> {
    report_item(client, session, run_id, ticket_id, item)?;
    cycle::record(&mut session.cycles, run_id, item);
    Ok(())
}

fn report_item(
    client: &RustGridClient,
    session: &mut Session,
    run_id: &str,
    ticket_id: Option<&str>,
    item: &TraceItem,
) -> Result<()> {
    let key = |id: &str| event_key(run_id, id);
    match item {
        TraceItem::Prompt {
            id,
            text,
            images,
            at,
        } => {
            session.turn = session.turn.saturating_add(1);
            client.publish_trace_event(
                run_id,
                "message",
                json!({
                    "event_type": "user.prompt",
                    "message": text,
                    "images": images,
                    "turn": session.turn,
                    "at": at,
                    "source": "claude-code-ide"
                }),
                &key(id),
            )
        }
        TraceItem::AgentMessage { id, text, at } => client.publish_trace_event(
            run_id,
            "message",
            json!({"event_type": "agent.message", "message": text, "turn": session.turn, "at": at}),
            &key(id),
        ),
        TraceItem::Phase { id, message } => client.append_step(
            run_id,
            u64::from(stable_uuid(&format!("{run_id}:{id}")).as_u128() as u32),
            &format!("ide_{}", message.to_ascii_lowercase().replace(' ', "_")),
            StepStatus::Running,
            message,
            Some(json!({"source": "claude-code-ide", "turn": session.turn})),
        ),
        TraceItem::Command {
            id,
            command,
            exit_code,
            output,
        } => client.publish_trace_event(
            run_id,
            "progress",
            json!({
                "event_type": "ide.command",
                "message": match exit_code {
                    Some(0) => "Ran a command",
                    Some(_) => "A command failed",
                    None => "The command tool reported an error without a process exit code",
                },
                "command": command,
                "exit_code": exit_code,
                "output": output,
                "turn": session.turn
            }),
            &key(id),
        ),
        TraceItem::FileChange { id, paths } => client.publish_trace_event(
            run_id,
            "progress",
            json!({
                "event_type": "ide.file_change",
                "message": format!("Edited {}", paths.join(", ")),
                "paths": paths,
                "turn": session.turn
            }),
            &key(id),
        ),
        TraceItem::Tool {
            id,
            tool,
            target,
            failed,
        } => client.publish_trace_event(
            run_id,
            "progress",
            json!({
                "event_type": "ide.tool",
                "message": match target {
                    Some(target) => format!("{tool} {target}"),
                    None => tool.clone(),
                },
                "tool": tool,
                "target": target,
                "failed": failed,
                "turn": session.turn
            }),
            &key(id),
        ),
        TraceItem::ModelCall {
            message_id,
            request_id,
            model,
            at,
            usage,
        } => {
            session.calls = session.calls.saturating_add(1);
            let count = |field: &str| usage.get(field).and_then(Value::as_u64).unwrap_or(0);
            let input = count("input_tokens");
            let cached = count("cached_input_tokens");
            let output = count("output_tokens");
            session.totals.input += input;
            session.totals.cached += cached;
            session.totals.uncached += input.saturating_sub(cached);
            session.totals.output += output;
            let at = at.clone().unwrap_or_else(now_rfc3339);
            let call_id = stable_uuid(&format!("ide:{run_id}:call:{message_id}"));
            // A relink's earlier run never reopens, so it keeps the first execution.
            let generation = if session.run_id.as_deref() == Some(run_id) {
                session.generation
            } else {
                0
            };
            let snapshot = ModelCallSnapshot {
                id: call_id,
                execution_id: execution_id(run_id, generation),
                agent_id: None,
                agent_name: Some(AGENT_NAME.to_owned()),
                phase_id: None,
                phase_name: Some("interactive".to_owned()),
                turn_index: session.turn,
                call_index: session.calls,
                provider: "anthropic".to_owned(),
                model: model.clone(),
                started_at: at.clone(),
                completed_at: Some(at.clone()),
                status: ModelCallStatus::Success,
                input_tokens: Some(input),
                cached_input_tokens: Some(cached),
                uncached_input_tokens: Some(input.saturating_sub(cached)),
                output_tokens: Some(output),
                reasoning_tokens: usage.get("reasoning_output_tokens").and_then(Value::as_u64),
                total_tokens: usage.get("total_tokens").and_then(Value::as_u64),
                context_tokens_before_call: Some(input),
                peak_context_tokens_so_far: None,
                cumulative_input_tokens: session.totals.input,
                cumulative_cached_input_tokens: session.totals.cached,
                cumulative_uncached_input_tokens: session.totals.uncached,
                cumulative_output_tokens: session.totals.output,
                context_window_limit: None,
                finish_reason: None,
                retry_of_call_id: None,
                attempt_number: 1,
                provider_request_id: request_id.clone(),
                provider_usage_payload: usage.as_object().cloned(),
                usage_source: UsageSource::ProviderReported,
                capture_granularity: CaptureGranularity::ModelCall,
            };
            report_telemetry(
                client,
                session,
                run_id,
                &TelemetryBatch::new(vec![TelemetryEvent {
                    event_id: stable_uuid(&format!(
                        "entity:{call_id}:event:model_call.completed:revision:1"
                    )),
                    entity_revision: 1,
                    occurred_at: at,
                    event_type: "model_call.completed".to_owned(),
                    payload: TelemetryPayload::ModelCall {
                        model_call: Box::new(snapshot),
                    },
                }]),
            )
        }
        TraceItem::PullRequest {
            url,
            number,
            repository: _,
            branch,
        } => {
            if !session.pull_requests.contains(url) {
                session.pull_requests.push(url.clone());
            }
            let ticket_key = session.ticket.as_ref().map(|ticket| ticket.key.as_str());
            if let (Some(ticket_id), Some(ticket_key), Some(number)) =
                (ticket_id, ticket_key, number)
                && branch_belongs_to(branch.as_deref(), ticket_key)
            {
                client.attach_pr(ticket_id, run_id, url, *number)?;
            }
            client.publish_trace_event(
                run_id,
                "progress",
                json!({"event_type": "ide.pull_request", "message": format!("Opened {url}"), "url": url}),
                &key(url),
            )
        }
    }
}

/// Whether a pull request from `branch` is the ticket's work: the branch
/// carries the ticket's key. The branch RustGrid moves a session to always
/// does, so a pull request from the session's working branch qualifies.
fn branch_belongs_to(branch: Option<&str>, key: &str) -> bool {
    branch.is_some_and(|branch| {
        ticket_keys_in_branch(branch)
            .iter()
            .any(|found| found.eq_ignore_ascii_case(key))
    })
}

fn execution_id(run_id: &str, generation: u32) -> Uuid {
    if generation == 0 {
        stable_uuid(&format!("ide:{run_id}:execution"))
    } else {
        stable_uuid(&format!("ide:{run_id}:execution:{generation}"))
    }
}

/// Sends telemetry unless RustGrid already refused it for this run. A refusal
/// only stops telemetry: the run's prompts, replies and summary still upload.
fn report_telemetry(
    client: &RustGridClient,
    session: &mut Session,
    run_id: &str,
    batch: &TelemetryBatch,
) -> Result<()> {
    if session.telemetry_refused_run.as_deref() == Some(run_id) {
        return Ok(());
    }
    match client.report_telemetry_batch(run_id, batch) {
        Err(error)
            if api::refused_run(&error)
                .is_some_and(|refused| refused.telemetry && refused.run_id == run_id) =>
        {
            session.telemetry_refused_run = Some(run_id.to_owned());
            Ok(())
        }
        Err(error) if api::is_replayed_telemetry(&error) => Ok(()),
        result => result,
    }
}

fn report_execution(
    client: &RustGridClient,
    session: &mut Session,
    run_id: &str,
    status: ExecutionStatus,
) -> Result<()> {
    let id = execution_id(run_id, session.generation);
    let finished = !matches!(status, ExecutionStatus::Running);
    let (event_type, revision) = if finished {
        ("execution.completed", 2)
    } else {
        ("execution.started", 1)
    };
    let now = now_rfc3339();
    report_telemetry(
        client,
        session,
        run_id,
        &TelemetryBatch::new(vec![TelemetryEvent {
            event_id: stable_uuid(&format!(
                "entity:{id}:event:{event_type}:revision:{revision}"
            )),
            entity_revision: revision,
            occurred_at: now.clone(),
            event_type: event_type.to_owned(),
            payload: TelemetryPayload::Execution {
                execution: ExecutionSnapshot {
                    id,
                    agent_id: None,
                    agent_name: Some(AGENT_NAME.to_owned()),
                    role: Some("interactive".to_owned()),
                    started_at: now.clone(),
                    completed_at: finished.then_some(now),
                    status,
                },
            },
        }]),
    )
}

/// Ends a run with what changed since the session started on this ticket.
fn end_run(
    client: &RustGridClient,
    session: &Session,
    run_id: &str,
    generation: u32,
    start_sha: Option<&str>,
    pull_requests: &[String],
) -> Result<()> {
    let mut files = Vec::new();
    let mut commits = Vec::new();
    if let (Some(cwd), Some(start)) = (session.cwd.as_deref(), start_sha) {
        let mut changed: Vec<String> = git(cwd, &["diff", "--name-only", start])
            .into_iter()
            .chain(git(cwd, &["ls-files", "--others", "--exclude-standard"]))
            .flat_map(|text| text.lines().map(str::to_owned).collect::<Vec<_>>())
            .collect();
        changed.sort();
        changed.dedup();
        files = changed
            .into_iter()
            .take(1000)
            .map(|path| redact::redact(&path))
            .collect();
        if let Some(log) = git(
            cwd,
            &["log", "--format=%H%x1f%s", &format!("{start}..HEAD")],
        ) {
            commits = log
                .lines()
                .take(200)
                .filter_map(|line| line.split_once('\u{1f}'))
                .map(|(sha, subject)| json!({"sha": sha, "subject": redact::redact_truncated(subject, 400)}))
                .collect();
        }
    }
    let mut body = json!({"files_changed": files, "commits": commits});
    if let Some(url) = pull_requests.last() {
        body["pull_request_url"] = json!(url);
    }
    client.end_interactive_run(run_id, generation, body)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn repo_on(branch: &str) -> tempfile::TempDir {
        let repo = tempfile::tempdir().unwrap();
        let path = repo.path();
        for args in [
            vec!["init", "--quiet", "--initial-branch", branch],
            vec!["config", "user.email", "test@example.com"],
            vec!["config", "user.name", "Test"],
            // Pinned, so a --global prefix on the machine cannot change names.
            vec!["config", crate::git::BRANCH_PREFIX_KEY, "agent"],
            vec!["commit", "--quiet", "--allow-empty", "-m", "start"],
        ] {
            git_status(path, &args).unwrap();
        }
        repo
    }

    #[test]
    fn linking_moves_the_session_to_the_tickets_branch() {
        let repo = repo_on("main");
        fs::write(repo.path().join("work.txt"), "in progress").unwrap();
        assert_eq!(
            switch_to_ticket_branch(repo.path(), "AGENT-8", "Match the branch"),
            BranchSwitch::Switched {
                from: "main".into(),
                to: "agent/agent-8-match-the-branch".into(),
                created: true,
            }
        );
        let head = git(repo.path(), &["rev-parse", "--abbrev-ref", "HEAD"]);
        assert_eq!(head.as_deref(), Some("agent/agent-8-match-the-branch"));
        assert!(repo.path().join("work.txt").exists());

        // Already on a branch naming the ticket: nothing moves.
        assert_eq!(
            switch_to_ticket_branch(repo.path(), "AGENT-8", "Another title"),
            BranchSwitch::Unchanged
        );

        // Linking another ticket leaves this one's branch.
        assert!(matches!(
            switch_to_ticket_branch(repo.path(), "AGENT-9", "Next"),
            BranchSwitch::Switched { created: true, .. }
        ));

        // Coming back reuses the branch made before.
        assert_eq!(
            switch_to_ticket_branch(repo.path(), "AGENT-8", "Match the branch"),
            BranchSwitch::Switched {
                from: "agent/agent-9-next".into(),
                to: "agent/agent-8-match-the-branch".into(),
                created: false,
            }
        );
    }

    #[test]
    fn linking_uses_the_repositorys_branch_prefix() {
        let repo = repo_on("main");
        git_status(
            repo.path(),
            &["config", crate::git::BRANCH_PREFIX_KEY, "rustgrid"],
        )
        .unwrap();
        assert_eq!(
            switch_to_ticket_branch(repo.path(), "ADD-437", "Redesign sign in"),
            BranchSwitch::Switched {
                from: "main".into(),
                to: "rustgrid/add-437-redesign-sign-in".into(),
                created: true,
            }
        );
        // The prefixed branch is recognised as the ticket's own.
        assert_eq!(
            switch_to_ticket_branch(repo.path(), "ADD-437", "Redesign sign in"),
            BranchSwitch::Unchanged
        );
    }

    #[test]
    fn a_branch_for_another_ticket_is_not_reused() {
        let repo = repo_on("rustgrid/ADD-12-old-work");
        let switch = switch_to_ticket_branch(repo.path(), "ADD-13", "New work");
        assert!(
            matches!(&switch, BranchSwitch::Switched { from, to, .. }
                if from == "rustgrid/ADD-12-old-work" && to == "agent/add-13-new-work"),
            "{switch:?}"
        );
        assert!(switch.note().unwrap().contains("agent/add-13-new-work"));
    }

    #[test]
    fn a_failed_switch_is_reported_and_outside_git_nothing_happens() {
        // The ticket's branch changes f.txt, and main has its own edit to it.
        let repo = repo_on("main");
        let path = repo.path();
        let commit_f = |text: &str| {
            fs::write(path.join("f.txt"), text).unwrap();
            git_status(path, &["add", "f.txt"]).unwrap();
            git_status(path, &["commit", "--quiet", "-m", text]).unwrap();
        };
        commit_f("main");
        git_status(path, &["switch", "--quiet", "--create", "agent/add-5-x"]).unwrap();
        commit_f("ticket");
        git_status(path, &["switch", "--quiet", "main"]).unwrap();
        fs::write(path.join("f.txt"), "edited").unwrap();

        let switch = switch_to_ticket_branch(repo.path(), "ADD-5", "x");
        let BranchSwitch::Failed { from, to, .. } = &switch else {
            panic!("a conflicting switch must fail: {switch:?}");
        };
        assert_eq!((from.as_str(), to.as_str()), ("main", "agent/add-5-x"));
        assert!(switch.note().unwrap().contains("git switch agent/add-5-x"));
        let head = git(repo.path(), &["rev-parse", "--abbrev-ref", "HEAD"]);
        assert_eq!(head.as_deref(), Some("main"));

        let plain = tempfile::tempdir().unwrap();
        assert_eq!(
            switch_to_ticket_branch(plain.path(), "ADD-5", "x"),
            BranchSwitch::Unchanged
        );
    }

    #[test]
    fn branch_names_carry_ticket_keys() {
        assert_eq!(
            ticket_keys_in_branch("agent/add-354-do-a-final-adjustment"),
            vec!["ADD-354"]
        );
        assert_eq!(ticket_keys_in_branch("rustgrid/ADD-12"), vec!["ADD-12"]);
        assert_eq!(ticket_keys_in_branch("ADD-7_fix"), vec!["ADD-7"]);
        assert!(ticket_keys_in_branch("rustgrid/interactive-runs").is_empty());
        assert!(ticket_keys_in_branch("main").is_empty());
    }

    #[test]
    fn link_commands_are_recognised() {
        assert_eq!(
            &LINK_COMMAND.captures("/rustgrid-link add-354").unwrap()[1],
            "add-354"
        );
        assert_eq!(
            &LINK_COMMAND.captures("rustgrid-link ADD-1 ").unwrap()[1],
            "ADD-1"
        );
        assert!(
            LINK_COMMAND
                .captures("please /rustgrid-link ADD-1 and fix")
                .is_none()
        );
    }

    #[test]
    fn link_commands_are_recognised_next_to_ide_context() {
        let key = |key: &str| Some(LinkRequest::Key(key.to_owned()));
        assert_eq!(
            link_request(
                "<ide_opened_file>The user opened the file /repo/tests/page.test.tsx in the IDE. This may or may not be related to the current task.</ide_opened_file>/rustgrid-link ADD-374"
            ),
            key("ADD-374")
        );
        assert_eq!(
            link_request(
                "/rustgrid-link add-374\n<ide_selection>The user selected lines 1 to 3:\nfn main() {}\n</ide_selection>"
            ),
            key("ADD-374")
        );
        assert_eq!(
            link_request("/rustgrid-link"),
            Some(LinkRequest::Unreadable)
        );
        assert_eq!(
            link_request("/rustgrid-link nope"),
            Some(LinkRequest::Unreadable)
        );
        assert_eq!(link_request("please /rustgrid-link ADD-1 and fix"), None);
        assert_eq!(link_request("/rustgrid-linker ADD-1"), None);
        assert_eq!(link_request("fix the login page"), None);
    }

    #[test]
    fn remotes_name_their_repository() {
        assert_eq!(
            repository_from_remote("git@github.com:RustGrid/rustgrid.git").as_deref(),
            Some("RustGrid/rustgrid")
        );
        assert_eq!(
            repository_from_remote("https://github.com/RustGrid/rustgrid-agentops").as_deref(),
            Some("RustGrid/rustgrid-agentops")
        );
    }

    fn prompt(dir: &Path, config: &Path, cwd: &Path, text: &str) -> HookOutcome {
        hook_in(
            dir,
            config,
            "UserPromptSubmit",
            HookInput {
                session_id: "s-1".into(),
                transcript_path: None,
                cwd: Some(cwd.to_path_buf()),
                prompt: Some(text.into()),
                source: None,
                tool_name: None,
                tool_input: None,
            },
            false,
        )
        .unwrap()
    }

    #[test]
    fn prompts_wait_for_a_login_and_a_linked_ticket() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("trace");
        fs::create_dir_all(&dir).unwrap();
        let repo = root.path().join("repo");
        fs::create_dir_all(&repo).unwrap();
        let config = root.path().join("config.json");

        fs::write(&config, "{}").unwrap();
        let HookOutcome::Block(reason) = prompt(&dir, &config, &repo, "fix it") else {
            panic!("a signed-out session must not prompt");
        };
        assert!(reason.contains("rustgrid-agent login"), "{reason}");

        fs::write(
            &config,
            r#"{"worker_id":"9b0f4c4e-8f43-4a07-9a3e-3d2b0c3e1f10"}"#,
        )
        .unwrap();
        let HookOutcome::Block(reason) = prompt(&dir, &config, &repo, "fix it") else {
            panic!("an unlinked session must not prompt");
        };
        assert!(reason.contains("/rustgrid-link ADD-123"), "{reason}");

        // A linked session prompts.
        let mut session = Session::load(&dir, "s-1").unwrap();
        session.ticket = Some(LinkedTicket {
            key: "ADD-354".into(),
            id: Some("ticket-1".into()),
            ..LinkedTicket::default()
        });
        session.run_id = Some("run-1".into());
        session.save(&dir).unwrap();
        assert_eq!(
            prompt(&dir, &config, &repo, "fix it"),
            HookOutcome::Continue
        );
        assert!(dir.join("s-1.dirty").exists());
    }

    fn pre_edit(dir: &Path, cwd: &Path, file: &str) -> HookOutcome {
        hook_in(
            dir,
            Path::new("/nonexistent/config.json"),
            "PreToolUse",
            HookInput {
                session_id: "s-1".into(),
                cwd: Some(cwd.to_path_buf()),
                tool_input: Some(json!({"file_path": file, "old_string": "a", "new_string": "b"})),
                ..HookInput::default()
            },
            false,
        )
        .unwrap()
    }

    #[test]
    fn edits_to_protected_paths_are_blocked_in_a_linked_session() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("trace");
        fs::create_dir_all(&dir).unwrap();
        let repo = repo_on("main");
        let protected = repo.path().join("crates/core/src/lib.rs");
        let protected = protected.to_str().unwrap();

        // Unlinked: nothing to check against.
        assert_eq!(
            pre_edit(&dir, repo.path(), protected),
            HookOutcome::Continue
        );

        let mut session = Session::load(&dir, "s-1").unwrap();
        session.ticket = Some(LinkedTicket {
            key: "ADD-354".into(),
            ..LinkedTicket::default()
        });
        session.run_id = Some("run-1".into());
        session.save(&dir).unwrap();
        // Linked, but the project has no contract.
        assert_eq!(
            pre_edit(&dir, repo.path(), protected),
            HookOutcome::Continue
        );

        let ticket_dir = ticket::context_dir(Some(repo.path()), "ADD-354").unwrap();
        architecture::prepare(
            &ticket_dir,
            "run-1",
            Some(&json!({
                "version": 1,
                "document": {
                    "schema_version": crate::architecture::SCHEMA_VERSION,
                    "boundaries": [{"id": "core", "name": "Core", "paths": ["crates/core/**"], "access": "read_only"}]
                },
                "protected_paths": [{"boundary_id": "core", "paths": ["crates/core/**"], "access": "read_only"}],
                "escalation_path": "/api/v1/agent-runs/run-1/architecture-escalations"
            })),
        )
        .unwrap();

        let HookOutcome::Block(reason) = pre_edit(&dir, repo.path(), protected) else {
            panic!("an edit to a read-only path must be blocked");
        };
        assert!(reason.contains("crates/core/src/lib.rs"), "{reason}");
        // Relative and `..` paths resolve to the same file.
        assert!(matches!(
            pre_edit(&dir, repo.path(), "crates/http/../core/src/lib.rs"),
            HookOutcome::Block(_)
        ));
        assert_eq!(
            pre_edit(&dir, repo.path(), "crates/http/src/lib.rs"),
            HookOutcome::Continue
        );
        assert_eq!(
            pre_edit(&dir, repo.path(), "/elsewhere/crates/core/src/lib.rs"),
            HookOutcome::Continue
        );
        // The guard records nothing for the flush.
        assert!(!dir.join("s-1.dirty").exists());
    }

    fn session_start(dir: &Path, config: &Path, cwd: &Path, source: &str) {
        hook_in(
            dir,
            config,
            "SessionStart",
            HookInput {
                session_id: "s-1".into(),
                cwd: Some(cwd.to_path_buf()),
                source: Some(source.into()),
                ..HookInput::default()
            },
            false,
        )
        .unwrap();
    }

    fn linked_session(dir: &Path, transcript: &Path) {
        Session {
            session_id: "s-1".into(),
            transcript_path: Some(transcript.to_path_buf()),
            ticket: Some(LinkedTicket {
                key: "ADD-437".into(),
                id: Some("ticket-1".into()),
                title: Some("Redesign sign in".into()),
                unconfirmed: false,
            }),
            run_id: Some("run-old".into()),
            execution_reported: true,
            ..Session::default()
        }
        .save(dir)
        .unwrap();
    }

    /// Answers every request with `200 {}` and records `METHOD path`.
    fn fake_rustgrid() -> (String, std::sync::mpsc::Receiver<String>) {
        serve(|_| (200, "{}".into()), |request| request.line)
    }

    /// A request the scripted RustGrid received.
    struct Received {
        /// `METHOD path`.
        line: String,
        if_match: Option<String>,
        authorization: Option<String>,
        body: Value,
    }

    /// Answers each request with what `respond` returns for it, and records it.
    fn scripted_rustgrid(
        respond: impl Fn(&Received) -> (u16, String) + Send + 'static,
    ) -> (String, std::sync::mpsc::Receiver<Received>) {
        serve(respond, |request| request)
    }

    /// Records each request as `record` makes it before answering, so a
    /// request is in the channel once its client has the answer.
    fn serve<T: Send + 'static>(
        respond: impl Fn(&Received) -> (u16, String) + Send + 'static,
        record: impl Fn(Received) -> T + Send + 'static,
    ) -> (String, std::sync::mpsc::Receiver<T>) {
        use std::io::{BufRead, BufReader};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (sender, receiver) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { return };
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut request_line = String::new();
                reader.read_line(&mut request_line).unwrap();
                let mut length = 0usize;
                let mut if_match = None;
                let mut authorization = None;
                loop {
                    let mut header = String::new();
                    reader.read_line(&mut header).unwrap();
                    if header.trim().is_empty() {
                        break;
                    }
                    if let Some((name, value)) = header.split_once(':') {
                        if name.eq_ignore_ascii_case("content-length") {
                            length = value.trim().parse().unwrap();
                        } else if name.eq_ignore_ascii_case("if-match") {
                            if_match = Some(value.trim().to_owned());
                        } else if name.eq_ignore_ascii_case("authorization") {
                            authorization = Some(value.trim().to_owned());
                        }
                    }
                }
                let mut body = vec![0; length];
                reader.read_exact(&mut body).unwrap();
                let mut parts = request_line.split_whitespace();
                let received = Received {
                    line: format!(
                        "{} {}",
                        parts.next().unwrap_or_default(),
                        parts.next().unwrap_or_default()
                    ),
                    if_match,
                    authorization,
                    body: serde_json::from_slice(&body).unwrap_or(Value::Null),
                };
                let (status, text) = respond(&received);
                let _ = sender.send(record(received));
                let _ = stream.write_all(
                    format!(
                        "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}",
                        text.len()
                    )
                    .as_bytes(),
                );
            }
        });
        (url, receiver)
    }

    /// The run as RustGrid returns it, recording `branch`.
    fn run_on(branch: &str, row_version: i64) -> Value {
        json!({
            "id": "run-1",
            "status": "running",
            "metadata": {
                "dispatch": "interactive",
                "claude_session_id": "s-1",
                "model": "claude-opus-5-5",
                "branch": branch,
                "head_sha": "14ccf21",
            },
            "row_version": row_version,
        })
    }

    fn interactive_run(value: Value) -> InteractiveRun {
        serde_json::from_value(value).unwrap()
    }

    /// A session linked to ADD-493's run in `repo`, as `link` leaves it.
    fn session_in(repo: &Path, reported: &str) -> Session {
        Session {
            session_id: "s-1".into(),
            cwd: Some(repo.to_path_buf()),
            branch: git(repo, &["rev-parse", "--abbrev-ref", "HEAD"]),
            start_sha: git(repo, &["rev-parse", "HEAD"]),
            reported_branch: Some(reported.into()),
            ticket: Some(LinkedTicket {
                key: "ADD-493".into(),
                id: Some("ticket-1".into()),
                title: Some("Human review sign-off".into()),
                unconfirmed: false,
            }),
            run_id: Some("run-1".into()),
            execution_reported: true,
            ..Session::default()
        }
    }

    const TICKET_BRANCH: &str = "agent/add-493-human-review-sign-off";

    #[test]
    fn linking_from_another_tickets_branch_records_the_ticket_branch() {
        let repo = repo_on("rustgrid/add-499-run-sessions");
        let (url, requests) = scripted_rustgrid(|_| (200, "{}".into()));
        let client = RustGridClient::for_tests(&url);
        let run = interactive_run(run_on("rustgrid/add-499-run-sessions", 3));
        let mut session = session_in(repo.path(), "rustgrid/add-499-run-sessions");

        let note = move_to_ticket_branch(
            &client,
            &mut session,
            &run,
            "ADD-493",
            "Human review sign-off",
        );
        assert!(note.is_some_and(|note| note.contains(TICKET_BRANCH)));

        // The update is sent after the switch, so it carries the new branch.
        let requests: Vec<Received> = requests.try_iter().collect();
        assert_eq!(requests.len(), 1);
        let update = &requests[0];
        assert_eq!(update.line, "PATCH /agent-runs/run-1");
        assert_eq!(update.if_match.as_deref(), Some("\"agent-runs:run-1:3\""));
        let metadata = &update.body["metadata"];
        assert_eq!(metadata["branch"], TICKET_BRANCH);
        assert_eq!(
            metadata["head_sha"].as_str(),
            git(repo.path(), &["rev-parse", "HEAD"]).as_deref()
        );
        // The rest of the run's metadata is kept: RustGrid replaces it.
        assert_eq!(metadata["model"], "claude-opus-5-5");
        assert_eq!(metadata["dispatch"], "interactive");
        assert_eq!(session.reported_branch.as_deref(), Some(TICKET_BRANCH));
        assert!(!branch_unreported(&session));
    }

    #[test]
    fn linking_on_the_tickets_branch_sends_no_update() {
        let repo = repo_on(TICKET_BRANCH);
        let (url, requests) = scripted_rustgrid(|_| (200, "{}".into()));
        let client = RustGridClient::for_tests(&url);
        let run = interactive_run(run_on(TICKET_BRANCH, 1));
        let mut session = session_in(repo.path(), TICKET_BRANCH);

        let note = move_to_ticket_branch(
            &client,
            &mut session,
            &run,
            "ADD-493",
            "Human review sign-off",
        );
        assert!(note.is_none());
        assert_eq!(requests.try_iter().count(), 0);
        assert_eq!(session.reported_branch.as_deref(), Some(TICKET_BRANCH));
        assert!(!branch_unreported(&session));
    }

    #[test]
    fn a_failed_branch_update_is_retried_by_the_flush() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().to_path_buf();
        let repo = repo_on("rustgrid/add-499-run-sessions");
        // The first two updates are refused, as for a stale row version.
        let updates = std::sync::atomic::AtomicUsize::new(0);
        let (url, requests) = scripted_rustgrid(move |request| {
            if request.line == "POST /agent-runs/interactive" {
                let started = json!({
                    "run": run_on("rustgrid/add-499-run-sessions", 7),
                    "ticket": {"id": "ticket-1", "key": "ADD-493", "title": "Human review sign-off"},
                    "created": false,
                });
                return (200, started.to_string());
            }
            if request.line == "PATCH /agent-runs/run-1"
                && updates.fetch_add(1, std::sync::atomic::Ordering::SeqCst) < 2
            {
                return (409, r#"{"code":"conflict"}"#.into());
            }
            (200, "{}".into())
        });
        let client = RustGridClient::for_tests(&url);
        let run = interactive_run(run_on("rustgrid/add-499-run-sessions", 3));
        let mut session = session_in(repo.path(), "rustgrid/add-499-run-sessions");

        // The link stands, and the run is still on the old branch.
        let note = move_to_ticket_branch(
            &client,
            &mut session,
            &run,
            "ADD-493",
            "Human review sign-off",
        );
        assert!(note.is_some());
        assert_eq!(
            session.reported_branch.as_deref(),
            Some("rustgrid/add-499-run-sessions")
        );
        assert!(branch_unreported(&session));
        session.save(&dir).unwrap();
        let lines = |requests: &std::sync::mpsc::Receiver<Received>| {
            requests.try_iter().map(|r| r.line).collect::<Vec<_>>()
        };
        assert_eq!(lines(&requests), ["PATCH /agent-runs/run-1"]);

        // The next flush retries from the run's current row version. Failing
        // again, it says so for `trace status`.
        let error = flush_pass(&client, &dir, "s-1").unwrap_err();
        assert!(format!("{error:#}").contains(TICKET_BRANCH), "{error:#}");
        assert_eq!(
            lines(&requests),
            ["POST /agent-runs/interactive", "PATCH /agent-runs/run-1"]
        );
        assert!(branch_unreported(&Session::load(&dir, "s-1").unwrap()));

        flush_pass(&client, &dir, "s-1").unwrap();
        let retried: Vec<Received> = requests.try_iter().collect();
        assert_eq!(retried[1].line, "PATCH /agent-runs/run-1");
        assert_eq!(
            retried[1].if_match.as_deref(),
            Some("\"agent-runs:run-1:7\"")
        );
        assert_eq!(retried[1].body["metadata"]["branch"], TICKET_BRANCH);
        let saved = Session::load(&dir, "s-1").unwrap();
        assert_eq!(saved.reported_branch.as_deref(), Some(TICKET_BRANCH));

        // Once recorded, flushes send nothing more about the branch.
        flush_pass(&client, &dir, "s-1").unwrap();
        assert!(lines(&requests).is_empty());
    }

    #[test]
    fn a_checkout_before_a_pull_request_is_reported_on_the_next_hook() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("trace");
        fs::create_dir_all(&dir).unwrap();
        let config = root.path().join("config.json");
        fs::write(
            &config,
            r#"{"worker_id":"9b0f4c4e-8f43-4a07-9a3e-3d2b0c3e1f10"}"#,
        )
        .unwrap();
        let repo = repo_on(TICKET_BRANCH);
        let (url, requests) = scripted_rustgrid(|request| {
            if request.line == "POST /agent-runs/interactive" {
                let started = json!({
                    "run": run_on(TICKET_BRANCH, 4),
                    "ticket": {"id": "ticket-1", "key": "ADD-493", "title": "Human review sign-off"},
                    "created": false,
                });
                return (200, started.to_string());
            }
            (200, "{}".into())
        });
        let client = RustGridClient::for_tests(&url);
        session_in(repo.path(), TICKET_BRANCH).save(&dir).unwrap();

        git_status(
            repo.path(),
            &["switch", "--quiet", "--create", "add-493-retry"],
        )
        .unwrap();
        prompt(&dir, &config, repo.path(), "go on");
        flush_pass(&client, &dir, "s-1").unwrap();
        let sent: Vec<Received> = requests.try_iter().collect();
        assert_eq!(sent[1].line, "PATCH /agent-runs/run-1");
        assert_eq!(sent[1].body["metadata"]["branch"], "add-493-retry");

        // After a pull request, the run keeps the pull request's branch.
        let mut session = Session::load(&dir, "s-1").unwrap();
        session.pull_requests = vec!["https://github.com/RustGrid/x/pull/57".into()];
        session.save(&dir).unwrap();
        git_status(repo.path(), &["switch", "--quiet", "--create", "other"]).unwrap();
        prompt(&dir, &config, repo.path(), "and again");
        flush_pass(&client, &dir, "s-1").unwrap();
        assert!(
            requests
                .try_iter()
                .all(|request| request.line != "PATCH /agent-runs/run-1")
        );
    }

    const USER_LINE: &str = r#"{"type":"user","uuid":"u1","timestamp":"2026-11-14T10:00:00Z","origin":{"kind":"human"},"message":{"role":"user","content":[{"type":"text","text":"Redesign the dialog"}]}}"#;

    #[test]
    fn a_new_conversation_starts_unlinked_even_on_a_ticket_branch() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("trace");
        fs::create_dir_all(&dir).unwrap();
        let repo = repo_on("rustgrid/add-437-redesign-sign-in");
        let config = root.path().join("config.json");
        fs::write(
            &config,
            r#"{"worker_id":"9b0f4c4e-8f43-4a07-9a3e-3d2b0c3e1f10"}"#,
        )
        .unwrap();

        session_start(&dir, &config, repo.path(), "startup");
        let session = Session::load(&dir, "s-1").unwrap();
        assert!(session.ticket.is_none(), "the branch must not link it");
        let HookOutcome::Block(reason) = prompt(&dir, &config, repo.path(), "go") else {
            panic!("a new conversation must be linked before it prompts");
        };
        assert!(reason.contains("/rustgrid-link ADD-123"), "{reason}");
        assert!(!reason.contains("branch"), "{reason}");
    }

    #[test]
    fn resumed_and_compacted_conversations_keep_their_link() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("trace");
        fs::create_dir_all(&dir).unwrap();
        let config = root.path().join("config.json");
        fs::write(&config, "{}").unwrap();
        let transcript = root.path().join("t.jsonl");
        linked_session(&dir, &transcript);

        for source in ["resume", "compact"] {
            session_start(&dir, &config, root.path(), source);
            let session = Session::load(&dir, "s-1").unwrap();
            assert_eq!(session.run_id.as_deref(), Some("run-old"), "{source}");
            assert!(session.ticket.is_some(), "{source}");
        }
        assert!(!starts_new_conversation(None));
    }

    #[test]
    fn clearing_unlinks_and_closes_the_run_at_the_clear() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("trace");
        fs::create_dir_all(&dir).unwrap();
        let config = root.path().join("config.json");
        fs::write(&config, "{}").unwrap();
        let transcript = root.path().join("t.jsonl");
        fs::write(&transcript, format!("{USER_LINE}\n")).unwrap();
        linked_session(&dir, &transcript);

        session_start(&dir, &config, root.path(), "clear");
        let session = Session::load(&dir, "s-1").unwrap();
        assert!(session.ticket.is_none());
        assert!(session.run_id.is_none());
        let retired = session.previous_run.clone().expect("the run is closed");
        assert_eq!(retired.run_id, "run-old");
        assert_eq!(
            retired.until_offset,
            fs::metadata(&transcript).unwrap().len()
        );
        assert!(session.generation > 0, "a running flush must not relink it");

        // Lines after the clear wait for the next link.
        let mut file = File::options().append(true).open(&transcript).unwrap();
        writeln!(file, "{}", USER_LINE.replace("u1", "u2")).unwrap();

        let (url, requests) = fake_rustgrid();
        let client = RustGridClient::for_tests(&url);
        flush_pass(&client, &dir, "s-1").unwrap();
        let requests: Vec<String> = requests.try_iter().collect();
        assert!(
            requests
                .iter()
                .any(|r| r == "POST /agent-runs/run-old/events"),
            "{requests:?}"
        );
        assert_eq!(
            requests.last().map(String::as_str),
            Some("POST /agent-runs/run-old/interactive/end"),
            "{requests:?}"
        );
        let session = Session::load(&dir, "s-1").unwrap();
        assert!(session.previous_run.is_none());
        assert_eq!(session.offset, retired.until_offset);
    }

    #[test]
    fn a_flush_racing_a_relink_keeps_the_retired_run() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("trace");
        fs::create_dir_all(&dir).unwrap();
        let transcript = root.path().join("t.jsonl");
        linked_session(&dir, &transcript);
        // The flush read the session before the hook unlinked it.
        let flushed = Session::load(&dir, "s-1").unwrap();
        let mut session = flushed.clone();
        session.unlink();
        session.save(&dir).unwrap();

        save_merged(&dir, &flushed).unwrap();
        let merged = Session::load(&dir, "s-1").unwrap();
        assert_eq!(
            merged
                .previous_run
                .map(|previous| previous.run_id)
                .as_deref(),
            Some("run-old")
        );
        assert!(merged.run_id.is_none());
        assert!(merged.ticket.is_none());
    }

    fn waiting_session(dir: &Path, id: &str, cwd: &Path, prompts: u64, idle: Duration) {
        let session = Session {
            session_id: id.into(),
            cwd: Some(cwd.to_path_buf()),
            ticket: Some(LinkedTicket {
                key: "ADD-363".into(),
                id: Some("ticket-1".into()),
                ..LinkedTicket::default()
            }),
            run_id: Some(format!("run-{id}")),
            prompts,
            stops: 1,
            ..Session::default()
        };
        session.save(dir).unwrap();
        File::options()
            .write(true)
            .open(Session::path(dir, id))
            .unwrap()
            .set_modified(std::time::SystemTime::now() - idle)
            .unwrap();
    }

    fn start(dir: &Path, config: &Path, id: &str, cwd: &Path) {
        hook_in(
            dir,
            config,
            "SessionStart",
            HookInput {
                session_id: id.into(),
                cwd: Some(cwd.to_path_buf()),
                ..HookInput::default()
            },
            false,
        )
        .unwrap();
    }

    #[test]
    fn a_new_conversation_ends_the_one_it_replaced() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("trace");
        fs::create_dir_all(&dir).unwrap();
        let repo = root.path().join("repo");
        let elsewhere = root.path().join("elsewhere");
        let config = root.path().join("config.json");
        fs::write(&config, "{}").unwrap();
        let minute = Duration::from_secs(60);

        waiting_session(&dir, "replaced", &repo, 1, minute);
        waiting_session(&dir, "mid-turn", &repo, 2, minute);
        waiting_session(&dir, "just-used", &repo, 1, Duration::ZERO);
        waiting_session(&dir, "other-folder", &elsewhere, 1, minute);
        waiting_session(
            &dir,
            "forgotten",
            &elsewhere,
            2,
            Duration::from_secs(31 * 60),
        );
        start(&dir, &config, "new", &repo);

        let ended = |id: &str| Session::load(&dir, id).unwrap().ended;
        assert!(ended("replaced"));
        assert!(dir.join("replaced.dirty").exists());
        assert!(
            ended("forgotten"),
            "a session idle for half an hour is over"
        );
        assert!(!ended("mid-turn"), "a running turn is not left behind");
        assert!(!ended("just-used"), "a session in use is not left behind");
        assert!(
            !ended("other-folder"),
            "another folder's session may be in use"
        );
        // The replaced session's final reply is still flushed.
        let replaced = Session::load(&dir, "replaced").unwrap();
        assert!(replaced.stops > replaced.stops_handled);
    }

    #[test]
    fn an_ended_session_used_again_reopens_its_run() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("trace");
        fs::create_dir_all(&dir).unwrap();
        let repo = root.path().join("repo");
        let config = root.path().join("config.json");
        fs::write(
            &config,
            r#"{"worker_id":"9b0f4c4e-8f43-4a07-9a3e-3d2b0c3e1f10"}"#,
        )
        .unwrap();

        waiting_session(&dir, "s-1", &repo, 1, Duration::ZERO);
        let mut session = Session::load(&dir, "s-1").unwrap();
        session.ended = true;
        session.finalized = true;
        session.execution_reported = true;
        session.save(&dir).unwrap();

        assert_eq!(
            prompt(&dir, &config, &repo, "one more thing"),
            HookOutcome::Continue
        );
        let session = Session::load(&dir, "s-1").unwrap();
        assert!(!session.ended && !session.finalized);
        // The next flush starts the run again; RustGrid reopens the same one.
        assert!(session.run_id.is_none());
        assert!(session.ticket.is_some());
        assert_eq!(session.generation, 1);
        assert_ne!(execution_id("run", 0), execution_id("run", 1));
    }

    #[test]
    fn a_reopen_during_a_flush_is_kept() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().to_path_buf();
        let repo = root.path().join("repo");
        waiting_session(&dir, "s-1", &repo, 1, Duration::ZERO);
        let mut flushed = Session::load(&dir, "s-1").unwrap();
        flushed.finalized = true;

        let mut current = Session::load(&dir, "s-1").unwrap();
        current.finalized = true;
        current.reopen();
        current.save(&dir).unwrap();

        save_merged(&dir, &flushed).unwrap();
        let merged = Session::load(&dir, "s-1").unwrap();
        assert!(merged.run_id.is_none() && !merged.finalized);
    }

    #[test]
    fn a_turn_that_opens_a_pull_request_ends_the_run() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().to_path_buf();
        let repo = root.path().join("repo");
        waiting_session(&dir, "s-1", &repo, 1, Duration::ZERO);
        let mut flushed = Session::load(&dir, "s-1").unwrap();
        flushed.pull_requests = vec!["https://github.com/RustGrid/x/pull/57".into()];

        end_on_pull_request(&dir, &mut flushed).unwrap();
        assert!(flushed.ended);
        let saved = Session::load(&dir, "s-1").unwrap();
        assert!(saved.ended);
        assert_eq!(saved.pull_requests_ended, 1);

        // Reopened by another prompt, the run ends again only on a new PR.
        let mut current = saved;
        current.finalized = true;
        current.reopen();
        current.save(&dir).unwrap();
        assert!(current.pull_requests.len() <= current.pull_requests_ended);
    }

    #[test]
    fn a_pull_request_does_not_end_a_turn_already_running() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().to_path_buf();
        let repo = root.path().join("repo");
        waiting_session(&dir, "s-1", &repo, 2, Duration::ZERO);
        let mut flushed = Session::load(&dir, "s-1").unwrap();
        flushed.pull_requests = vec!["https://github.com/RustGrid/x/pull/57".into()];

        end_on_pull_request(&dir, &mut flushed).unwrap();
        assert!(!flushed.ended);
        assert!(!Session::load(&dir, "s-1").unwrap().ended);
    }

    #[test]
    fn a_run_another_sign_in_owns_stops_uploading() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().to_path_buf();
        let repo = root.path().join("repo");
        waiting_session(&dir, "s-1", &repo, 1, Duration::ZERO);

        assert!(!refuse_run(&dir, "s-1", "run-other").unwrap());
        assert!(Session::load(&dir, "s-1").unwrap().refused_run.is_none());

        assert!(refuse_run(&dir, "s-1", "run-s-1").unwrap());
        let session = Session::load(&dir, "s-1").unwrap();
        assert_eq!(session.refused_run.as_deref(), Some("run-s-1"));
        // Unrelated flush progress keeps the refusal.
        save_merged(&dir, &session).unwrap();
        assert!(Session::load(&dir, "s-1").unwrap().refused_run.is_some());
    }

    #[test]
    fn a_refused_earlier_ticket_run_is_dropped_so_the_new_one_uploads() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().to_path_buf();
        let repo = root.path().join("repo");
        waiting_session(&dir, "s-1", &repo, 1, Duration::ZERO);
        let mut session = Session::load(&dir, "s-1").unwrap();
        session.previous_run = Some(PreviousRun {
            run_id: "run-old".into(),
            ..PreviousRun::default()
        });
        session.save(&dir).unwrap();

        assert!(refuse_run(&dir, "s-1", "run-old").unwrap());
        let session = Session::load(&dir, "s-1").unwrap();
        assert!(session.previous_run.is_none());
        assert!(session.refused_run.is_none());
    }

    #[test]
    fn flush_problems_are_kept_until_a_flush_succeeds() {
        let root = tempfile::tempdir().unwrap();
        let error = anyhow::anyhow!("RustGrid answered 409");
        record_problem(root.path(), "s-1", Some(&error));
        let text = fs::read_to_string(problem_path(root.path(), "s-1")).unwrap();
        assert!(text.contains("RustGrid answered 409"), "{text}");
        record_problem(root.path(), "s-1", None);
        assert!(!problem_path(root.path(), "s-1").exists());
    }

    #[test]
    fn session_ids_cannot_escape_the_trace_directory() {
        assert!(valid_session_id("b1d026a4-cf3a-4f40-a325-5d5cdcea34d4"));
        assert!(!valid_session_id("../../etc/passwd"));
        assert!(!valid_session_id(""));
    }

    /// RustGrid answering every request the pull request cases make.
    fn rustgrid_for_pull_requests() -> (String, std::sync::mpsc::Receiver<Received>) {
        scripted_rustgrid(|_| (200, json!({}).to_string()))
    }

    /// Reports a pull request opened by a session linked to ADD-493, and
    /// returns the requests RustGrid received.
    fn report_pull_request(repository: &str, branch: &str) -> Vec<Received> {
        let (url, requests) = rustgrid_for_pull_requests();
        let client = RustGridClient::for_tests(&url);
        let mut session = Session {
            ticket: Some(LinkedTicket {
                key: "ADD-493".into(),
                id: Some("ticket-1".into()),
                title: None,
                unconfirmed: false,
            }),
            run_id: Some("run-1".into()),
            ..Session::default()
        };
        report_item(
            &client,
            &mut session,
            "run-1",
            Some("ticket-1"),
            &TraceItem::PullRequest {
                url: format!("https://github.com/{repository}/pull/508"),
                number: Some(508),
                repository: Some(repository.into()),
                branch: Some(branch.into()),
            },
        )
        .unwrap();
        assert_eq!(session.pull_requests.len(), 1);
        requests.try_iter().collect()
    }

    fn attached(requests: &[Received]) -> bool {
        requests
            .iter()
            .any(|request| request.line == "POST /tickets/ticket-1/external-links")
    }

    fn opened_event(requests: &[Received]) -> bool {
        requests.iter().any(|request| {
            request.line == "POST /agent-runs/run-1/events"
                && request.body["data"]["event_type"] == "ide.pull_request"
        })
    }

    #[test]
    fn a_pull_request_from_the_sessions_working_branch_is_attached() {
        let requests = report_pull_request("RustGrid/app", TICKET_BRANCH);
        assert!(attached(&requests));
        assert!(opened_event(&requests));
    }

    #[test]
    fn a_pull_request_from_an_unrelated_branch_is_only_recorded_on_the_run() {
        let requests = report_pull_request("RustGrid/app", "regenerate-api-client");
        assert!(!attached(&requests));
        assert!(opened_event(&requests));
        // A branch naming another ticket is not this ticket's work either.
        let requests = report_pull_request("RustGrid/app", "rustgrid/add-499-run-sessions");
        assert!(!attached(&requests));
        assert!(opened_event(&requests));
    }

    /// A session linked to ADD-610's run, with a transcript holding the
    /// link's prompt. No cycle is tied to it yet: a person opens cycles in
    /// RustGrid, and a prompt takes the open one up.
    fn l1_session(dir: &Path, repo: &Path) -> Session {
        let transcript = dir.join("transcript.jsonl");
        fs::write(
            &transcript,
            format!(
                "{}\n",
                json!({"type": "user", "uuid": "u-link", "message": {"role": "user", "content": "/rustgrid-link ADD-610"}})
            ),
        )
        .unwrap();
        let session = Session {
            session_id: "s-1".into(),
            transcript_path: Some(transcript),
            cwd: Some(repo.to_path_buf()),
            ticket: Some(LinkedTicket {
                key: "ADD-610".into(),
                id: Some("ticket-1".into()),
                title: Some("Rename the flag".into()),
                unconfirmed: false,
            }),
            run_id: Some("run-1".into()),
            execution_reported: true,
            prompts: 1,
            ..Session::default()
        };
        session.save(dir).unwrap();
        session
    }

    /// Claude Code's `UserPromptSubmit` for an L1 session, as `hook_in` runs
    /// it once the session is linked: the cycle is taken up before the
    /// prompt reaches Claude, and the session saved.
    fn l1_prompt(client: &RustGridClient, dir: &Path) -> Option<HookOutcome> {
        let mut session = Session::load(dir, "s-1").unwrap();
        session.cycles.retain(|cycle| !cycle.closed);
        let length = fs::metadata(session.transcript_path.as_ref().unwrap())
            .unwrap()
            .len();
        let outcome = cycle::on_prompt(client, &mut session, length);
        if !matches!(outcome, Some(HookOutcome::Block(_))) {
            session.prompts += 1;
        }
        session.save(dir).unwrap();
        outcome
    }

    fn append(path: &Path, records: &[Value]) {
        let mut file = OpenOptions::new().append(true).open(path).unwrap();
        for record in records {
            writeln!(file, "{record}").unwrap();
        }
    }

    /// One turn: the prompt, a read, an edit, a test run and Claude's reply
    /// with `status`.
    fn turn(transcript: &Path, status: &str) {
        append(
            transcript,
            &[
                json!({"type": "user", "uuid": "u-1", "message": {"role": "user", "content": "Go ahead with the L1 cycle"}}),
                json!({"type": "assistant", "uuid": "a-1", "message": {"id": "m-1", "content": [
                    {"type": "tool_use", "id": "toolu_read", "name": "Read", "input": {"file_path": "src/cli.rs"}},
                    {"type": "tool_use", "id": "toolu_edit", "name": "Edit", "input": {"file_path": "src/cli.rs"}}
                ]}}),
                json!({"type": "user", "uuid": "u-2", "toolUseResult": {}, "message": {"content": [
                    {"type": "tool_result", "tool_use_id": "toolu_read", "content": "fn main() {}"},
                    {"type": "tool_result", "tool_use_id": "toolu_edit", "content": "ok"}
                ]}}),
                // A subagent's prompt is not a human prompt.
                json!({"type": "user", "uuid": "u-side", "isSidechain": true, "message": {"role": "user", "content": "Find every use of --fast"}}),
                json!({"type": "assistant", "uuid": "a-2", "message": {"id": "m-2", "content": [
                    {"type": "tool_use", "id": "toolu_bash", "name": "Bash", "input": {"command": "cargo test"}}
                ]}}),
                json!({"type": "user", "uuid": "u-3", "toolUseResult": {}, "message": {"content": [
                    {"type": "tool_result", "tool_use_id": "toolu_bash", "content": "test result: ok"}
                ]}}),
                json!({"type": "assistant", "uuid": "a-3", "message": {"id": "m-3", "content": [
                    {"type": "text", "text": format!("Renamed it.\nRUSTGRID_AGENT_STATUS: {status}\nRUSTGRID_RESULT: Renamed --fast to --quick; cargo test passed.\nRUSTGRID_NEXT_STEP: Review the diff and commit it.")}
                ]}}),
            ],
        );
    }

    /// Claude Code's Stop hook, as `hook_in` records it.
    fn stop(dir: &Path) {
        let mut session = Session::load(dir, "s-1").unwrap();
        session.stops += 1;
        session.end_cycle_turns(false);
        session.save(dir).unwrap();
    }

    const INSTRUCTION: &str = "Rename --fast to --quick in src/cli.rs, nothing else.";
    /// The action kind the person chose when opening `cycle-1`.
    const CHOSEN: &str = "file_change";

    /// `L1CycleResponse` for `cycle-1`: the example of RustGrid's contract
    /// with this `state`, `termination_reason`, the person's instruction and
    /// the action kind they chose.
    fn l1_cycle(state: &str, reason: Option<&str>) -> Value {
        let mut cycle =
            cycle::contract::document()["components"]["schemas"]["L1CycleResponse"]["example"]
                .clone();
        cycle["id"] = json!("cycle-1");
        cycle["state"] = json!(state);
        cycle["termination_reason"] = json!(reason);
        cycle["instruction"] = json!(INSTRUCTION);
        cycle["chosen_action_kind"] = json!(CHOSEN);
        cycle["action_class"] = json!("write_code");
        cycle["instructed_by"] = json!(PERSON);
        cycle
    }

    /// The person signed in on this computer, who instructed `cycle-1`.
    const PERSON: &str = "9e8d7c6b-5a4f-4e3d-2c1b-0a9f8e7d6c5b";

    /// `ErrorEnvelope` as RustGrid sends it.
    fn envelope(code: &str, message: &str) -> String {
        json!({"code": code, "message": message, "error": message, "request_id": null}).to_string()
    }

    /// RustGrid for an L1 session: the ticket's project is at `level`, the
    /// run's cycles are `cycles`, and every other answer comes from
    /// `respond`, falling back to `200 {}`.
    fn l1_rustgrid(
        level: &'static str,
        cycles: impl Fn() -> Vec<Value> + Send + 'static,
        respond: impl Fn(&str) -> Option<(u16, String)> + Send + 'static,
    ) -> (RustGridClient, std::sync::mpsc::Receiver<Received>) {
        let (url, requests) = scripted_rustgrid(move |request| {
            if let Some(answer) = respond(&request.line) {
                return answer;
            }
            match request.line.as_str() {
                "GET /tickets/ticket-1" => (
                    200,
                    json!({"id": "ticket-1", "project_id": "project-1", "title": "Rename the flag"})
                        .to_string(),
                ),
                "GET /users/me" => (200, json!({"id": PERSON}).to_string()),
                "GET /projects/project-1/autonomy" => (
                    200,
                    json!({"autonomy_level": level, "l1_default_maximum_cycles": null, "l1_default_maximum_duration_seconds": null}).to_string(),
                ),
                "GET /agent-runs/run-1/l1-cycles" => {
                    (200, json!({"items": cycles()}).to_string())
                }
                "GET /agent-runs/run-1/l1-contract" => (
                    200,
                    cycle::contract::document()["components"]["schemas"]["L1ContractResponse"]
                        ["example"]
                        .to_string(),
                ),
                _ => (200, "{}".into()),
            }
        });
        (RustGridClient::for_tests(&url), requests)
    }

    /// The L1 calls among `requests`, as `METHOD path-after-the-run`.
    fn l1_calls(requests: &[Received]) -> Vec<(String, &Received)> {
        requests
            .iter()
            .filter_map(|request| {
                let (method, path) = request.line.split_once(' ')?;
                let rest = path.strip_prefix("/agent-runs/run-1/l1-")?;
                Some((format!("{method} l1-{rest}"), request))
            })
            .collect()
    }

    fn l1_lines(requests: &[Received]) -> Vec<String> {
        l1_calls(requests)
            .into_iter()
            .map(|(line, _)| line)
            .collect()
    }

    /// Every L1 call is an operation of RustGrid's contract, sent with the
    /// worker credential, and none is one a person's session alone may make:
    /// opening a cycle, confirming or declining its action.
    fn assert_worker_calls(requests: &[Received]) {
        for (line, request) in l1_calls(requests) {
            let (method, rest) = line.split_once(' ').unwrap();
            let template = rest
                .replace("l1-cycles/cycle-1", "l1-cycles/{cycle_id}")
                .to_owned();
            cycle::contract::assert_operation(
                &method.to_ascii_lowercase(),
                &format!("/agent-runs/{{run_id}}/{template}"),
            );
            assert_eq!(request.authorization.as_deref(), Some(WORKER_CREDENTIAL));
            assert!(
                !matches!(
                    line.as_str(),
                    "POST l1-cycles"
                        | "POST l1-cycles/cycle-1/confirm"
                        | "POST l1-cycles/cycle-1/decline"
                ),
                "{line} is a person's"
            );
        }
    }

    /// What the tracer's client authenticates with: the worker credential
    /// `rustgrid-agent login` stored (`AppContext::require_api_key`), here
    /// the test client's stand-in for it.
    const WORKER_CREDENTIAL: &str = "Bearer test-key";

    #[test]
    fn the_cycle_a_person_opened_is_declared_before_its_turn_then_reported_and_handed_back() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().to_path_buf();
        let repo = repo_on("agent/add-610-rename-the-flag");
        let (client, requests) = l1_rustgrid(
            "l1",
            || vec![l1_cycle("instructed", None)],
            |line| match line {
                "POST /agent-runs/run-1/l1-cycles/cycle-1/action" => {
                    Some((200, l1_cycle("executing", None).to_string()))
                }
                "POST /agent-runs/run-1/l1-cycles/cycle-1/result" => {
                    Some((200, l1_cycle("reported", Some("completed")).to_string()))
                }
                "POST /agent-runs/run-1/l1-cycles/cycle-1/close" => {
                    Some((200, l1_cycle("returned", Some("completed")).to_string()))
                }
                _ => None,
            },
        );
        let session = l1_session(&dir, repo.path());
        let transcript = session.transcript_path.clone().unwrap();

        // Before the prompt reaches Claude: the action is declared.
        let Some(HookOutcome::Context(text)) = l1_prompt(&client, &dir) else {
            panic!("the prompt goes on, told about its cycle");
        };
        assert!(text.contains("L1 cycle 1"), "{text}");
        assert!(text.contains(INSTRUCTION), "{text}");
        assert!(text.contains("`file_change`"), "{text}");
        assert!(text.contains("rustgrid.l1.contract.v1"), "{text}");
        assert!(text.contains("RUSTGRID_AGENT_STATUS:"), "{text}");
        let before: Vec<Received> = requests.try_iter().collect();
        assert_eq!(
            l1_lines(&before),
            [
                "GET l1-cycles",
                "POST l1-cycles/cycle-1/action",
                "GET l1-contract"
            ]
        );
        let action = &l1_calls(&before)[1].1.body;
        cycle::contract::assert_conforms("ReportL1ActionRequest", action);
        assert_eq!(
            action,
            &json!({
                "action_kind": "file_change",
                "action_class": "write_code",
                "action_summary": INSTRUCTION,
            })
        );
        // Only RustGrid's digest of the concrete form is optional, and
        // before the turn there is no concrete form to digest.
        assert!(action.get("action_digest").is_none());

        // The turn runs: nothing more is sent on the cycle until it ends.
        turn(&transcript, "COMPLETED");
        flush_pass(&client, &dir, "s-1").unwrap();
        let during: Vec<Received> = requests.try_iter().collect();
        assert!(l1_calls(&during).is_empty());

        stop(&dir);
        flush_pass(&client, &dir, "s-1").unwrap();
        let after: Vec<Received> = requests.try_iter().collect();
        assert_eq!(
            l1_lines(&after),
            [
                "POST l1-cycles/cycle-1/result",
                "POST l1-cycles/cycle-1/close"
            ]
        );
        let calls = l1_calls(&after);
        let result = &calls[0].1.body;
        cycle::contract::assert_conforms("ReportL1ResultRequest", result);
        assert_eq!(result["termination_reason"], "completed");
        assert_eq!(
            result["outcome_summary"],
            "Renamed --fast to --quick; cargo test passed."
        );
        assert_eq!(
            result["next_recommendation"],
            "Review the diff and commit it."
        );
        // The edit was the declared action, so the result names none.
        assert!(result.get("action_kind").is_none());
        let evidence = result["evidence"].as_array().unwrap();
        assert!(evidence.contains(&json!({"kind": "file", "ref": "src/cli.rs"})));
        assert!(evidence.iter().any(|item| item["kind"] == "command"
            && item["ref"] == event_key("run-1", "toolu_bash")
            && item["exit_code"] == 0));
        // Closing has no body.
        assert_eq!(calls[1].1.body, Value::Null);
        // No L1 write needs `If-Match`: RustGrid's middleware asks it of
        // POST only for a ticket's `assign` and `labels`
        // (`requires_if_match`), and none is sent.
        assert!(after.iter().all(|request| request.if_match.is_none()));
        assert_worker_calls(&before);
        assert_worker_calls(&after);

        // Flushing again reports nothing twice, and the next prompt finds
        // the cycle returned: no other cycle waits.
        flush_pass(&client, &dir, "s-1").unwrap();
        assert!(l1_calls(&requests.try_iter().collect::<Vec<_>>()).is_empty());
    }

    #[test]
    fn without_an_open_cycle_nothing_is_written_and_the_person_is_told() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().to_path_buf();
        let repo = repo_on("main");
        let (client, requests) = l1_rustgrid(
            "l1",
            || vec![l1_cycle("returned", Some("completed"))],
            |_| None,
        );
        l1_session(&dir, repo.path());
        let Some(HookOutcome::Context(text)) = l1_prompt(&client, &dir) else {
            panic!("the prompt goes on, told why it is not a cycle");
        };
        assert!(
            text.contains("A person must open a cycle for this run (run-1) in RustGrid first"),
            "{text}"
        );
        let received: Vec<Received> = requests.try_iter().collect();
        assert!(
            received
                .iter()
                .all(|request| request.line.starts_with("GET ")),
            "nothing is written"
        );
        assert_eq!(l1_lines(&received), ["GET l1-cycles"]);
        assert!(Session::load(&dir, "s-1").unwrap().cycles.is_empty());
        // The ticket's project is read once.
        l1_prompt(&client, &dir);
        let received: Vec<Received> = requests.try_iter().collect();
        assert!(
            !received
                .iter()
                .any(|request| request.line == "GET /tickets/ticket-1")
        );

        // A session in a project that is not at L1 is not told anything, and
        // its run's cycles are not read.
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().to_path_buf();
        let (client, requests) = l1_rustgrid("off", Vec::new, |_| None);
        l1_session(&dir, repo.path());
        assert_eq!(l1_prompt(&client, &dir), None);
        let received: Vec<Received> = requests.try_iter().collect();
        assert!(l1_calls(&received).is_empty());
        // One whose project RustGrid cannot be asked about now, and was never
        // read below L1, is held rather than let through; its cycles are not
        // read.
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().to_path_buf();
        let (client, requests) = l1_rustgrid("l1", Vec::new, |line| {
            (line == "GET /projects/project-1/autonomy")
                .then(|| (503, envelope("unavailable", "try later")))
        });
        l1_session(&dir, repo.path());
        assert!(matches!(
            l1_prompt(&client, &dir),
            Some(HookOutcome::Block(_))
        ));
        assert!(l1_calls(&requests.try_iter().collect::<Vec<_>>()).is_empty());
    }

    #[test]
    fn a_cycle_opened_without_a_kind_gets_a_question_and_no_action() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().to_path_buf();
        let repo = repo_on("main");
        let vague = || {
            let mut cycle = l1_cycle("instructed", None);
            // The person left the action kind open: nothing is guessed, even
            // from an instruction whose words name one.
            cycle["chosen_action_kind"] = Value::Null;
            cycle["instruction"] = json!("file_change: fix whatever you find in the CLI.");
            cycle
        };
        let (client, requests) = l1_rustgrid(
            "l1",
            move || vec![vague()],
            |line| match line {
                "POST /agent-runs/run-1/l1-cycles/cycle-1/clarification" => Some((
                    200,
                    l1_cycle("reported", Some("needs_clarification")).to_string(),
                )),
                "POST /agent-runs/run-1/l1-cycles/cycle-1/close" => Some((
                    200,
                    l1_cycle("returned", Some("needs_clarification")).to_string(),
                )),
                _ => None,
            },
        );
        l1_session(&dir, repo.path());
        let Some(HookOutcome::Context(text)) = l1_prompt(&client, &dir) else {
            panic!("the prompt goes on, told the question");
        };
        assert!(text.contains(cycle::CHOOSE_A_KIND), "{text}");
        assert!(text.contains("choosing exactly one action kind"), "{text}");
        assert!(text.contains("do not carry it out"), "{text}");
        let received: Vec<Received> = requests.try_iter().collect();
        assert_eq!(
            l1_lines(&received),
            [
                "GET l1-cycles",
                "POST l1-cycles/cycle-1/clarification",
                "POST l1-cycles/cycle-1/close"
            ]
        );
        cycle::contract::assert_conforms(
            "RequestL1ClarificationRequest",
            &l1_calls(&received)[1].1.body,
        );
        assert_worker_calls(&received);
        // No action was declared, and no turn is tied to the cycle.
        assert!(Session::load(&dir, "s-1").unwrap().cycles.is_empty());
    }

    #[test]
    fn an_action_held_for_confirmation_waits_for_a_person_and_is_never_confirmed_here() {
        use std::sync::{Arc, Mutex};
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().to_path_buf();
        let repo = repo_on("main");
        let state = Arc::new(Mutex::new("awaiting_confirmation"));
        let current = state.clone();
        let (client, requests) = l1_rustgrid(
            "l1",
            || vec![l1_cycle("instructed", None)],
            move |line| {
                let state = *current.lock().unwrap();
                match line {
                    "POST /agent-runs/run-1/l1-cycles/cycle-1/action" => {
                        Some((200, l1_cycle("awaiting_confirmation", None).to_string()))
                    }
                    "GET /agent-runs/run-1/l1-cycles/cycle-1" => {
                        let mut cycle = l1_cycle(state, None);
                        cycle["action_class"] = json!("write_code");
                        Some((200, cycle.to_string()))
                    }
                    "GET /agent-runs/run-1/l1-cycles/cycle-1/confirmation" => Some((
                        200,
                        cycle::contract::document()["components"]["schemas"]
                            ["L1ConfirmationResponse"]["example"]
                            .to_string(),
                    )),
                    "POST /agent-runs/run-1/l1-cycles/cycle-1/result" => {
                        Some((200, l1_cycle("reported", Some("completed")).to_string()))
                    }
                    "POST /agent-runs/run-1/l1-cycles/cycle-1/close" => {
                        Some((200, l1_cycle("returned", Some("completed")).to_string()))
                    }
                    _ => None,
                }
            },
        );
        let session = l1_session(&dir, repo.path());
        let transcript = session.transcript_path.clone().unwrap();

        // The prompt waits: a person decides in RustGrid, never this tool.
        let Some(HookOutcome::Block(reason)) = l1_prompt(&client, &dir) else {
            panic!("a held action holds the prompt");
        };
        assert!(reason.contains("for a person's confirmation"), "{reason}");
        assert!(reason.contains("`comments:create`"), "{reason}");
        assert!(reason.contains("never confirms or declines"), "{reason}");
        let received: Vec<Received> = requests.try_iter().collect();
        assert_eq!(
            l1_lines(&received),
            [
                "GET l1-cycles",
                "POST l1-cycles/cycle-1/action",
                "GET l1-cycles/cycle-1/confirmation"
            ]
        );
        assert_worker_calls(&received);
        // A Stop of another turn does not end a held cycle's turn, and the
        // flush sends it no result.
        stop(&dir);
        flush_pass(&client, &dir, "s-1").unwrap();
        assert!(l1_calls(&requests.try_iter().collect::<Vec<_>>()).is_empty());

        // Still undecided: the next prompt waits again, with nothing written.
        assert!(matches!(
            l1_prompt(&client, &dir),
            Some(HookOutcome::Block(_))
        ));
        let received: Vec<Received> = requests.try_iter().collect();
        assert!(
            received
                .iter()
                .all(|request| request.line.starts_with("GET "))
        );

        // A person confirmed in RustGrid: this prompt's turn carries it out.
        *state.lock().unwrap() = "executing";
        let Some(HookOutcome::Context(text)) = l1_prompt(&client, &dir) else {
            panic!("a confirmed action runs");
        };
        assert!(text.contains("a person confirmed it"), "{text}");
        requests.try_iter().count();
        turn(&transcript, "COMPLETED");
        stop(&dir);
        flush_pass(&client, &dir, "s-1").unwrap();
        let received: Vec<Received> = requests.try_iter().collect();
        assert_eq!(
            l1_lines(&received),
            [
                "POST l1-cycles/cycle-1/result",
                "POST l1-cycles/cycle-1/close"
            ]
        );
        assert_worker_calls(&received);
        // The turn after the confirmation is the cycle's, not the turn that
        // ran while it waited.
        let result = &l1_calls(&received)[0].1.body;
        assert_eq!(result["termination_reason"], "completed");
        assert!(
            result["evidence"]
                .as_array()
                .unwrap()
                .contains(&json!({"kind": "file", "ref": "src/cli.rs"}))
        );
    }

    /// AGENT-101, end to end: a person opens a `ticket_comment` cycle whose
    /// instruction quotes the comment, RustGrid holds it for confirmation,
    /// and once confirmed the turn posts exactly that comment on the
    /// session's ticket with one call and no file. Nothing else passes the
    /// gate, before the confirmation or after it, and the result names the
    /// declared action only.
    #[test]
    fn a_confirmed_ticket_comment_cycle_posts_its_quoted_comment_and_nothing_else() {
        use std::sync::{Arc, Mutex};
        const QUOTING: &str =
            "Post this comment on the ticket: \"Renamed --fast to --quick; the gate is green.\"";
        const COMMENT: &str = r#"rustgrid-agent api POST /tickets/ADD-610/comments --json '{"body":"Renamed --fast to --quick; the gate is green."}'"#;
        let comment_cycle = |state: &str, reason: Option<&str>| {
            let mut cycle = l1_cycle(state, reason);
            cycle["instruction"] = json!(QUOTING);
            cycle["chosen_action_kind"] = json!("ticket_comment");
            cycle["action_class"] = json!("write_ticket");
            cycle
        };
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().to_path_buf();
        let repo = repo_on("main");
        let state = Arc::new(Mutex::new("awaiting_confirmation"));
        let current = state.clone();
        let (client, requests) = l1_rustgrid(
            "l1",
            move || vec![comment_cycle("instructed", None)],
            move |line| {
                let state = *current.lock().unwrap();
                match line {
                    "POST /agent-runs/run-1/l1-cycles/cycle-1/action" => Some((
                        200,
                        comment_cycle("awaiting_confirmation", None).to_string(),
                    )),
                    "GET /agent-runs/run-1/l1-cycles/cycle-1" => {
                        Some((200, comment_cycle(state, None).to_string()))
                    }
                    "POST /agent-runs/run-1/l1-cycles/cycle-1/result" => Some((
                        200,
                        comment_cycle("reported", Some("completed")).to_string(),
                    )),
                    "POST /agent-runs/run-1/l1-cycles/cycle-1/close" => Some((
                        200,
                        comment_cycle("returned", Some("completed")).to_string(),
                    )),
                    _ => None,
                }
            },
        );
        let session = l1_session(&dir, repo.path());
        let transcript = session.transcript_path.clone().unwrap();
        let bash = |command: &str| pre_tool(&dir, "Bash", json!({"command": command}));
        let held = |outcome: HookOutcome, why: &str| {
            let HookOutcome::Block(reason) = outcome else {
                panic!("held: {why}");
            };
            assert!(reason.contains(why), "{reason}");
        };

        // Declared as the kind the person chose, and held for a person.
        assert!(matches!(
            l1_prompt(&client, &dir),
            Some(HookOutcome::Block(_))
        ));
        let received: Vec<Received> = requests.try_iter().collect();
        assert_eq!(
            l1_calls(&received)[1].1.body,
            json!({
                "action_kind": "ticket_comment",
                "action_class": "write_ticket",
                "action_summary": QUOTING,
            })
        );
        // Not confirmed yet: the comment does not run.
        held(bash(COMMENT), "for a person's confirmation");

        // A person confirmed in RustGrid: the turn is told the one call.
        *state.lock().unwrap() = "executing";
        let Some(HookOutcome::Context(text)) = l1_prompt(&client, &dir) else {
            panic!("a confirmed action runs");
        };
        assert!(text.contains("a person confirmed it"), "{text}");
        assert!(text.contains("as `ticket_comment`"), "{text}");
        assert!(text.contains("--json '{\"body\":\"<text>\"}'"), "{text}");
        requests.try_iter().count();

        // What the ticket reported: no file can be written for the body.
        held(
            pre_tool(&dir, "Write", json!({"file_path": "body.json"})),
            "`write_code` write",
        );
        held(
            pre_tool(
                &dir,
                "Write",
                json!({"file_path": "/private/tmp/x/body.json"}),
            ),
            "cannot be told from the call",
        );
        held(
            bash("rustgrid-agent api POST /tickets/ADD-610/comments --input body.json"),
            "not that one call written literally",
        );
        // Another text, another ticket, another write to the ticket.
        held(
            bash(
                r#"rustgrid-agent api POST /tickets/ADD-610/comments --json '{"body":"The gate is green."}'"#,
            ),
            "not one the cycle's instruction quotes",
        );
        held(
            bash(&COMMENT.replace("ADD-610", "ADD-611")),
            "not the comments of this session's ticket ADD-610",
        );
        held(
            bash(r#"rustgrid-agent api PATCH /tickets/ADD-610 --json '{"status":"done"}'"#),
            "`objective_changing` write",
        );
        // The confirmed comment, by the ticket's key or its id.
        assert_eq!(bash(COMMENT), HookOutcome::Continue);
        assert_eq!(
            bash(&COMMENT.replace("ADD-610", "ticket-1")),
            HookOutcome::Continue
        );

        // The turn posts it; the result is the declared action's.
        append(
            &transcript,
            &[
                json!({"type": "user", "uuid": "u-1", "message": {"role": "user", "content": "Go ahead with the L1 cycle"}}),
                json!({"type": "assistant", "uuid": "a-1", "message": {"id": "m-1", "content": [
                    {"type": "tool_use", "id": "toolu_comment", "name": "Bash", "input": {"command": COMMENT}}
                ]}}),
                json!({"type": "user", "uuid": "u-2", "toolUseResult": {}, "message": {"content": [
                    {"type": "tool_result", "tool_use_id": "toolu_comment", "content": "{\"id\": \"c-1\"}"}
                ]}}),
                json!({"type": "assistant", "uuid": "a-2", "message": {"id": "m-2", "content": [
                    {"type": "text", "text": "Posted.\nRUSTGRID_AGENT_STATUS: COMPLETED\nRUSTGRID_RESULT: Posted the comment."}
                ]}}),
            ],
        );
        stop(&dir);
        flush_pass(&client, &dir, "s-1").unwrap();
        let received: Vec<Received> = requests.try_iter().collect();
        let calls = l1_calls(&received);
        let result = &calls
            .iter()
            .find(|(line, _)| line == "POST l1-cycles/cycle-1/result")
            .expect("the result is reported")
            .1
            .body;
        cycle::contract::assert_conforms("ReportL1ResultRequest", result);
        assert_eq!(result["termination_reason"], "completed");
        assert!(result.get("action_kind").is_none(), "{result}");
        assert!(result.get("action_class").is_none(), "{result}");
        assert!(
            result["evidence"]
                .as_array()
                .unwrap()
                .iter()
                .any(|item| item["kind"] == "command"
                    && item["ref"] == event_key("run-1", "toolu_comment")),
            "{result}"
        );
        assert_worker_calls(&received);
        // The turn is over: the session is no longer gated.
        assert_eq!(bash("git status"), HookOutcome::Continue);
    }

    #[test]
    fn a_held_action_a_person_declined_is_handed_back_without_running() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().to_path_buf();
        let repo = repo_on("main");
        let (client, requests) = l1_rustgrid(
            "l1",
            || vec![l1_cycle("instructed", None)],
            |line| match line {
                "POST /agent-runs/run-1/l1-cycles/cycle-1/action" => {
                    Some((200, l1_cycle("awaiting_confirmation", None).to_string()))
                }
                "GET /agent-runs/run-1/l1-cycles/cycle-1" => {
                    Some((200, l1_cycle("reported", Some("declined")).to_string()))
                }
                "POST /agent-runs/run-1/l1-cycles/cycle-1/close" => {
                    Some((200, l1_cycle("returned", Some("declined")).to_string()))
                }
                _ => None,
            },
        );
        l1_session(&dir, repo.path());
        assert!(matches!(
            l1_prompt(&client, &dir),
            Some(HookOutcome::Block(_))
        ));
        requests.try_iter().count();
        let Some(HookOutcome::Context(text)) = l1_prompt(&client, &dir) else {
            panic!("the prompt goes on");
        };
        assert!(text.contains("ended `declined`"), "{text}");
        assert!(text.contains("Do not carry out its instruction"), "{text}");
        let received: Vec<Received> = requests.try_iter().collect();
        assert_eq!(
            l1_lines(&received),
            ["GET l1-cycles/cycle-1", "POST l1-cycles/cycle-1/close"]
        );
        // No result for an action that never ran.
        let session = Session::load(&dir, "s-1").unwrap();
        assert!(session.cycles.iter().all(|cycle| cycle.closed));
    }

    #[test]
    fn a_cycle_another_person_instructed_is_not_taken_up() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().to_path_buf();
        let repo = repo_on("main");
        let (client, requests) = l1_rustgrid(
            "l1",
            || {
                let mut cycle = l1_cycle("instructed", None);
                cycle["instructed_by"] = json!("00000000-0000-4000-8000-000000000000");
                vec![cycle]
            },
            |_| None,
        );
        l1_session(&dir, repo.path());
        let Some(HookOutcome::Context(text)) = l1_prompt(&client, &dir) else {
            panic!("the prompt goes on, told the cycle is not taken up");
        };
        assert!(
            text.contains("not instructed by the person signed in"),
            "{text}"
        );
        let received: Vec<Received> = requests.try_iter().collect();
        assert_eq!(l1_lines(&received), ["GET l1-cycles"]);
        assert!(Session::load(&dir, "s-1").unwrap().cycles.is_empty());
    }

    #[test]
    fn a_cycle_without_an_instructing_person_is_not_taken_up() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().to_path_buf();
        let repo = repo_on("main");
        let (client, requests) = l1_rustgrid(
            "l1",
            || {
                let mut cycle = l1_cycle("instructed", None);
                cycle.as_object_mut().unwrap().remove("instructed_by");
                vec![cycle]
            },
            |_| None,
        );
        l1_session(&dir, repo.path());
        assert!(matches!(
            l1_prompt(&client, &dir),
            Some(HookOutcome::Context(_))
        ));
        assert_eq!(
            l1_lines(&requests.try_iter().collect::<Vec<_>>()),
            ["GET l1-cycles"]
        );
    }

    #[test]
    fn an_unreadable_autonomy_level_holds_the_prompt_unless_the_session_is_below_l1() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().to_path_buf();
        let repo = repo_on("main");
        let (client, _requests) = l1_rustgrid(
            "l1",
            || vec![l1_cycle("returned", Some("completed"))],
            |line| {
                (line == "GET /projects/project-1/autonomy")
                    .then(|| (500, envelope("internal", "unavailable")))
            },
        );
        // Never read, as on the session's first prompt: it may be at L1.
        l1_session(&dir, repo.path());
        let Some(HookOutcome::Block(text)) = l1_prompt(&client, &dir) else {
            panic!("a level never read and unreadable now holds the prompt");
        };
        assert!(text.contains("may be at autonomy level L1"), "{text}");
        assert!(text.contains("could not read its level"), "{text}");

        // Last read at L1: held.
        let mut session = Session::load(&dir, "s-1").unwrap();
        session.l1 = Some(true);
        session.save(&dir).unwrap();
        let Some(HookOutcome::Block(text)) = l1_prompt(&client, &dir) else {
            panic!("a level that cannot be read holds an L1 session");
        };
        assert!(text.contains("was at autonomy level L1"), "{text}");

        // Last read below L1: left alone, as before.
        let mut session = Session::load(&dir, "s-1").unwrap();
        session.l1 = Some(false);
        session.save(&dir).unwrap();
        assert_eq!(l1_prompt(&client, &dir), None);
    }

    #[test]
    fn a_refused_level_or_project_does_not_hold_a_session_never_read_at_l1() {
        for (refused, status) in [
            ("GET /projects/project-1/autonomy", 403),
            ("GET /projects/project-1/autonomy", 404),
            ("GET /tickets/ticket-1", 403),
            ("GET /tickets/ticket-1", 404),
        ] {
            let root = tempfile::tempdir().unwrap();
            let dir = root.path().to_path_buf();
            let repo = repo_on("main");
            let (client, _requests) = l1_rustgrid("l1", Vec::new, move |line| {
                (line == refused).then(|| (status, envelope("forbidden", "no access")))
            });
            // Never read: a definitive refusal leaves the session as it was.
            l1_session(&dir, repo.path());
            assert_eq!(l1_prompt(&client, &dir), None, "{refused} {status}");
            assert_eq!(
                Session::load(&dir, "s-1").unwrap().l1,
                None,
                "asks again next time"
            );

            // Last read at L1: still held.
            let mut session = Session::load(&dir, "s-1").unwrap();
            session.l1 = Some(true);
            session.save(&dir).unwrap();
            assert!(
                matches!(l1_prompt(&client, &dir), Some(HookOutcome::Block(_))),
                "{refused} {status}"
            );
        }
    }

    #[test]
    fn reading_the_level_remembers_whether_the_session_is_at_l1() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().to_path_buf();
        let repo = repo_on("main");
        let (below, _requests) = l1_rustgrid("l2", Vec::new, |_| None);
        l1_session(&dir, repo.path());
        assert_eq!(l1_prompt(&below, &dir), None);
        assert_eq!(Session::load(&dir, "s-1").unwrap().l1, Some(false));

        let (at_l1, _requests) = l1_rustgrid("l1", Vec::new, |_| None);
        assert!(matches!(
            l1_prompt(&at_l1, &dir),
            Some(HookOutcome::Context(_))
        ));
        assert_eq!(Session::load(&dir, "s-1").unwrap().l1, Some(true));
    }

    #[test]
    fn a_project_that_cannot_be_looked_up_holds_the_prompt() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().to_path_buf();
        let repo = repo_on("main");
        let (client, _requests) = l1_rustgrid("l1", Vec::new, |line| {
            (line == "GET /tickets/ticket-1").then(|| (503, envelope("unavailable", "down")))
        });
        l1_session(&dir, repo.path());
        assert!(matches!(
            l1_prompt(&client, &dir),
            Some(HookOutcome::Block(_))
        ));
        assert_eq!(Session::load(&dir, "s-1").unwrap().project_id, None);
    }

    #[test]
    fn a_client_that_cannot_be_built_holds_the_prompt_of_a_session_not_below_l1() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().to_path_buf();
        let repo = repo_on("main");
        let mut session = l1_session(&dir, repo.path());
        let config = Path::new("/nonexistent/rustgrid-agent/config.json");
        let Some(HookOutcome::Block(text)) = prompt_cycle(config, &mut session) else {
            panic!("a client that cannot be built holds the prompt");
        };
        assert!(text.contains("could not read its level"), "{text}");

        session.l1 = Some(true);
        assert!(matches!(
            prompt_cycle(config, &mut session),
            Some(HookOutcome::Block(_))
        ));

        // Below L1, or with no run to take a cycle on: as before.
        session.l1 = Some(false);
        assert_eq!(prompt_cycle(config, &mut session), None);
        session.l1 = None;
        session.run_id = None;
        assert_eq!(prompt_cycle(config, &mut session), None);
    }

    #[test]
    fn relinking_forgets_the_person_and_the_level() {
        let mut session = Session {
            person_id: Some(PERSON.into()),
            l1: Some(true),
            project_id: Some("project-1".into()),
            ..Session::default()
        };
        session.forget_updates();
        assert_eq!(session.person_id, None);
        assert_eq!(session.l1, None);
        assert_eq!(session.project_id, None);
    }

    fn pre_tool(dir: &Path, tool: &str, input: Value) -> HookOutcome {
        hook_in(
            dir,
            Path::new("/nonexistent/config.json"),
            "PreToolUse",
            HookInput {
                session_id: "s-1".into(),
                tool_name: Some(tool.into()),
                tool_input: Some(input),
                ..HookInput::default()
            },
            false,
        )
        .unwrap()
    }

    #[test]
    fn writes_outside_the_declared_class_are_held_before_they_run() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().to_path_buf();
        let repo = repo_on("main");
        let mut session = l1_session(&dir, repo.path());
        let bash = |command: &str| json!({"command": command});

        // No cycle is carried out: nothing is held.
        assert_eq!(
            pre_tool(&dir, "Bash", bash("git push")),
            HookOutcome::Continue
        );

        session.cycles.push(cycle::Cycle {
            id: "cycle-1".into(),
            run_id: "run-1".into(),
            sequence: 1,
            declared_class: Some("write_code".into()),
            ..cycle::Cycle::default()
        });
        session.save(&dir).unwrap();
        let inside = repo.path().join("src/b.rs");
        // Inside the declared class, and reading, are let through.
        for (tool, input) in [
            ("Bash", bash("cargo test")),
            ("Bash", bash("git push origin x")),
            ("Bash", bash("mkdir -p src/x && cargo fmt")),
            ("Bash", bash("cargo test 2>&1 | tail -5 > /dev/null")),
            ("Bash", bash("sed -n '1,20p' src/a.rs")),
            (
                "Bash",
                bash("git commit -m \"$(cat <<'EOF'\nFix the flag\n\nIt was wrong.\nEOF\n)\""),
            ),
            ("Edit", json!({"file_path": "src/a.rs"})),
            ("Write", json!({"file_path": inside.to_str().unwrap()})),
            ("Read", json!({"file_path": "src/a.rs"})),
            ("TodoWrite", json!({"todos": []})),
        ] {
            assert_eq!(
                pre_tool(&dir, tool, input.clone()),
                HookOutcome::Continue,
                "{tool} {input}"
            );
        }
        // Another class is held, however the command is written.
        for (tool, input) in [
            ("Bash", bash("sh -c 'gh pr merge 3'")),
            ("Bash", bash("curl -X POST https://example.com/hook")),
            ("Bash", bash("gh api repos/o/r/issues -f title=x")),
            ("Task", json!({"description": "do it"})),
            ("Agent", json!({"description": "do it"})),
            ("mcp__linear__save_issue", json!({})),
        ] {
            let HookOutcome::Block(reason) = pre_tool(&dir, tool, input) else {
                panic!("{tool} is held");
            };
            assert!(reason.contains("held before it ran"), "{reason}");
        }
        // A script, inline code, an unknown program or tool, or a write that
        // can change what runs next is held even under `write_code`.
        for (tool, input) in [
            ("Bash", bash("./release.sh")),
            ("Bash", bash("bash scripts/deploy.sh")),
            (
                "Bash",
                bash("python3 -c 'import os; os.system(\"gh pr merge 3\")'"),
            ),
            ("Bash", bash("node -e 'require(\"child_process\")'")),
            ("Bash", bash("make deploy")),
            ("Bash", bash("npm install")),
            ("Bash", bash("echo 3 | xargs gh pr merge")),
            ("Bash", bash("git -c alias.p='!gh pr merge 3' p")),
            ("Bash", bash("GIT_SSH_COMMAND='sh -c x' git push")),
            ("Bash", bash("echo '{}' > ~/.rustgrid/trace/s-1.json")),
            ("Bash", bash("cp hook .git/hooks/pre-commit")),
            ("Bash", bash("bash <<EOF\ngh pr merge 3\nEOF")),
            ("Edit", json!({"file_path": "/etc/hosts"})),
            ("Write", json!({"file_path": ".claude/settings.json"})),
            ("FancyNewTool", json!({})),
        ] {
            let HookOutcome::Block(reason) = pre_tool(&dir, tool, input.clone()) else {
                panic!("{tool} {input} is held");
            };
            assert!(reason.contains("held before it ran"), "{reason}");
        }
        let HookOutcome::Block(reason) = pre_tool(&dir, "Bash", bash("perl x.pl")) else {
            panic!("a script is held");
        };
        assert!(reason.contains("cannot be told from the call"), "{reason}");

        // A cycle declared to read holds a push, which the words alone miss.
        let mut session = Session::load(&dir, "s-1").unwrap();
        session.cycles[0].declared_class = Some("analyse".into());
        session.save(&dir).unwrap();
        for command in [
            "git -C ../other push",
            "bash -c \"git push\"",
            "echo $(git push)",
            "cd x && git push",
            "./release.sh",
        ] {
            assert!(
                matches!(pre_tool(&dir, "Bash", bash(command)), HookOutcome::Block(_)),
                "{command}"
            );
        }
        assert!(matches!(
            pre_tool(&dir, "Edit", json!({"file_path": "src/a.rs"})),
            HookOutcome::Block(_)
        ));
        assert_eq!(
            pre_tool(&dir, "Bash", bash("cargo test && git status")),
            HookOutcome::Continue
        );

        // Once the turn ended, nothing is gated.
        let mut session = Session::load(&dir, "s-1").unwrap();
        session.cycles[0].turn_ended = true;
        session.save(&dir).unwrap();
        assert_eq!(
            pre_tool(&dir, "Bash", bash("git push")),
            HookOutcome::Continue
        );
    }

    #[test]
    fn a_session_file_that_cannot_be_read_holds_calls_only_in_an_l1_turn() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().to_path_buf();
        let repo = repo_on("main");
        let mut session = l1_session(&dir, repo.path());
        let marker = Session::gate_marker(&dir, "s-1");
        let edit = || pre_tool(&dir, "Edit", json!({"file_path": "src/a.rs"}));

        // Outside an L1 turn a broken session file lets work go on.
        assert!(!marker.exists());
        fs::write(Session::path(&dir, "s-1"), "{not json").unwrap();
        assert_eq!(edit(), HookOutcome::Continue);

        session.cycles.push(cycle::Cycle {
            id: "cycle-1".into(),
            run_id: "run-1".into(),
            sequence: 1,
            declared_class: Some("write_code".into()),
            ..cycle::Cycle::default()
        });
        session.save(&dir).unwrap();
        assert!(marker.exists());
        assert_eq!(edit(), HookOutcome::Continue);

        // During one, it holds every call: unreadable, or gone.
        fs::write(Session::path(&dir, "s-1"), "{not json").unwrap();
        let HookOutcome::Block(reason) = edit() else {
            panic!("an unreadable session holds calls in an L1 turn");
        };
        assert!(reason.contains("could not read the session"), "{reason}");
        fs::remove_file(Session::path(&dir, "s-1")).unwrap();
        assert!(matches!(edit(), HookOutcome::Block(_)));

        // Once the turn ended the marker goes.
        session.end_cycle_turns(false);
        session.save(&dir).unwrap();
        assert!(!marker.exists());
        assert_eq!(edit(), HookOutcome::Continue);
    }

    #[test]
    fn refusals_and_errors_from_rustgrid_are_told_and_never_invent_a_report() {
        use std::sync::{Arc, Mutex};
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().to_path_buf();
        let repo = repo_on("main");
        let action = Arc::new(Mutex::new((
            403,
            envelope(
                "l1_cycle_worker_mismatch",
                "this worker cannot report on the run's L1 cycles",
            ),
        )));
        let answer = action.clone();
        let list = Arc::new(Mutex::new((200u16, String::new())));
        let listed = list.clone();
        let result = Arc::new(Mutex::new((404u16, envelope("not_found", "not found"))));
        let reported = result.clone();
        let (url, requests) = scripted_rustgrid(move |request| match request.line.as_str() {
            "GET /tickets/ticket-1" => (200, json!({"project_id": "project-1"}).to_string()),
            "GET /users/me" => (200, json!({"id": PERSON}).to_string()),
            "GET /projects/project-1/autonomy" => {
                (200, json!({"autonomy_level": "l1"}).to_string())
            }
            "GET /agent-runs/run-1/l1-cycles" => match listed.lock().unwrap().clone() {
                (200, _) => (
                    200,
                    json!({"items": [l1_cycle("instructed", None)]}).to_string(),
                ),
                other => other,
            },
            "POST /agent-runs/run-1/l1-cycles/cycle-1/action" => answer.lock().unwrap().clone(),
            "POST /agent-runs/run-1/l1-cycles/cycle-1/result" => reported.lock().unwrap().clone(),
            "GET /agent-runs/run-1/l1-cycles/cycle-1" => {
                (200, l1_cycle("reported", Some("failed")).to_string())
            }
            "POST /agent-runs/run-1/l1-cycles/cycle-1/close" => {
                (200, l1_cycle("returned", Some("failed")).to_string())
            }
            _ => (200, "{}".into()),
        });
        let client = RustGridClient::for_tests(&url);
        let session = l1_session(&dir, repo.path());
        let transcript = session.transcript_path.clone().unwrap();

        // 403 with an L1 code: RustGrid's refusal, told with its code; the
        // cycle is not taken up and nothing else is written.
        let Some(HookOutcome::Context(text)) = l1_prompt(&client, &dir) else {
            panic!("a refusal never holds the prompt");
        };
        assert!(text.contains("403 l1_cycle_worker_mismatch"), "{text}");
        assert!(text.contains("do not carry out its instruction"), "{text}");
        let received: Vec<Received> = requests.try_iter().collect();
        assert_eq!(
            l1_lines(&received),
            ["GET l1-cycles", "POST l1-cycles/cycle-1/action"]
        );
        assert!(Session::load(&dir, "s-1").unwrap().cycles.is_empty());

        // 409 with an L1 code, likewise.
        *action.lock().unwrap() = (
            409,
            envelope(
                "l1_cycle_second_action",
                "an L1 cycle carries exactly one action",
            ),
        );
        let Some(HookOutcome::Context(text)) = l1_prompt(&client, &dir) else {
            panic!("a refusal never holds the prompt");
        };
        assert!(text.contains("409 l1_cycle_second_action"), "{text}");
        requests.try_iter().count();

        // 409 `l1_action_kind_mismatch`: RustGrid says the declared kind is
        // not the one the person chose. Told as a refusal; the cycle is not
        // taken up and nothing else is written.
        *action.lock().unwrap() = (
            409,
            envelope(
                "l1_action_kind_mismatch",
                "the action kind is not the one the person chose",
            ),
        );
        let Some(HookOutcome::Context(text)) = l1_prompt(&client, &dir) else {
            panic!("a refusal never holds the prompt");
        };
        assert!(text.contains("409 l1_action_kind_mismatch"), "{text}");
        assert!(text.contains("not the one the person chose"), "{text}");
        let received: Vec<Received> = requests.try_iter().collect();
        assert_eq!(
            l1_lines(&received),
            ["GET l1-cycles", "POST l1-cycles/cycle-1/action"]
        );
        assert_eq!(l1_calls(&received)[1].1.body["action_kind"], CHOSEN);
        assert!(Session::load(&dir, "s-1").unwrap().cycles.is_empty());

        // 404 listing the cycles: an error, not a refusal. Told, nothing
        // written, and the next prompt asks again.
        *list.lock().unwrap() = (404, envelope("not_found", "not found"));
        let Some(HookOutcome::Context(text)) = l1_prompt(&client, &dir) else {
            panic!("an error never holds the prompt");
        };
        assert!(text.contains("could not settle"), "{text}");
        assert!(text.contains("404"), "{text}");
        let received: Vec<Received> = requests.try_iter().collect();
        assert!(
            received
                .iter()
                .all(|request| request.line.starts_with("GET "))
        );

        // Accepted, the turn runs; then a 404 on its result is an error the
        // next flush retries, not a refusal.
        *list.lock().unwrap() = (200, String::new());
        *action.lock().unwrap() = (200, l1_cycle("executing", None).to_string());
        assert!(matches!(
            l1_prompt(&client, &dir),
            Some(HookOutcome::Context(_))
        ));
        turn(&transcript, "COMPLETED");
        stop(&dir);
        requests.try_iter().count();
        let problem = format!("{:#}", flush_pass(&client, &dir, "s-1").unwrap_err());
        assert!(
            problem.contains("could not report L1 cycle cycle-1"),
            "{problem}"
        );
        assert!(problem.contains("404"), "{problem}");
        assert!(!Session::load(&dir, "s-1").unwrap().cycles[0].closed);
        requests.try_iter().count();

        // 409 `l1_cycle_not_acting`: RustGrid ended the cycle itself. The
        // refusal is told once, and the cycle still goes back.
        *result.lock().unwrap() = (
            409,
            envelope(
                "l1_cycle_not_acting",
                "the L1 cycle is not executing or recommending",
            ),
        );
        let problem = flush_pass(&client, &dir, "s-1").unwrap_err().to_string();
        assert!(problem.contains("409 l1_cycle_not_acting"), "{problem}");
        let received: Vec<Received> = requests.try_iter().collect();
        assert_eq!(
            l1_lines(&received),
            [
                "POST l1-cycles/cycle-1/result",
                "GET l1-cycles/cycle-1",
                "POST l1-cycles/cycle-1/close"
            ]
        );
        assert_worker_calls(&received);
        // Final: nothing is sent again.
        flush_pass(&client, &dir, "s-1").unwrap();
        assert!(l1_calls(&requests.try_iter().collect::<Vec<_>>()).is_empty());
    }

    #[test]
    fn attaching_needs_no_repository_lookups() {
        // The branch decides. The trace doesn't read projects or GitHub
        // repository bindings, which many API keys can't read: RustGrid
        // already ignores a link whose repository isn't bound to the
        // ticket's project.
        let requests = report_pull_request("RustGrid/agentops", TICKET_BRANCH);
        assert!(attached(&requests));
        assert!(opened_event(&requests));
        assert!(!requests.iter().any(|request| {
            request.line.starts_with("GET /projects")
                || request.line.starts_with("GET /integrations/")
        }));
    }
}
