//! The worker's half of an L1 cycle on a linked IDE session.
//!
//! RustGrid's L1 contract (API 3.38.0, `l1-cycles` under an agent run) splits
//! a cycle between two principals. A person opens it in RustGrid with their
//! own signed-in session and one instruction; API keys and worker
//! credentials are refused with 403 `l1_person_required`, so nothing here
//! opens a cycle. The run's worker then declares the cycle's one action
//! before anything runs, reports its result with evidence, and hands control
//! back. Every call here is the worker's, sent with the worker credential
//! `rustgrid-agent login` stored.
//!
//! When a prompt reaches a session whose ticket's project works at autonomy
//! level `l1`, [`on_prompt`] looks for the cycle a person opened on the run
//! (a run holds at most one cycle that has not returned control):
//!
//! - none: no L1 call is written, and Claude is told that a person must open
//!   a cycle in RustGrid first;
//! - `instructed`: the action kind the person chose when opening the cycle
//!   is declared before the turn runs ([`declaration`]). RustGrid answers `executing` or
//!   `recommending` (the turn carries it out), `awaiting_confirmation` (the
//!   prompt waits for a person to confirm in RustGrid; nothing here confirms
//!   or declines), or `reported` (denied: nothing runs, control is handed
//!   back). A cycle opened without a kind gets one question
//!   (`clarification`) instead of an action; nothing is guessed from the
//!   instruction;
//! - `reported` before any action (a limit, a cancellation): control is
//!   handed back.
//!
//! When the turn ends (Stop, the next prompt, the session's end or an
//! unlink), the flush reports what the transcript shows Claude did as the
//! result, from the status lines Claude ended its reply with, then closes the
//! cycle. RustGrid answers each call again with the stored cycle when it is
//! repeated, so both halves retry after a network failure without a second
//! report. A refusal RustGrid names with an `l1_…` code ends the reporting of
//! that cycle; any other failure is an error and is retried.

use std::{
    collections::BTreeMap,
    time::{Duration, Instant},
};

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{HookOutcome, Session, event_key, transcript::TraceItem};
use crate::api::{L1Answer, L1Contract, L1Cycle, L1Refusal, RustGridClient};

const MAX_EVIDENCE: usize = 50;
/// RustGrid's limits: 2,000 characters for an action summary and for a
/// question, 8,000 for an outcome summary.
const MAX_ACTION_SUMMARY_CHARS: usize = 2_000;
const MAX_OUTCOME_CHARS: usize = 8_000;
const MAX_LINE_CHARS: usize = 500;

const MODE_RECOMMEND: &str = "recommend";
/// The autonomy level at which a project's runs take L1 cycles.
const LEVEL_L1: &str = "l1";
/// How long a prompt waits on RustGrid for its cycle; the prompt hook has 15
/// seconds in all.
const PROMPT_BUDGET: Duration = Duration::from_secs(8);

/// RustGrid's permitted-action catalogue (policy `rustgrid.l1.actions.v1`,
/// `crates/ticket-app/src/application/l1_cycles/actions.rs`): every kind a
/// run may declare, and its `L1ActionClass`.
pub(super) const CATALOGUE: &[(&str, &str)] = &[
    ("inspect", "read"),
    ("recommend", "draft"),
    ("command", "analyse"),
    ("ticket_comment", "write_ticket"),
    ("ticket_mutation", "write_ticket"),
    ("file_change", "write_code"),
    ("publish_to_git", "write_code"),
    ("pull_request", "write_code"),
    ("dependency_change", "write_code"),
    ("ci_deploy_config", "privileged"),
    ("migration", "privileged"),
    ("protected_path", "privileged"),
    ("objective_change", "objective_changing"),
];

/// What a turn did, from least to most consequential, as RustGrid's
/// permitted-action catalogue names it. Where an action could fit two
/// classes it takes the stricter one, as the catalogue does.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Action {
    /// Reading or searching files, the web or RustGrid.
    Inspect,
    /// Running a shell command or another local tool.
    Command,
    /// Changing files in the working tree.
    FileChange,
    /// Posting a comment on a RustGrid ticket.
    TicketComment,
    /// Pushing commits.
    PublishToGit,
    /// Opening a pull request.
    PullRequest,
    /// Calling another system, such as an MCP tool, or a subagent, whose own
    /// tool calls are not seen.
    External,
    /// Merging a pull request, or publishing a release or a package.
    Privileged,
    /// Any other write to RustGrid: it may change a ticket's status,
    /// priority, assignee, sprint or parent.
    ObjectiveChange,
}

impl Action {
    /// `action_kind` in RustGrid's catalogue, when it names one for this.
    fn kind(self) -> Option<&'static str> {
        match self {
            Self::Inspect => Some("inspect"),
            Self::Command => Some("command"),
            Self::FileChange => Some("file_change"),
            Self::TicketComment => Some("ticket_comment"),
            Self::PublishToGit => Some("publish_to_git"),
            Self::PullRequest => Some("pull_request"),
            Self::ObjectiveChange => Some("objective_change"),
            Self::External | Self::Privileged => None,
        }
    }

    /// `L1ActionClass`: the class of [`Self::kind`] in the catalogue.
    fn class(self) -> &'static str {
        match self {
            Self::Inspect => "read",
            Self::Command => "analyse",
            Self::TicketComment => "write_ticket",
            Self::FileChange | Self::PublishToGit | Self::PullRequest => "write_code",
            Self::External => "write_external",
            Self::Privileged => "privileged",
            Self::ObjectiveChange => "objective_changing",
        }
    }
}

/// What the worker declares for an `instructed` cycle before its turn runs.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Declaration {
    /// `ReportL1ActionRequest`: the kind the person chose, its class, and the
    /// instruction itself as the summary (its target and its stated end).
    Action {
        kind: String,
        /// `None` for a kind this version's catalogue lacks: RustGrid knows
        /// its class.
        class: Option<&'static str>,
        summary: String,
    },
    /// `RequestL1ClarificationRequest`: the person did not choose the
    /// action, so it is not executed and its one question goes back.
    Question(String),
}

impl Declaration {
    fn body(&self) -> Option<Value> {
        match self {
            Self::Action {
                kind,
                class,
                summary,
            } => {
                let mut body = json!({
                    "action_kind": kind,
                    "action_summary": summary,
                });
                if let Some(class) = class {
                    body["action_class"] = json!(class);
                }
                Some(body)
            }
            Self::Question(_) => None,
        }
    }
}

/// The question a cycle whose action kind nobody chose gets.
pub(super) const CHOOSE_A_KIND: &str = "Which one action should this cycle take? The cycle was opened without an action kind. Open it again in RustGrid choosing exactly one action kind, with the instruction naming its target and its end.";

/// The declaration for `cycle` before its turn runs: exactly the action kind
/// the person chose when opening it (`chosen_action_kind`; RustGrid refuses
/// any other with 409 `l1_action_kind_mismatch`), with the instruction as
/// its summary. Nothing is guessed from the instruction: a cycle opened
/// without a kind gets one question ([`CHOOSE_A_KIND`]), except a
/// recommendation, whose kind is the `recommend` its mode asks for.
pub(super) fn declaration(cycle: &L1Cycle) -> Declaration {
    let kind = match cycle.chosen_action_kind.as_deref().map(str::trim) {
        Some(kind) if !kind.is_empty() => kind.to_owned(),
        _ if cycle.mode == MODE_RECOMMEND => "recommend".to_owned(),
        _ => return Declaration::Question(CHOOSE_A_KIND.to_owned()),
    };
    let class = CATALOGUE
        .iter()
        .find(|(name, _)| *name == kind)
        .map(|(_, class)| *class);
    Declaration::Action {
        kind,
        class,
        summary: truncate(cycle.instruction.trim(), MAX_ACTION_SUMMARY_CHARS),
    }
}

/// How a turn ended, from the status line of Claude's reply.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Outcome {
    Completed,
    Blocked,
    Escalated,
    NeedsClarification,
}

/// The status lines a reply ended with.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Markers {
    pub status: Option<Outcome>,
    pub result: Option<String>,
    pub next_step: Option<String>,
}

