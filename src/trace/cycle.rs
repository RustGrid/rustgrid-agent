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
use crate::api::{L1Answer, L1Contract, L1Cycle, L1Refusal, RustGridClient, http_status};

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
    /// Running code whose effect the call does not show: a script, inline
    /// code, a program or tool this version does not recognise. It may do
    /// anything, so it counts as privileged, above any change to code.
    Opaque,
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
            Self::External | Self::Privileged | Self::Opaque => None,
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
            Self::Privileged | Self::Opaque => "privileged",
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
        TraceItem::Command { command, .. } => Some(classify_command(command, &Scope::transcript())),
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

/// Claude Code tools that only read, or change nothing but Claude Code's
/// own state.
const QUIET_TOOL_USES: &[&str] = &[
    "Read",
    "Grep",
    "Glob",
    "LS",
    "NotebookRead",
    "WebFetch",
    "WebSearch",
    "TodoWrite",
    "TodoRead",
    "BashOutput",
    "KillShell",
    "KillBash",
    "ExitPlanMode",
    "AskUserQuestion",
    "ListMcpResourcesTool",
    "ReadMcpResourceTool",
];

/// What classifying a command needs besides its words.
pub(super) struct Scope<'a> {
    /// Where a path is: relative to the root of the session's repository,
    /// or `None` outside it.
    tree: &'a dyn Fn(&str) -> Option<String>,
    /// How deep in nested shells and substitutions this command is.
    depth: u8,
}

/// Nested shells and substitutions deeper than this are not looked into:
/// they count as opaque.
const MAX_NESTING: u8 = 8;

impl Scope<'_> {
    /// For the transcript, which has no working tree to look in: a relative
    /// path that does not climb out is in the tree.
    fn transcript() -> Scope<'static> {
        Scope {
            tree: &|word: &str| {
                (!word.starts_with('/') && !word.split('/').any(|part| part == ".."))
                    .then(|| word.to_owned())
            },
            depth: 0,
        }
    }

    fn nested(&self) -> Scope<'_> {
        Scope {
            tree: self.tree,
            depth: self.depth + 1,
        }
    }
}

/// The action Claude Code's tool `tool` is about to take with `input`
/// (`PreToolUse`). Unlike the transcript, which shows what a call did, this
/// fails closed: a tool it does not know may do anything.
fn classify_tool_use(tool: &str, input: Option<&Value>, scope: &Scope) -> Action {
    let field = |name: &str| {
        input
            .and_then(|input| input.get(name))
            .and_then(Value::as_str)
    };
    match tool {
        "Bash" => classify_command(field("command").unwrap_or_default(), scope),
        "Edit" | "MultiEdit" | "Write" | "NotebookEdit" => {
            match field("file_path").or_else(|| field("notebook_path")) {
                Some(path) if !outside_tree(path, scope) => Action::FileChange,
                // Outside the working tree, or in Git's, Claude Code's or
                // tracing's own files: it may change what runs next.
                _ => Action::Opaque,
            }
        }
        tool if QUIET_TOOL_USES.contains(&tool) => Action::Inspect,
        "Subagent" | "Task" | "Agent" => Action::External,
        tool if tool.starts_with("mcp__") => classify_tool(tool),
        _ => Action::Opaque,
    }
}

/// Whether `action` is a write of another class than `declared_class`.
/// Reading and running commands belong to any action.
fn outside(action: Action, declared_class: &str) -> bool {
    !matches!(action.class(), "read" | "analyse") && action.class() != declared_class
}

/// Whether the cycles hold a turn being carried out, which [`gate`] gates.
pub(super) fn gating(cycles: &[Cycle]) -> bool {
    running(cycles).is_some()
}

fn running(cycles: &[Cycle]) -> Option<&Cycle> {
    cycles
        .iter()
        .find(|cycle| !cycle.closed && !cycle.held && !cycle.turn_ended)
}

/// The ticket a session is linked to: the one its run's cycles act on.
#[derive(Clone, Copy, Debug)]
pub(super) struct Ticket<'a> {
    pub id: Option<&'a str>,
    pub key: &'a str,
}

/// `PreToolUse` gate: why the tool call is held, when a cycle's turn is
/// being carried out and the call is a write outside the declared class, or
/// a ticket comment other than the one the cycle's instruction quotes
/// ([`comment_refusal`]). While RustGrid holds a cycle's action for a
/// person's confirmation, a write of that action's class is held too. The
/// transcript only shows a call after it ran, so this is the one place a
/// write can be stopped before it happens. `ticket` is the session's;
/// `tree` places a path in the session's repository.
pub(super) fn gate(
    cycles: &[Cycle],
    ticket: Option<Ticket>,
    tool: &str,
    input: Option<&Value>,
    tree: &dyn Fn(&str) -> Option<String>,
) -> Option<String> {
    let action = || classify_tool_use(tool, input, &Scope { tree, depth: 0 });
    let Some(cycle) = running(cycles) else {
        let waiting = cycles.iter().find(|cycle| cycle.held && !cycle.closed)?;
        let action = action();
        return (!matches!(action.class(), "read" | "analyse")
            && waiting.declared_class.as_deref() == Some(action.class()))
        .then(|| {
            format!(
                "RustGrid holds the `{}` action of L1 cycle {} for a person's confirmation, and this call is a `{}` write. It was held before it ran: nothing of the action runs until a person confirmed it in RustGrid. Do not retry it or work around it.",
                action.class(),
                waiting.sequence,
                action.class(),
            )
        });
    };
    // A class this version does not know is held to reading.
    let declared = cycle.declared_class.as_deref();
    let action = action();
    if action == Action::TicketComment
        && !outside(action, declared.unwrap_or("read"))
        && let Some(why) = comment_refusal(cycle, ticket, input)
    {
        return Some(format!(
            "L1 cycle {} holds this ticket comment: {why}. It was held before it ran: do not retry it another way or work around it. A `ticket_comment` cycle posts exactly one kind of call, alone in its Bash command, with the JSON in single quotes: {COMMENT_CALL}, where the text is one the cycle's instruction gives between double quotes or in a ``` block. Tell the user what you wanted to post, and that a person must open a cycle whose instruction quotes it.",
            cycle.sequence,
        ));
    }
    outside(action, declared.unwrap_or("read")).then(|| {
        let what = if action == Action::Opaque {
            "its effect cannot be told from the call (a script, inline code, or a program or tool rustgrid-agent does not recognise), so it counts as a `privileged` write".to_owned()
        } else {
            format!("this call is a `{}` write", action.class())
        };
        format!(
            "L1 cycle {} declared a `{}` action, and {what}, which it did not declare. It was held before it ran: do not retry it or work around it. Tell the user what you wanted to do, and that a person must open a cycle that declares it in RustGrid.",
            cycle.sequence,
            declared.unwrap_or("unknown"),
        )
    })
}

/// The one call a `ticket_comment` cycle posts its comment with.
const COMMENT_CALL: &str = "`rustgrid-agent api POST /tickets/<this session's ticket>/comments --json '{\"body\":\"<text>\"}'`";
const KIND_TICKET_COMMENT: &str = "ticket_comment";

/// Why a call classified as a ticket comment is not the one comment
/// `cycle` covers, or `None` when it is. The cycle covers a comment only
/// when all of this holds; anything that cannot be checked is refused:
///
/// - the cycle declared the kind `ticket_comment` (another kind of the same
///   class, such as `ticket_mutation`, covers no comment);
/// - the whole Bash command is the literal call
///   [`COMMENT_CALL`] ([`literal_api_call`]), so the path and the body are
///   exactly what `rustgrid-agent` receives: no file, no pipe, nothing the
///   shell expands, no other command beside it;
/// - the path is the comments of the session's own ticket, by id or key;
/// - the body is a JSON object with the one member `body`, a string;
/// - that string is quoted in the cycle's instruction ([`quoted_in`]), which
///   is what the person gave and confirmed.
fn comment_refusal(cycle: &Cycle, ticket: Option<Ticket>, input: Option<&Value>) -> Option<String> {
    match cycle.declared_kind.as_deref() {
        Some(KIND_TICKET_COMMENT) => {}
        Some(kind) => {
            return Some(format!(
                "the cycle declared `{kind}`, not `{KIND_TICKET_COMMENT}`"
            ));
        }
        None => return Some("the kind the cycle declared is not known".to_owned()),
    }
    // Only the Bash tool's `command` is ever classified as a comment.
    let command = input.and_then(|input| input.get("command")?.as_str());
    let call = match command.and_then(literal_api_call).as_deref() {
        Some([method, path, option, json]) if method == "POST" && option == "--json" => {
            Some((path.clone(), json.clone()))
        }
        _ => None,
    };
    let Some((path, json)) = call else {
        return Some(
            "it is not that one call written literally (a body from a file or a pipe, a quoted or expanded word, or another command beside it cannot be checked)"
                .to_owned(),
        );
    };
    let Some(ticket) = ticket else {
        return Some("the session's ticket is not known".to_owned());
    };
    let route = path.strip_prefix("/api/v1").unwrap_or(&path);
    let own = [ticket.id, Some(ticket.key)]
        .into_iter()
        .flatten()
        .filter(|name| !name.is_empty())
        .any(|name| route == format!("/tickets/{name}/comments"));
    if !own {
        return Some(format!(
            "`{path}` is not the comments of this session's ticket {}",
            ticket.key
        ));
    }
    let body = match serde_json::from_str::<Value>(&json) {
        Ok(Value::Object(members)) if members.len() == 1 => members
            .get("body")
            .and_then(Value::as_str)
            .map(str::to_owned),
        _ => None,
    };
    let Some(body) = body else {
        return Some("its JSON is not an object with the one member `body`, a string".to_owned());
    };
    let Some(instruction) = cycle.instruction.as_deref() else {
        return Some("the cycle's instruction is not known".to_owned());
    };
    (!quoted_in(instruction, &body))
        .then(|| "its text is not one the cycle's instruction quotes".to_owned())
}

