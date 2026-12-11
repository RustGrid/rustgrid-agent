//! L1 assisted execution for a linked IDE session: every human prompt is one
//! cycle on RustGrid.
//!
//! When the linked project's autonomy level is `l1`, the link writes the L1
//! contract RustGrid sent to `l1.md` next to `ticket.md` and gives it to
//! Claude, as it does the architecture contract. Each human prompt then opens
//! a cycle with the prompt as its instruction before Claude sees it. When
//! RustGrid refuses the cycle (validation, limits, autonomy off) or holds it
//! for a person to confirm, the prompt is blocked with RustGrid's reason, so
//! Claude does nothing. A held cycle's decision arrives with the run's
//! updates on a later prompt.
//!
//! When the turn ends (Stop, the next prompt, the session's end or an
//! unlink), the flush classifies what the transcript shows Claude did into
//! action classes, reads the status lines Claude ended its reply with, and
//! closes the cycle with the action, result, evidence and recommended next
//! step. Closing uses one idempotency key per cycle, so the flush retries it
//! after a network failure without a second report.
//!
//! The flush ties a cycle to its turn through the transcript: the prompt's
//! record is written after the prompt hook ran, so the first human prompt at
//! or after the transcript length the hook saw is the cycle's.

use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Result, anyhow};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{IDE_CONTEXT, Session, event_key, redact::redact_truncated, transcript::TraceItem};
use crate::{
    api::{AgentCycle, CycleOpening, RustGridClient},
    telemetry::stable_uuid,
};

/// Opening a cycle holds up the prompt; it gets at most this long per try.
pub(super) const OPEN_TIMEOUT: Duration = Duration::from_secs(3);
const CONTRACT_FILE: &str = "l1.md";
const LEVEL_L1: &str = "l1";
const MAX_INSTRUCTION_CHARS: usize = 20_000;
/// Contract characters given to Claude inline; `l1.md` keeps it all.
const INLINE_CONTRACT_CHARS: usize = 8_000;
const MAX_EVIDENCE: usize = 50;
const MAX_RESULT_CHARS: usize = 2_000;
const MAX_LINE_CHARS: usize = 500;

/// The status lines Claude ends an L1 reply with.
const REPORT_PROTOCOL: &str = "End every reply with these lines, each on its own line:
RUSTGRID_AGENT_STATUS: COMPLETED | BLOCKED | ESCALATE | NEEDS_CLARIFICATION
RUSTGRID_RESULT: <one line: what the action did, with its evidence>
RUSTGRID_NEXT_STEP: <one line: the next step you recommend the user decide on>
Use COMPLETED when the requested action is done, BLOCKED when it cannot be done, NEEDS_CLARIFICATION when you need the user to decide something before acting, and ESCALATE only together with the architecture plan check's escalation lines.";

/// What kind of thing a turn did, from least to most consequential.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum ActionClass {
    /// Reading or searching files and the web.
    Read,
    /// Running a shell command.
    Command,
    /// Changing files in the working tree.
    Edit,
    /// Handing work to a subagent.
    Delegate,
    /// Calling another system, such as an MCP tool or the RustGrid API.
    External,
    /// Publishing work: pushing, or opening or merging a pull request.
    Publish,
}

impl ActionClass {
    fn as_str(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Command => "command",
            Self::Edit => "edit",
            Self::Delegate => "delegate",
            Self::External => "external",
            Self::Publish => "publish",
        }
    }
}

/// How a cycle ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Outcome {
    Completed,
    Blocked,
    Escalated,
    NeedsClarification,
    /// The turn ended without Claude reporting a status: interrupted, or
    /// the session ended.
    Interrupted,
    /// The turn finished, but Claude's reply carried no status line.
    Unreported,
}

impl Outcome {
    fn as_str(self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::Blocked => "blocked",
            Self::Escalated => "escalated",
            Self::NeedsClarification => "needs_clarification",
            Self::Interrupted => "interrupted",
            Self::Unreported => "unreported",
        }
    }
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
    truncate(text.trim(), MAX_RESULT_CHARS)
}

fn truncate(text: &str, max: usize) -> String {
    text.chars().take(max).collect()
}