/// Reads `RUSTGRID_AGENT_STATUS`, `RUSTGRID_RESULT` and `RUSTGRID_NEXT_STEP`
/// from a reply; the last of each wins. Unknown statuses are ignored.
pub(super) fn parse_markers(reply: &str) -> Markers {
    let mut markers = Markers::default();
    for line in reply.lines() {
        let Some((label, value)) = line.split_once(':') else {
            continue;
        };
        let label = label.trim().trim_matches(['*', '`']).trim();
        let value = value.trim().trim_matches(['*', '`']).trim();
        match label.to_ascii_uppercase().as_str() {
            "RUSTGRID_AGENT_STATUS" => {
                let status = value.to_ascii_uppercase().replace([' ', '-'], "_");
                let status = match status.as_str() {
                    "COMPLETED" | "COMPLETE" | "DONE" => Some(Outcome::Completed),
                    "BLOCKED" => Some(Outcome::Blocked),
                    "ESCALATE" | "ESCALATED" => Some(Outcome::Escalated),
                    "NEEDS_CLARIFICATION" | "NEEDS_CLARIFICATIONS" | "CLARIFICATION_NEEDED" => {
                        Some(Outcome::NeedsClarification)
                    }
                    _ => None,
                };
                if status.is_some() {
                    markers.status = status;
                }
            }
            "RUSTGRID_RESULT" if !value.is_empty() => {
                markers.result = Some(truncate(value, MAX_LINE_CHARS));
            }
            "RUSTGRID_NEXT_STEP" if !value.is_empty() => {
                markers.next_step = Some(truncate(value, MAX_LINE_CHARS));
            }
            _ => {}
        }
    }
    markers
}

/// The reply without its status lines, as the cycle's result when Claude
/// gave no `RUSTGRID_RESULT`.
fn reply_without_markers(reply: &str) -> String {
    let text = reply
        .lines()
        .filter(|line| {
            !line
                .trim_start()
                .trim_start_matches(['*', '`'])
                .starts_with("RUSTGRID_")
        })
        .collect::<Vec<_>>()
        .join("\n");
    truncate(text.trim(), MAX_OUTCOME_CHARS)
}

fn truncate(text: &str, max: usize) -> String {
    text.chars().take(max).collect()
}

/// The action a trace item shows, if it shows one.
pub(super) fn classify(item: &TraceItem) -> Option<Action> {
    match item {
        TraceItem::Command { command, .. } => Some(classify_command(command)),
        TraceItem::FileChange { .. } => Some(Action::FileChange),
        TraceItem::PullRequest { .. } => Some(Action::PullRequest),
        TraceItem::Tool { tool, .. } => Some(classify_tool(tool)),
        TraceItem::Prompt { .. }
        | TraceItem::AgentMessage { .. }
        | TraceItem::Phase { .. }
        | TraceItem::ModelCall { .. } => None,
    }
}

/// The action a tool other than the shell or a file edit shows.
fn classify_tool(tool: &str) -> Action {
    match tool {
        "Web" | "WebFetch" | "WebSearch" => Action::Inspect,
        // A subagent's own tool calls are not in this transcript, so it may
        // do anything: it counts as a call to another system.
        "Subagent" | "Task" | "Agent" => Action::External,
        tool if tool.ends_with("create_pull_request") => Action::PullRequest,
        tool if tool.ends_with("merge_pull_request") => Action::Privileged,
        tool if tool.starts_with("mcp__") => Action::External,
        _ => Action::Command,
    }
}

/// The action Claude Code's tool `tool` is about to take with `input`
/// (`PreToolUse`), classified as the transcript's items are.
fn classify_tool_use(tool: &str, input: Option<&Value>) -> Action {
    match tool {
        "Bash" => classify_command(
            input
                .and_then(|input| input.get("command"))
                .and_then(Value::as_str)
                .unwrap_or_default(),
        ),
        "Edit" | "MultiEdit" | "Write" | "NotebookEdit" => Action::FileChange,
        "Read" | "Grep" | "Glob" | "LS" | "TodoWrite" | "NotebookRead" => Action::Inspect,
        other => classify_tool(other),
    }
}

/// Whether `action` is a write of another class than `declared_class`.
/// Reading and running commands belong to any action.
fn outside(action: Action, declared_class: &str) -> bool {
    !matches!(action.class(), "read" | "analyse") && action.class() != declared_class
}

/// `PreToolUse` gate: why the tool call is held, when a cycle's turn is
/// being carried out and the call is a write outside the declared class. The
/// transcript only shows a call after it ran, so this is the one place a
/// write can be stopped before it happens.
pub(super) fn gate(cycles: &[Cycle], tool: &str, input: Option<&Value>) -> Option<String> {
    let cycle = cycles
        .iter()
        .find(|cycle| !cycle.closed && !cycle.held && !cycle.turn_ended)?;
    let declared = cycle.declared_class.as_deref()?;
    let action = classify_tool_use(tool, input);
    outside(action, declared).then(|| {
        format!(
            "L1 cycle {} declared a `{declared}` action, and this call is a `{}` write, which it did not declare. It was held before it ran: do not retry it or work around it. Tell the user what you wanted to do, and that a person must open a cycle that declares it in RustGrid.",
            cycle.sequence,
            action.class()
        )
    })
}

/// A shell command's action: the most consequential thing it names, looking
/// into nested shells, wrappers and command substitutions.
fn classify_command(command: &str) -> Action {
    simple_commands(command)
        .iter()
        .map(|words| classify_words(words))
        .max()
        .unwrap_or(Action::Command)
}

/// The simple commands of a shell command line, each as its words: split at
/// `;`, `&`, `|`, newlines, parentheses and backticks outside quotes.
fn simple_commands(command: &str) -> Vec<Vec<String>> {
    let mut commands = Vec::new();
    let mut words: Vec<String> = Vec::new();
    let mut word = String::new();
    let mut started = false;
    let mut chars = command.chars();
    while let Some(c) = chars.next() {
        match c {
            '\'' => {
                started = true;
                for quoted in chars.by_ref() {
                    if quoted == '\'' {
                        break;
                    }
                    word.push(quoted);
                }
            }
            '"' => {
                started = true;
                while let Some(quoted) = chars.next() {
                    match quoted {
                        '"' => break,
                        '\\' => {
                            if let Some(escaped) = chars.next() {
                                if !matches!(escaped, '"' | '\\' | '$' | '`') {
                                    word.push('\\');
                                }
                                word.push(escaped);
                            }
                        }
                        _ => word.push(quoted),
                    }
                }
            }
            '\\' => {
                started = true;
                if let Some(escaped) = chars.next()
                    && escaped != '\n'
                {
                    word.push(escaped);
                }
            }
            ';' | '&' | '|' | '\n' | '(' | ')' | '`' => {
                if started {
                    words.push(std::mem::take(&mut word));
                    started = false;
                }
                if !words.is_empty() {
                    commands.push(std::mem::take(&mut words));
                }
            }
            c if c.is_whitespace() => {
                if started {
                    words.push(std::mem::take(&mut word));
                    started = false;
                }
            }
            c => {
                started = true;
                word.push(c);
            }
        }
    }
    if started {
        words.push(word);
    }
    if !words.is_empty() {
        commands.push(words);
    }
    commands
}

const SHELLS: [&str; 5] = ["sh", "bash", "zsh", "dash", "ksh"];
const INTERPRETERS: [&str; 7] = ["python", "python3", "node", "deno", "bun", "ruby", "perl"];
/// Programs that run the command after their own options.
const WRAPPERS: [&str; 9] = [
    "env", "sudo", "command", "exec", "nohup", "time", "nice", "xargs", "builtin",
];

fn is_assignment(word: &str) -> bool {
    word.split_once('=').is_some_and(|(name, _)| {
        name.chars()
            .next()
            .is_some_and(|c| c.is_alphabetic() || c == '_')
            && name.chars().all(|c| c.is_alphanumeric() || c == '_')
    })
}