/// Whether `instruction` quotes `text`: the whole of a passage between
/// double quotes (`"…"` or `“…”`) or in a ``` block. Runs of white space
/// compare equal, so line breaks may differ; nothing else may. A passage
/// ends at the first closing mark, so a text that holds one is not matched.
fn quoted_in(instruction: &str, text: &str) -> bool {
    let squeeze = |text: &str| text.split_whitespace().collect::<Vec<_>>().join(" ");
    let (instruction, text) = (squeeze(instruction), squeeze(text));
    if text.is_empty() {
        return false;
    }
    [("\"", "\""), ("“", "”"), ("```", "```")]
        .into_iter()
        .any(|(open, close)| {
            // With one mark for both ends, every second one opens a passage.
            let mut passages = instruction.split(open);
            if open == close {
                passages.next();
                passages.step_by(2).any(|passage| {
                    // An opening mark without its closing one quotes nothing.
                    passage.trim() == text && closed(&instruction, open)
                })
            } else {
                passages.skip(1).any(|rest| {
                    rest.split_once(close)
                        .is_some_and(|(passage, _)| passage.trim() == text)
                })
            }
        })
}

/// Whether every `mark` in `text` has its pair.
fn closed(text: &str, mark: &str) -> bool {
    text.matches(mark).count().is_multiple_of(2)
}

/// The words after `rustgrid-agent api` when `command` is exactly that one
/// call written literally: bare words of letters, digits and `_-./`, and
/// single-quoted words, which a shell passes on unchanged. `None` for
/// anything a shell might expand, split or run besides it (double quotes,
/// `$`, backticks, a backslash, a redirection, a second command, a line
/// break outside quotes, two quoted parts in a row, a path to the program).
fn literal_api_call(command: &str) -> Option<Vec<String>> {
    let mut words = Vec::new();
    let mut word: Option<String> = None;
    let mut chars = command.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            ' ' | '\t' => words.extend(word.take()),
            '\'' => {
                let word = word.get_or_insert_with(String::new);
                loop {
                    match chars.next()? {
                        '\'' => break,
                        c => word.push(c),
                    }
                }
                // `''` right after a quoted part is an apostrophe to a
                // shell with zsh's `RC_QUOTES`, and nothing to others.
                if chars.peek() == Some(&'\'') {
                    return None;
                }
            }
            c if c.is_ascii_alphanumeric() || "_-./".contains(c) => {
                word.get_or_insert_with(String::new).push(c);
            }
            _ => return None,
        }
    }
    words.extend(word);
    match words.as_slice() {
        [program, api, rest @ ..] if program == "rustgrid-agent" && api == "api" => {
            Some(rest.to_vec())
        }
        _ => None,
    }
}

/// A shell command's action: the most consequential thing it may do,
/// looking into nested shells, wrappers and command substitutions. Only a
/// command recognised as reading or as a local build or test counts as a
/// command; one it cannot tell is opaque.
fn classify_command(command: &str, scope: &Scope) -> Action {
    if scope.depth > MAX_NESTING {
        return Action::Opaque;
    }
    // Only the command as Claude Code gives it is literal: inside a nested
    // shell or a substitution an outer shell expanded it first.
    if scope.depth == 0
        && let Some(call) = literal_api_call(command)
    {
        let mut args = vec!["api".to_owned()];
        args.extend(call);
        return classify_rustgrid_agent(&args);
    }
    let scope = scope.nested();
    simple_commands(command)
        .iter()
        .map(|simple| classify_simple(simple, &scope))
        .max()
        .unwrap_or(Action::Command)
}

/// One simple command of a shell command line.
#[derive(Debug, Default, PartialEq)]
struct Simple {
    words: Vec<String>,
    /// Files its output is redirected to.
    redirects: Vec<String>,
    /// Text the shell expands for it besides its words: here-strings,
    /// unquoted here-documents and input files.
    expansions: Vec<String>,
}

/// The simple commands of a shell command line: split at `;`, `&`, `|`,
/// newlines, parentheses and backticks outside quotes, with redirections
/// and here-documents taken apart from the words. It errs towards finding
/// more commands, never fewer.
fn simple_commands(command: &str) -> Vec<Simple> {
    let mut splitter = Splitter {
        chars: command.chars().peekable(),
        commands: Vec::new(),
        current: Simple::default(),
        word: String::new(),
        started: false,
        heredocs: Vec::new(),
    };
    splitter.run();
    splitter.commands
}

struct Heredoc {
    delimiter: String,
    quoted: bool,
    strip_tabs: bool,
}

struct Splitter<'a> {
    chars: std::iter::Peekable<std::str::Chars<'a>>,
    commands: Vec<Simple>,
    current: Simple,
    word: String,
    started: bool,
    /// Here-documents whose bodies start after the current line.
    heredocs: Vec<Heredoc>,
}

impl Splitter<'_> {
    fn run(&mut self) {
        while let Some(c) = self.chars.next() {
            match c {
                '\'' | '"' => {
                    self.started = true;
                    let text = self.quoted(c);
                    self.word.push_str(&text);
                }
                '\\' => {
                    self.started = true;
                    if let Some(escaped) = self.chars.next()
                        && escaped != '\n'
                    {
                        self.word.push(escaped);
                    }
                }
                '#' if !self.started => while self.chars.next_if(|c| *c != '\n').is_some() {},
                '>' => self.redirect_out(),
                '<' => self.redirect_in(),
                '&' if self.chars.peek() == Some(&'>') => {
                    self.end_word();
                    self.chars.next();
                    self.redirect_out();
                }
                // `$(` starts a command substitution.
                '(' if self.started && self.word.ends_with('$') => {
                    self.word.pop();
                    self.started = !self.word.is_empty();
                    self.end_command();
                }
                ';' | '&' | '|' | '(' | ')' | '`' => self.end_command(),
                '\n' => {
                    self.end_command();
                    self.heredoc_bodies();
                }
                c if c.is_whitespace() => self.end_word(),
                c => {
                    self.started = true;
                    self.word.push(c);
                }
            }
        }
        self.end_command();
    }

    /// The rest of a quoted string opened by `quote`, without its quotes.
    fn quoted(&mut self, quote: char) -> String {
        let mut text = String::new();
        while let Some(c) = self.chars.next() {
            match c {
                c if c == quote => break,
                '\\' if quote == '"' => {
                    if let Some(escaped) = self.chars.next() {
                        if !matches!(escaped, '"' | '\\' | '$' | '`' | '\n') {
                            text.push('\\');
                        }
                        if escaped != '\n' {
                            text.push(escaped);
                        }
                    }
                }
                c => text.push(c),
            }
        }
        text
    }

    fn end_word(&mut self) {
        if self.started {
            self.current.words.push(std::mem::take(&mut self.word));
            self.started = false;
        }
    }

    fn end_command(&mut self) {
        self.end_word();
        let simple = std::mem::take(&mut self.current);
        if simple != Simple::default() {
            self.commands.push(simple);
        }
    }

    /// Ends the word before a redirection; a file descriptor number written
    /// right before it belongs to the redirection.
    fn end_word_before_redirect(&mut self) {
        if self.started && self.word.chars().all(|c| c.is_ascii_digit()) {
            self.word.clear();
            self.started = false;
        } else {
            self.end_word();
        }
    }

    /// The next word, for a redirection's target or a here-document's
    /// delimiter, and whether any of it was quoted.
    fn next_word(&mut self) -> (String, bool) {
        while self.chars.next_if(|c| *c == ' ' || *c == '\t').is_some() {}
        let mut word = String::new();
        let mut quoted = false;
        while let Some(&c) = self.chars.peek() {
            match c {
                '\'' | '"' => {
                    self.chars.next();
                    quoted = true;
                    let text = self.quoted(c);
                    word.push_str(&text);
                }
                '\\' => {
                    self.chars.next();
                    quoted = true;
                    if let Some(escaped) = self.chars.next() {
                        word.push(escaped);
                    }
                }
                c if c.is_whitespace() || ";&|()<>`".contains(c) => break,
                c => {
                    self.chars.next();
                    word.push(c);
                }
            }
        }
        (word, quoted)
    }

    fn redirect_out(&mut self) {
        self.end_word_before_redirect();
        while self.chars.next_if(|c| matches!(c, '>' | '|')).is_some() {}
        if self.chars.next_if_eq(&'&').is_some() {
            // `>&2` duplicates a descriptor; `>&file` writes a file.
            let (target, _) = self.next_word();
            if target == "-" || !target.is_empty() && target.chars().all(|c| c.is_ascii_digit()) {
                return;
            }
            self.redirect(target);
            return;
        }
        let (target, _) = self.next_word();
        self.redirect(target);
    }

    fn redirect(&mut self, target: String) {
        if !matches!(target.as_str(), "/dev/null" | "/dev/stdout" | "/dev/stderr") {
            self.current.redirects.push(target);
        }
    }

    fn redirect_in(&mut self) {
        self.end_word_before_redirect();
        match self.chars.peek() {
            Some('<') => {
                self.chars.next();
                if self.chars.next_if_eq(&'<').is_some() {
                    let (text, _) = self.next_word();
                    self.current.expansions.push(text);
                    return;
                }
                let strip_tabs = self.chars.next_if_eq(&'-').is_some();
                let (delimiter, quoted) = self.next_word();
                self.heredocs.push(Heredoc {
                    delimiter,
                    quoted,
                    strip_tabs,
                });
            }
            // A process substitution: its command is split out.
            Some('(') => {}
            // `<>` opens a file for writing too.
            Some('>') => {
                self.chars.next();
                let (target, _) = self.next_word();
                self.redirect(target);
            }
            Some('&') => {
                self.chars.next();
                self.next_word();
            }
            _ => {
                let (input, _) = self.next_word();
                self.current.expansions.push(input);
            }
        }
    }

    /// Reads past the bodies of the here-documents the line just ended
    /// started. An unquoted body is expanded, so it is kept for its command
    /// substitutions.
    fn heredoc_bodies(&mut self) {
        for heredoc in std::mem::take(&mut self.heredocs) {
            let mut body = String::new();
            while self.chars.peek().is_some() {
                let line: String = self.chars.by_ref().take_while(|c| *c != '\n').collect();
                let bare = if heredoc.strip_tabs {
                    line.trim_start_matches('\t')
                } else {
                    &line
                };
                if bare == heredoc.delimiter {
                    break;
                }
                body.push_str(&line);
                body.push('\n');
            }
            if !heredoc.quoted {
                match self.commands.last_mut() {
                    Some(owner) => owner.expansions.push(body),
                    None => self.commands.push(Simple {
                        expansions: vec![body],
                        ..Simple::default()
                    }),
                }
            }
        }
    }
}

/// The action of one simple command, with its redirections and the
/// commands its substitutions run.
fn classify_simple(simple: &Simple, scope: &Scope) -> Action {
    let mut action = classify_words(&simple.words, scope);
    for text in simple.words.iter().chain(&simple.expansions) {
        if text.contains("$(") || text.contains('`') {
            action = action.max(classify_command(text, scope));
        }
    }
    action.max(file_writes(
        simple.redirects.iter().map(String::as_str),
        scope,
    ))
}