/// The class of action a trace item shows, if it shows one.
pub(super) fn classify(item: &TraceItem) -> Option<ActionClass> {
    match item {
        TraceItem::Command { command, .. } => Some(classify_command(command)),
        TraceItem::FileChange { .. } => Some(ActionClass::Edit),
        TraceItem::PullRequest { .. } => Some(ActionClass::Publish),
        TraceItem::Tool { tool, .. } => Some(match tool.as_str() {
            "Web" | "WebFetch" | "WebSearch" => ActionClass::Read,
            "Subagent" | "Task" | "Agent" => ActionClass::Delegate,
            tool if publishes_pull_request(tool) => ActionClass::Publish,
            tool if tool.starts_with("mcp__") => ActionClass::External,
            _ => ActionClass::Command,
        }),
        TraceItem::Prompt { .. }
        | TraceItem::AgentMessage { .. }
        | TraceItem::Phase { .. }
        | TraceItem::ModelCall { .. } => None,
    }
}

/// A tool that opens or merges a pull request, such as GitHub's MCP tools.
fn publishes_pull_request(tool: &str) -> bool {
    tool.ends_with("create_pull_request") || tool.ends_with("merge_pull_request")
}

/// A shell command's class: publishing, calling RustGrid, or a command.
fn classify_command(command: &str) -> ActionClass {
    let words = shlex::split(command)
        .unwrap_or_else(|| command.split_whitespace().map(str::to_owned).collect());
    let has = |pattern: &[&str]| {
        words
            .windows(pattern.len())
            .any(|window| window.iter().zip(pattern).all(|(word, want)| word == want))
    };
    if has(&["git", "push"])
        || has(&["gh", "pr", "create"])
        || has(&["gh", "pr", "merge"])
        || has(&["gh", "release", "create"])
        || has(&["cargo", "publish"])
        || has(&["npm", "publish"])
    {
        return ActionClass::Publish;
    }
    if let Some(start) = words
        .windows(2)
        .position(|window| window == ["rustgrid-agent", "api"])
    {
        let read = words
            .get(start + 2)
            .is_some_and(|method| method.eq_ignore_ascii_case("GET"));
        return if read {
            ActionClass::Read
        } else {
            ActionClass::External
        };
    }
    ActionClass::Command
}

/// One piece of evidence: a changed file, a pull request, or an event on the
/// run's timeline.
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
    pub actions: BTreeMap<ActionClass, u32>,
    #[serde(default)]
    pub evidence: Vec<Evidence>,
    /// Claude's latest reply in the turn; the last one is its outcome.
    #[serde(default)]
    pub reply: Option<String>,
}

impl Report {
    /// Adds what `item`, reported to run `run_id`, shows.
    pub(super) fn record(&mut self, run_id: &str, item: &TraceItem) {
        if let TraceItem::AgentMessage { text, .. } = item {
            self.reply = Some(text.clone());
            return;
        }
        let Some(class) = classify(item) else {
            return;
        };
        *self.actions.entry(class).or_default() += 1;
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
            *self.actions.entry(ActionClass::Read).or_default() += reads;
        }
    }

    fn add(&mut self, evidence: Evidence) {
        if self.evidence.len() < MAX_EVIDENCE && !self.evidence.contains(&evidence) {
            self.evidence.push(evidence);
        }
    }

    /// The most consequential action the turn took, `none` when it only
    /// answered.
    pub(super) fn action(&self) -> &'static str {
        self.actions
            .keys()
            .next_back()
            .map_or("none", |class| class.as_str())
    }

    /// The closing report RustGrid records for the cycle.
    pub(super) fn body(&self, interrupted: bool) -> Value {
        let markers = parse_markers(self.reply.as_deref().unwrap_or_default());
        let ended = if interrupted || self.reply.is_none() {
            Outcome::Interrupted
        } else {
            Outcome::Unreported
        };
        let outcome = markers.status.unwrap_or(ended);
        let result = markers.result.or_else(|| {
            self.reply
                .as_deref()
                .map(reply_without_markers)
                .filter(|text| !text.is_empty())
        });
        let classes: Vec<Value> = self
            .actions
            .iter()
            .map(|(class, count)| json!({"class": class.as_str(), "count": count}))
            .collect();
        json!({
            "outcome": outcome.as_str(),
            "action": self.action(),
            "action_classes": classes,
            "result": result,
            "evidence": self.evidence,
            "recommended_next_step": markers.next_step,
            "source": "claude-code-ide",
        })
    }
}