/// The action of one simple command.
fn classify_words(words: &[String]) -> Action {
    let has = |pattern: &[&str]| {
        words
            .windows(pattern.len())
            .any(|window| window.iter().zip(pattern).all(|(word, want)| word == want))
    };
    let mut action = Action::Command;
    if let Some(start) = words
        .windows(2)
        .position(|window| window == ["rustgrid-agent", "api"])
    {
        let method = words
            .get(start + 2)
            .map(|method| method.to_ascii_uppercase());
        let path = words.get(start + 3).map(String::as_str).unwrap_or_default();
        action = match method.as_deref() {
            Some("GET") => Action::Inspect,
            Some("POST") if path.trim_end_matches('/').ends_with("/comments") => {
                Action::TicketComment
            }
            _ => Action::ObjectiveChange,
        };
    }
    if has(&["git", "push"]) {
        action = action.max(Action::PublishToGit);
    }
    if has(&["gh", "pr", "create"]) {
        action = action.max(Action::PullRequest);
    }
    if has(&["gh", "pr", "merge"])
        || has(&["gh", "release", "create"])
        || has(&["cargo", "publish"])
        || has(&["npm", "publish"])
    {
        action = action.max(Action::Privileged);
    }
    // A command substitution inside a word is a command of its own.
    for word in words {
        if word.contains("$(") || word.contains('`') {
            action = action.max(classify_command(word));
        }
    }
    // The program, after environment assignments and wrappers such as `env`.
    let mut rest = words;
    while let Some(first) = rest.first() {
        let wrapped = is_assignment(first) || WRAPPERS.contains(&program(first));
        if !wrapped {
            break;
        }
        rest = &rest[1..];
        while rest
            .first()
            .is_some_and(|word| word.starts_with('-') || is_assignment(word))
        {
            rest = &rest[1..];
        }
    }
    let Some(first) = rest.first() else {
        return action;
    };
    let args = &rest[1..];
    let first_argument = args.iter().find(|word| !word.starts_with('-'));
    let program = program(first);
    let opaque = match program {
        shell if SHELLS.contains(&shell) => {
            match args.iter().position(|word| {
                word.starts_with('-') && !word.starts_with("--") && word.contains('c')
            }) {
                Some(flag) => {
                    if let Some(script) = args.get(flag + 1) {
                        action = action.max(classify_command(script));
                    }
                    false
                }
                None => first_argument.is_some(),
            }
        }
        "eval" => {
            action = action.max(classify_command(&args.join(" ")));
            false
        }
        "git" => {
            if git_subcommand(args) == Some("push") {
                action = action.max(Action::PublishToGit);
            }
            false
        }
        "gh" => {
            if args.iter().any(|word| word == "api")
                && sends_request(
                    args,
                    &["-f", "-F", "--field", "--raw-field", "--input"],
                    "-X",
                    "--method",
                )
            {
                action = action.max(Action::External);
            }
            false
        }
        "curl" => {
            if sends_request(
                args,
                &[
                    "-d",
                    "--data",
                    "--data-raw",
                    "--data-binary",
                    "--data-urlencode",
                    "--json",
                    "-F",
                    "--form",
                    "-T",
                    "--upload-file",
                ],
                "-X",
                "--request",
            ) {
                action = action.max(Action::External);
            }
            false
        }
        "wget" => {
            if args.iter().any(|word| {
                word.starts_with("--post-")
                    || word.starts_with("--method=") && !word.ends_with("=GET")
            }) {
                action = action.max(Action::External);
            }
            false
        }
        interpreter if INTERPRETERS.contains(&interpreter) => {
            args.iter().any(|word| word == "-c" || word == "-e")
                || first_argument.is_some_and(|word| word.contains('.') && !word.starts_with('-'))
        }
        _ => first.contains('/') && !first.starts_with('-'),
    };
    // A script's content is not in the command: it may change anything in
    // the working tree.
    if opaque {
        action = action.max(Action::FileChange);
    }
    action
}

/// A program's name without its folder.
fn program(word: &str) -> &str {
    word.rsplit('/').next().unwrap_or(word)
}

/// `git`'s subcommand: the first word after its global options.
fn git_subcommand(args: &[String]) -> Option<&str> {
    let mut args = args.iter();
    while let Some(word) = args.next() {
        match word.as_str() {
            "-C" | "-c" | "--git-dir" | "--work-tree" | "--namespace" | "--exec-path" => {
                args.next();
            }
            option if option.starts_with('-') => {}
            subcommand => return Some(subcommand),
        }
    }
    None
}

/// Whether an HTTP client's arguments send a request that is not a plain
/// read: a body flag, or a method other than GET or HEAD.
fn sends_request(args: &[String], body_flags: &[&str], short: &str, long: &str) -> bool {
    let mut args = args.iter();
    while let Some(word) = args.next() {
        let method = if word == short || word == long {
            args.next().map(String::as_str)
        } else if let Some(method) = word.strip_prefix(&format!("{long}=")) {
            Some(method)
        } else {
            word.strip_prefix(short).filter(|method| !method.is_empty())
        };
        if let Some(method) = method {
            if !matches!(method.to_ascii_uppercase().as_str(), "GET" | "HEAD") {
                return true;
            }
        } else if body_flags
            .iter()
            .any(|flag| word == flag || word.starts_with(&format!("{flag}=")))
            || (body_flags.iter().any(|flag| {
                flag.len() == 2
                    && word.starts_with(flag)
                    && word.len() > 2
                    && !word.starts_with("--")
            }))
        {
            return true;
        }
    }
    false
}

/// One piece of evidence: a changed file, a pull request, or an event on the
/// run's timeline (its idempotency key).
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
pub(super) struct Evidence {
    pub kind: String,
    #[serde(rename = "ref")]
    pub reference: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i64>,
}

/// What a cycle's turn did, collected while the flush reads it.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq)]
pub(super) struct Report {
    #[serde(default)]
    pub actions: BTreeMap<Action, u32>,
    #[serde(default)]
    pub evidence: Vec<Evidence>,
    /// Claude's latest reply in the turn; the last one is its outcome.
    #[serde(default)]
    pub reply: Option<String>,
    /// The timeline event of that reply.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_event: Option<String>,
}

impl Report {
    /// Adds what `item`, reported to run `run_id`, shows.
    pub(super) fn record(&mut self, run_id: &str, item: &TraceItem) {
        if let TraceItem::AgentMessage { id, text, .. } = item {
            self.reply = Some(text.clone());
            self.reply_event = Some(event_key(run_id, id));
            return;
        }
        let Some(action) = classify(item) else {
            return;
        };
        *self.actions.entry(action).or_default() += 1;
        match item {
            TraceItem::Command {
                id,
                command,
                exit_code,
                ..
            } => self.add(Evidence {
                kind: "command".into(),
                reference: event_key(run_id, id),
                detail: Some(truncate(command, 300)),
                exit_code: *exit_code,
            }),
            TraceItem::FileChange { paths, .. } => {
                for path in paths {
                    self.add(Evidence {
                        kind: "file".into(),
                        reference: path.clone(),
                        ..Evidence::default()
                    });
                }
            }
            TraceItem::PullRequest { url, .. } => self.add(Evidence {
                kind: "pull_request".into(),
                reference: url.clone(),
                ..Evidence::default()
            }),
            TraceItem::Tool {
                id, tool, target, ..
            } => self.add(Evidence {
                kind: "tool".into(),
                reference: event_key(run_id, id),
                detail: Some(match target {
                    Some(target) => format!("{tool} {target}"),
                    None => tool.clone(),
                }),
                exit_code: None,
            }),
            _ => {}
        }
    }

    /// Counts read-only tool calls, which are not reported one by one.
    pub(super) fn record_reads(&mut self, reads: u32) {
        if reads > 0 {
            *self.actions.entry(Action::Inspect).or_default() += reads;
        }
    }

    fn add(&mut self, evidence: Evidence) {
        if self.evidence.len() < MAX_EVIDENCE && !self.evidence.contains(&evidence) {
            self.evidence.push(evidence);
        }
    }

    fn markers(&self) -> Markers {
        parse_markers(self.reply.as_deref().unwrap_or_default())
    }

    /// The most consequential thing the turn did beyond the action declared
    /// as `declared_class`: a write of another class. Reading and running
    /// commands belong to any action, so they are never beyond it.
    pub(super) fn beyond(&self, declared_class: &str) -> Option<Action> {
        self.actions
            .keys()
            .rev()
            .copied()
            .find(|action| outside(*action, declared_class))
    }

    /// `ReportL1ResultRequest` for a cycle RustGrid answered `executing`, or
    /// `recommending` when `recommending`. Only what Claude said is claimed: a
    /// turn that was interrupted, or ended without a status line, is
    /// reported `failed` with that as its summary, never `completed`. A turn
    /// that went beyond the declared action names what it did, so RustGrid
    /// checks it against the declared one (a scope violation is never
    /// accepted as the result).
    pub(super) fn result_body(
        &self,
        recommending: bool,
        interrupted: bool,
        declared_class: Option<&str>,
    ) -> Value {
        let markers = self.markers();
        let unfinished = interrupted || self.reply.is_none();
        let reason = match markers.status {
            _ if unfinished => "failed",
            Some(Outcome::Completed) if recommending => "recommended_only",
            Some(Outcome::Completed) => "completed",
            Some(Outcome::Blocked | Outcome::NeedsClarification) if !recommending => "blocked",
            Some(Outcome::Escalated) if !recommending => "escalated",
            _ => "failed",
        };
        let mut evidence: Vec<Value> = self.evidence.iter().map(|item| json!(item)).collect();
        if let Some(reply) = &self.reply_event {
            evidence.push(json!({"kind": "run_event", "ref": reply}));
        }
        let mut body = json!({
            "termination_reason": reason,
            "outcome_summary": self.summary(&markers, unfinished),
            "evidence": evidence,
        });
        if let Some(next) = markers.next_step {
            body["next_recommendation"] = json!(next);
        }
        if let Some(performed) = declared_class.and_then(|class| self.beyond(class)) {
            if let Some(kind) = performed.kind() {
                body["action_kind"] = json!(kind);
            }
            body["action_class"] = json!(performed.class());
        }
        body
    }