/// `FileChange` for writes to `paths` in the working tree; `Opaque` when
/// one may be outside it, in Git's own files or in Claude Code's or
/// tracing's settings; `Inspect` for no paths.
fn file_writes<'a>(paths: impl IntoIterator<Item = &'a str>, scope: &Scope) -> Action {
    paths
        .into_iter()
        .map(|path| {
            if outside_tree(path, scope) {
                Action::Opaque
            } else {
                Action::FileChange
            }
        })
        .max()
        .unwrap_or(Action::Inspect)
}

/// Whether a path written to may be outside the working tree or in the
/// files that decide what runs next: `.git`, `.claude` and `.rustgrid`.
/// A path only the shell can tell (`~`, a variable, a substitution, a glob
/// that may match a dot folder) may be anywhere.
fn outside_tree(path: &str, scope: &Scope) -> bool {
    if path.starts_with("/tmp/") {
        return false;
    }
    if path.starts_with(['~', '$'])
        || path.contains("$(")
        || path.contains('`')
        || path
            .split('/')
            .any(|part| part.starts_with('.') && part.contains(['*', '?', '[', '{']))
    {
        return true;
    }
    (scope.tree)(path).is_none_or(|relative| {
        relative
            .split('/')
            .any(|part| matches!(part, ".git" | ".claude" | ".rustgrid"))
    })
}

const SHELLS: [&str; 6] = ["sh", "bash", "zsh", "dash", "ksh", "fish"];
/// Folders whose programs are the system's, not the working tree's.
const SYSTEM_FOLDERS: [&str; 6] = [
    "/bin",
    "/usr/bin",
    "/usr/local/bin",
    "/opt/homebrew/bin",
    "/sbin",
    "/usr/sbin",
];
/// Programs and shell words that only read or print, whatever their
/// arguments.
const READ_ONLY: &[&str] = &[
    "ls",
    "cat",
    "head",
    "tail",
    "wc",
    "grep",
    "egrep",
    "fgrep",
    "pwd",
    "echo",
    "printf",
    "true",
    "false",
    "test",
    "[",
    "[[",
    "which",
    "type",
    "whoami",
    "id",
    "uname",
    "date",
    "printenv",
    "file",
    "stat",
    "du",
    "df",
    "basename",
    "dirname",
    "realpath",
    "readlink",
    "cut",
    "tr",
    "comm",
    "diff",
    "cmp",
    "column",
    "nl",
    "jq",
    "od",
    "hexdump",
    "sha256sum",
    "sha1sum",
    "md5sum",
    "shasum",
    "cksum",
    "popd",
    "ps",
    "sleep",
    "seq",
    "expr",
    "tac",
    "rev",
    "fold",
    "paste",
    "join",
    "strings",
    "wait",
    "hostname",
    "nproc",
    "locale",
    "uptime",
    "set",
    "unset",
    "read",
    "exit",
    "return",
    "local",
    "shift",
    "break",
    "continue",
    ":",
    "for",
    "case",
    "fi",
    "done",
    "esac",
];
/// Programs that change files at the paths they are given.
const LOCAL_WRITES: &[&str] = &[
    "mkdir", "rmdir", "rm", "cp", "mv", "touch", "ln", "chmod", "tee", "patch", "truncate",
    "rustfmt", "gofmt", "tar", "unzip", "zip", "gzip", "gunzip", "install",
];
/// Environment variables that change no program a command runs.
const HARMLESS_VARIABLES: &[&str] = &[
    "RUST_LOG",
    "RUST_BACKTRACE",
    "RUST_TEST_THREADS",
    "RUST_MIN_STACK",
    "CARGO_TERM_COLOR",
    "CARGO_BUILD_JOBS",
    "CARGO_INCREMENTAL",
    "CARGO_PROFILE_DEV_DEBUG",
    "CARGO_PROFILE_TEST_DEBUG",
    "NO_COLOR",
    "CLICOLOR",
    "FORCE_COLOR",
    "CI",
    "TERM",
    "LANG",
    "LC_ALL",
    "TZ",
    "COLUMNS",
];

fn is_assignment(word: &str) -> bool {
    word.split_once('=').is_some_and(|(name, _)| {
        name.chars()
            .next()
            .is_some_and(|c| c.is_alphabetic() || c == '_')
            && name.chars().all(|c| c.is_alphanumeric() || c == '_')
    })
}

/// Whether an assignment before a command leaves what it runs alone. Any
/// other may point it at another program (`GIT_SSH_COMMAND`, `PAGER`,
/// `LD_PRELOAD`, `PATH`, …).
fn harmless_assignment(word: &str) -> bool {
    let (name, value) = word.split_once('=').unwrap_or((word, ""));
    HARMLESS_VARIABLES.contains(&name)
        || matches!(name, "PAGER" | "GIT_PAGER") && matches!(value, "" | "cat")
}

/// The words after a wrapper's own options, where an option in `with_value`
/// takes the next word.
fn after_options<'w>(words: &'w [String], with_value: &[&str]) -> &'w [String] {
    let mut rest = words;
    while let Some(word) = rest.first() {
        if word == "--" {
            return &rest[1..];
        }
        if !word.starts_with('-') || word == "-" {
            break;
        }
        let taken = if with_value.contains(&word.as_str()) {
            2
        } else {
            1
        };
        rest = &rest[taken.min(rest.len())..];
    }
    rest
}

/// A command's options as `(name, value)`: `--name=value`, `--name value`
/// for a name in `long_values`, and `-abc` clusters, where a letter in
/// `short_values` takes the rest of the word or the next word.
fn options(
    args: &[String],
    short_values: &str,
    long_values: &[&str],
) -> Vec<(String, Option<String>)> {
    let mut found = Vec::new();
    let mut args = args.iter();
    while let Some(word) = args.next() {
        if word == "--" {
            break;
        }
        if let Some(long) = word.strip_prefix("--") {
            match long.split_once('=') {
                Some((name, value)) => found.push((format!("--{name}"), Some(value.to_owned()))),
                None if long_values.contains(&long) => {
                    found.push((word.clone(), args.next().cloned()));
                }
                None => found.push((word.clone(), None)),
            }
        } else if let Some(cluster) = word.strip_prefix('-').filter(|cluster| !cluster.is_empty()) {
            for (index, letter) in cluster.char_indices() {
                if short_values.contains(letter) {
                    let rest = &cluster[index + letter.len_utf8()..];
                    let value = if rest.is_empty() {
                        args.next().cloned()
                    } else {
                        Some(rest.to_owned())
                    };
                    found.push((format!("-{letter}"), value));
                    break;
                }
                found.push((format!("-{letter}"), None));
            }
        }
    }
    found
}

/// The words of a command that are not options.
fn positional(args: &[String]) -> impl Iterator<Item = &str> {
    args.iter()
        .map(String::as_str)
        .filter(|word| !word.starts_with('-'))
}

/// The action of one simple command's words.
fn classify_words(words: &[String], scope: &Scope) -> Action {
    let has = |pattern: &[&str]| {
        words
            .windows(pattern.len())
            .any(|window| window.iter().zip(pattern).all(|(word, want)| word == want))
    };
    let mut action = Action::Inspect;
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
    // The program, after environment assignments, reserved words and
    // wrappers such as `env`.
    let mut rest = words;
    while let Some(first) = rest.first() {
        if is_assignment(first) {
            if !harmless_assignment(first) {
                action = action.max(Action::Opaque);
            }
            rest = &rest[1..];
            continue;
        }
        rest = match first.as_str() {
            "!" | "{" | "}" | "if" | "then" | "else" | "elif" | "do" | "while" | "until" => {
                &rest[1..]
            }
            "env" => {
                let options = &rest[1..rest.len() - after_options(&rest[1..], &[]).len()];
                // `-S` splits a string into a command; `-C` changes folder.
                if options.iter().any(|word| {
                    word.starts_with("-S")
                        || word.starts_with("--split-string")
                        || word.starts_with("-C")
                        || word.starts_with("--chdir")
                }) {
                    return Action::Opaque;
                }
                after_options(&rest[1..], &["-u", "--unset"])
            }
            "command" => {
                if rest[1..]
                    .iter()
                    .any(|word| word.starts_with('-') && word.contains(['v', 'V']))
                {
                    return action.max(Action::Command);
                }
                after_options(&rest[1..], &[])
            }
            "builtin" | "nohup" => after_options(&rest[1..], &[]),
            "exec" => after_options(&rest[1..], &["-a"]),
            "time" => after_options(&rest[1..], &["-o", "-f"]),
            "nice" => after_options(&rest[1..], &["-n"]),
            "timeout" => {
                let rest = after_options(&rest[1..], &["-s", "-k", "--signal", "--kill-after"]);
                rest.get(1..).unwrap_or_default()
            }
            _ => break,
        };
    }
    let Some(first) = rest.first() else {
        return action.max(Action::Command);
    };
    let program = match first.rsplit_once('/') {
        None => first.as_str(),
        Some((folder, name)) if SYSTEM_FOLDERS.contains(&folder) => name,
        // A program from the working tree or elsewhere: its content is not
        // in the command.
        Some(_) => return Action::Opaque,
    };
    action.max(classify_program(program, &rest[1..], scope))
}