/// One cycle a prompt opened, until the flush closed it.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq)]
pub(super) struct Cycle {
    pub id: String,
    pub run_id: String,
    pub instruction: String,
    /// The transcript's length when the prompt hook ran: the prompt's record
    /// comes at or after it.
    pub from_offset: u64,
    /// As RustGrid last reported it.
    pub status: String,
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
    #[serde(default)]
    pub closed: bool,
    #[serde(default)]
    pub report: Report,
}

impl Cycle {
    /// RustGrid finished the cycle itself, so the flush sends no report.
    fn final_on_server(&self) -> bool {
        matches!(
            self.status.as_str(),
            "cancelled" | "rejected" | "refused" | "closed"
        )
    }
}

/// The level RustGrid reported for the project, lowercased; `None` when it
/// sent none.
fn level(autonomy: Option<&Value>) -> Option<String> {
    autonomy?
        .get("level")
        .and_then(Value::as_str)
        .map(|level| level.trim().to_ascii_lowercase())
}

/// The L1 contract's text, as a string or `{text}` / `{document}`.
fn contract_text(autonomy: &Value) -> Option<String> {
    let contract = autonomy.get("contract")?;
    contract
        .as_str()
        .or_else(|| contract.get("text").and_then(Value::as_str))
        .or_else(|| contract.get("document").and_then(Value::as_str))
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
}

/// At link: whether the session works under L1, and the context Claude gets
/// about it. Writes `l1.md` into the ticket's directory for an L1 project,
/// and removes one an earlier link left otherwise.
pub(super) fn prepare(dir: Option<&Path>, autonomy: Option<&Value>) -> Option<(String, String)> {
    let path = dir.map(|dir| dir.join(CONTRACT_FILE));
    if level(autonomy).as_deref() != Some(LEVEL_L1) {
        if let Some(path) = path {
            let _ = fs::remove_file(path);
        }
        return None;
    }
    let contract = autonomy.and_then(contract_text);
    let written = path.and_then(|path| {
        let document = format!(
            "# L1 contract\n\n{}\n\n## Reporting each turn\n\n{REPORT_PROTOCOL}\n",
            contract
                .as_deref()
                .unwrap_or("RustGrid sent no contract text.")
        );
        let dir = path.parent()?;
        fs::create_dir_all(dir).ok()?;
        super::ticket::write_private(&path, document.as_bytes()).ok()?;
        Some(path)
    });
    let inline = match contract.as_deref() {
        Some(text) => {
            let inline = truncate(text, INLINE_CONTRACT_CHARS);
            if inline.len() < text.len() {
                format!("{inline}\n[…the rest is in the contract file]")
            } else {
                inline
            }
        }
        None => "RustGrid sent no contract text. L1 means: the user owns the objective and every decision; you perform or recommend ONE explicitly requested, bounded action, report its result with evidence, and hand control back. Never create, expand or continue an objective by yourself.".to_owned(),
    };
    let file = written.map_or_else(String::new, |path| {
        format!(" The contract is also in {}.", path.display())
    });
    Some((
        LEVEL_L1.to_owned(),
        format!(
            "L1 assisted execution: this project works under RustGrid's L1 contract, which this session follows.{file} Every prompt the user sends is one RustGrid cycle, opened before you see it.\n{inline}\n\n{REPORT_PROTOCOL}\n\n"
        ),
    ))
}

impl Session {
    pub(super) fn is_l1(&self) -> bool {
        self.autonomy.as_deref() == Some(LEVEL_L1)
    }

    /// Marks every open cycle's turn over. `interrupted` when it ended
    /// without a Stop.
    pub(super) fn end_cycle_turns(&mut self, interrupted: bool) {
        for cycle in self.cycles.iter_mut().filter(|cycle| !cycle.turn_ended) {
            cycle.turn_ended = true;
            cycle.interrupted = interrupted;
        }
    }