    /// What the turn came to, in Claude's words where it gave them.
    fn summary(&self, markers: &Markers, unfinished: bool) -> String {
        let said = markers.result.clone().or_else(|| {
            self.reply
                .as_deref()
                .map(reply_without_markers)
                .filter(|text| !text.is_empty())
        });
        let text = match (unfinished, markers.status, said) {
            (true, _, Some(said)) => {
                format!(
                    "The turn was interrupted before Claude reported a result. Its last reply: {said}"
                )
            }
            (true, _, None) => "The turn was interrupted before Claude reported a result.".into(),
            (false, None, Some(said)) => {
                format!("Claude ended the turn without a status line. Its reply: {said}")
            }
            (false, None, None) => "Claude ended the turn without a status line.".into(),
            (false, Some(_), Some(said)) => said,
            (false, Some(_), None) => "Claude reported a status without a result.".into(),
        };
        truncate(&text, MAX_OUTCOME_CHARS)
    }
}

/// An L1 cycle whose action this session declared, until it handed control
/// back.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq)]
pub(super) struct Cycle {
    pub id: String,
    pub run_id: String,
    /// 1-based position among the run's cycles, as people see it.
    #[serde(default)]
    pub sequence: i64,
    /// The transcript's length when the cycle was tied to a turn: the turn's
    /// prompt record comes at or after it.
    pub from_offset: u64,
    /// The `L1ActionClass` declared for the cycle.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub declared_class: Option<String>,
    /// The cycle prepares a recommendation and changes nothing.
    #[serde(default)]
    pub recommending: bool,
    /// RustGrid holds the declared action for a person's confirmation: no
    /// turn carries it out until a person confirmed it (hook-owned).
    #[serde(default)]
    pub held: bool,
    /// Claude Code reported the turn over (hook-owned).
    #[serde(default)]
    pub turn_ended: bool,
    /// The turn ended without a Stop: interrupted, or the session ended.
    #[serde(default)]
    pub interrupted: bool,
    /// The flush found the cycle's prompt, or gave up looking for it.
    #[serde(default)]
    pub bound: bool,
    /// What the flush reads now belongs to this cycle's turn.
    #[serde(default)]
    pub collecting: bool,
    /// Done with: handed back, or refused.
    #[serde(default)]
    pub closed: bool,
    #[serde(default)]
    pub report: Report,
}

impl Session {
    /// Marks the turn of every cycle being carried out over. `interrupted`
    /// when it ended without a Stop. A held cycle has no turn.
    pub(super) fn end_cycle_turns(&mut self, interrupted: bool) {
        for cycle in self
            .cycles
            .iter_mut()
            .filter(|cycle| !cycle.turn_ended && !cycle.held)
        {
            cycle.turn_ended = true;
            cycle.interrupted = interrupted;
        }
    }
}

/// The flush read a human prompt of run `run_id` starting at transcript
/// offset `line_start`: the latest cycle tied before it collects what
/// follows. Earlier cycles still waiting never got their prompt recorded.
pub(super) fn bind_prompt(cycles: &mut [Cycle], run_id: &str, line_start: u64) {
    for cycle in cycles.iter_mut().filter(|cycle| cycle.run_id == run_id) {
        cycle.collecting = false;
    }
    let mut waiting: Vec<&mut Cycle> = cycles
        .iter_mut()
        .filter(|cycle| {
            cycle.run_id == run_id
                && !cycle.bound
                && !cycle.closed
                && !cycle.held
                && cycle.from_offset <= line_start
        })
        .collect();
    let Some(latest) = waiting.pop() else {
        return;
    };
    latest.bound = true;
    latest.collecting = true;
    for orphan in waiting {
        orphan.bound = true;
        orphan.turn_ended = true;
        orphan.interrupted = true;
    }
}

/// Adds what an item reported to run `run_id` shows to the cycle collecting
/// that run's turn.
pub(super) fn record(cycles: &mut [Cycle], run_id: &str, item: &TraceItem) {
    if let Some(cycle) = collecting(cycles, run_id) {
        cycle.report.record(run_id, item);
    }
}

pub(super) fn record_reads(cycles: &mut [Cycle], run_id: &str, reads: u32) {
    if let Some(cycle) = collecting(cycles, run_id) {
        cycle.report.record_reads(reads);
    }
}

fn collecting<'a>(cycles: &'a mut [Cycle], run_id: &str) -> Option<&'a mut Cycle> {
    cycles
        .iter_mut()
        .rev()
        .find(|cycle| cycle.run_id == run_id && cycle.collecting && !cycle.closed)
}

/// What a person reads about an L1 refusal: the code's meaning where this
/// version knows it, and always RustGrid's own code and message.
pub(super) fn refusal_text(refusal: &L1Refusal) -> String {
    let meaning = match refusal.code.as_str() {
        "l1_worker_required" => {
            "RustGrid takes L1 reports only with the run's worker credential; run `rustgrid-agent login`"
        }
        "l1_cycle_worker_mismatch" => {
            "the run belongs to another person's worker, so this sign-in cannot report on it"
        }
        "l1_cycle_second_action" => {
            "the cycle already carries another action; a cycle has exactly one"
        }
        "l1_clarification_after_action" => {
            "the cycle already declared its action, so it is too late to ask a question"
        }
        "l1_cycle_not_acting" => {
            "the cycle is not executing or recommending, so it takes no result"
        }
        "l1_cycle_illegal_transition" | "l1_cycle_illegal_reason" | "l1_cycle_terminal_state" => {
            "the cycle is not in a state that allows this report"
        }
        "l1_cycle_preempted_by_cancellation" => "the cycle's cancellation was requested",
        "l1_evidence_required" => "a completed action needs at least one evidence reference",
        "l1_result_summary_required" | "l1_result_invalid" => "RustGrid did not accept the result",
        "l1_reason_set_by_person" => "only a person sets that termination reason",
        "l1_action_kind_mismatch" => {
            "the declared action kind is not the one the person chose when opening the cycle"
        }
        "l1_action_kind_invalid" | "l1_action_class_mismatch" | "l1_action_required" => {
            "RustGrid did not accept the declared action"
        }
        "l1_person_required" => {
            "RustGrid takes this only from a person's signed-in session, never from rustgrid-agent"
        }
        _ => "RustGrid refused the report",
    };
    format!(
        "{meaning} ({} {}: {})",
        refusal.status, refusal.code, refusal.message
    )
}

/// The calls a prompt makes share [`PROMPT_BUDGET`].
struct Budget(Instant);

impl Budget {
    fn check(&self) -> Result<()> {
        if self.0.elapsed() > PROMPT_BUDGET {
            bail!("RustGrid answered too slowly for the prompt to wait");
        }
        Ok(())
    }
}

/// Runs before a prompt reaches Claude: finds the L1 cycle a person opened
/// on the session's run and declares its action before the turn runs (see
/// the module's documentation). `transcript_len` is the transcript's length
/// now; the turn's prompt is written after it. Returns what Claude, or the
/// person when the prompt must wait, is told; `None` for a session that is
/// not at L1. Never fails: RustGrid being unreachable is told, not blocking.
pub(super) fn on_prompt(
    client: &RustGridClient,
    session: &mut Session,
    transcript_len: u64,
) -> Option<HookOutcome> {
    let run_id = session.run_id.clone()?;
    if session.refused_run.as_deref() == Some(run_id.as_str()) {
        return None;
    }
    let budget = Budget(Instant::now());
    prompt_cycle(client, session, &run_id, transcript_len, &budget).unwrap_or_else(|error| {
        Some(HookOutcome::Context(format!(
            "rustgrid-agent could not settle this run's L1 cycle with RustGrid ({error:#}). This turn is not reported as an L1 cycle, and the next prompt tries again. Tell the user so plainly in one sentence, and do not carry out an L1 instruction in this turn."
        )))
    })
}

