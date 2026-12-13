//! Reporting a turn of a linked IDE session on its L1 cycle.
//!
//! RustGrid's L1 contract (API 3.37.0, `l1-cycles` under an agent run) splits
//! a cycle between two principals. A person's signed-in session opens it with
//! one instruction; API keys and worker credentials are refused with 403
//! `l1_person_required`. The run's worker then declares the cycle's one
//! action, reports its result with evidence, and hands control back.
//!
//! This module is the worker's half. When a cycle's turn ends (Stop, the
//! next prompt, the session's end or an unlink), the flush classifies what
//! the transcript shows Claude did, reads the status lines Claude ended its
//! reply with, and sends `action`, then `result`, then `close` (or
//! `clarification`, then `close`). RustGrid answers each of them again with
//! the stored cycle when it is repeated, so the flush retries after a
//! network failure without a second report. A refusal RustGrid names with an
//! `l1_…` code ends the reporting of that cycle; any other failure is an
//! error and is retried.
//!
//! Nothing here opens a cycle, and no hook does: `rustgrid-agent` holds a
//! worker credential and a personal API key, and RustGrid accepts neither as
//! a person. Until it is decided how a person's instruction reaches the
//! session, no cycle is tied to a turn and this module reports nothing. See
//! `docs/ide-session-tracing.md`.
//!
//! The flush ties a cycle to its turn through the transcript: the first
//! human prompt at or after the transcript length the cycle was tied at is
//! the cycle's.

use std::collections::BTreeMap;

use anyhow::{Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{Session, event_key, transcript::TraceItem};
use crate::api::{L1Answer, L1Cycle, L1Refusal, RustGridClient};

const MAX_EVIDENCE: usize = 50;
/// RustGrid's limits: 2,000 characters for an action summary and for a
/// question, 8,000 for an outcome summary, 4,000 for a recommendation.
const MAX_ACTION_SUMMARY_CHARS: usize = 2_000;
const MAX_QUESTION_CHARS: usize = 2_000;
const MAX_OUTCOME_CHARS: usize = 8_000;
const MAX_LINE_CHARS: usize = 500;

const MODE_RECOMMEND: &str = "recommend";

/// What a turn did, from least to most consequential, as RustGrid's
/// permitted-action catalogue names it. Where an action could fit two
/// classes it takes the stricter one, as the catalogue does.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Action {
    /// Reading or searching files, the web or RustGrid.
    Inspect,
    /// Running a shell command or another local tool, or a subagent.
    Command,
    /// Changing files in the working tree.
    FileChange,
    /// Posting a comment on a RustGrid ticket.
    TicketComment,
    /// Pushing commits.
    PublishToGit,
    /// Opening a pull request.
    PullRequest,
    /// Calling another system, such as an MCP tool.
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

    fn describe(self, count: u32) -> String {
        let (one, many) = match self {
            Self::Inspect => ("read or search", "reads or searches"),
            Self::Command => ("command or local tool", "commands or local tools"),
            Self::FileChange => ("file change", "file changes"),
            Self::TicketComment => ("ticket comment", "ticket comments"),
            Self::PublishToGit => ("push", "pushes"),
            Self::PullRequest => ("pull request", "pull requests"),
            Self::External => ("call to another system", "calls to other systems"),
            Self::Privileged => ("merge or publish", "merges or publishes"),
            Self::ObjectiveChange => ("write to RustGrid", "writes to RustGrid"),
        };
        format!("{count} {}", if count == 1 { one } else { many })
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
        TraceItem::Tool { tool, .. } => Some(match tool.as_str() {
            "Web" | "WebFetch" | "WebSearch" => Action::Inspect,
            tool if tool.ends_with("create_pull_request") => Action::PullRequest,
            tool if tool.ends_with("merge_pull_request") => Action::Privileged,
            tool if tool.starts_with("mcp__") => Action::External,
            // A subagent's own tool calls are not in this transcript.
            _ => Action::Command,
        }),
        TraceItem::Prompt { .. }
        | TraceItem::AgentMessage { .. }
        | TraceItem::Phase { .. }
        | TraceItem::ModelCall { .. } => None,
    }
}