    /// On an unlink: open cycles end, and a held one is closed unrun.
    pub(super) fn drop_cycles(&mut self) {
        self.end_cycle_turns(true);
        if let Some(mut held) = self.held_cycle.take() {
            held.turn_ended = true;
            held.interrupted = true;
            held.bound = true;
            held.from_offset = u64::MAX;
            self.cycles.push(held);
        }
        self.autonomy = None;
    }
}

/// The transcript's length now.
fn transcript_length(session: &Session) -> u64 {
    session
        .transcript_path
        .as_deref()
        .and_then(|path| fs::metadata(path).ok())
        .map_or(0, |metadata| metadata.len())
}

/// The instruction a prompt gives: what the person typed, without the
/// context the IDE added around it.
fn instruction(prompt: &str) -> String {
    let typed = IDE_CONTEXT.replace_all(prompt, "");
    let typed = match typed.trim() {
        "" => prompt.trim(),
        typed => typed,
    };
    redact_truncated(typed, MAX_INSTRUCTION_CHARS)
}

fn quoted(instruction: &str) -> String {
    let short = truncate(instruction, 200);
    if short.len() < instruction.len() {
        format!("\"{short}…\"")
    } else {
        format!("\"{short}\"")
    }
}

/// Records status changes RustGrid reported for the session's cycles, and
/// returns what Claude must hear: a cycle it is working on was cancelled.
pub(super) fn apply_updates(session: &mut Session, updates: &[AgentCycle]) -> Vec<String> {
    let mut lines = Vec::new();
    for update in updates {
        if let Some(held) = session
            .held_cycle
            .as_mut()
            .filter(|held| held.id == update.id)
        {
            held.status = update.status.clone();
            continue;
        }
        let Some(cycle) = session
            .cycles
            .iter_mut()
            .find(|cycle| cycle.id == update.id && !cycle.closed)
        else {
            continue;
        };
        let newly_cancelled = update.status == "cancelled" && cycle.status != "cancelled";
        cycle.status = update.status.clone();
        if newly_cancelled {
            lines.push(format!(
                "RustGrid cancelled the cycle for the instruction {}{}. Stop that work: do not continue or finish it, and tell the user.",
                quoted(&cycle.instruction),
                update
                    .reason
                    .as_deref()
                    .map(|reason| format!(" ({reason})"))
                    .unwrap_or_default()
            ));
        }
    }
    lines
}