fn prompt_cycle(
    client: &RustGridClient,
    session: &mut Session,
    run_id: &str,
    transcript_len: u64,
    budget: &Budget,
) -> Result<Option<HookOutcome>> {
    if let Some(index) = session
        .cycles
        .iter()
        .position(|cycle| cycle.run_id == run_id && cycle.held && !cycle.closed)
    {
        return resume_held(client, session, index, transcript_len, budget).map(Some);
    }
    if let Some(running) = session
        .cycles
        .iter()
        .find(|cycle| cycle.run_id == run_id && !cycle.closed)
    {
        return Ok(Some(HookOutcome::Context(format!(
            "L1 cycle {} of this run is still being reported from the previous turn. This turn is not part of an L1 cycle: do not carry out an L1 instruction in it. Tell the user so in one short sentence.",
            running.sequence
        ))));
    }
    // Only a project at L1 has cycles; any other session is left alone. A
    // level that cannot be read leaves alone a session never seen at L1, but
    // holds the prompt of one that was: it must not slip out of L1.
    match l1_enabled(client, session) {
        Ok(true) => session.l1_seen = true,
        Ok(false) => {
            session.l1_seen = false;
            return Ok(None);
        }
        Err(error) if session.l1_seen => {
            return Ok(Some(HookOutcome::Block(format!(
                "This session's project was at autonomy level L1, and rustgrid-agent could not read its level now ({error:#}), so the prompt is held rather than run without L1. Send it again once RustGrid can be reached."
            ))));
        }
        Err(_) => return Ok(None),
    }
    budget.check()?;
    // A run holds at most one cycle that has not returned control.
    let Some(open) = client
        .l1_cycles(run_id)?
        .into_iter()
        .find(|cycle| cycle.state != "returned")
    else {
        return Ok(Some(HookOutcome::Context(format!(
            "This session's ticket is in a project at autonomy level L1, but no L1 cycle waits for it. A person must open a cycle for this run ({run_id}) in RustGrid first, with their own signed-in session; rustgrid-agent cannot open one. Until then this turn is traced as usual and is not reported as an L1 cycle. Tell the user so plainly in one or two sentences, then work on their prompt."
        ))));
    };
    // Second line of defence (RustGrid enforces it too): only a cycle this
    // session's own person instructed is taken up.
    let own = person_id(client, session)?;
    if open.instructed_by.as_deref() != Some(own.as_str()) {
        return Ok(Some(HookOutcome::Context(format!(
            "L1 cycle {} of this run was not instructed by the person signed in on this computer, so rustgrid-agent did not take it up: nothing is declared and this turn is not part of an L1 cycle. Do not carry out its instruction. Tell the user so plainly in one or two sentences, then work on their prompt.",
            open.sequence
        ))));
    }
    if open.state == "reported" {
        // Ended before any action (a limit, a cancellation): hand it back.
        hand_back(client, run_id, &open, budget)?;
        return Ok(Some(HookOutcome::Context(ended_text(&open))));
    }
    declare(client, session, run_id, &open, transcript_len, budget).map(Some)
}

/// The signed-in person's user id, read once per session.
fn person_id(client: &RustGridClient, session: &mut Session) -> Result<String> {
    if let Some(person_id) = &session.person_id {
        return Ok(person_id.clone());
    }
    let person_id = client.current_user_id()?;
    session.person_id = Some(person_id.clone());
    Ok(person_id)
}

/// Whether the project of the session's ticket works at autonomy level L1.
fn l1_enabled(client: &RustGridClient, session: &mut Session) -> Result<bool> {
    let project_id = match session.project_id.clone() {
        Some(project_id) => project_id,
        None => {
            let Some(ticket_id) = session.ticket.as_ref().and_then(|ticket| ticket.id.clone())
            else {
                return Ok(false);
            };
            let project_id = client.ticket_project_id(&ticket_id)?;
            session.project_id = Some(project_id.clone());
            project_id
        }
    };
    Ok(client.project_autonomy(&project_id)?.autonomy_level == LEVEL_L1)
}

/// Declares the action of `cycle`, which this session has not taken up yet,
/// before its turn. A cycle that already carries an action (a declaration
/// whose answer was lost) gets the same declaration again, which RustGrid
/// answers with the cycle unchanged.
fn declare(
    client: &RustGridClient,
    session: &mut Session,
    run_id: &str,
    cycle: &L1Cycle,
    transcript_len: u64,
    budget: &Budget,
) -> Result<HookOutcome> {
    let declaration = declaration(cycle);
    budget.check()?;
    let Some(body) = declaration.body() else {
        let Declaration::Question(question) = declaration else {
            unreachable!("a declaration without a body is a question");
        };
        let asked = match client.request_l1_clarification(run_id, &cycle.id, &question)? {
            L1Answer::Cycle(asked) => asked,
            L1Answer::Refused(refusal) => return Ok(refused(cycle, &refusal)),
        };
        hand_back(client, run_id, &asked, budget)?;
        return Ok(HookOutcome::Context(format!(
            "L1 cycle {} (\"{}\") was opened without choosing its action kind, so rustgrid-agent asked RustGrid this question instead of acting, and handed control back: \"{question}\" Nothing of the instruction runs: do not carry it out in this turn. Tell the user the question plainly; they answer it by opening the cycle again in RustGrid with an action kind chosen.",
            cycle.sequence, cycle.instruction
        )));
    };
    let declared = match client.report_l1_action(run_id, &cycle.id, body.clone())? {
        L1Answer::Cycle(declared) => declared,
        L1Answer::Refused(refusal) => return Ok(refused(cycle, &refusal)),
    };
    let mut tracked = Cycle {
        id: cycle.id.clone(),
        run_id: run_id.to_owned(),
        sequence: cycle.sequence,
        from_offset: transcript_len,
        declared_class: declared
            .action_class
            .clone()
            .or_else(|| body["action_class"].as_str().map(str::to_owned)),
        recommending: declared.state == "recommending" || cycle.mode == MODE_RECOMMEND,
        ..Cycle::default()
    };
    let kind = body["action_kind"].as_str().unwrap_or_default().to_owned();
    match declared.state.as_str() {
        "executing" | "recommending" => {
            session.cycles.push(tracked);
            let contract = budget
                .check()
                .and_then(|()| client.l1_contract(run_id))
                .ok();
            Ok(HookOutcome::Context(carry_out_text(
                &declared,
                &kind,
                contract.as_ref(),
                false,
            )))
        }
        "awaiting_confirmation" => {
            tracked.held = true;
            session.cycles.push(tracked);
            Ok(held(client, run_id, &declared, &kind, budget))
        }
        "reported" => {
            hand_back(client, run_id, &declared, budget)?;
            Ok(HookOutcome::Context(ended_text(&declared)))
        }
        state => bail!(
            "RustGrid left L1 cycle {} in state {state} after its action",
            cycle.id
        ),
    }
}

/// A prompt after RustGrid held the cycle's action: whether a person decided.
fn resume_held(
    client: &RustGridClient,
    session: &mut Session,
    index: usize,
    transcript_len: u64,
    budget: &Budget,
) -> Result<HookOutcome> {
    let (run_id, id) = {
        let tracked = &session.cycles[index];
        (tracked.run_id.clone(), tracked.id.clone())
    };
    let cycle = client.l1_cycle(&run_id, &id)?;
    let kind = cycle.action_class.clone().unwrap_or_default();
    match cycle.state.as_str() {
        "awaiting_confirmation" => Ok(held(client, &run_id, &cycle, &kind, budget)),
        // A person confirmed: this turn carries the action out.
        "executing" | "recommending" => {
            let tracked = &mut session.cycles[index];
            tracked.held = false;
            tracked.from_offset = transcript_len;
            let contract = budget
                .check()
                .and_then(|()| client.l1_contract(&run_id))
                .ok();
            Ok(HookOutcome::Context(carry_out_text(
                &cycle,
                &kind,
                contract.as_ref(),
                true,
            )))
        }
        // Declined, expired or cancelled: nothing runs.
        "reported" | "returned" => {
            hand_back(client, &run_id, &cycle, budget)?;
            let tracked = &mut session.cycles[index];
            tracked.held = false;
            tracked.closed = true;
            Ok(HookOutcome::Context(ended_text(&cycle)))
        }
        state => bail!("RustGrid has L1 cycle {id} in state {state}"),
    }
}

/// Hands a `reported` cycle back (`close`). A returned one is done already.
fn hand_back(
    client: &RustGridClient,
    run_id: &str,
    cycle: &L1Cycle,
    budget: &Budget,
) -> Result<()> {
    if cycle.state != "reported" {
        return Ok(());
    }
    budget.check()?;
    match client.close_l1_cycle(run_id, &cycle.id)? {
        L1Answer::Cycle(closed) => check_returned(&closed),
        L1Answer::Refused(refusal) => bail!(
            "L1 cycle {} was not handed back: {}",
            cycle.id,
            refusal_text(&refusal)
        ),
    }
}

/// The prompt waits: RustGrid holds the cycle's action until a person with
/// its permission confirms or declines it there. Nothing here decides it.
fn held(
    client: &RustGridClient,
    run_id: &str,
    cycle: &L1Cycle,
    kind: &str,
    budget: &Budget,
) -> HookOutcome {
    let who = budget
        .check()
        .and_then(|()| client.l1_confirmation(run_id, &cycle.id))
        .map(|confirmation| {
            format!(
                ": a person holding `{}` in the project must confirm or decline it in RustGrid before {}",
                confirmation.permission, confirmation.expires_at
            )
        })
        .unwrap_or_else(|_| ": a person must confirm or decline it in RustGrid".to_owned());
    HookOutcome::Block(format!(
        "RustGrid holds the action of L1 cycle {} (`{kind}`) for a person's confirmation{who}. rustgrid-agent never confirms or declines an action, and nothing of it runs before then. Once it is decided, send your prompt again.",
        cycle.sequence
    ))
}