/// What `program` does with `args`.
fn classify_program(program: &str, args: &[String], scope: &Scope) -> Action {
    match program {
        program if READ_ONLY.contains(&program) => Action::Command,
        program if LOCAL_WRITES.contains(&program) => {
            let paths = args
                .iter()
                .filter_map(|word| match word.strip_prefix("--") {
                    Some(option) => option.split_once('=').map(|(_, value)| value),
                    None => (!word.starts_with('-')).then_some(word.as_str()),
                });
            Action::FileChange.max(file_writes(paths, scope))
        }
        // A folder change out of the working tree leaves the relative paths
        // after it unknown.
        "cd" | "pushd" => match positional(args).next() {
            Some(folder) if !outside_tree(folder, scope) => Action::Command,
            _ => Action::Opaque,
        },
        "sort" | "tree" => {
            let output = options(args, "ok", &["output"])
                .into_iter()
                .filter(|(name, _)| matches!(name.as_str(), "-o" | "--output"))
                .map(|(_, value)| value.unwrap_or_default())
                .collect::<Vec<_>>();
            Action::Command.max(file_writes(output.iter().map(String::as_str), scope))
        }
        // `uniq INPUT OUTPUT` writes OUTPUT.
        "uniq" => Action::Command.max(file_writes(positional(args).skip(1), scope)),
        // `--pre` runs a program on every file searched.
        "rg" if args.iter().any(|word| word.starts_with("--pre")) => Action::Opaque,
        "rg" => Action::Command,
        "fd" if args
            .iter()
            .any(|word| matches!(word.as_str(), "-x" | "-X") || word.starts_with("--exec")) =>
        {
            Action::Opaque
        }
        "fd" => Action::Command,
        "sed" => classify_sed(args, scope),
        "find" => classify_find(args, scope),
        shell if SHELLS.contains(&shell) => {
            // Only `-c` shows the commands a shell runs; a script, standard
            // input or a here-document does not.
            let flag = args.iter().position(|word| {
                word.starts_with('-') && !word.starts_with("--") && word.contains('c')
            });
            match flag {
                Some(flag) if !args[..flag].iter().any(|word| word.starts_with("--")) => {
                    match args.get(flag + 1) {
                        Some(script) => Action::Command.max(classify_command(script, scope)),
                        None => Action::Opaque,
                    }
                }
                _ => Action::Opaque,
            }
        }
        "eval" => Action::Command.max(classify_command(&args.join(" "), scope)),
        "git" => classify_git(args, scope),
        "gh" => classify_gh(args),
        "curl" => classify_curl(args, scope),
        "wget" => classify_wget(args, scope),
        "cargo" => classify_cargo(args),
        "npm" | "pnpm" | "yarn" => classify_node(args),
        "go" => classify_go(args),
        // A known gap: tests run the project's own code, which the command
        // does not show.
        "pytest" => Action::Command,
        "rustgrid-agent" => classify_rustgrid_agent(args),
        // Interpreters, `source`, `xargs`, `sudo`, `make`, `ssh`, … and any
        // program this version does not recognise.
        _ => Action::Opaque,
    }
}

/// `git`: what its subcommand does. Configuration given on the command line
/// and options that name a program can run anything.
fn classify_git(args: &[String], scope: &Scope) -> Action {
    let mut index = 0;
    while let Some(word) = args.get(index) {
        match word.as_str() {
            "-c" | "--config-env" => return Action::Opaque,
            word if ["--config-env=", "--exec-path=", "--git-dir", "--work-tree"]
                .iter()
                .any(|option| word.starts_with(option)) =>
            {
                return Action::Opaque;
            }
            "-C" => match args.get(index + 1) {
                Some(folder) if !outside_tree(folder, scope) => index += 2,
                _ => return Action::Opaque,
            },
            "--namespace" | "--super-prefix" => index += 2,
            word if word.starts_with('-') => index += 1,
            subcommand => return git_subcommand(subcommand, &args[index + 1..], scope),
        }
    }
    Action::Command
}

fn git_subcommand(subcommand: &str, rest: &[String], scope: &Scope) -> Action {
    let runs_a_program = rest.iter().any(|word| {
        [
            "--upload-pack",
            "--receive-pack",
            "--exec",
            "--ext-diff",
            "--extcmd",
        ]
        .iter()
        .any(|option| word == option || word.starts_with(&format!("{option}=")))
    });
    if runs_a_program {
        return Action::Opaque;
    }
    let first = positional(rest).next();
    // Only listing options: a name would create, rename or delete.
    let only = |allowed: &[&str]| rest.iter().all(|word| allowed.contains(&word.as_str()));
    match subcommand {
        "status" | "log" | "diff" | "show" | "rev-parse" | "ls-files" | "ls-tree" | "ls-remote"
        | "blame" | "grep" | "describe" | "cat-file" | "shortlog" | "rev-list" | "merge-base"
        | "name-rev" | "for-each-ref" | "show-ref" | "show-branch" | "whatchanged"
        | "check-ignore" | "count-objects" | "var" | "version" | "help" | "fetch" | "diff-tree"
        | "diff-files" | "diff-index" | "range-diff" | "cherry" => {
            let output = rest
                .iter()
                .filter_map(|word| word.strip_prefix("--output="));
            Action::Command.max(file_writes(output, scope))
        }
        "push" => Action::PublishToGit,
        "branch"
            if only(&[
                "-a",
                "-r",
                "--all",
                "--remotes",
                "-v",
                "-vv",
                "--verbose",
                "-l",
                "--list",
                "--show-current",
                "--no-color",
            ]) =>
        {
            Action::Command
        }
        "tag" if only(&["-l", "--list", "-n"]) => Action::Command,
        "remote" if only(&["-v", "--verbose"]) || matches!(first, Some("show" | "get-url")) => {
            Action::Command
        }
        "stash" if matches!(first, Some("list" | "show")) => Action::Command,
        "worktree" if first == Some("list") => Action::Command,
        "notes" if matches!(first, None | Some("list" | "show")) => Action::Command,
        "reflog" if matches!(first, None | Some("show")) => Action::Command,
        // Setting configuration can point later commands at any program.
        "config"
            if rest.iter().any(|word| {
                matches!(
                    word.as_str(),
                    "--get" | "--get-all" | "--get-regexp" | "-l" | "--list"
                )
            }) || matches!(first, Some("get" | "list")) =>
        {
            Action::Command
        }
        "rebase"
            if rest
                .iter()
                .any(|word| matches!(word.as_str(), "-i" | "--interactive" | "-x")) =>
        {
            Action::Opaque
        }
        "bisect" if first == Some("run") => Action::Opaque,
        "add" | "commit" | "checkout" | "switch" | "restore" | "reset" | "rebase" | "merge"
        | "pull" | "cherry-pick" | "revert" | "apply" | "am" | "clean" | "rm" | "mv" | "init"
        | "clone" | "gc" | "prune" | "update-index" | "sparse-checkout" | "format-patch"
        | "update-ref" | "symbolic-ref" | "read-tree" | "commit-tree" | "hash-object"
        | "write-tree" | "mktree" | "repack" | "branch" | "tag" | "remote" | "stash"
        | "worktree" | "notes" | "reflog" | "bisect" => Action::FileChange,
        // `config` that sets, an alias, or a subcommand that runs other
        // programs (`submodule foreach`, `filter-branch`, `difftool`, …).
        _ => Action::Opaque,
    }
}

const GH_GROUPS: &[&str] = &[
    "pr",
    "issue",
    "repo",
    "release",
    "run",
    "workflow",
    "label",
    "gist",
    "cache",
    "ruleset",
    "secret",
    "variable",
    "project",
    "org",
    "ssh-key",
    "gpg-key",
    "attestation",
];

/// `gh`: what its command does on GitHub.
fn classify_gh(args: &[String]) -> Action {
    let mut words = Vec::new();
    let mut index = 0;
    while let Some(word) = args.get(index) {
        match word.as_str() {
            "-R" | "--repo" => index += 2,
            word if word.starts_with('-') => index += 1,
            word => {
                words.push(word);
                index += 1;
            }
        }
    }
    let group = words.first().copied();
    let verb = words.get(1).copied();
    match (group, verb) {
        (Some("api"), _) => {
            let writes = options(
                args,
                "XfFHqtp",
                &[
                    "method",
                    "field",
                    "raw-field",
                    "input",
                    "header",
                    "jq",
                    "template",
                    "preview",
                    "hostname",
                    "cache",
                ],
            )
            .into_iter()
            .any(|(name, value)| match name.as_str() {
                "-X" | "--method" => !value.as_deref().is_some_and(is_read_method),
                "-f" | "-F" | "--field" | "--raw-field" | "--input" => true,
                _ => false,
            });
            if writes {
                Action::External
            } else {
                Action::Command
            }
        }
        (Some("pr"), Some("create")) => Action::PullRequest,
        (Some("pr"), Some("merge")) | (Some("release"), Some("create")) => Action::Privileged,
        (Some("pr"), Some("checkout"))
        | (Some("repo" | "gist"), Some("clone"))
        | (Some("run" | "release"), Some("download")) => Action::FileChange,
        (None | Some("search" | "status" | "browse" | "version"), _)
        | (Some("auth"), Some("status"))
        | (Some("config"), Some("get" | "list")) => Action::Command,
        (
            Some(group),
            Some("view" | "list" | "status" | "diff" | "checks" | "watch" | "verify"),
        ) if GH_GROUPS.contains(&group) => Action::Command,
        (Some(group), _) if GH_GROUPS.contains(&group) => Action::External,
        // An alias, an extension, `config set` or a command this version
        // does not recognise.
        _ => Action::Opaque,
    }
}

fn is_read_method(method: &str) -> bool {
    matches!(method.to_ascii_uppercase().as_str(), "GET" | "HEAD")
}

/// `curl`: a body or another method sends data, a configuration file may
/// hold anything, and an output file is a file change.
fn classify_curl(args: &[String], scope: &Scope) -> Action {
    const LONG_VALUES: &[&str] = &[
        "request",
        "data",
        "data-raw",
        "data-binary",
        "data-urlencode",
        "data-ascii",
        "json",
        "form",
        "form-string",
        "upload-file",
        "quote",
        "config",
        "output",
        "dump-header",
        "cookie-jar",
        "trace",
        "trace-ascii",
        "stderr",
        "etag-save",
        "libcurl",
        "output-dir",
        "header",
        "user",
        "url",
        "user-agent",
        "referer",
        "cookie",
        "max-time",
        "connect-timeout",
        "proxy",
        "write-out",
        "retry",
        "cert",
        "key",
        "cacert",
        "range",
        "resolve",
        "connect-to",
    ];
    options(args, "XdFTKoDcHuAebmwxErUyYzCPQt", LONG_VALUES)
        .into_iter()
        .map(|(name, value)| match name.as_str() {
            "-X" | "--request" if value.as_deref().is_some_and(is_read_method) => Action::Command,
            "-X" | "--request" | "-d" | "-F" | "-T" | "-Q" | "--data" | "--data-raw"
            | "--data-binary" | "--data-urlencode" | "--data-ascii" | "--json" | "--form"
            | "--form-string" | "--upload-file" | "--quote" => Action::External,
            "-K" | "--config" => Action::Opaque,
            "-o" | "-D" | "-c" | "--output" | "--dump-header" | "--cookie-jar" | "--trace"
            | "--trace-ascii" | "--stderr" | "--etag-save" | "--libcurl" | "--output-dir" => {
                match value.as_deref() {
                    Some("-") => Action::Command,
                    value => Action::FileChange.max(file_writes(value, scope)),
                }
            }
            "-O" | "-J" | "--remote-name" | "--remote-name-all" => Action::FileChange,
            _ => Action::Command,
        })
        .max()
        .unwrap_or(Action::Command)
}