/// The prompt of an L1 session, after the run's updates were checked
/// (`checked` says whether that worked): resumes a held cycle RustGrid
/// confirmed, or opens this prompt's cycle. `Err` blocks the prompt with the
/// reason, so Claude does nothing; `Ok` is the context Claude gets.
pub(super) fn on_prompt(
    client: Result<&RustGridClient>,
    session: &mut Session,
    prompt: &str,
    checked: bool,
) -> Result<String, String> {
    let key = session
        .ticket
        .as_ref()
        .map(|ticket| ticket.key.clone())
        .unwrap_or_default();
    let Some(run_id) = session.run_id.clone() else {
        return Err(format!(
            "RustGrid has no run for {key} yet to open this prompt's cycle on. Nothing ran; send the prompt again in a moment."
        ));
    };
    let mut notes = String::new();
    if let Some(held) = session.held_cycle.clone() {
        let status = held.status.clone();
        match status.as_str() {
            "awaiting_confirmation" if !checked => {
                return Err(format!(
                    "RustGrid could not be reached to check whether the held instruction {} was confirmed. Nothing ran; send a prompt again in a moment.",
                    quoted(&held.instruction)
                ));
            }
            "awaiting_confirmation" => {
                return Err(format!(
                    "RustGrid still waits for a person to confirm the instruction {} on {key}. Nothing runs until it is confirmed or rejected in RustGrid; send a prompt again after that.",
                    quoted(&held.instruction)
                ));
            }
            "confirmed" | "open" | "running" => {
                session.held_cycle = None;
                session.end_cycle_turns(true);
                let cycle = Cycle {
                    from_offset: transcript_length(session),
                    ..held
                };
                let context = format!(
                    "RustGrid: a person confirmed the instruction this session held for cycle {id} on {key}:\n{instruction}\nCarry out exactly that instruction in this turn, as the request this prompt resumes, under the L1 contract.\n{REPORT_PROTOCOL}",
                    id = cycle.id,
                    instruction = cycle.instruction,
                );
                session.cycles.push(cycle);
                return Ok(context);
            }
            status => {
                session.held_cycle = None;
                let decided = match status {
                    "rejected" => "rejected",
                    "cancelled" => "cancelled",
                    _ => "closed",
                };
                notes = format!(
                    "RustGrid {decided} the instruction {} the session held for confirmation; it did not run. Tell the user in one sentence.\n\n",
                    quoted(&held.instruction)
                );
            }
        }
    }
    // A prompt ends the turn before it, even one that was interrupted.
    session.end_cycle_turns(true);
    let instruction = instruction(prompt);
    let sequence = session.cycles_opened;
    let turn = format!("{run_id}:{}:{sequence}:{instruction}", session.session_id);
    let idempotency = format!("ide-cycle-{}", stable_uuid(&turn));
    let body = json!({
        "instruction": instruction,
        "source": "claude-code-ide",
        "claude_session_id": session.session_id,
        "sequence": sequence + 1,
    });
    let opened = match client.and_then(|client| client.open_cycle(&run_id, body, &idempotency)) {
        Ok(opened) => opened,
        Err(error) => {
            return Err(format!(
                "RustGrid could not be reached to open this prompt's cycle on {key} ({error:#}). Under L1 nothing runs without one; send the prompt again."
            ));
        }
    };
    session.cycles_opened += 1;
    match opened {
        CycleOpening::Refused { reason } => Err(format!(
            "RustGrid refused this instruction on {key}: {reason}. Nothing ran."
        )),
        CycleOpening::Opened { id, status, reason } => {
            let cycle = Cycle {
                id,
                run_id,
                instruction,
                from_offset: transcript_length(session),
                status,
                ..Cycle::default()
            };
            if cycle.status == "awaiting_confirmation" {
                let message = format!(
                    "RustGrid holds this instruction on {key} until a person confirms it{}. Nothing ran. Once it is confirmed in RustGrid, send any prompt and Claude carries it out; if it is rejected, nothing happens.",
                    reason
                        .map(|reason| format!(" ({reason})"))
                        .unwrap_or_default()
                );
                session.held_cycle = Some(cycle);
                return Err(message);
            }
            let file = contract_path(session)
                .map(|path| format!(" in {}", path.display()))
                .unwrap_or_default();
            let context = format!(
                "{notes}RustGrid L1: this prompt is cycle {id} on {key}. Carry out only the one bounded action the user asks for here, under the L1 contract{file}; never start, widen or continue an objective on your own, and hand control back.\n{REPORT_PROTOCOL}",
                id = cycle.id,
            );
            session.cycles.push(cycle);
            Ok(context)
        }
    }
}

fn contract_path(session: &Session) -> Option<PathBuf> {
    let key = &session.ticket.as_ref()?.key;
    let path = super::ticket::context_dir(session.cwd.as_deref(), key)
        .ok()?
        .join(CONTRACT_FILE);
    path.exists().then_some(path)
}

/// The flush read a human prompt of run `run_id` starting at transcript
/// offset `line_start`: the latest cycle opened before it collects what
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