/// What Claude is told about the cycle its turn carries out.
fn carry_out_text(
    cycle: &L1Cycle,
    kind: &str,
    contract: Option<&L1Contract>,
    confirmed: bool,
) -> String {
    let what = if cycle.state == "recommending" {
        "Recommend that one action only: change nothing."
    } else {
        "Perform that one action only."
    };
    let accepted = if confirmed {
        "and a person confirmed it"
    } else {
        "and RustGrid accepted it"
    };
    let mut text = format!(
        "This prompt carries out L1 cycle {} of this run. A person instructed it in RustGrid: \"{}\". Before this turn, rustgrid-agent declared its one action to RustGrid as `{kind}`, {accepted}. {what} Work the instruction does not ask for is not done: name it as the next step instead.",
        cycle.sequence, cycle.instruction
    );
    if let Some(contract) = contract {
        text.push_str(&format!(
            "\n\nRustGrid's L1 contract ({}), which rustgrid-agent follows for you: it makes the calls the contract names, so do not call them yourself.\n{}",
            contract.version, contract.text
        ));
    }
    text.push_str(&format!(
        "\n\nEnd your reply with these lines; rustgrid-agent reports them to RustGrid as the cycle's result, then hands control back:\nRUSTGRID_AGENT_STATUS: COMPLETED, BLOCKED, ESCALATE or NEEDS_CLARIFICATION\nRUSTGRID_RESULT: what the action came to, in one line\nRUSTGRID_NEXT_STEP: what you would recommend next, if anything\nTell the user in one short sentence that this turn is L1 cycle {}.",
        cycle.sequence
    ));
    text
}

/// What Claude is told about a cycle that ended before anything ran.
fn ended_text(cycle: &L1Cycle) -> String {
    let reason = cycle
        .termination_reason
        .as_deref()
        .unwrap_or("without a reason");
    let summary = cycle
        .outcome_summary
        .as_deref()
        .map(|summary| format!(" ({summary})"))
        .unwrap_or_default();
    format!(
        "L1 cycle {} ended `{reason}` in RustGrid before anything ran{summary}, and rustgrid-agent handed control back. Do not carry out its instruction (\"{}\") in this turn; that needs a new cycle a person opens in RustGrid. Tell the user so plainly in one or two sentences.",
        cycle.sequence, cycle.instruction
    )
}

fn refused(cycle: &L1Cycle, refusal: &L1Refusal) -> HookOutcome {
    HookOutcome::Context(format!(
        "RustGrid refused what rustgrid-agent declared for L1 cycle {}: {}. This turn is not part of the cycle: do not carry out its instruction. Tell the user so plainly in one sentence.",
        cycle.sequence,
        refusal_text(refusal)
    ))
}

/// Reports one finished turn on its cycle: `result`, then `close`. Every call
/// is the run's worker's, sent with the worker credential `client` holds.
/// `Ok(None)`: reported and handed back.
pub(super) fn report_turn(client: &RustGridClient, cycle: &Cycle) -> Result<Option<L1Refusal>> {
    let (run_id, id) = (cycle.run_id.as_str(), cycle.id.as_str());
    let body = cycle.report.result_body(
        cycle.recommending,
        cycle.interrupted,
        cycle.declared_class.as_deref(),
    );
    let reported = match client.report_l1_result(run_id, id, body)? {
        L1Answer::Cycle(reported) => reported,
        L1Answer::Refused(refusal) => {
            // The cycle may have ended without this result (RustGrid ended
            // it when its session or a limit did): it still goes back.
            let current = client.l1_cycle(run_id, id)?;
            if current.state == "reported" {
                close(client, run_id, id)?;
            }
            return Ok(Some(refusal));
        }
    };
    match reported.state.as_str() {
        "returned" => Ok(None),
        "reported" => close(client, run_id, id),
        state => bail!("RustGrid left L1 cycle {id} in state {state} after its result"),
    }
}

fn close(client: &RustGridClient, run_id: &str, id: &str) -> Result<Option<L1Refusal>> {
    match client.close_l1_cycle(run_id, id)? {
        L1Answer::Cycle(closed) => check_returned(&closed).map(|()| None),
        L1Answer::Refused(refusal) => Ok(Some(refusal)),
    }
}

fn check_returned(cycle: &L1Cycle) -> Result<()> {
    if cycle.state == "returned" {
        Ok(())
    } else {
        bail!(
            "RustGrid left L1 cycle {} in state {} after closing it",
            cycle.id,
            cycle.state
        )
    }
}

/// Reports every cycle whose turn is over, of run `only` when given. Run by
/// the flush after it read the transcript, so each turn is complete. Returns
/// what a person should know: cycles RustGrid refused.
pub(super) fn report_finished(
    client: &RustGridClient,
    session: &mut Session,
    only: Option<&str>,
) -> Result<Vec<String>> {
    let refused_run = session.refused_run.clone();
    let mut problems = Vec::new();
    for cycle in &mut session.cycles {
        if !cycle.turn_ended
            || cycle.closed
            || cycle.held
            || only.is_some_and(|run| run != cycle.run_id)
        {
            continue;
        }
        // A run RustGrid refuses this sign-in's writes to takes no report.
        if refused_run.as_deref() != Some(cycle.run_id.as_str())
            && let Some(refusal) = report_turn(client, cycle).map_err(|error| {
                anyhow::anyhow!("could not report L1 cycle {}: {error:#}", cycle.id)
            })?
        {
            problems.push(format!(
                "L1 cycle {} was not reported: {}",
                cycle.id,
                refusal_text(&refusal)
            ));
        }
        cycle.closed = true;
        cycle.collecting = false;
    }
    Ok(problems)
}

/// The session's cycles after a flush: the hook's list, with what the flush
/// collected and reported. The hook owns the turn's end, the hold and when
/// the turn starts.
pub(super) fn merge(current: &[Cycle], flushed: &[Cycle]) -> Vec<Cycle> {
    current
        .iter()
        .map(|hook| {
            let Some(flush) = flushed.iter().find(|cycle| cycle.id == hook.id) else {
                return hook.clone();
            };
            Cycle {
                turn_ended: hook.turn_ended || flush.turn_ended,
                interrupted: hook.interrupted || flush.interrupted,
                closed: hook.closed || flush.closed,
                held: hook.held,
                from_offset: hook.from_offset,
                ..flush.clone()
            }
        })
        .collect()
}

/// RustGrid's L1 contract for tests: `tests/fixtures/rustgrid_l1_openapi.json`
/// is the L1 part of RustGrid's OpenAPI document (3.38.0), copied unchanged.
#[cfg(test)]
pub(super) mod contract {
    use serde_json::Value;

    pub fn document() -> Value {
        serde_json::from_str(include_str!(
            "../../tests/fixtures/rustgrid_l1_openapi.json"
        ))
        .expect("the L1 contract fixture is JSON")
    }

    /// Fails unless the document has `method` on `/api/v1{path}`.
    pub fn assert_operation(method: &str, path: &str) {
        let document = document();
        assert!(
            document["paths"][format!("/api/v1{path}")][method].is_object(),
            "RustGrid's contract has no {method} /api/v1{path}"
        );
    }