/// `wget`: downloads to a file unless told to print, and sends data with a
/// body or another method.
fn classify_wget(args: &[String], scope: &Scope) -> Action {
    const LONG_VALUES: &[&str] = &[
        "post-data",
        "post-file",
        "body-data",
        "body-file",
        "method",
        "execute",
        "output-document",
        "output-file",
        "append-output",
        "directory-prefix",
        "input-file",
        "user",
        "password",
        "header",
        "user-agent",
        "referer",
        "tries",
        "timeout",
    ];
    let mut action = Action::Command;
    let mut prints = args.iter().any(|word| word == "--spider");
    for (name, value) in options(args, "OoaiePBtwTQlADRUXI", LONG_VALUES) {
        action = action.max(match name.as_str() {
            "--post-data" | "--post-file" | "--body-data" | "--body-file" => Action::External,
            "--method" if !value.as_deref().is_some_and(is_read_method) => Action::External,
            "-e" | "--execute" => Action::Opaque,
            "-O" | "--output-document" if value.as_deref() == Some("-") => {
                prints = true;
                Action::Command
            }
            "-O" | "-o" | "-a" | "-P" | "--output-document" | "--output-file"
            | "--append-output" | "--directory-prefix" => {
                Action::FileChange.max(file_writes(value.as_deref(), scope))
            }
            _ => Action::Command,
        });
    }
    if prints {
        action
    } else {
        action.max(Action::FileChange)
    }
}

/// `cargo`: builds, checks and tests are commands, though they run the
/// project's build scripts and tests (a known gap); a subcommand it does
/// not recognise (`run`, `install`, a plugin) is opaque.
fn classify_cargo(args: &[String]) -> Action {
    if args
        .iter()
        .any(|word| word == "--config" || word.starts_with("--config=") || word.starts_with("-Z"))
    {
        return Action::Opaque;
    }
    let mut words = args.iter().map(String::as_str);
    let mut subcommand = None;
    while let Some(word) = words.next() {
        match word {
            "--manifest-path" | "--color" | "-C" => {
                words.next();
            }
            word if word.starts_with(['+', '-']) => {}
            word => {
                subcommand = Some(word);
                break;
            }
        }
    }
    let rest: Vec<&str> = words.collect();
    match subcommand {
        Some("clippy") if rest.contains(&"--fix") => Action::FileChange,
        None
        | Some(
            "build" | "b" | "check" | "c" | "test" | "t" | "clippy" | "doc" | "d" | "bench"
            | "tree" | "metadata" | "nextest" | "version" | "search" | "locate-project"
            | "verify-project" | "pkgid" | "help" | "read-manifest",
        ) => Action::Command,
        Some("fmt") if rest.contains(&"--check") => Action::Command,
        Some(
            "fmt" | "add" | "remove" | "rm" | "update" | "fix" | "new" | "init"
            | "generate-lockfile" | "clean" | "vendor" | "package" | "fetch",
        ) => Action::FileChange,
        Some("publish" | "yank" | "owner") => Action::Privileged,
        Some(_) => Action::Opaque,
    }
}

/// `npm`, `pnpm` and `yarn`: installing runs the packages' lifecycle
/// scripts unless they are ignored, and a script by name is opaque.
/// `test` runs the project's test script (a known gap).
fn classify_node(args: &[String]) -> Action {
    let ignores_scripts = args.iter().any(|word| word == "--ignore-scripts");
    match positional(args).next() {
        None
        | Some(
            "test" | "t" | "ls" | "list" | "outdated" | "view" | "info" | "why" | "explain"
            | "help" | "query",
        ) => Action::Command,
        Some("audit") if !positional(args).any(|word| word == "fix") => Action::Command,
        Some(
            "install" | "i" | "ci" | "add" | "uninstall" | "remove" | "rm" | "un" | "update" | "up"
            | "upgrade" | "dedupe" | "prune",
        ) if ignores_scripts => Action::FileChange,
        Some("publish" | "unpublish" | "deprecate" | "dist-tag") => Action::Privileged,
        Some(_) => Action::Opaque,
    }
}

/// `go`: builds and tests are commands (the same known gap as `cargo`);
/// `run`, `generate` and `-exec` run other programs.
fn classify_go(args: &[String]) -> Action {
    if args.iter().any(|word| {
        let option = word.trim_start_matches('-');
        word.starts_with('-') && (option.starts_with("exec") || option.starts_with("toolexec"))
    }) {
        return Action::Opaque;
    }
    let mut words = positional(args);
    match words.next() {
        None | Some("build" | "test" | "vet" | "list" | "version" | "doc" | "help") => {
            Action::Command
        }
        Some("env") if !args.iter().any(|word| matches!(word.as_str(), "-w" | "-u")) => {
            Action::Command
        }
        Some("mod") if matches!(words.next(), Some("graph" | "why" | "verify")) => Action::Command,
        Some("env" | "fmt" | "get" | "mod") => Action::FileChange,
        Some(_) => Action::Opaque,
    }
}

/// `rustgrid-agent`: an API call by its method and path, and status checks.
fn classify_rustgrid_agent(args: &[String]) -> Action {
    let word = |index: usize| args.get(index).map(String::as_str);
    match word(0) {
        Some("api") => match word(1).map(str::to_ascii_uppercase).as_deref() {
            Some("GET") => Action::Inspect,
            Some("POST")
                if word(2)
                    .unwrap_or_default()
                    .trim_end_matches('/')
                    .ends_with("/comments") =>
            {
                Action::TicketComment
            }
            _ => Action::ObjectiveChange,
        },
        None | Some("status" | "--version" | "-V" | "--help" | "help") => Action::Command,
        Some("api-key" | "trace") if word(1) == Some("status") => Action::Command,
        Some(_) => Action::Opaque,
    }
}

/// `sed`: `-i` changes the files it is given, a script file is not in the
/// command, and the `e` command or flag runs commands and `w` writes files.
fn classify_sed(args: &[String], scope: &Scope) -> Action {
    let mut scripts = Vec::new();
    let mut files = Vec::new();
    let mut in_place = false;
    let mut index = 0;
    while let Some(word) = args.get(index) {
        index += 1;
        if let Some(script) = word.strip_prefix("--expression=") {
            scripts.push(script);
        } else if word == "--expression" {
            scripts.extend(args.get(index).map(String::as_str));
            index += 1;
        } else if word.starts_with("--file") {
            return Action::Opaque;
        } else if word.starts_with("--in-place") {
            in_place = true;
        } else if let Some(cluster) = word.strip_prefix('-').filter(|_| !word.starts_with("--")) {
            for letter in cluster.chars() {
                match letter {
                    // `-i` takes an optional suffix: the rest of the word.
                    'i' => {
                        in_place = true;
                        break;
                    }
                    'f' => return Action::Opaque,
                    'e' => {
                        scripts.extend(args.get(index).map(String::as_str));
                        index += 1;
                        break;
                    }
                    _ => {}
                }
            }
        } else if word.starts_with("--") {
        } else if scripts.is_empty() {
            scripts.push(word);
        } else {
            files.push(word.as_str());
        }
    }
    let mut action = scripts
        .into_iter()
        .map(sed_script)
        .max()
        .unwrap_or(Action::Command)
        .max(Action::Command);
    if in_place {
        action = action
            .max(Action::FileChange)
            .max(file_writes(files, scope));
    }
    action
}

/// A `sed` script's action: `Opaque` when a command or an `s` flag runs a
/// command (`e`) or writes a file (`w`, `W`).
fn sed_script(script: &str) -> Action {
    let chars: Vec<char> = script.chars().collect();
    // The index after `count` unescaped `delimiter`s from `start`.
    let past = |start: usize, delimiter: char, count: usize| {
        let mut index = start;
        let mut seen = 0;
        while index < chars.len() && seen < count {
            match chars[index] {
                '\\' => index += 1,
                c if c == delimiter => seen += 1,
                _ => {}
            }
            index += 1;
        }
        index
    };
    let to_line_end = |start: usize| {
        chars[start..]
            .iter()
            .position(|c| *c == '\n')
            .map_or(chars.len(), |end| start + end)
    };
    let mut index = 0;
    while let Some(&c) = chars.get(index) {
        index = match c {
            '/' => past(index + 1, '/', 1),
            '\\' => match chars.get(index + 1) {
                Some(&delimiter) => past(index + 2, delimiter, 1),
                None => chars.len(),
            },
            's' | 'y' => {
                let Some(&delimiter) = chars.get(index + 1) else {
                    break;
                };
                let mut end = past(index + 2, delimiter, 2);
                if c == 's' {
                    while let Some(&flag) = chars.get(end) {
                        match flag {
                            'e' | 'w' | 'W' => return Action::Opaque,
                            flag if flag.is_ascii_alphanumeric() => end += 1,
                            _ => break,
                        }
                    }
                }
                end
            }
            'e' | 'w' | 'W' => return Action::Opaque,
            // Text, a file name or a label runs to the end of the line.
            'a' | 'i' | 'c' | 'r' | 'R' | ':' | 'b' | 't' | 'T' => to_line_end(index + 1),
            _ => index + 1,
        };
    }
    Action::Command
}