/// Adds the cycles a prompt hook opened since the flush loaded the session.
pub(super) fn adopt(cycles: &mut Vec<Cycle>, current: &[Cycle]) {
    for cycle in current {
        if !cycles.iter().any(|known| known.id == cycle.id) {
            cycles.push(cycle.clone());
        }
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

/// Closes every cycle whose turn is over, of run `only` when given. Run by
/// the flush after it read the transcript, so each turn is complete.
pub(super) fn close_finished(
    client: &RustGridClient,
    session: &mut Session,
    only: Option<&str>,
) -> Result<()> {
    let refused_run = session.refused_run.clone();
    for cycle in &mut session.cycles {
        if !cycle.turn_ended || cycle.closed || only.is_some_and(|run| run != cycle.run_id) {
            continue;
        }
        // A run RustGrid refuses this sign-in's writes to takes no report.
        let refused = refused_run.as_deref() == Some(cycle.run_id.as_str());
        if !refused && !cycle.final_on_server() {
            let body = cycle.report.body(cycle.interrupted);
            client
                .close_cycle(&cycle.run_id, &cycle.id, body)
                .map_err(|error| anyhow!("could not close L1 cycle {}: {error:#}", cycle.id))?;
        }
        cycle.closed = true;
        cycle.collecting = false;
    }
    Ok(())
}

/// The session's cycles after a flush: the hook's list, with what the flush
/// collected and closed. The hook owns the turn's end and RustGrid's status.
pub(super) fn merge(current: &[Cycle], flushed: &[Cycle]) -> Vec<Cycle> {
    current
        .iter()
        .map(|hook| {
            let Some(flush) = flushed.iter().find(|cycle| cycle.id == hook.id) else {
                return hook.clone();
            };
            Cycle {
                status: hook.status.clone(),
                turn_ended: hook.turn_ended || flush.turn_ended,
                interrupted: hook.interrupted || flush.interrupted,
                ..flush.clone()
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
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

    #[test]
    fn transcript_items_fall_into_action_classes() {
        assert_eq!(
            classify(&command("c", "cargo test", 0)),
            Some(ActionClass::Command)
        );
        assert_eq!(
            classify(&command("c", "git push -u origin x", 0)),
            Some(ActionClass::Publish)
        );
        assert_eq!(
            classify(&command("c", "git add -A && gh pr create --fill", 0)),
            Some(ActionClass::Publish)
        );
        assert_eq!(
            classify(&command("c", "rustgrid-agent api GET /tickets/ADD-1", 0)),
            Some(ActionClass::Read)
        );
        assert_eq!(
            classify(&command(
                "c",
                "rustgrid-agent api PATCH /tickets/ADD-1 --input s.json",
                0
            )),
            Some(ActionClass::External)
        );
        assert_eq!(
            classify(&TraceItem::FileChange {
                id: "f".into(),
                paths: vec!["src/a.rs".into()]
            }),
            Some(ActionClass::Edit)
        );
        assert_eq!(classify(&tool("Subagent")), Some(ActionClass::Delegate));
        assert_eq!(classify(&tool("Web")), Some(ActionClass::Read));
        assert_eq!(
            classify(&tool("mcp__linear__save_issue")),
            Some(ActionClass::External)
        );
        assert_eq!(
            classify(&tool("mcp__github__create_pull_request")),
            Some(ActionClass::Publish)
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
    fn a_report_names_the_most_consequential_action_and_its_evidence() {
        let mut report = Report::default();
        assert_eq!(report.action(), "none");
        report.record_reads(3);
        assert_eq!(report.action(), "read");
        report.record("run-1", &command("toolu_1", "cargo test", 0));
        report.record(
            "run-1",
            &TraceItem::FileChange {
                id: "toolu_2".into(),
                paths: vec!["src/a.rs".into()],
            },
        );
        report.record(
            "run-1",
            &TraceItem::FileChange {
                id: "toolu_3".into(),
                paths: vec!["src/a.rs".into()],
            },
        );
        assert_eq!(report.action(), "edit");
        let body = report.body(false);
        assert_eq!(body["action"], "edit");
        assert_eq!(
            body["action_classes"],
            json!([
                {"class": "read", "count": 3},
                {"class": "command", "count": 1},
                {"class": "edit", "count": 2}
            ])
        );
        // The same file twice is one piece of evidence.
        assert_eq!(body["evidence"].as_array().unwrap().len(), 2);
        assert_eq!(body["evidence"][0]["kind"], "command");
        assert_eq!(body["evidence"][0]["ref"], event_key("run-1", "toolu_1"));
        assert_eq!(body["evidence"][0]["exit_code"], 0);
        assert_eq!(
            body["evidence"][1],
            json!({"kind": "file", "ref": "src/a.rs"})
        );
        // No reply yet: the turn did not finish.
        assert_eq!(body["outcome"], "interrupted");
    }

    #[test]
    fn status_markers_become_the_cycle_outcome() {
        let reply = "Renamed the flag and ran the tests.\n\nRUSTGRID_AGENT_STATUS: COMPLETED\nRUSTGRID_RESULT: Renamed `--fast` to `--quick`; cargo test passed.\nRUSTGRID_NEXT_STEP: Review the diff and commit it.";
        let markers = parse_markers(reply);
        assert_eq!(markers.status, Some(Outcome::Completed));
        assert_eq!(
            markers.result.as_deref(),
            Some("Renamed `--fast` to `--quick`; cargo test passed.")
        );
        assert_eq!(
            markers.next_step.as_deref(),
            Some("Review the diff and commit it.")
        );

        for (line, outcome) in [
            ("RUSTGRID_AGENT_STATUS: BLOCKED", Outcome::Blocked),
            ("RUSTGRID_AGENT_STATUS: ESCALATE", Outcome::Escalated),
            (
                "RUSTGRID_AGENT_STATUS: NEEDS_CLARIFICATION",
                Outcome::NeedsClarification,
            ),
            (
                "**RUSTGRID_AGENT_STATUS:** needs clarification",
                Outcome::NeedsClarification,
            ),
            ("`RUSTGRID_AGENT_STATUS: completed`", Outcome::Completed),
        ] {
            assert_eq!(parse_markers(line).status, Some(outcome), "{line}");
        }
        assert_eq!(parse_markers("RUSTGRID_AGENT_STATUS: MAYBE").status, None);
        assert_eq!(parse_markers("All done.").status, None);

        let mut report = Report {
            reply: Some(reply.into()),
            ..Report::default()
        };
        let body = report.body(false);
        assert_eq!(body["outcome"], "completed");
        assert_eq!(
            body["recommended_next_step"],
            "Review the diff and commit it."
        );
        // Without status lines the reply is the result, and the outcome says
        // Claude reported none.
        report.reply = Some("I looked, the flag is fine.".into());
        let body = report.body(false);
        assert_eq!(body["outcome"], "unreported");
        assert_eq!(body["result"], "I looked, the flag is fine.");
        assert!(body["recommended_next_step"].is_null());
        assert_eq!(report.body(true)["outcome"], "interrupted");
    }

    fn cycle(id: &str, from_offset: u64) -> Cycle {
        Cycle {
            id: id.into(),
            run_id: "run-1".into(),
            from_offset,
            status: "open".into(),
            ..Cycle::default()
        }
    }

    #[test]
    fn a_prompt_binds_the_latest_cycle_opened_before_it() {
        let mut cycles = vec![cycle("c-1", 100), cycle("c-2", 300)];
        // A prompt before either cycle opened (the link) binds none.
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
    }

    #[test]
    fn merging_keeps_the_hooks_turn_end_and_the_flushes_report() {
        let mut hook = cycle("c-1", 0);
        hook.turn_ended = true;
        hook.status = "cancelled".into();
        let added = cycle("c-2", 10);
        let mut flush = cycle("c-1", 0);
        flush.bound = true;
        flush.report.record_reads(2);
        let mut closed = cycle("c-0", 0);
        closed.closed = true;

        let merged = merge(&[hook, added.clone()], &[closed, flush]);
        assert_eq!(merged.len(), 2);
        assert!(merged[0].turn_ended && merged[0].bound);
        assert_eq!(merged[0].status, "cancelled");
        assert_eq!(merged[0].report.action(), "read");
        assert_eq!(merged[1], added);
    }

    #[test]
    fn only_an_l1_level_turns_cycles_on() {
        let dir = tempfile::tempdir().unwrap();
        assert!(prepare(Some(dir.path()), None).is_none());
        assert!(prepare(Some(dir.path()), Some(&json!({"level": "off"}))).is_none());
        let (level, context) = prepare(
            Some(dir.path()),
            Some(&json!({"level": "L1", "contract": "Do one thing at a time."})),
        )
        .unwrap();
        assert_eq!(level, "l1");
        assert!(context.contains("Do one thing at a time."), "{context}");
        assert!(context.contains("RUSTGRID_NEXT_STEP"), "{context}");
        let written = fs::read_to_string(dir.path().join(CONTRACT_FILE)).unwrap();
        assert!(written.contains("Do one thing at a time."));
        // Linking again to a project without L1 removes the old contract.
        assert!(prepare(Some(dir.path()), Some(&json!({"level": "off"}))).is_none());
        assert!(!dir.path().join(CONTRACT_FILE).exists());
    }
}