    /// Fails unless `body` is a valid `schema` of the document: an object
    /// with every required property, no property the schema does not name,
    /// and enum values the schema allows.
    pub fn assert_conforms(schema: &str, body: &Value) {
        let document = document();
        let schemas = &document["components"]["schemas"];
        let spec = &schemas[schema];
        assert!(spec.is_object(), "no schema {schema}");
        let body = body.as_object().expect("a request body is an object");
        let properties = spec["properties"].as_object().unwrap();
        for required in spec["required"].as_array().into_iter().flatten() {
            let name = required.as_str().unwrap();
            assert!(body.contains_key(name), "{schema} requires {name}");
        }
        for (name, value) in body {
            let property = properties
                .get(name)
                .unwrap_or_else(|| panic!("{schema} has no property {name}"));
            if let Some(reference) = property["$ref"].as_str() {
                let target = &schemas[reference.rsplit('/').next().unwrap()];
                if let Some(allowed) = target["enum"].as_array() {
                    assert!(
                        allowed.contains(value),
                        "{schema}.{name} cannot be {value}: {allowed:?}"
                    );
                }
            }
            match property["type"].as_str() {
                Some("string") => assert!(value.is_string(), "{schema}.{name} is a string"),
                Some("array") => assert!(value.is_array(), "{schema}.{name} is an array"),
                _ => {}
            }
            if let Some(max) = property["maxLength"].as_u64() {
                let length = value.as_str().map_or(0, |text| text.chars().count());
                assert!(length as u64 <= max, "{schema}.{name} is too long");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::contract::assert_conforms;
    use super::*;

    fn command(id: &str, command: &str, exit_code: i64) -> TraceItem {
        TraceItem::Command {
            id: id.into(),
            command: command.into(),
            exit_code: Some(exit_code),
            output: String::new(),
        }
    }

    fn tool(tool: &str) -> TraceItem {
        TraceItem::Tool {
            id: "t-1".into(),
            tool: tool.into(),
            target: None,
            failed: false,
        }
    }

    fn reply(text: &str) -> TraceItem {
        TraceItem::AgentMessage {
            id: "a-1".into(),
            text: text.into(),
            at: None,
        }
    }

    #[test]
    fn transcript_items_become_catalogue_actions() {
        for (line, action) in [
            ("cargo test", Action::Command),
            ("git push -u origin x", Action::PublishToGit),
            ("git add -A && gh pr create --fill", Action::PullRequest),
            ("gh pr merge 12 --squash", Action::Privileged),
            ("cargo publish", Action::Privileged),
            ("rustgrid-agent api GET /tickets/ADD-1", Action::Inspect),
            (
                "rustgrid-agent api POST /tickets/ADD-1/comments --input c.json",
                Action::TicketComment,
            ),
            // Any other write may change status, priority or assignee.
            (
                "rustgrid-agent api PATCH /tickets/ADD-1 --input s.json",
                Action::ObjectiveChange,
            ),
        ] {
            assert_eq!(classify(&command("c", line, 0)), Some(action), "{line}");
        }
        assert_eq!(
            classify(&TraceItem::FileChange {
                id: "f".into(),
                paths: vec!["src/a.rs".into()]
            }),
            Some(Action::FileChange)
        );
        assert_eq!(classify(&tool("Subagent")), Some(Action::External));
        assert_eq!(classify(&tool("Task")), Some(Action::External));
        assert_eq!(classify(&tool("Web")), Some(Action::Inspect));
        assert_eq!(
            classify(&tool("mcp__linear__save_issue")),
            Some(Action::External)
        );
        assert_eq!(
            classify(&tool("mcp__github__create_pull_request")),
            Some(Action::PullRequest)
        );
        assert_eq!(
            classify(&tool("mcp__github__merge_pull_request")),
            Some(Action::Privileged)
        );
        assert_eq!(
            classify(&TraceItem::Phase {
                id: "p".into(),
                message: "Updating implementation".into()
            }),
            None
        );
    }

    #[test]
    fn commands_are_classified_through_shells_options_and_requests() {
        for (line, action) in [
            ("sh -c 'git push'", Action::PublishToGit),
            ("bash -lc \"git push origin x\"", Action::PublishToGit),
            ("git -C dir push", Action::PublishToGit),
            ("git -c core.x=1 --no-pager push", Action::PublishToGit),
            ("env GIT_X=1 git push", Action::PublishToGit),
            ("eval 'git push'", Action::PublishToGit),
            ("echo $(git push)", Action::PublishToGit),
            ("true; git push", Action::PublishToGit),
            ("/usr/bin/git push", Action::PublishToGit),
            ("sh -c 'gh pr merge 1'", Action::Privileged),
            ("curl -X POST https://x.test", Action::External),
            ("curl -d a=b https://x.test", Action::External),
            ("curl -XDELETE https://x.test", Action::External),
            ("curl https://x.test", Action::Command),
            ("curl -X GET https://x.test", Action::Command),
            ("gh api repos/o/r/pulls -f title=x", Action::External),
            ("gh api -X PATCH repos/o/r/issues/1", Action::External),
            ("gh api repos/o/r/pulls", Action::Command),
            ("./deploy.sh", Action::FileChange),
            ("bash scripts/run.sh", Action::FileChange),
            ("python3 tool.py", Action::FileChange),
            ("python3 -c 'print(1)'", Action::FileChange),
            ("git status", Action::Command),
            ("git -C dir log", Action::Command),
            ("cargo test && git diff | head", Action::Command),
            ("echo 'git push'", Action::Command),
        ] {
            assert_eq!(classify_command(line), action, "{line}");
        }
    }

    /// The catalogue is RustGrid's: every kind is one its contract lists for
    /// `action_kind`, with an `L1ActionClass` of the contract, and every
    /// action a turn can show maps onto it.
    #[test]
    fn the_catalogue_is_the_contracts() {
        let document = contract::document();
        let description = document["components"]["schemas"]["ReportL1ActionRequest"]["properties"]
            ["action_kind"]["description"]
            .as_str()
            .unwrap()
            .to_owned();
        let classes = document["components"]["schemas"]["L1ActionClass"]["enum"]
            .as_array()
            .unwrap()
            .clone();
        // The list ends where the description turns to what a kind does.
        let list = description
            .split("A kind outside the catalogue")
            .next()
            .unwrap();
        let listed: Vec<&str> = list
            .split('`')
            .skip(1)
            .step_by(2)
            .filter(|word| !matches!(*word, "action_kind" | "action_class"))
            .collect();
        let kinds: Vec<&str> = CATALOGUE.iter().map(|(kind, _)| *kind).collect();
        assert_eq!(listed, kinds);
        for (_, class) in CATALOGUE {
            assert!(classes.contains(&json!(class)), "{class}");
        }
        for action in [
            Action::Inspect,
            Action::Command,
            Action::FileChange,
            Action::TicketComment,
            Action::PublishToGit,
            Action::PullRequest,
            Action::External,
            Action::Privileged,
            Action::ObjectiveChange,
        ] {
            assert!(classes.contains(&json!(action.class())), "{action:?}");
            if let Some(kind) = action.kind() {
                assert!(
                    CATALOGUE.contains(&(kind, action.class())),
                    "{action:?} is not {kind} of class {}",
                    action.class()
                );
            }
        }
    }

    /// `L1CycleResponse`: the contract's example, `instructed`, with this
    /// mode and chosen kind.
    fn instructed(mode: &str, chosen: Option<&str>, instruction: &str) -> L1Cycle {
        let mut cycle =
            contract::document()["components"]["schemas"]["L1CycleResponse"]["example"].clone();
        cycle["state"] = json!("instructed");
        cycle["mode"] = json!(mode);
        cycle["chosen_action_kind"] = json!(chosen);
        cycle["instruction"] = json!(instruction);
        serde_json::from_value(cycle).unwrap()
    }

    /// The action is the kind the person chose when opening the cycle, with
    /// the instruction as its summary; nothing is read from its text.
    #[test]
    fn the_kind_the_person_chose_is_declared_exactly() {
        for (kind, class) in CATALOGUE {
            for mode in ["execute", "recommend"] {
                // An instruction whose words name another kind changes nothing.
                let cycle = instructed(mode, Some(kind), "Inspect the logs, then run a command.");
                let declaration = declaration(&cycle);
                assert_eq!(
                    declaration,
                    Declaration::Action {
                        kind: (*kind).to_owned(),
                        class: Some(*class),
                        summary: "Inspect the logs, then run a command.".into()
                    }
                );
                let body = declaration.body().unwrap();
                assert_conforms("ReportL1ActionRequest", &body);
                assert_eq!(body["action_kind"], *kind);
                assert_eq!(body["action_class"], *class);
            }
        }
        // A kind a later RustGrid adds is declared as chosen; RustGrid knows
        // its class.
        let body = declaration(&instructed("execute", Some("future_kind"), "Do it."))
            .body()
            .unwrap();
        assert_eq!(
            body,
            json!({"action_kind": "future_kind", "action_summary": "Do it."})
        );
        // The summary is RustGrid's at most 2,000 characters.
        let long = "x".repeat(3_000);
        let body = declaration(&instructed("execute", Some("command"), &long))
            .body()
            .unwrap();
        assert_eq!(
            body["action_summary"].as_str().unwrap().chars().count(),
            2_000
        );
        assert_conforms("ReportL1ActionRequest", &body);
    }

    /// Without a chosen kind nothing is guessed: the person is asked to open
    /// the cycle again choosing one. A recommendation is the `recommend` its
    /// mode asks for.
    #[test]
    fn a_cycle_without_a_chosen_kind_gets_a_question() {
        for instruction in [
            "file_change: rename --fast to --quick in src/cli.rs.",
            "Fix whatever you find in the CLI.",
        ] {
            for chosen in [None, Some(""), Some("  ")] {
                let Declaration::Question(question) =
                    declaration(&instructed("execute", chosen, instruction))
                else {
                    panic!("{instruction} declared an action");
                };
                assert_eq!(question, CHOOSE_A_KIND);
                assert_conforms(
                    "RequestL1ClarificationRequest",
                    &json!({"question": question}),
                );
            }
        }
        assert_eq!(
            declaration(&instructed(
                "recommend",
                None,
                "How should the retry helper be split?"
            )),
            Declaration::Action {
                kind: "recommend".into(),
                class: Some("draft"),
                summary: "How should the retry helper be split?".into()
            }
        );
    }

    #[test]
    fn a_result_carries_the_turns_evidence() {
        let mut report = Report::default();
        report.record_reads(3);
        report.record("run-1", &command("toolu_1", "cargo test", 0));
        for id in ["toolu_2", "toolu_3"] {
            report.record(
                "run-1",
                &TraceItem::FileChange {
                    id: id.into(),
                    paths: vec!["src/a.rs".into()],
                },
            );
        }
        // No reply yet: the turn did not finish, and is not claimed complete.
        let body = report.result_body(false, false, Some("write_code"));
        assert_conforms("ReportL1ResultRequest", &body);
        assert_eq!(body["termination_reason"], "failed");
        // Within the declared action: the declared action is reported.
        assert!(body.get("action_kind").is_none());
        assert!(body.get("action_class").is_none());
        // The same file twice is one piece of evidence.
        assert_eq!(
            body["evidence"],
            json!([
                {"kind": "command", "ref": event_key("run-1", "toolu_1"),
                 "detail": "cargo test", "exit_code": 0},
                {"kind": "file", "ref": "src/a.rs"}
            ])
        );
    }

    /// A turn that went beyond its declared action says what it did, so
    /// RustGrid's scope check sees it; reads and commands never count.
    #[test]
    fn a_turn_beyond_its_declared_action_names_what_it_did() {
        let mut report = Report::default();
        report.record_reads(2);
        report.record("run-1", &command("c-1", "cargo test", 0));
        // Declared `inspect`: reading and a command stay within it.
        assert_eq!(report.beyond("read"), None);
        report.record(
            "run-1",
            &TraceItem::FileChange {
                id: "f".into(),
                paths: vec!["src/a.rs".into()],
            },
        );
        report.record("run-1", &reply("Done.\nRUSTGRID_AGENT_STATUS: COMPLETED"));
        let body = report.result_body(false, false, Some("read"));
        assert_conforms("ReportL1ResultRequest", &body);
        assert_eq!(body["action_kind"], "file_change");
        assert_eq!(body["action_class"], "write_code");
        // Declared as a code change, an edit is within it.
        assert!(
            report
                .result_body(false, false, Some("write_code"))
                .get("action_kind")
                .is_none()
        );
        // Another system has no catalogue kind: its class alone is named.
        report.record("run-1", &tool("mcp__linear__save_issue"));
        let body = report.result_body(false, false, Some("write_code"));
        assert_conforms("ReportL1ResultRequest", &body);
        assert!(body.get("action_kind").is_none());
        assert_eq!(body["action_class"], "write_external");
    }

    #[test]
    fn status_lines_become_the_termination_reason() {
        let text = "Renamed the flag and ran the tests.\n\nRUSTGRID_AGENT_STATUS: COMPLETED\nRUSTGRID_RESULT: Renamed `--fast` to `--quick`; cargo test passed.\nRUSTGRID_NEXT_STEP: Review the diff and commit it.";
        let markers = parse_markers(text);
        assert_eq!(markers.status, Some(Outcome::Completed));
        for (line, outcome) in [
            ("RUSTGRID_AGENT_STATUS: BLOCKED", Outcome::Blocked),
            ("RUSTGRID_AGENT_STATUS: ESCALATE", Outcome::Escalated),
            (
                "**RUSTGRID_AGENT_STATUS:** needs clarification",
                Outcome::NeedsClarification,
            ),
            ("`RUSTGRID_AGENT_STATUS: completed`", Outcome::Completed),
        ] {
            assert_eq!(parse_markers(line).status, Some(outcome), "{line}");
        }
        assert_eq!(parse_markers("RUSTGRID_AGENT_STATUS: MAYBE").status, None);

        let mut report = Report::default();
        report.record("run-1", &reply(text));
        let body = report.result_body(false, false, None);
        assert_conforms("ReportL1ResultRequest", &body);
        assert_eq!(body["termination_reason"], "completed");
        assert_eq!(
            body["outcome_summary"],
            "Renamed `--fast` to `--quick`; cargo test passed."
        );
        assert_eq!(
            body["next_recommendation"],
            "Review the diff and commit it."
        );
        // A completed action needs evidence (`l1_evidence_required`): a turn
        // that only answered has its reply's event.
        assert_eq!(
            body["evidence"],
            json!([{"kind": "run_event", "ref": event_key("run-1", "a-1")}])
        );
        // A recommendation changed nothing.
        assert_eq!(
            report.result_body(true, false, None)["termination_reason"],
            "recommended_only"
        );
        // Interrupted, the turn is not claimed complete whatever it said.
        let body = report.result_body(false, true, None);
        assert_eq!(body["termination_reason"], "failed");
        assert!(
            body["outcome_summary"]
                .as_str()
                .unwrap()
                .starts_with("The turn was interrupted"),
        );

        // Too late to ask once the action is declared
        // (`l1_clarification_after_action`): the question is the result of
        // a blocked action.
        for (status, executing, recommending) in [
            ("BLOCKED", "blocked", "failed"),
            ("ESCALATE", "escalated", "failed"),
            ("NEEDS_CLARIFICATION", "blocked", "failed"),
        ] {
            let mut report = Report::default();
            report.record(
                "run-1",
                &reply(&format!("No.\nRUSTGRID_AGENT_STATUS: {status}")),
            );
            for (mode, reason) in [(false, executing), (true, recommending)] {
                let body = report.result_body(mode, false, None);
                assert_conforms("ReportL1ResultRequest", &body);
                assert_eq!(body["termination_reason"], reason, "{status}");
                assert_eq!(body["outcome_summary"], "No.");
            }
        }
        // Without a status line the turn is not claimed complete either, and
        // no reason a person sets (`cancelled`, `declined`) is ever sent.
        let mut report = Report::default();
        report.record("run-1", &reply("I looked, the flag is fine."));
        let body = report.result_body(false, false, None);
        assert_eq!(body["termination_reason"], "failed");
        assert_eq!(
            body["outcome_summary"],
            "Claude ended the turn without a status line. Its reply: I looked, the flag is fine."
        );
        assert!(body.get("next_recommendation").is_none());
    }

    #[test]
    fn a_refusal_is_told_with_rustgrids_code_and_message() {
        let text = refusal_text(&L1Refusal {
            status: 403,
            code: "l1_worker_required".into(),
            message: "L1 cycles are reported with the run's worker credential".into(),
        });
        assert!(text.contains("rustgrid-agent login"), "{text}");
        assert!(text.contains("403 l1_worker_required"), "{text}");
        let unknown = refusal_text(&L1Refusal {
            status: 409,
            code: "l1_something_new".into(),
            message: "A later rule".into(),
        });
        assert_eq!(
            unknown,
            "RustGrid refused the report (409 l1_something_new: A later rule)"
        );
    }

    fn cycle(id: &str, from_offset: u64) -> Cycle {
        Cycle {
            id: id.into(),
            run_id: "run-1".into(),
            from_offset,
            ..Cycle::default()
        }
    }

    #[test]
    fn a_prompt_binds_the_latest_cycle_tied_before_it() {
        let mut cycles = vec![cycle("c-1", 100), cycle("c-2", 300)];
        // A prompt before either cycle (the link) binds none.
        bind_prompt(&mut cycles, "run-1", 50);
        assert!(cycles.iter().all(|cycle| !cycle.bound));
        bind_prompt(&mut cycles, "run-1", 120);
        assert!(cycles[0].bound && cycles[0].collecting);
        record(&mut cycles, "run-1", &command("x", "ls", 0));
        // Another run's items are not this cycle's.
        record(&mut cycles, "run-2", &command("y", "ls", 0));
        assert_eq!(cycles[0].report.evidence.len(), 1);
        bind_prompt(&mut cycles, "run-1", 320);
        assert!(!cycles[0].collecting);
        assert!(cycles[1].collecting);

        // A cycle whose prompt never reached the transcript is ended empty.
        let mut cycles = vec![cycle("c-1", 100), cycle("c-2", 300)];
        bind_prompt(&mut cycles, "run-1", 320);
        assert!(cycles[0].bound && cycles[0].turn_ended && cycles[0].interrupted);
        assert!(cycles[1].collecting);

        // A held cycle has no turn: no prompt binds it and no Stop ends it.
        let mut held = cycle("c-3", 100);
        held.held = true;
        let mut cycles = vec![held];
        bind_prompt(&mut cycles, "run-1", 120);
        assert!(!cycles[0].bound);
    }

    #[test]
    fn merging_keeps_the_hooks_turn_end_and_hold_and_the_flushes_report() {
        let mut hook = cycle("c-1", 40);
        hook.turn_ended = true;
        let added = cycle("c-2", 10);
        let mut flush = cycle("c-1", 0);
        flush.held = true;
        flush.bound = true;
        flush.report.record_reads(2);
        let mut closed = cycle("c-0", 0);
        closed.closed = true;

        let merged = merge(&[hook, added.clone()], &[closed, flush]);
        assert_eq!(merged.len(), 2);
        assert!(merged[0].turn_ended && merged[0].bound);
        // The hook released the hold and tied the turn while the flush ran.
        assert!(!merged[0].held);
        assert_eq!(merged[0].from_offset, 40);
        assert_eq!(merged[0].report.actions.get(&Action::Inspect), Some(&2));
        assert_eq!(merged[1], added);
    }
}