/// `find`: `-exec` runs the command it names on what it finds, and
/// `-delete` and `-fprint` change files.
fn classify_find(args: &[String], scope: &Scope) -> Action {
    let starts: Vec<&str> = args
        .iter()
        .map(String::as_str)
        .take_while(|word| !word.starts_with(['-', '(', '!']))
        .collect();
    let starts_outside = starts.is_empty() && outside_tree(".", scope)
        || starts.iter().any(|start| outside_tree(start, scope));
    let mut action = Action::Command;
    let mut index = 0;
    while let Some(word) = args.get(index) {
        index += 1;
        let found = match word.as_str() {
            "-exec" | "-execdir" | "-ok" | "-okdir" => {
                let end = args[index..]
                    .iter()
                    .position(|word| word == ";" || word == "+")
                    .map_or(args.len(), |end| index + end);
                let command = Simple {
                    words: args[index..end].to_vec(),
                    ..Simple::default()
                };
                index = end + 1;
                classify_simple(&command, scope)
            }
            "-delete" => Action::FileChange,
            "-fprint" | "-fprint0" | "-fls" | "-fprintf" => {
                let file = args.get(index).map(String::as_str);
                index += if word == "-fprintf" { 2 } else { 1 };
                Action::FileChange.max(file_writes(file, scope))
            }
            _ => continue,
        };
        action = action.max(if found > Action::Command && starts_outside {
            Action::Opaque
        } else {
            found
        });
    }
    action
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
    /// The catalogue kind declared for the cycle: the one the person chose.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub declared_kind: Option<String>,
    /// The person's instruction, as RustGrid stores it: what a held action
    /// is confirmed against.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instruction: Option<String>,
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
    // level that cannot be read holds the prompt unless the session is known
    // to be below L1: it must not slip out of L1.
    match l1_enabled(client, session) {
        Ok(true) => session.l1 = Some(true),
        Ok(false) => {
            session.l1 = Some(false);
            return Ok(None);
        }
        // A definitive refusal (no access to the project or its level, or a
        // server without them) is not a reason to hold a session never read at
        // L1: it is left as it was, and the next prompt asks again. A session
        // last read at L1 stays held.
        Err(error)
            if session.l1 != Some(true) && matches!(http_status(&error), Some(403 | 404)) =>
        {
            return Ok(None);
        }
        Err(error) => return Ok(level_unread(session, &error)),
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

/// What a prompt gets when the autonomy level of the session's project
/// cannot be read, its project cannot be looked up, or the RustGrid client
/// cannot be built: held, unless the session has no run to take a cycle on
/// or its project was last read below L1, which leaves sessions outside L1
/// as they were. A session whose level was never read, such as on its first
/// prompt, is held too: it may be at L1.
pub(super) fn level_unread(session: &Session, error: &anyhow::Error) -> Option<HookOutcome> {
    let run_id = session.run_id.as_deref()?;
    if session.refused_run.as_deref() == Some(run_id) || session.l1 == Some(false) {
        return None;
    }
    let was = if session.l1 == Some(true) {
        "was at autonomy level L1"
    } else {
        "may be at autonomy level L1"
    };
    Some(HookOutcome::Block(format!(
        "This session's project {was}, and rustgrid-agent could not read its level now ({error:#}), so the prompt is held rather than run without L1. Send it again once RustGrid can be reached."
    )))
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
        declared_kind: body["action_kind"].as_str().map(str::to_owned),
        instruction: Some(cycle.instruction.clone()),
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
    // The kind declared before the hold; a session an older version wrote
    // has only the class.
    let kind = session.cycles[index]
        .declared_kind
        .clone()
        .or_else(|| cycle.action_class.clone())
        .unwrap_or_default();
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
    if kind == KIND_TICKET_COMMENT && cycle.state == "executing" {
        text.push_str(&format!(
            "\n\nPost the comment with exactly this one call, alone in its Bash command, with the JSON in single quotes: {COMMENT_CALL}. Its text must be one the instruction above gives between double quotes or in a ``` block, unchanged. rustgrid-agent holds every other way of posting a comment (a body file, a pipe, another command beside it), a comment on another ticket, and any other text; if the instruction quotes no text, post nothing and say so. Inside the single quotes write an apostrophe as \\u0027."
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

    fn classified(line: &str) -> Action {
        classify_command(line, &Scope::transcript())
    }

    #[test]
    fn commands_are_classified_through_shells_options_and_requests() {
        for (line, action) in [
            ("sh -c 'git push'", Action::PublishToGit),
            ("bash -lc \"git push origin x\"", Action::PublishToGit),
            ("git -C dir push", Action::PublishToGit),
            ("git --no-pager push", Action::PublishToGit),
            ("env RUST_LOG=debug git push", Action::PublishToGit),
            ("eval 'git push'", Action::PublishToGit),
            ("echo $(git push)", Action::PublishToGit),
            ("echo \"$(git push)\"", Action::PublishToGit),
            ("echo `git push`", Action::PublishToGit),
            ("true; git push", Action::PublishToGit),
            ("if true; then git push; fi", Action::PublishToGit),
            ("/usr/bin/git push", Action::PublishToGit),
            ("timeout 60 git push", Action::PublishToGit),
            ("sh -c 'gh pr merge 1'", Action::Privileged),
            ("curl -X POST https://x.test", Action::External),
            ("curl -d a=b https://x.test", Action::External),
            ("curl -XDELETE https://x.test", Action::External),
            ("curl -sXPOST https://x.test", Action::External),
            ("curl --request=PUT https://x.test", Action::External),
            ("curl https://x.test", Action::Command),
            ("curl -sSL -X GET https://x.test", Action::Command),
            ("curl -o out.json https://x.test", Action::FileChange),
            ("gh api repos/o/r/pulls -f title=x", Action::External),
            ("gh api -X PATCH repos/o/r/issues/1", Action::External),
            ("gh api --method=POST repos/o/r/issues", Action::External),
            ("gh api repos/o/r/pulls", Action::Command),
            ("gh pr view 3 --json title", Action::Command),
            ("gh issue comment 3 --body x", Action::External),
            ("gh workflow run ci.yml", Action::External),
            ("git status", Action::Command),
            ("git -C dir log", Action::Command),
            ("git branch --show-current", Action::Command),
            ("git branch feature", Action::FileChange),
            ("git add -A && git commit -m x", Action::FileChange),
            ("cargo test && git diff | head", Action::Command),
            ("cargo test 2>&1 | tail -3", Action::Command),
            ("cargo fmt", Action::FileChange),
            ("cargo fmt --check", Action::Command),
            ("echo 'git push'", Action::Command),
            ("ls src > /dev/null 2>&1", Action::Command),
            ("echo x > notes.txt", Action::FileChange),
            ("sed -n '1,20p;/error/p' src/a.rs", Action::Command),
            ("sed -i 's/a/b/g' src/a.rs", Action::FileChange),
            (
                "find . -name '*.rs' -exec grep -l x {} \\;",
                Action::Command,
            ),
            ("find . -name '*.orig' -delete", Action::FileChange),
            ("rustgrid-agent api GET /tickets/ADD-1", Action::Inspect),
            (
                "git commit -m \"$(cat <<'EOF'\nFix `x` and $(y)\nEOF\n)\"",
                Action::FileChange,
            ),
        ] {
            assert_eq!(classified(line), action, "{line}");
        }
    }

    /// A command that cannot be recognised as reading, a local build or test,
    /// or a change to the working tree is opaque: held under any class below
    /// `privileged`, `write_code` included.
    #[test]
    fn what_cannot_be_told_is_opaque() {
        for line in [
            // Scripts and inline code.
            "./deploy.sh",
            "bash scripts/run.sh",
            "sh",
            "bash < script.sh",
            "bash <<'EOF'\ngh pr merge 1\nEOF",
            "source ./env.sh",
            ". ./env.sh",
            "python3 tool.py",
            "python3 -c 'print(1)'",
            "node -e 'x'",
            "perl -e 'system(1)'",
            "ruby x.rb",
            "awk 'BEGIN { system(\"gh pr merge 1\") }'",
            "make release",
            "cargo run",
            "cargo xtask ci",
            "npm run deploy",
            "npm install",
            "npx something",
            "go run ./cmd",
            "sed -f script.sed a.txt",
            "sed 's/a/b/e' a.txt",
            "sed '1e date' a.txt",
            "find . -exec ./x.sh {} \\;",
            // Wrappers that hide what runs.
            "xargs gh pr merge",
            "sudo -u root gh pr merge 1",
            "env -S 'gh pr merge 1'",
            "watch gh pr merge 1",
            // Configuration and environment that point at another program.
            "git -c core.sshCommand='sh -c x' push",
            "git -c alias.p='!gh pr merge 1' p",
            "git p",
            "git config core.hooksPath hooks",
            "git rebase -x 'gh pr merge 1' main",
            "git fetch --upload-pack='sh -c x' origin",
            "GIT_SSH_COMMAND='sh -c x' git push",
            "PATH=./bin:$PATH ls",
            "LD_PRELOAD=./x.so ls",
            "env GIT_X=1 git push",
            // Programs and variables nothing here recognises.
            "$CMD push",
            "git $SUB",
            "ssh host 'gh pr merge 1'",
            "docker run --rm image",
            "gh extension-command",
            "c=push; git $c",
            // Writes that may land outside the working tree or in the files
            // that decide what runs next.
            "echo x > ~/.rustgrid/trace/s-1.json",
            "cp x \"$HOME/.bashrc\"",
            "tee /etc/profile",
            "cp hook .git/hooks/pre-commit",
            "echo x > .claude/settings.json",
            "rm -rf .*",
            "cd .. && rm -rf repo",
            "cd /",
            "git -C ../other push",
        ] {
            assert_eq!(classified(line), Action::Opaque, "{line}");
        }
    }

    /// Known gaps, recorded so a change to them is deliberate. Build and test
    /// commands run the project's own code (a test or build script written
    /// earlier in the turn included), and Git runs the repository's hooks and
    /// configured drivers; neither is in the command. Functions, aliases and
    /// variables an earlier command defined in a persistent shell are not
    /// seen either.
    #[test]
    fn known_gaps_are_recorded() {
        for (line, action) in [
            ("cargo test", Action::Command),
            ("cargo build", Action::Command),
            ("npm test", Action::Command),
            ("go test ./...", Action::Command),
            ("pytest", Action::Command),
            ("git commit -m x", Action::FileChange),
            ("git diff", Action::Command),
            ("cat notes.txt", Action::Command),
        ] {
            assert_eq!(classified(line), action, "{line}");
        }
    }

    #[test]
    fn the_gate_fails_closed_for_unknown_tools_and_undeclared_classes() {
        let tree = |path: &str| (!path.starts_with('/')).then(|| path.to_owned());
        let running = |declared: Option<&str>| {
            vec![Cycle {
                id: "cycle-1".into(),
                run_id: "run-1".into(),
                sequence: 1,
                declared_class: declared.map(str::to_owned),
                ..Cycle::default()
            }]
        };
        fn gate(
            cycles: &[Cycle],
            tool: &str,
            input: Option<&Value>,
            tree: &dyn Fn(&str) -> Option<String>,
        ) -> Option<String> {
            super::gate(cycles, None, tool, input, tree)
        }
        let write_code = running(Some("write_code"));
        assert!(gate(&write_code, "SomeNewTool", None, &tree).is_some());
        assert!(gate(&write_code, "", None, &tree).is_some());
        assert!(gate(&write_code, "Read", None, &tree).is_none());
        assert!(
            gate(
                &write_code,
                "Edit",
                Some(&json!({"file_path": "a.rs"})),
                &tree
            )
            .is_none()
        );
        // An edit with no path may be anywhere.
        assert!(gate(&write_code, "Edit", Some(&json!({})), &tree).is_some());
        // A script is held under `write_code`, and let through only where a
        // privileged action was declared.
        let script = json!({"command": "./deploy.sh"});
        assert!(gate(&write_code, "Bash", Some(&script), &tree).is_some());
        assert!(gate(&running(Some("privileged")), "Bash", Some(&script), &tree).is_none());
        // A class this version does not know holds every write.
        let unknown = running(None);
        assert!(gate(&unknown, "Edit", Some(&json!({"file_path": "a.rs"})), &tree).is_some());
        assert!(
            gate(
                &unknown,
                "Bash",
                Some(&json!({"command": "git status"})),
                &tree
            )
            .is_none()
        );
        // No cycle's turn is running: nothing is gated.
        let mut ended = write_code.clone();
        ended[0].turn_ended = true;
        assert!(gate(&ended, "SomeNewTool", None, &tree).is_none());
        assert!(!gating(&ended));
        assert!(gating(&write_code));
    }

    /// The instruction the comment cycles of these tests carry.
    const COMMENT_INSTRUCTION: &str = "Post this comment on the ticket: \"The gate is green on 4f2a.\" Nothing else; do not say \"merged\" before it is.";
    const OWN: Ticket = Ticket {
        id: Some("0b7c1d52-ticket"),
        key: "ADD-610",
    };

    fn comment_cycle() -> Cycle {
        Cycle {
            id: "cycle-1".into(),
            run_id: "run-1".into(),
            sequence: 2,
            declared_class: Some("write_ticket".into()),
            declared_kind: Some("ticket_comment".into()),
            instruction: Some(COMMENT_INSTRUCTION.into()),
            ..Cycle::default()
        }
    }

    /// Whether the gate holds Bash running `command` for `cycle` on `ticket`.
    fn holds(cycle: &Cycle, ticket: Option<Ticket>, command: &str) -> Option<String> {
        let tree = |path: &str| (!path.starts_with('/')).then(|| path.to_owned());
        gate(
            std::slice::from_ref(cycle),
            ticket,
            "Bash",
            Some(&json!({"command": command})),
            &tree,
        )
    }

    const CONFIRMED_COMMENT: &str = r#"rustgrid-agent api POST /tickets/ADD-610/comments --json '{"body":"The gate is green on 4f2a."}'"#;

    /// AGENT-101: a `ticket_comment` cycle posts the comment its instruction
    /// quotes, on the session's ticket, in one call that needs no file.
    #[test]
    fn a_ticket_comment_cycle_posts_the_comment_its_instruction_quotes() {
        let cycle = comment_cycle();
        for command in [
            CONFIRMED_COMMENT,
            // By the ticket's id, with the API prefix, and with other white
            // space in the JSON and in the text.
            r#"rustgrid-agent api POST /tickets/0b7c1d52-ticket/comments --json '{"body":"The gate is green on 4f2a."}'"#,
            r#"rustgrid-agent api POST /api/v1/tickets/ADD-610/comments --json '{"body":"The gate is green on 4f2a."}'"#,
            "rustgrid-agent  api POST /tickets/ADD-610/comments --json '{ \"body\" : \"The gate is\\ngreen on 4f2a.\" }'",
            // The other passage the instruction quotes.
            r#"rustgrid-agent api POST /tickets/ADD-610/comments --json '{"body":"merged"}'"#,
        ] {
            assert_eq!(holds(&cycle, Some(OWN), command), None, "{command}");
        }
        // The same call is the declared action in the transcript, whatever
        // its text holds: single quotes pass it to the program unchanged.
        for command in [
            CONFIRMED_COMMENT,
            r#"rustgrid-agent api POST /tickets/ADD-610/comments --json '{"body":"Ran `cargo test`; $(date) is not run"}'"#,
        ] {
            assert_eq!(classified(command), Action::TicketComment, "{command}");
        }
    }

    /// The cycle covers that one comment and nothing more: every other
    /// call is held, each for its own reason.
    #[test]
    fn a_ticket_comment_cycle_holds_everything_but_that_comment() {
        let cycle = comment_cycle();
        let held = |command: &str, why: &str| {
            let reason =
                holds(&cycle, Some(OWN), command).unwrap_or_else(|| panic!("{command} is held"));
            assert!(reason.contains(why), "{command}: {reason}");
            assert!(reason.contains("held before it ran"), "{reason}");
        };
        // Another text than the one confirmed.
        for command in [
            r#"rustgrid-agent api POST /tickets/ADD-610/comments --json '{"body":"The gate is red on 4f2a."}'"#,
            // Part of a quoted passage, or more than it.
            r#"rustgrid-agent api POST /tickets/ADD-610/comments --json '{"body":"The gate is green"}'"#,
            r#"rustgrid-agent api POST /tickets/ADD-610/comments --json '{"body":"The gate is green on 4f2a. Merged."}'"#,
            // The instruction's own words, but not ones it quotes.
            r#"rustgrid-agent api POST /tickets/ADD-610/comments --json '{"body":"Nothing else; do not say"}'"#,
            r#"rustgrid-agent api POST /tickets/ADD-610/comments --json '{"body":"Post this comment on the ticket:"}'"#,
            r#"rustgrid-agent api POST /tickets/ADD-610/comments --json '{"body":"before it is."}'"#,
            r#"rustgrid-agent api POST /tickets/ADD-610/comments --json '{"body":" "}'"#,
            r#"rustgrid-agent api POST /tickets/ADD-610/comments --json '{"body":""}'"#,
        ] {
            held(command, "not one the cycle's instruction quotes");
        }
        // Another target than the session's ticket.
        for command in [
            r#"rustgrid-agent api POST /tickets/ADD-611/comments --json '{"body":"The gate is green on 4f2a."}'"#,
            r#"rustgrid-agent api POST /tickets/add-610/comments --json '{"body":"The gate is green on 4f2a."}'"#,
            r#"rustgrid-agent api POST /tickets/ADD-610/comments/ --json '{"body":"The gate is green on 4f2a."}'"#,
            r#"rustgrid-agent api POST /tickets/ADD-610/links/ADD-1/comments --json '{"body":"The gate is green on 4f2a."}'"#,
            r#"rustgrid-agent api POST /pull-requests/ADD-610/comments --json '{"body":"The gate is green on 4f2a."}'"#,
            r#"rustgrid-agent api POST tickets/ADD-610/comments --json '{"body":"The gate is green on 4f2a."}'"#,
            r#"rustgrid-agent api POST /tickets//comments --json '{"body":"The gate is green on 4f2a."}'"#,
        ] {
            held(
                command,
                "is not the comments of this session's ticket ADD-610",
            );
        }
        // More in the body than the text.
        for command in [
            r#"rustgrid-agent api POST /tickets/ADD-610/comments --json '{"body":"The gate is green on 4f2a.","parent_id":"c-1"}'"#,
            r#"rustgrid-agent api POST /tickets/ADD-610/comments --json '{"text":"The gate is green on 4f2a."}'"#,
            r#"rustgrid-agent api POST /tickets/ADD-610/comments --json '{"body":["The gate is green on 4f2a."]}'"#,
            r#"rustgrid-agent api POST /tickets/ADD-610/comments --json '"The gate is green on 4f2a."'"#,
            r#"rustgrid-agent api POST /tickets/ADD-610/comments --json '{"body":"The gate is green on 4f2a."'"#,
        ] {
            held(command, "not an object with the one member `body`");
        }
        // Any other way of writing the call: its body or its path cannot
        // be checked, or something runs beside it.
        for command in [
            "rustgrid-agent api POST /tickets/ADD-610/comments --input body.json",
            "rustgrid-agent api POST /tickets/ADD-610/comments --input /tmp/body.json",
            "rustgrid-agent api POST /tickets/ADD-610/comments --input -",
            "rustgrid-agent api POST /tickets/ADD-610/comments",
            "rustgrid-agent api post /tickets/ADD-610/comments --json '{\"body\":\"merged\"}'",
            "rustgrid-agent api POST /tickets/ADD-610/comments --json '{\"body\":\"merged\"}' --input body.json",
            "rustgrid-agent api POST /tickets/ADD-610/comments --json '{\"body\":\"merged\"}' --idempotency-key k",
            "rustgrid-agent api POST /tickets/ADD-610/comments --json='{\"body\":\"merged\"}'",
            "rustgrid-agent api POST /tickets/ADD-610/comments --json \"{\\\"body\\\":\\\"merged\\\"}\"",
            "rustgrid-agent api POST /tickets/ADD-610/comments --json \"$BODY\"",
            "rustgrid-agent api POST /tickets/ADD-610/comments --json $BODY",
            "rustgrid-agent api POST /tickets/ADD-610/comments --json '{\"body\":\"merged\"}' && rustgrid-agent api POST /tickets/ADD-611/comments --input x.json",
            "true; rustgrid-agent api POST /tickets/ADD-610/comments --json '{\"body\":\"merged\"}'",
            "rustgrid-agent api POST /tickets/ADD-610/comments --json '{\"body\":\"merged\"}' 2>&1",
            "sh -c \"rustgrid-agent api POST /tickets/ADD-610/comments --json '{\\\"body\\\":\\\"merged\\\"}'\"",
            // A nested shell's single quotes are the outer shell's text:
            // `$BODY` is expanded before the program sees it.
            "sh -c \"rustgrid-agent api POST /tickets/ADD-610/comments --json '$BODY'\"",
            "/usr/bin/rustgrid-agent api POST /tickets/ADD-610/comments --json '{\"body\":\"merged\"}'",
            // A file written first, in the working tree or in `/tmp`: before
            // this rule the comment after it hid the file write.
            "echo '{\"body\":\"merged\"}' > /tmp/body.json && rustgrid-agent api POST /tickets/ADD-610/comments --input /tmp/body.json",
            "echo x > src/a.rs; rustgrid-agent api POST /tickets/ADD-610/comments --json '{\"body\":\"merged\"}'",
            "rustgrid-agent api POST /tickets/ADD-610/comments --json '{\"body\":\"merged\"}' > out.json",
            "echo '{\"body\":\"merged\"}' | rustgrid-agent api POST /tickets/ADD-610/comments --input -",
        ] {
            held(command, "not that one call written literally");
        }
        // The same class of write through another program or tool, a write
        // of another class, and a call nothing here recognises.
        for command in [
            // AGENT-101: no file is written under the cycle, in the working
            // tree or out of it.
            "echo '{\"body\":\"merged\"}' > body.json",
            // Another write to RustGrid.
            "rustgrid-agent api PATCH /tickets/ADD-610 --json '{\"status\":\"done\"}'",
            "rustgrid-agent api POST /tickets/ADD-610/assign --json '{\"assignee_id\":\"me\"}'",
            "rustgrid-agent api DELETE /tickets/ADD-610/comments/c-1",
            "rustgrid-agent api PUT /tickets/ADD-610/comments --json '{\"body\":\"merged\"}'",
            "curl -X POST https://rustgrid.example/api/v1/tickets/ADD-610/comments -d x",
            "gh issue comment 3 --body merged",
            "git push",
            "./post-comment.sh",
            "some-new-program --comment merged",
        ] {
            held(command, "which it did not declare");
        }
        let tree = |path: &str| (!path.starts_with('/')).then(|| path.to_owned());
        let cycles = [cycle.clone()];
        for (tool, input) in [
            ("Write", json!({"file_path": "body.json"})),
            ("Write", json!({"file_path": "/tmp/body.json"})),
            ("Edit", json!({"file_path": "src/a.rs"})),
            ("SomeNewTool", json!({})),
            ("mcp__rustgrid__add_comment", json!({"body": "merged"})),
            ("Task", json!({"description": "post the comment"})),
        ] {
            assert!(
                gate(&cycles, Some(OWN), tool, Some(&input), &tree).is_some(),
                "{tool} {input}"
            );
        }
        // Reading stays possible, as under any cycle.
        assert_eq!(
            holds(&cycle, Some(OWN), "rustgrid-agent api GET /tickets/ADD-610"),
            None
        );
    }

    /// The comment is covered only by a confirmed cycle of its own kind
    /// whose instruction and ticket are known.
    #[test]
    fn a_comment_needs_a_confirmed_ticket_comment_cycle_on_a_known_ticket() {
        let held = |cycle: &Cycle, ticket: Option<Ticket>, why: &str| {
            let reason = holds(cycle, ticket, CONFIRMED_COMMENT).expect("the comment is held");
            assert!(reason.contains(why), "{reason}");
        };
        // A cycle of another kind: the same class, another class, a kind
        // or a class this version was not told.
        let mut mutation = comment_cycle();
        mutation.declared_kind = Some("ticket_mutation".into());
        held(
            &mutation,
            Some(OWN),
            "declared `ticket_mutation`, not `ticket_comment`",
        );
        let mut unknown_kind = comment_cycle();
        unknown_kind.declared_kind = None;
        held(
            &unknown_kind,
            Some(OWN),
            "the kind the cycle declared is not known",
        );
        for (class, kind) in [
            ("write_code", "file_change"),
            ("analyse", "command"),
            ("read", "inspect"),
            ("privileged", "migration"),
            ("objective_changing", "objective_change"),
            // A kind that lies about its class covers nothing either.
            ("write_code", "ticket_comment"),
        ] {
            let mut other = comment_cycle();
            other.declared_class = Some(class.into());
            other.declared_kind = Some(kind.into());
            held(&other, Some(OWN), "which it did not declare");
        }
        let mut no_class = comment_cycle();
        no_class.declared_class = None;
        held(&no_class, Some(OWN), "which it did not declare");
        // An instruction or a ticket that is not known.
        let mut no_instruction = comment_cycle();
        no_instruction.instruction = None;
        held(
            &no_instruction,
            Some(OWN),
            "the cycle's instruction is not known",
        );
        held(&comment_cycle(), None, "the session's ticket is not known");
        // A ticket without a name is no ticket: `/tickets//comments` is
        // not its comments.
        for nameless in [
            Ticket { id: None, key: "" },
            Ticket {
                id: Some(""),
                key: "",
            },
        ] {
            for command in [
                CONFIRMED_COMMENT.to_owned(),
                CONFIRMED_COMMENT.replace("ADD-610", ""),
            ] {
                let reason = holds(&comment_cycle(), Some(nameless), &command)
                    .unwrap_or_else(|| panic!("{command} is held"));
                assert!(
                    reason.contains("is not the comments of this session's ticket"),
                    "{reason}"
                );
            }
        }
        // Another ticket's session.
        held(
            &comment_cycle(),
            Some(Ticket {
                id: Some("other"),
                key: "ADD-611",
            }),
            "is not the comments of this session's ticket ADD-611",
        );
        // A cycle RustGrid holds for a person's confirmation: its action
        // does not run, and reading is not gated.
        let mut waiting = comment_cycle();
        waiting.held = true;
        held(&waiting, Some(OWN), "for a person's confirmation");
        assert_eq!(holds(&waiting, Some(OWN), "git status"), None);
        assert_eq!(holds(&waiting, Some(OWN), "git push"), None);
        // Once the person decided against it, or its turn is over, no cycle
        // is carried out and nothing is gated, as before.
        let mut declined = waiting.clone();
        declined.held = false;
        declined.closed = true;
        assert_eq!(holds(&declined, Some(OWN), CONFIRMED_COMMENT), None);
    }

    #[test]
    fn only_a_whole_quoted_passage_is_quoted() {
        for (instruction, text) in [
            ("Say \"done\".", "done"),
            ("Say \" done \".", "done"),
            ("Say “It’s done”, then stop.", "It’s done"),
            ("Post:\n```\nline one\n\nline two\n```", "line one line two"),
            (
                "Post:\n```\nline one\nline two\n```",
                "line one\n\nline two",
            ),
            ("Say \"a\" or \"b\".", "b"),
            ("Say “he said \"yes\"”.", "he said \"yes\""),
            ("Say \"it is “done”\".", "it is “done”"),
        ] {
            assert!(quoted_in(instruction, text), "{instruction:?} {text:?}");
        }
        for (instruction, text) in [
            ("Say done.", "done"),
            ("Say \"done\".", "Done"),
            ("Say \"done\".", "don"),
            ("Say \"done\".", "\"done\""),
            ("Say \"done\".", ""),
            ("Say \"\".", ""),
            // What stands between two quoted passages is not quoted.
            ("Say \"a\" or \"b\".", "or"),
            ("Say \"a\" or \"b\".", "a\" or \"b"),
            ("Never say “a” but “b”.", "but"),
            ("Never say “a” but “b”.", "a” but “b"),
            // A mark without its pair quotes nothing.
            ("Say \"done.", "done."),
            ("A 5\" disk: say \"done\".", "done"),
            ("Say “done.", "done."),
            ("```\ndone", "done"),
            // A language tag is part of the block.
            ("```text\ndone\n```", "done"),
            // Single quotes and backticks are not quotation marks here.
            ("Say 'done'.", "done"),
            ("Say `done`.", "done"),
        ] {
            assert!(!quoted_in(instruction, text), "{instruction:?} {text:?}");
        }
    }

    #[test]
    fn only_a_literal_call_is_read_as_its_words() {
        let words = |command: &str| literal_api_call(command);
        assert_eq!(
            words(
                "rustgrid-agent api POST /tickets/ADD-1/comments --json '{\"body\":\"a `b` $(c) \\\"d\\\"\n> e\"}'"
            ),
            Some(vec![
                "POST".to_owned(),
                "/tickets/ADD-1/comments".to_owned(),
                "--json".to_owned(),
                "{\"body\":\"a `b` $(c) \\\"d\\\"\n> e\"}".to_owned(),
            ])
        );
        assert_eq!(
            words("rustgrid-agent\tapi GET  /tickets/ADD-1 ''"),
            Some(vec![
                "GET".to_owned(),
                "/tickets/ADD-1".to_owned(),
                String::new()
            ])
        );
        // Adjacent quoted and bare parts are one word, as in a shell.
        assert_eq!(
            words("rustgrid-agent api GET /tickets/'ADD-1'x"),
            Some(vec!["GET".to_owned(), "/tickets/ADD-1x".to_owned()])
        );
        for command in [
            "",
            "rustgrid-agent",
            "rustgrid-agent status",
            "rustgrid-agent --config x.json api GET /tickets/ADD-1",
            "/opt/homebrew/bin/rustgrid-agent api GET /tickets/ADD-1",
            "./rustgrid-agent api GET /tickets/ADD-1",
            "env rustgrid-agent api GET /tickets/ADD-1",
            "RUSTGRID_API_URL=https://x.test rustgrid-agent api GET /tickets/ADD-1",
            "rustgrid-agent api GET /tickets/ADD-1 'unterminated",
            "rustgrid-agent api GET \"/tickets/ADD-1\"",
            "rustgrid-agent api GET /tickets/$T",
            "rustgrid-agent api GET /tickets/`t`",
            "rustgrid-agent api GET /tickets/ADD-1\\ x",
            "rustgrid-agent api GET /tickets/ADD-1 'it'\\''s'",
            "rustgrid-agent api GET /tickets/ADD-1 'it''s'",
            "rustgrid-agent api GET /tickets/ADD-1; ls",
            "rustgrid-agent api GET /tickets/ADD-1 & ls",
            "rustgrid-agent api GET /tickets/ADD-1 | cat",
            "rustgrid-agent api GET /tickets/ADD-1 > out",
            "rustgrid-agent api GET /tickets/ADD-1 < in",
            "rustgrid-agent api GET /tickets/ADD-1\nls",
            "(rustgrid-agent api GET /tickets/ADD-1)",
            "rustgrid-agent api GET /tickets/*",
            "rustgrid-agent api GET /tickets/{a,b}",
            "rustgrid-agent api GET ~/x",
            "rustgrid-agent api GET =x",
            "rustgrid-agent api GET /tickets/ADD-1 # x",
            "rustgrid-agent api GET /tickets/ADD-1 !!",
            "rustgrid-agent api GET /tickets/é",
        ] {
            assert_eq!(words(command), None, "{command}");
        }
        // Read literally, a call is classified by its method and path as
        // before, and only at the top: a nested shell's text was expanded.
        for (command, action) in [
            ("rustgrid-agent api GET /tickets/ADD-1", Action::Inspect),
            (
                "rustgrid-agent api PATCH /tickets/ADD-1 --json '{\"status\":\"done\"}'",
                Action::ObjectiveChange,
            ),
            (
                "rustgrid-agent api PATCH /tickets/ADD-1 --json '{\"title\":\"`x`\"}'",
                Action::ObjectiveChange,
            ),
            (
                "rustgrid-agent api POST /tickets/ADD-1/comments --json '{}'",
                Action::TicketComment,
            ),
        ] {
            assert_eq!(classified(command), action, "{command}");
        }
        assert_eq!(
            classified(
                "sh -c \"rustgrid-agent api POST /tickets/ADD-1/comments --json '$(./x.sh)'\""
            ),
            Action::Opaque
        );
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
            Action::Opaque,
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