/// A shell command's action: the most consequential thing it names.
fn classify_command(command: &str) -> Action {
    let words = shlex::split(command)
        .unwrap_or_else(|| command.split_whitespace().map(str::to_owned).collect());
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

    /// The most consequential action the turn took. A turn that only
    /// answered inspected.
    pub(super) fn action(&self) -> Action {
        self.actions
            .keys()
            .next_back()
            .copied()
            .unwrap_or(Action::Inspect)
    }

    fn markers(&self) -> Markers {
        parse_markers(self.reply.as_deref().unwrap_or_default())
    }

    /// Claude asked one question instead of acting: the turn ended
    /// `NEEDS_CLARIFICATION` and did nothing beyond reading.
    fn question(&self) -> Option<String> {
        let markers = self.markers();
        if markers.status != Some(Outcome::NeedsClarification) || self.action() > Action::Inspect {
            return None;
        }
        Some(truncate(&self.summary(&markers, false), MAX_QUESTION_CHARS))
    }

    /// `ReportL1ActionRequest`: the cycle's one action. A cycle carries one,
    /// so a turn that took several declares the most consequential and
    /// counts the rest in its summary.
    pub(super) fn action_body(&self) -> Value {
        let action = self.action();
        let summary = if self.actions.is_empty() {
            "Answered without using a tool.".to_owned()
        } else {
            let parts: Vec<String> = self
                .actions
                .iter()
                .map(|(action, count)| action.describe(*count))
                .collect();
            format!("The turn made {}.", parts.join(", "))
        };
        let mut body = json!({
            "action_class": action.class(),
            "action_summary": truncate(&summary, MAX_ACTION_SUMMARY_CHARS),
        });
        if let Some(kind) = action.kind() {
            body["action_kind"] = json!(kind);
        }
        body
    }

    /// `ReportL1ResultRequest` for a cycle RustGrid answered `executing`, or
    /// `recommending` when `recommending`. Only what Claude said is claimed: a
    /// turn that was interrupted, or ended without a status line, is
    /// reported `failed` with that as its summary, never `completed`.
    pub(super) fn result_body(&self, recommending: bool, interrupted: bool) -> Value {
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

/// An L1 cycle tied to one turn of the session, until the flush reported it.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq)]
pub(super) struct Cycle {
    pub id: String,
    pub run_id: String,
    /// The transcript's length when the cycle was tied to the session: the
    /// turn's prompt record comes at or after it.
    pub from_offset: u64,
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
    /// The flush is done with the cycle: reported and handed back, held by
    /// RustGrid for a person, or refused.
    #[serde(default)]
    pub closed: bool,
    #[serde(default)]
    pub report: Report,
}

impl Session {
    /// Marks every open cycle's turn over. `interrupted` when it ended
    /// without a Stop.
    pub(super) fn end_cycle_turns(&mut self, interrupted: bool) {
        for cycle in self.cycles.iter_mut().filter(|cycle| !cycle.turn_ended) {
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

/// Why the flush stopped reporting a cycle before handing it back.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Stopped {
    /// RustGrid holds the declared action for a person's confirmation.
    Held,
    Refused(L1Refusal),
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

/// Reports one finished turn on its cycle: `action`, `result`, `close`, or
/// `clarification`, `close`. Every call is the run's worker's, sent with the
/// worker credential `client` holds. `Ok(None)`: reported and handed back.
pub(super) fn report_turn(client: &RustGridClient, cycle: &Cycle) -> Result<Option<Stopped>> {
    let (run_id, id) = (cycle.run_id.as_str(), cycle.id.as_str());
    let declared = match cycle.report.question() {
        Some(question) => client.request_l1_clarification(run_id, id, &question)?,
        None => client.report_l1_action(run_id, id, cycle.report.action_body())?,
    };
    let declared = match declared {
        L1Answer::Cycle(declared) => declared,
        L1Answer::Refused(refusal) => return Ok(Some(Stopped::Refused(refusal))),
    };
    let reported = match declared.state.as_str() {
        "executing" | "recommending" => {
            let recommending = declared.state == "recommending" || declared.mode == MODE_RECOMMEND;
            let body = cycle.report.result_body(recommending, cycle.interrupted);
            match client.report_l1_result(run_id, id, body)? {
                L1Answer::Cycle(reported) => reported,
                L1Answer::Refused(refusal) => return Ok(Some(Stopped::Refused(refusal))),
            }
        }
        // The action waits for a person holding its permission. The run
        // never confirms its own action, and sends no result for one that
        // was not confirmed.
        "awaiting_confirmation" => return Ok(Some(Stopped::Held)),
        _ => declared,
    };
    match reported.state.as_str() {
        "returned" => Ok(None),
        "reported" => match client.close_l1_cycle(run_id, id)? {
            L1Answer::Cycle(closed) => check_returned(&closed),
            L1Answer::Refused(refusal) => Ok(Some(Stopped::Refused(refusal))),
        },
        state => bail!("RustGrid left L1 cycle {id} in state {state} after its report"),
    }
}

fn check_returned(cycle: &L1Cycle) -> Result<Option<Stopped>> {
    if cycle.state == "returned" {
        Ok(None)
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
/// what a person should know: cycles RustGrid holds or refused.
pub(super) fn report_finished(
    client: &RustGridClient,
    session: &mut Session,
    only: Option<&str>,
) -> Result<Vec<String>> {
    let refused_run = session.refused_run.clone();
    let mut problems = Vec::new();
    for cycle in &mut session.cycles {
        if !cycle.turn_ended || cycle.closed || only.is_some_and(|run| run != cycle.run_id) {
            continue;
        }
        // A run RustGrid refuses this sign-in's writes to takes no report.
        if refused_run.as_deref() != Some(cycle.run_id.as_str()) {
            match report_turn(client, cycle)
                .map_err(|error| anyhow!("could not report L1 cycle {}: {error:#}", cycle.id))?
            {
                None => {}
                Some(Stopped::Held) => problems.push(format!(
                    "L1 cycle {} waits for a person to confirm its action in RustGrid, but its turn already ran: the action was declared after the turn, not before it",
                    cycle.id
                )),
                Some(Stopped::Refused(refusal)) => problems.push(format!(
                    "L1 cycle {} was not reported: {}",
                    cycle.id,
                    refusal_text(&refusal)
                )),
            }
        }
        cycle.closed = true;
        cycle.collecting = false;
    }
    Ok(problems)
}

/// The session's cycles after a flush: the hook's list, with what the flush
/// collected and reported. The hook owns the turn's end.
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
                ..flush.clone()
            }
        })
        .collect()
}

/// RustGrid's L1 contract for tests: `tests/fixtures/rustgrid_l1_openapi.json`
/// is the L1 part of RustGrid's OpenAPI document (3.37.0), copied unchanged.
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
        assert_eq!(classify(&tool("Subagent")), Some(Action::Command));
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

    /// Every action this module can declare is a valid `ReportL1ActionRequest`
    /// and names a class of `L1ActionClass`; a kind is one of the catalogue's
    /// (RustGrid `crates/ticket-app/src/application/l1_cycles/actions.rs`).
    #[test]
    fn every_action_is_declared_as_the_contract_defines_it() {
        let description = contract::document()["components"]["schemas"]["ReportL1ActionRequest"]
            ["properties"]["action_kind"]["description"]
            .as_str()
            .unwrap()
            .to_owned();
        for (action, kind, class) in [
            (Action::Inspect, Some("inspect"), "read"),
            (Action::Command, Some("command"), "analyse"),
            (Action::FileChange, Some("file_change"), "write_code"),
            (
                Action::TicketComment,
                Some("ticket_comment"),
                "write_ticket",
            ),
            (Action::PublishToGit, Some("publish_to_git"), "write_code"),
            (Action::PullRequest, Some("pull_request"), "write_code"),
            (Action::External, None, "write_external"),
            (Action::Privileged, None, "privileged"),
            (
                Action::ObjectiveChange,
                Some("objective_change"),
                "objective_changing",
            ),
        ] {
            let mut report = Report::default();
            report.actions.insert(action, 2);
            let body = report.action_body();
            assert_conforms("ReportL1ActionRequest", &body);
            assert_eq!(body["action_class"], class, "{action:?}");
            assert_eq!(body.get("action_kind").and_then(Value::as_str), kind);
            if let Some(kind) = kind {
                assert!(description.contains(&format!("`{kind}`")), "{kind}");
            }
            assert!(!body["action_summary"].as_str().unwrap().is_empty());
        }
        // A turn that only answered inspected.
        let body = Report::default().action_body();
        assert_conforms("ReportL1ActionRequest", &body);
        assert_eq!(body["action_kind"], "inspect");
    }

    #[test]
    fn a_report_declares_the_most_consequential_action_with_its_evidence() {
        let mut report = Report::default();
        report.record_reads(3);
        assert_eq!(report.action(), Action::Inspect);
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
        assert_eq!(report.action(), Action::FileChange);
        let action = report.action_body();
        assert_eq!(action["action_kind"], "file_change");
        assert_eq!(
            action["action_summary"],
            "The turn made 3 reads or searches, 1 command or local tool, 2 file changes."
        );
        // No reply yet: the turn did not finish, and is not claimed complete.
        let body = report.result_body(false, false);
        assert_conforms("ReportL1ResultRequest", &body);
        assert_eq!(body["termination_reason"], "failed");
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
        let body = report.result_body(false, false);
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
            report.result_body(true, false)["termination_reason"],
            "recommended_only"
        );
        // Interrupted, the turn is not claimed complete whatever it said.
        let body = report.result_body(false, true);
        assert_eq!(body["termination_reason"], "failed");
        assert!(
            body["outcome_summary"]
                .as_str()
                .unwrap()
                .starts_with("The turn was interrupted"),
        );

        for (status, executing, recommending) in [
            ("BLOCKED", "blocked", "failed"),
            ("ESCALATE", "escalated", "failed"),
        ] {
            let mut report = Report::default();
            report.record(
                "run-1",
                &reply(&format!("No.\nRUSTGRID_AGENT_STATUS: {status}")),
            );
            for (mode, reason) in [(false, executing), (true, recommending)] {
                let body = report.result_body(mode, false);
                assert_conforms("ReportL1ResultRequest", &body);
                assert_eq!(body["termination_reason"], reason, "{status}");
                assert_eq!(body["outcome_summary"], "No.");
            }
        }
        // Without a status line the turn is not claimed complete either, and
        // no reason a person sets (`cancelled`, `declined`) is ever sent.
        let mut report = Report::default();
        report.record("run-1", &reply("I looked, the flag is fine."));
        let body = report.result_body(false, false);
        assert_eq!(body["termination_reason"], "failed");
        assert_eq!(
            body["outcome_summary"],
            "Claude ended the turn without a status line. Its reply: I looked, the flag is fine."
        );
        assert!(body.get("next_recommendation").is_none());
    }

    #[test]
    fn only_a_turn_that_did_nothing_but_read_asks_a_question() {
        let ask = "Which flag?\nRUSTGRID_AGENT_STATUS: NEEDS_CLARIFICATION\nRUSTGRID_RESULT: Which of the two --fast flags should be renamed?";
        let mut report = Report::default();
        report.record_reads(2);
        report.record("run-1", &reply(ask));
        let question = report.question().unwrap();
        assert_eq!(question, "Which of the two --fast flags should be renamed?");
        assert_conforms(
            "RequestL1ClarificationRequest",
            &json!({"question": question}),
        );
        // After an edit it is too late to ask (`l1_clarification_after_action`):
        // the edit is declared and the turn reported blocked on the question.
        report.record(
            "run-1",
            &TraceItem::FileChange {
                id: "f".into(),
                paths: vec!["src/a.rs".into()],
            },
        );
        assert_eq!(report.question(), None);
        assert_eq!(
            report.result_body(false, false)["termination_reason"],
            "blocked"
        );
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
    }

    #[test]
    fn merging_keeps_the_hooks_turn_end_and_the_flushes_report() {
        let mut hook = cycle("c-1", 0);
        hook.turn_ended = true;
        let added = cycle("c-2", 10);
        let mut flush = cycle("c-1", 0);
        flush.bound = true;
        flush.report.record_reads(2);
        let mut closed = cycle("c-0", 0);
        closed.closed = true;

        let merged = merge(&[hook, added.clone()], &[closed, flush]);
        assert_eq!(merged.len(), 2);
        assert!(merged[0].turn_ended && merged[0].bound);
        assert_eq!(merged[0].report.actions.get(&Action::Inspect), Some(&2));
        assert_eq!(merged[1], added);
    }
}
