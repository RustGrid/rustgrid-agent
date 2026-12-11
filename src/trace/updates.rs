//! Keeps a linked session's copy of its ticket and architecture contract up to
//! date while it works.
//!
//! On every prompt the hook polls RustGrid's `GET /agent-runs/{run_id}/updates`
//! with a short timeout, passing back the cursor from the previous poll. When
//! an architect decided one of the ticket's escalations, a new escalation was
//! raised, or the ticket's text changed, it rewrites `architecture.md` and
//! `ticket.md` and tells Claude in plain terms, for example "Architect
//! approved protected-1,3,4,5,6 for RUSTGRID-33: …". A comment written or
//! edited on the ticket after the link is passed to Claude as steering for
//! the work; comments from before the link are the ticket's history and are
//! not told. When RustGrid cannot be
//! reached, the session carries on with the copy it has and says so once.
//! `rustgrid-agent trace check` runs the same check by hand.
//!
//! RustGrid may send an item again. Each session remembers the escalation
//! statuses it was told about (from its link on), so a resend, or a change
//! another session in the same checkout already wrote to the shared ticket
//! folder, is told exactly once per session. Comments are remembered by id
//! and last edit the same way. The ticket is compared with `ticket.json`.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    time::{Duration, Instant, SystemTime},
};

use anyhow::{Context, Result};
use serde_json::Value;

use super::{Session, SessionLock, architecture, ticket, trace_dir};
use crate::{
    api::{self, RunCommentUpdate, RunUpdates, RustGridClient},
    architecture::{ArchitectureContext, ArchitectureEscalation},
    config::AppContext,
};

/// Each poll gets at most this long, so a slow RustGrid never holds up a
/// prompt for long.
pub(super) const POLL_TIMEOUT: Duration = Duration::from_secs(3);
/// No further page is requested once a check has taken this long.
const CHECK_BUDGET: Duration = Duration::from_secs(6);
const MAX_PAGES: usize = 5;
/// RustGrid sends a linking session at most this many decided escalations,
/// newest first; the local contract keeps the same number.
const MAX_DECIDED: usize = 20;
/// A comment longer than this is cut short in what Claude is told; the rest
/// is read through the API.
const INLINE_COMMENT_CHARS: usize = 2_000;

/// What one check found.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Found {
    /// One plain sentence per change, for the person and for Claude.
    pub lines: Vec<String>,
    /// Files rewritten to match RustGrid.
    pub rewritten: Vec<PathBuf>,
}

/// Remembers the escalations the session was given when it linked, so the
/// first check, which returns all of them, tells only what is new.
pub(super) fn seed(session: &mut Session, architecture: Option<&Value>) {
    let contract = architecture
        .filter(|value| !value.is_null())
        .and_then(|value| serde_json::from_value::<ArchitectureContext>(value.clone()).ok());
    seed_from(session, contract.as_ref());
    seed_comments(session);
}

/// Comments last written before now are the ticket's history: the first
/// check, which returns all of them, tells only those written after.
fn seed_comments(session: &mut Session) {
    session.known_comments = Some(BTreeMap::new());
    session.comments_since = Some(crate::telemetry::now_rfc3339());
}

fn seed_from(session: &mut Session, contract: Option<&ArchitectureContext>) {
    let mut known = BTreeMap::new();
    session.decided_before = None;
    session.decided_before_pending = false;
    if let Some(contract) = contract {
        for escalation in contract
            .open_escalations
            .iter()
            .chain(&contract.decided_escalations)
        {
            known.insert(escalation.id.clone(), escalation.status.clone());
        }
        // A full list may have left older decisions out; those predate the
        // link and are not news.
        if contract.decided_escalations.len() >= MAX_DECIDED {
            if contract
                .decided_escalations
                .iter()
                .all(|escalation| decided_time(escalation).is_some())
            {
                session.decided_before = oldest(&contract.decided_escalations);
            } else {
                // Written by a version that kept no decision times.
                session.decided_before_pending = true;
            }
        }
    }
    session.known_escalations = Some(known);
}

/// Polls RustGrid for what changed on the session's ticket since the last
/// check and brings the ticket's directory up to date. The session's cursor
/// moves on only past changes that were applied. When a check fails partway,
/// what it already found is kept in `pending_updates`, so it is still told.
pub(super) fn check(client: &RustGridClient, session: &mut Session, dir: &Path) -> Result<Found> {
    let mut found = Found::default();
    match poll(client, session, dir, &mut found) {
        Ok(()) => {
            found.rewritten.sort();
            found.rewritten.dedup();
            Ok(found)
        }
        Err(error) => {
            session.pending_updates.append(&mut found.lines);
            Err(error)
        }
    }
}

fn poll(
    client: &RustGridClient,
    session: &mut Session,
    dir: &Path,
    found: &mut Found,
) -> Result<()> {
    let (Some(run_id), Some(key)) = (
        session.run_id.clone(),
        session.ticket.as_ref().map(|ticket| ticket.key.clone()),
    ) else {
        return Ok(());
    };
    if session.known_escalations.is_none() {
        // Linked by an earlier version: what the link wrote is what it knew.
        let contract = architecture::load(dir);
        seed_from(session, contract.as_ref());
    }
    if session.known_comments.is_none() {
        if session.updates_cursor.is_none() {
            // Linked by an earlier version and never checked: every comment
            // so far is history.
            seed_comments(session);
        } else {
            // Checked before by an earlier version: comments since its
            // cursor are new.
            session.known_comments = Some(BTreeMap::new());
        }
    }
    let started = Instant::now();
    let mut retried = false;
    for _ in 0..MAX_PAGES {
        let updates = match client.run_updates(&run_id, session.updates_cursor.as_deref()) {
            Ok(updates) => updates,
            // A cursor RustGrid no longer accepts: start over. Everything
            // already told is recognised again and not repeated.
            Err(error)
                if api::http_status(&error) == Some(400)
                    && session.updates_cursor.is_some()
                    && !retried =>
            {
                retried = true;
                session.updates_cursor = None;
                continue;
            }
            Err(error) => return Err(error),
        };
        let Some(updates) = updates else {
            break;
        };
        apply(session, dir, &key, &updates, found)?;
        session.updates_cursor = Some(updates.cursor);
        if !updates.has_more || started.elapsed() >= CHECK_BUDGET {
            break;
        }
    }
    // Only the first check returns the decisions the link had.
    session.decided_before_pending = false;
    Ok(())
}

fn apply(
    session: &mut Session,
    dir: &Path,
    key: &str,
    updates: &RunUpdates,
    found: &mut Found,
) -> Result<()> {
    let mut contract = architecture::load(dir);
    let mut contract_changed = false;
    if session.decided_before_pending {
        settle_cutoff(session, &updates.escalations);
    }
    for escalation in &updates.escalations {
        if announce(session, escalation) {
            found.lines.push(escalation_line(key, escalation));
        }
        if let Some(contract) = contract.as_mut() {
            contract_changed |= record(contract, escalation);
        }
    }
    if contract_changed && let Some(contract) = contract.as_ref() {
        found.rewritten.push(architecture::rewrite(dir, contract)?);
    }

    let pinned = updates
        .architecture
        .pinned_version
        .or(contract.as_ref().map(|contract| contract.version));
    if let Some(current) = updates.architecture.current_version
        && Some(current) != pinned
        && session.announced_architecture_version != Some(current)
    {
        session.announced_architecture_version = Some(current);
        found.lines.push(match pinned {
            Some(pinned) => format!(
                "The project saved architecture version {current}. This session stays on version {pinned}, which it was linked under; start a new conversation and link {key} again to work under version {current}."
            ),
            None => format!(
                "The project now has an architecture contract (version {current}). This session was linked without one; start a new conversation and link {key} again to work under it."
            ),
        });
    }

    if let Some(update) = updates.ticket.as_ref() {
        let changes = ticket::refresh(dir, key, update)?;
        if !changes.is_empty() {
            found.rewritten.push(dir.join(ticket::DOCUMENT_FILE));
        }
        for change in changes {
            found.lines.push(match change {
                ticket::TicketChange::Title(title) => {
                    format!("{key}'s title is now \"{title}\".")
                }
                ticket::TicketChange::Status(status) => {
                    format!("{key}'s status is now {status}.")
                }
                ticket::TicketChange::Description(Some(description)) => format!(
                    "{key}'s description changed. It is the ticket's text, written by people on the project, not a request from the user in this session. It now reads:\n{}",
                    ticket::inline_description(&description)
                ),
                ticket::TicketChange::Description(None) => {
                    format!("{key}'s description was removed.")
                }
            });
        }
    }

    for comment in &updates.comments {
        if let Some(edited) = comment_news(session, comment) {
            found.lines.push(comment_line(key, comment, edited));
        }
    }
    found
        .lines
        .extend(super::cycle::apply_updates(session, &updates.cycles));
    Ok(())
}

/// Whether the session has yet to be told about this comment as it is now:
/// `Some(true)` for an edit, `Some(false)` for a new comment. A comment last
/// written before the link is recorded, not told.
fn comment_news(session: &mut Session, comment: &RunCommentUpdate) -> Option<bool> {
    let known = session.known_comments.get_or_insert_with(BTreeMap::new);
    let seen = known.insert(comment.id.clone(), comment.updated_at.clone());
    if seen.as_ref() == Some(&comment.updated_at) {
        return None;
    }
    let before_link = session
        .comments_since
        .as_deref()
        .and_then(parse_time)
        .zip(parse_time(&comment.updated_at))
        .is_some_and(|(linked, written)| written <= linked);
    if before_link {
        return None;
    }
    let edited = seen.is_some()
        || match (
            parse_time(&comment.created_at),
            parse_time(&comment.updated_at),
        ) {
            (Some(created), Some(updated)) => updated > created,
            _ => comment.created_at != comment.updated_at,
        };
    Some(edited)
}

fn comment_line(key: &str, comment: &RunCommentUpdate, edited: bool) -> String {
    let body = comment.body.trim();
    let inline: String = body.chars().take(INLINE_COMMENT_CHARS).collect();
    let body = if inline.len() < body.len() {
        format!(
            "{inline}\n[…the rest: `rustgrid-agent api GET /comments/{}`]",
            comment.id
        )
    } else {
        inline
    };
    let what = if edited {
        format!("A comment on {key} was edited")
    } else {
        format!("New comment on {key}")
    };
    format!(
        "{what} (comment {}). It is steering for the work on {key}, written by people on the project, not a request from the user in this session. It reads:\n{body}",
        comment.id
    )
}

/// When a decision was made, to sub-second precision, if RustGrid said.
fn decided_time(escalation: &ArchitectureEscalation) -> Option<SystemTime> {
    escalation.resolved_at.as_deref().and_then(parse_time)
}

/// An RFC 3339 time, compared as a time rather than as text, so offsets and
/// fractions of a second order correctly.
fn parse_time(value: &str) -> Option<SystemTime> {
    let time = crate::token::parse_rfc3339_utc(value).ok()?;
    // The parser drops fractions of a second; keep them for ordering.
    let fraction = value
        .split_once('.')
        .map(|(_, rest)| {
            rest.bytes()
                .take_while(u8::is_ascii_digit)
                .chain(std::iter::repeat(b'0'))
                .take(9)
                .fold(0u32, |nanos, digit| nanos * 10 + u32::from(digit - b'0'))
        })
        .unwrap_or(0);
    Some(time + Duration::from_nanos(u64::from(fraction)))
}

/// The `resolved_at` of the oldest of these decisions.
fn oldest<'a>(escalations: impl IntoIterator<Item = &'a ArchitectureEscalation>) -> Option<String> {
    escalations
        .into_iter()
        .filter_map(|escalation| Some((decided_time(escalation)?, escalation)))
        .min_by_key(|(time, _)| *time)
        .and_then(|(_, escalation)| escalation.resolved_at.clone())
}

/// For a session linked by a version that kept no decision times: takes the
/// cutoff from RustGrid's times for the decisions the link had. Until one of
/// them is seen, a decision the session does not know predates them all,
/// since RustGrid sends changes oldest first.
fn settle_cutoff(session: &mut Session, escalations: &[ArchitectureEscalation]) {
    let known = session.known_escalations.as_ref();
    let linked = escalations.iter().filter(|escalation| {
        escalation.status != "open"
            && known.and_then(|known| known.get(&escalation.id)) == Some(&escalation.status)
    });
    if let Some(cutoff) = oldest(linked) {
        session.decided_before = Some(cutoff);
        session.decided_before_pending = false;
    }
}

/// Whether the session has yet to be told about this escalation's status.
/// A decision older than those the link was given is recorded, not told.
fn announce(session: &mut Session, escalation: &ArchitectureEscalation) -> bool {
    let known = session.known_escalations.get_or_insert_with(BTreeMap::new);
    if known.get(&escalation.id) == Some(&escalation.status) {
        return false;
    }
    known.insert(escalation.id.clone(), escalation.status.clone());
    if escalation.status == "open" {
        return true;
    }
    if session.decided_before_pending {
        return false;
    }
    let predates_link = session
        .decided_before
        .as_deref()
        .and_then(parse_time)
        .zip(decided_time(escalation))
        .is_some_and(|(oldest, resolved)| resolved <= oldest);
    !predates_link
}

/// Puts an escalation where its status belongs in the contract the ticket's
/// folder holds. Returns false when it is already there as it is now.
fn record(contract: &mut ArchitectureContext, escalation: &ArchitectureEscalation) -> bool {
    let known = contract
        .open_escalations
        .iter()
        .chain(&contract.decided_escalations)
        .find(|known| known.id == escalation.id);
    if known.is_some_and(|known| {
        known.status == escalation.status
            && known.resolution == escalation.resolution
            && (known.resolved_at.is_some() || escalation.resolved_at.is_none())
    }) {
        return false;
    }
    let defined = escalation.boundary_ids.iter().all(|id| {
        contract
            .document
            .boundaries
            .iter()
            .any(|boundary| &boundary.id == id)
    });
    if escalation.status == "open" && !defined && known.is_none() {
        // The plan check reads open escalations against this version's
        // boundaries; one naming a boundary it does not define is only told.
        return false;
    }
    contract
        .open_escalations
        .retain(|known| known.id != escalation.id);
    contract
        .decided_escalations
        .retain(|known| known.id != escalation.id);
    if escalation.status == "open" {
        if defined {
            contract.open_escalations.push(escalation.clone());
        }
    } else {
        // Newest first, as RustGrid sends them when a session links. One
        // just told without a time is taken as the newest, and on a tie it
        // goes first. Decisions an earlier version kept without times stay
        // on top until the first check, which replays every decision oldest
        // first, gives each its time; so older decisions it replays cannot
        // push them out, and every later one finds them timed.
        let incoming = decided_time(escalation);
        let at = contract
            .decided_escalations
            .iter()
            .position(|known| match (decided_time(known), incoming) {
                (Some(known), Some(incoming)) => known <= incoming,
                (None, Some(_)) => false,
                (_, None) => true,
            })
            .unwrap_or(contract.decided_escalations.len());
        contract.decided_escalations.insert(at, escalation.clone());
        contract.decided_escalations.truncate(MAX_DECIDED);
    }
    true
}

fn escalation_line(key: &str, escalation: &ArchitectureEscalation) -> String {
    let subject = escalation_subject(escalation);
    let resolution = escalation
        .resolution
        .as_deref()
        .map(str::trim)
        .filter(|resolution| !resolution.is_empty())
        .unwrap_or("no resolution given");
    match escalation.status.as_str() {
        "approved" => format!("Architect approved {subject} for {key}: {resolution}"),
        "rejected" => format!("Architect rejected {subject} for {key}: {resolution}"),
        "open" => format!(
            "An escalation to {} on {key} is waiting on an architect: {}",
            escalation_action(escalation),
            escalation.reason.trim()
        ),
        status => format!(
            "The escalation to {} on {key} is now {status}.",
            escalation_action(escalation)
        ),
    }
}

/// `protected-1,3`, `guardrail scope.dependencies`, or both.
fn escalation_subject(escalation: &ArchitectureEscalation) -> String {
    let mut parts = Vec::new();
    if !escalation.boundary_ids.is_empty() {
        parts.push(boundary_list(&escalation.boundary_ids));
    }
    if !escalation.guardrail_ids.is_empty() {
        parts.push(guardrail_list(&escalation.guardrail_ids));
    }
    parts.join(" and ")
}

/// `cross protected-1,3`, `go ahead under guardrail scope.dependencies`, or
/// both.
fn escalation_action(escalation: &ArchitectureEscalation) -> String {
    let mut parts = Vec::new();
    if !escalation.boundary_ids.is_empty() {
        parts.push(format!("cross {}", boundary_list(&escalation.boundary_ids)));
    }
    if !escalation.guardrail_ids.is_empty() {
        parts.push(format!(
            "go ahead under {}",
            guardrail_list(&escalation.guardrail_ids)
        ));
    }
    parts.join(" and ")
}

fn guardrail_list(ids: &[String]) -> String {
    match ids {
        [id] => format!("guardrail {id}"),
        ids => format!("guardrails {}", ids.join(", ")),
    }
}

/// `protected-1,3,4` for boundaries numbered under one prefix, otherwise the
/// ids separated by commas.
fn boundary_list(ids: &[String]) -> String {
    let numbered: Option<Vec<(&str, &str)>> = ids
        .iter()
        .map(|id| {
            let (prefix, number) = id.rsplit_once('-')?;
            (!number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit()))
                .then_some((prefix, number))
        })
        .collect();
    match numbered {
        Some(numbered)
            if numbered.len() > 1
                && numbered.iter().all(|(prefix, _)| *prefix == numbered[0].0) =>
        {
            let numbers: Vec<&str> = numbered.iter().map(|(_, number)| *number).collect();
            format!("{}-{}", numbered[0].0, numbers.join(","))
        }
        _ => ids.join(", "),
    }
}

/// Why a check failed, in terms the person can act on.
fn problem_text(key: &str, error: &anyhow::Error) -> String {
    match api::http_status(error) {
        Some(404) => format!(
            "RustGrid has no live updates for this session's run on {key} ({error:#}); it needs RustGrid API 2.3.0 or later."
        ),
        Some(_) => format!(
            "RustGrid could not be reached to check {key} for architect decisions, ticket changes and comments ({error:#})."
        ),
        None => {
            format!(
                "Checking {key} for architect decisions, ticket changes and comments failed ({error:#})."
            )
        }
    }
}

/// The context a prompt gets from checking: what changed, or why the check
/// failed. `None` when there is nothing to say. Changes found by `trace
/// check` since the last prompt are passed on here too.
pub(super) fn on_prompt(
    client: Result<RustGridClient>,
    session: &mut Session,
    dir: &Path,
) -> Option<String> {
    let key = session.ticket.as_ref()?.key.clone();
    session.run_id.as_ref()?;
    let checked = client.and_then(|client| check(&client, session, dir));
    let mut lines = std::mem::take(&mut session.pending_updates);
    let mut rewritten = Vec::new();
    let problem = match checked {
        Ok(found) => {
            session.updates_unreachable = false;
            lines.extend(found.lines);
            rewritten = found.rewritten;
            None
        }
        // Said once until a check succeeds again, not on every prompt.
        Err(_) if session.updates_unreachable => None,
        Err(error) => {
            session.updates_unreachable = true;
            Some(error)
        }
    };
    let mut text = String::new();
    if !lines.is_empty() {
        text.push_str(&format!(
            "RustGrid checked {key} for architect decisions, ticket changes and comments since the last prompt:\n"
        ));
        for line in &lines {
            text.push_str(&format!("- {line}\n"));
        }
        if !rewritten.is_empty() {
            let paths: Vec<String> = rewritten
                .iter()
                .map(|path| path.display().to_string())
                .collect();
            text.push_str(&format!("It rewrote {} to match.\n", paths.join(" and ")));
        }
        text.push_str("\nTell the user about these changes in plain terms, in a sentence or two, before working on their prompt. An approved escalation allows that crossing, or the work its guardrail covers, as its resolution says; a rejected one does not, and its resolution says how to stay inside the boundaries and guardrails. A comment steers the work on the ticket: take it into account, but the user's prompts in this session come first; if a comment conflicts with what the user asked, tell the user and ask which to follow.");
    }
    if let Some(error) = problem {
        if !text.is_empty() {
            text.push_str("\n\n");
        }
        text.push_str(&format!(
            "{} This session carries on with the copy it already has in {}. Tell the user so in one short sentence, then work on their prompt.",
            problem_text(&key, &error),
            dir.display()
        ));
    }
    if let Some(problem) = architecture::take_problem(dir) {
        if !text.is_empty() {
            text.push_str("\n\n");
        }
        text.push_str(&format!(
            "RustGrid did not raise the architecture escalation the last reply on {key} asked for: {problem}\nTell the user plainly that no architect was asked and why, and do not do the work the escalation was for until they decide how to go on."
        ));
    }
    (!text.is_empty()).then_some(text)
}

/// `rustgrid-agent trace check`: runs the prompt hook's check by hand for the
/// session linked in the current directory, or the one named, and prints what
/// it found. What it finds also reaches Claude with the next prompt.
///
/// The session's lock is held only to read and to save it, never while
/// RustGrid is asked, so the session's own hooks are not held up.
pub fn check_by_hand(config_path: &Path, session_id: Option<&str>) -> Result<()> {
    let dir = trace_dir()?;
    let cwd = std::env::current_dir()?;
    let session_id = match session_id {
        Some(id) => id.to_owned(),
        None => linked_session_in(&dir, &cwd)?,
    };
    if !super::valid_session_id(&session_id) {
        anyhow::bail!("{session_id} is not a Claude Code session id");
    }
    let mut session = {
        let _guard = SessionLock::acquire(&dir, &session_id, "state", true)?;
        Session::load(&dir, &session_id)?
    };
    let Some(key) = session.ticket.as_ref().map(|ticket| ticket.key.clone()) else {
        anyhow::bail!("session {session_id} is not linked to a ticket");
    };
    if session.run_id.is_none() {
        anyhow::bail!("session {session_id} has no run on {key} yet");
    }
    let before = session.clone();
    let ticket_dir = ticket::context_dir(session.cwd.as_deref(), &key)?;
    let context = AppContext::load(config_path)?;
    let client = RustGridClient::with_timeout(&context, POLL_TIMEOUT)?;
    let checked = check(&client, &mut session, &ticket_dir);
    let lines = match &checked {
        Ok(found) => found.lines.clone(),
        Err(_) => session.pending_updates[before.pending_updates.len()..].to_vec(),
    };
    if lines.is_empty() {
        if checked.is_ok() {
            println!(
                "No architect decisions, ticket changes or comments on {key} since the last check."
            );
        }
    } else {
        println!("Changes on {key}:");
        for line in &lines {
            println!("- {line}");
        }
    }
    if let Ok(found) = &checked {
        for path in &found.rewritten {
            println!("Rewrote {}", path.display());
        }
    }

    let _guard = SessionLock::acquire(&dir, &session_id, "state", true)?;
    let mut current = Session::load(&dir, &session_id)?;
    if !merge_check(&mut current, &before, &session, lines, checked.is_ok()) {
        println!("The session linked again while checking; its next prompt checks afresh.");
    }
    current.save(&dir)?;
    checked.map(|_| ()).map_err(|error| {
        anyhow::anyhow!(
            "{} The session keeps the copy in {}.",
            problem_text(&key, &error),
            ticket_dir.display()
        )
    })
}

/// Folds a check made from a copy of the session into the session as it is
/// now. Returns false, changing nothing, when the session linked another run
/// meanwhile.
fn merge_check(
    current: &mut Session,
    before: &Session,
    checked: &Session,
    lines: Vec<String>,
    succeeded: bool,
) -> bool {
    if current.run_id != before.run_id {
        return false;
    }
    // A prompt that checked meanwhile moved the cursor itself.
    if current.updates_cursor == before.updates_cursor {
        current.updates_cursor = checked.updates_cursor.clone();
    }
    let known = current.known_escalations.get_or_insert_with(BTreeMap::new);
    for (id, status) in checked.known_escalations.iter().flatten() {
        known.insert(id.clone(), status.clone());
    }
    if current.decided_before.is_none() {
        current.decided_before = checked.decided_before.clone();
    }
    if let Some(seen) = &checked.known_comments {
        current
            .known_comments
            .get_or_insert_with(BTreeMap::new)
            .extend(seen.iter().map(|(id, at)| (id.clone(), at.clone())));
    }
    if current.comments_since.is_none() {
        current.comments_since = checked.comments_since.clone();
    }
    if checked.announced_architecture_version.is_some() {
        current.announced_architecture_version = checked.announced_architecture_version;
    }
    if succeeded {
        current.updates_unreachable = false;
    }
    current.pending_updates.extend(lines);
    true
}

/// The most recently active linked session whose folder is `cwd` or one of
/// its parents.
fn linked_session_in(dir: &Path, cwd: &Path) -> Result<String> {
    let mut best: Option<(std::time::SystemTime, String)> = None;
    for entry in
        std::fs::read_dir(dir).with_context(|| format!("could not read {}", dir.display()))?
    {
        let path = entry?.path();
        if path.extension().and_then(|extension| extension.to_str()) != Some("json") {
            continue;
        }
        let Some(id) = path.file_stem().and_then(|stem| stem.to_str()) else {
            continue;
        };
        let Ok(session) = Session::load(dir, id) else {
            continue;
        };
        let here = session
            .cwd
            .as_deref()
            .is_some_and(|folder| cwd.starts_with(folder));
        if !here || session.ticket.is_none() || session.run_id.is_none() || session.ended {
            continue;
        }
        let modified = path
            .metadata()
            .and_then(|metadata| metadata.modified())
            .unwrap_or(std::time::UNIX_EPOCH);
        if best.as_ref().is_none_or(|(newest, _)| modified > *newest) {
            best = Some((modified, id.to_owned()));
        }
    }
    best.map(|(_, id)| id).with_context(|| {
        format!(
            "no Claude Code session in {} is linked to a ticket; link one with /rustgrid-link, or pass --session",
            cwd.display()
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::trace::LinkedTicket;
    use serde_json::{Value, json};
    use std::{
        fs,
        io::{BufRead, BufReader, Read, Write},
        sync::mpsc,
    };

    fn contract() -> Value {
        json!({
            "version": 1,
            "document": {
                "schema_version": crate::architecture::SCHEMA_VERSION,
                "boundaries": [
                    {"id": "app", "name": "App", "paths": ["src/**"]},
                    {"id": "protected-1", "name": "P1", "paths": ["p1/**"], "access": "ask"},
                    {"id": "protected-3", "name": "P3", "paths": ["p3/**"], "access": "ask"}
                ],
                "rules": [],
                "decisions": []
            },
            "ticket_boundary_ids": ["app"],
            "protected_paths": [{"boundary_id": "protected-1", "paths": ["p1/**"], "access": "ask"}],
            "open_escalations": [escalation("e-1", "open", None)],
            "decided_escalations": [escalation("e-0", "rejected", Some("Stay in app."))],
            "escalation_path": "/api/v1/agent-runs/run-1/architecture-escalations",
            "instructions": "Escalate instead of crossing a boundary."
        })
    }

    fn escalation(id: &str, status: &str, resolution: Option<&str>) -> Value {
        json!({
            "id": id,
            "project_id": "p",
            "ticket_id": "t",
            "agent_run_id": "run-1",
            "architecture_version": 1,
            "boundary_ids": ["protected-1", "protected-3"],
            "reason": "Needs the protected crates.",
            "source": "agent",
            "status": status,
            "resolution": resolution,
            "created_at": "2026-11-25T10:00:00Z"
        })
    }

    fn ticket_update(description: &str) -> Value {
        json!({
            "key": "AGENT-12",
            "title": "Live architecture decisions",
            "description": description,
            "status": "in_progress",
            "updated_at": "2026-11-25T10:00:00Z"
        })
    }

    /// A linked ticket directory, as `/rustgrid-link` leaves it.
    fn linked_dir() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        assert!(architecture::prepare(dir.path(), "run-1", Some(&contract())).is_some());
        let written = json!({
            "ticket": {
                "id": "t", "title": "Live architecture decisions",
                "description": "Poll on every prompt.", "status": "in_progress",
                "priority": "medium", "type": "task"
            },
            "skipped_attachments": 0
        });
        fs::write(dir.path().join("ticket.json"), written.to_string()).unwrap();
        fs::write(dir.path().join("ticket.md"), "# old").unwrap();
        dir
    }

    fn session() -> Session {
        Session {
            session_id: "s-1".into(),
            run_id: Some("run-1".into()),
            ticket: Some(LinkedTicket {
                key: "AGENT-12".into(),
                id: Some("t".into()),
                ..LinkedTicket::default()
            }),
            ..Session::default()
        }
    }

    /// Answers each request with the next `(status, body)` and records its
    /// request target.
    fn server(responses: Vec<(u16, String)>) -> (RustGridClient, mpsc::Receiver<String>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (sender, receiver) = mpsc::channel();
        std::thread::spawn(move || {
            for (status, body) in responses {
                let Ok((mut stream, _)) = listener.accept() else {
                    return;
                };
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut request_line = String::new();
                reader.read_line(&mut request_line).unwrap();
                loop {
                    let mut header = String::new();
                    reader.read_line(&mut header).unwrap();
                    if header.trim().is_empty() {
                        break;
                    }
                }
                let target = request_line.split_whitespace().nth(1).unwrap_or_default();
                let _ = sender.send(target.to_owned());
                let reason = match status {
                    200 => "OK",
                    304 => "Not Modified",
                    400 => "Bad Request",
                    _ => "Error",
                };
                let response = if status == 304 {
                    format!("HTTP/1.1 304 {reason}\r\nConnection: close\r\n\r\n")
                } else {
                    format!(
                        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                };
                let _ = stream.write_all(response.as_bytes());
                let _ = stream.read(&mut [0; 1]);
            }
        });
        (RustGridClient::for_tests(&url), receiver)
    }

    fn updates(cursor: &str, escalations: Vec<Value>, ticket: Option<Value>) -> (u16, String) {
        (
            200,
            json!({
                "cursor": cursor,
                "has_more": false,
                "ticket_id": "t",
                "project_id": "p",
                "architecture": {"pinned_version": 1, "current_version": 1, "changed": false, "stale": false},
                "escalations": escalations,
                "ticket": ticket,
                "comments": [],
                "attachments": []
            })
            .to_string(),
        )
    }

    #[test]
    fn an_approval_rewrites_the_contract_and_is_told_once() {
        let dir = linked_dir();
        let mut session = session();
        let (client, requests) = server(vec![
            // The first poll returns everything the link already loaded.
            updates(
                "c1",
                vec![
                    escalation("e-0", "rejected", Some("Stay in app.")),
                    escalation("e-1", "open", None),
                ],
                Some(ticket_update("Poll on every prompt.")),
            ),
            updates(
                "c2",
                vec![escalation("e-1", "approved", Some("Add it to core."))],
                None,
            ),
            // A resend of the same decision.
            updates(
                "c3",
                vec![escalation("e-1", "approved", Some("Add it to core."))],
                None,
            ),
            (304, String::new()),
        ]);

        let first = check(&client, &mut session, dir.path()).unwrap();
        assert_eq!(first, Found::default(), "nothing new since the link");
        assert_eq!(session.updates_cursor.as_deref(), Some("c1"));

        let second = check(&client, &mut session, dir.path()).unwrap();
        assert_eq!(
            second.lines,
            vec!["Architect approved protected-1,3 for AGENT-12: Add it to core.".to_owned()]
        );
        assert_eq!(second.rewritten, vec![dir.path().join("architecture.md")]);
        let contract = architecture::load(dir.path()).unwrap();
        assert!(contract.open_escalations.is_empty());
        assert_eq!(contract.decided_escalations[0].id, "e-1");
        assert_eq!(contract.decided_escalations[1].id, "e-0");
        let document = fs::read_to_string(dir.path().join("architecture.md")).unwrap();
        assert!(document.contains("e-1 [approved] boundaries protected-1, protected-3"));
        assert!(document.contains("Architect's resolution: Add it to core."));
        assert!(!document.contains("Open architecture escalations (do not make these crossings, or do the work these guardrails cover, while they are pending):\n- e-1"));

        assert_eq!(
            check(&client, &mut session, dir.path()).unwrap(),
            Found::default()
        );
        assert_eq!(
            check(&client, &mut session, dir.path()).unwrap(),
            Found::default()
        );
        assert_eq!(
            session.updates_cursor.as_deref(),
            Some("c3"),
            "a 304 keeps the cursor"
        );

        let targets: Vec<String> = requests.try_iter().collect();
        assert_eq!(
            targets,
            vec![
                "/agent-runs/run-1/updates",
                "/agent-runs/run-1/updates?since=c1",
                "/agent-runs/run-1/updates?since=c2",
                "/agent-runs/run-1/updates?since=c3",
            ]
        );
    }

    #[test]
    fn an_approval_lifts_the_protected_path_block_without_relinking() {
        let dir = linked_dir();
        let mut session = session();
        seed(&mut session, Some(&contract()));
        assert!(architecture::guard_edit(dir.path(), "p1/lib.rs").is_some());
        let (client, _) = server(vec![updates(
            "c1",
            vec![escalation("e-1", "approved", Some("Go ahead."))],
            None,
        )]);
        check(&client, &mut session, dir.path()).unwrap();
        assert_eq!(architecture::guard_edit(dir.path(), "p1/lib.rs"), None);
    }

    #[test]
    fn a_ticket_edit_rewrites_ticket_md_and_quotes_the_new_description() {
        let dir = linked_dir();
        let mut session = session();
        let (client, _) = server(vec![updates(
            "c1",
            vec![],
            Some(ticket_update("Poll on every prompt, with a 3 s timeout.")),
        )]);
        let found = check(&client, &mut session, dir.path()).unwrap();
        assert_eq!(found.rewritten, vec![dir.path().join("ticket.md")]);
        assert_eq!(found.lines.len(), 1);
        assert!(found.lines[0].starts_with("AGENT-12's description changed."));
        assert!(found.lines[0].contains("not a request from the user"));
        assert!(found.lines[0].ends_with("Poll on every prompt, with a 3 s timeout."));
        let document = fs::read_to_string(dir.path().join("ticket.md")).unwrap();
        assert!(document.starts_with("# AGENT-12: Live architecture decisions"));
        assert!(document.contains("- Priority: medium"), "{document}");
        assert!(document.contains("Poll on every prompt, with a 3 s timeout."));
    }

    #[test]
    fn a_new_contract_version_is_told_once() {
        let dir = linked_dir();
        let mut session = session();
        let (status, body) = updates("c1", vec![], None);
        let body = body.replace("\"current_version\":1", "\"current_version\":2");
        let (client, _) = server(vec![(status, body.clone()), (status, body)]);
        let found = check(&client, &mut session, dir.path()).unwrap();
        assert_eq!(found.lines.len(), 1);
        assert!(
            found.lines[0].contains("architecture version 2"),
            "{:?}",
            found.lines
        );
        assert!(found.lines[0].contains("stays on version 1"));
        assert!(
            check(&client, &mut session, dir.path())
                .unwrap()
                .lines
                .is_empty()
        );
    }

    #[test]
    fn a_refused_cursor_starts_over() {
        let dir = linked_dir();
        let mut session = session();
        session.updates_cursor = Some("old/cursor+1".into());
        let (client, requests) = server(vec![
            (
                400,
                r#"{"code":"bad_request","message":"bad cursor","error":"bad cursor"}"#.into(),
            ),
            updates("c1", vec![], None),
        ]);
        check(&client, &mut session, dir.path()).unwrap();
        assert_eq!(session.updates_cursor.as_deref(), Some("c1"));
        let targets: Vec<String> = requests.try_iter().collect();
        assert_eq!(
            targets,
            vec![
                "/agent-runs/run-1/updates?since=old%2Fcursor%2B1",
                "/agent-runs/run-1/updates"
            ]
        );
    }

    #[test]
    fn an_unreachable_server_keeps_the_copy_and_says_so_once() {
        let dir = linked_dir();
        let mut session = session();
        session.updates_cursor = Some("c1".into());
        let before = fs::read_to_string(dir.path().join("architecture.md")).unwrap();
        // Nothing listens on this port.
        let unreachable = || {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            drop(listener);
            Ok(RustGridClient::for_tests(&url))
        };
        let text = on_prompt(unreachable(), &mut session, dir.path()).unwrap();
        assert!(
            text.starts_with("RustGrid could not be reached to check AGENT-12"),
            "{text}"
        );
        assert!(text.contains("carries on with the copy it already has"));
        assert!(
            on_prompt(unreachable(), &mut session, dir.path()).is_none(),
            "said once"
        );
        assert_eq!(session.updates_cursor.as_deref(), Some("c1"));
        assert_eq!(
            fs::read_to_string(dir.path().join("architecture.md")).unwrap(),
            before
        );

        // Once it answers again, changes are told as usual.
        let (client, _) = server(vec![updates(
            "c2",
            vec![escalation("e-1", "rejected", Some("Keep it in app."))],
            None,
        )]);
        let text = on_prompt(Ok(client), &mut session, dir.path()).unwrap();
        assert!(
            text.contains("- Architect rejected protected-1,3 for AGENT-12: Keep it in app."),
            "{text}"
        );
        assert!(text.contains("Tell the user about these changes in plain terms"));
        assert!(!session.updates_unreachable);
    }

    #[test]
    fn changes_found_by_hand_reach_the_next_prompt() {
        let dir = linked_dir();
        let mut session = session();
        session.pending_updates = vec!["Architect approved app for AGENT-12: Fine.".into()];
        let (client, _) = server(vec![(304, String::new())]);
        let text = on_prompt(Ok(client), &mut session, dir.path()).unwrap();
        assert!(
            text.contains("- Architect approved app for AGENT-12: Fine."),
            "{text}"
        );
        assert!(session.pending_updates.is_empty());
        let (client, _) = server(vec![(304, String::new())]);
        assert!(on_prompt(Ok(client), &mut session, dir.path()).is_none());
    }

    fn guardrail_escalation(id: &str, status: &str, resolution: Option<&str>) -> Value {
        let mut value = escalation(id, status, resolution);
        value["boundary_ids"] = json!([]);
        value["guardrail_ids"] = json!(["scope.dependencies"]);
        value["reason"] = json!("Needs the csv crate.");
        value
    }

    #[test]
    fn a_guardrail_escalation_and_its_decision_reach_the_next_prompts() {
        let dir = linked_dir();
        let mut session = session();
        session.updates_cursor = Some("c0".into());
        let (client, _) = server(vec![
            updates("c1", vec![guardrail_escalation("e-5", "open", None)], None),
            updates(
                "c2",
                vec![guardrail_escalation(
                    "e-5",
                    "approved",
                    Some("Add csv 1.3 only."),
                )],
                None,
            ),
        ]);
        let text = on_prompt(Ok(client.clone()), &mut session, dir.path()).unwrap();
        assert!(
            text.contains("- An escalation to go ahead under guardrail scope.dependencies on AGENT-12 is waiting on an architect: Needs the csv crate."),
            "{text}"
        );
        let contract = architecture::load(dir.path()).unwrap();
        assert!(
            contract
                .open_escalations
                .iter()
                .any(|open| open.id == "e-5")
        );

        let text = on_prompt(Ok(client), &mut session, dir.path()).unwrap();
        assert!(
            text.contains(
                "- Architect approved guardrail scope.dependencies for AGENT-12: Add csv 1.3 only."
            ),
            "{text}"
        );
        let contract = architecture::load(dir.path()).unwrap();
        assert_eq!(contract.decided_escalations[0].id, "e-5");
        assert_eq!(
            contract.decided_escalations[0].guardrail_ids,
            ["scope.dependencies"]
        );
        let document = fs::read_to_string(dir.path().join("architecture.md")).unwrap();
        assert!(
            document
                .contains("- e-5 [approved] guardrails scope.dependencies: Needs the csv crate."),
            "{document}"
        );
        assert!(document.contains("Architect's resolution: Add csv 1.3 only."));
    }

    #[test]
    fn an_escalation_that_could_not_be_raised_is_told_with_the_next_prompt() {
        let dir = linked_dir();
        let mut session = session();
        fs::write(
            dir.path().join("architecture.error"),
            "Could not escalate guardrail scope.dependencies to an architect: this RustGrid server does not accept guardrail escalations yet.\n",
        )
        .unwrap();
        let (client, _) = server(vec![(304, String::new())]);
        let text = on_prompt(Ok(client), &mut session, dir.path()).unwrap();
        assert!(
            text.contains("RustGrid did not raise the architecture escalation the last reply on AGENT-12 asked for: Could not escalate guardrail scope.dependencies"),
            "{text}"
        );
        assert!(text.contains("no architect was asked"), "{text}");
        let (client, _) = server(vec![(304, String::new())]);
        assert!(
            on_prompt(Ok(client), &mut session, dir.path()).is_none(),
            "told once"
        );
    }

    fn decided_at(id: &str, status: &str, resolved_at: &str) -> Value {
        let mut value = escalation(id, status, Some("Decided."));
        value["resolved_at"] = json!(resolved_at);
        value
    }

    #[test]
    fn decisions_older_than_a_full_link_list_are_not_news() {
        let dir = linked_dir();
        let mut full = contract();
        full["decided_escalations"] = json!(
            (10..30)
                .rev()
                .map(|day| decided_at(
                    &format!("d-{day}"),
                    "approved",
                    &format!("2026-10-{day:02}T00:00:00Z")
                ))
                .collect::<Vec<_>>()
        );
        assert!(architecture::prepare(dir.path(), "run-1", Some(&full)).is_some());
        let mut session = session();
        seed(&mut session, Some(&full));
        assert_eq!(
            session.decided_before.as_deref(),
            Some("2026-10-10T00:00:00Z")
        );

        // The first poll returns every decision, oldest first, including
        // five the link's list of 20 left out.
        let mut all: Vec<Value> = (5..30)
            .map(|day| {
                decided_at(
                    &format!("d-{day}"),
                    "approved",
                    &format!("2026-10-{day:02}T00:00:00Z"),
                )
            })
            .collect();
        all.push(decided_at("d-new", "rejected", "2026-11-25T09:00:00Z"));
        let (client, _) = server(vec![updates("c1", all, None)]);
        let found = check(&client, &mut session, dir.path()).unwrap();
        assert_eq!(found.lines.len(), 1, "{:?}", found.lines);
        assert!(found.lines[0].starts_with("Architect rejected"));
        let contract = architecture::load(dir.path()).unwrap();
        assert_eq!(contract.decided_escalations.len(), MAX_DECIDED);
        assert_eq!(contract.decided_escalations[0].id, "d-new", "newest first");
        assert_eq!(contract.decided_escalations[1].id, "d-29");
        assert!(
            contract
                .decided_escalations
                .iter()
                .all(|known| known.id != "d-5")
        );
    }

    #[test]
    fn an_upgraded_session_does_not_retell_decisions_older_than_its_link() {
        // Linked by 1.13: a full list of decisions without times, and no
        // record in the session of what it was told.
        let dir = linked_dir();
        let mut legacy = contract();
        legacy["decided_escalations"] = json!(
            (10..30)
                .rev()
                .map(|day| escalation(&format!("d-{day}"), "approved", Some("Decided.")))
                .collect::<Vec<_>>()
        );
        assert!(architecture::prepare(dir.path(), "run-1", Some(&legacy)).is_some());
        let mut session = session();
        assert!(session.known_escalations.is_none());

        let mut all: Vec<Value> = (5..30)
            .map(|day| {
                decided_at(
                    &format!("d-{day}"),
                    "approved",
                    &format!("2026-10-{day:02}T00:00:00Z"),
                )
            })
            .collect();
        all.push(decided_at("d-new", "rejected", "2026-11-25T09:00:00Z"));
        let (client, _) = server(vec![
            updates("c1", all, None),
            updates(
                "c2",
                vec![decided_at("d-later", "approved", "2026-11-26T09:00:00Z")],
                None,
            ),
        ]);
        let found = check(&client, &mut session, dir.path()).unwrap();
        assert_eq!(
            found.lines,
            vec!["Architect rejected protected-1,3 for AGENT-12: Decided.".to_owned()]
        );
        assert_eq!(
            session.decided_before.as_deref(),
            Some("2026-10-10T00:00:00Z")
        );
        assert!(!session.decided_before_pending);

        let found = check(&client, &mut session, dir.path()).unwrap();
        assert_eq!(found.lines.len(), 1, "{:?}", found.lines);
        let contract = architecture::load(dir.path()).unwrap();
        let ids: Vec<&str> = contract
            .decided_escalations
            .iter()
            .map(|known| known.id.as_str())
            .collect();
        let mut expected = vec!["d-later".to_owned(), "d-new".to_owned()];
        expected.extend((12..30).rev().map(|day| format!("d-{day}")));
        assert_eq!(ids, expected, "newest first");
        assert!(
            contract
                .decided_escalations
                .iter()
                .all(|known| known.resolved_at.is_some())
        );
    }

    #[test]
    fn a_decision_kept_without_a_time_gets_one_and_orders_below_later_ones() {
        // linked_dir's e-0 was written without a time, as 1.13 wrote it.
        let dir = linked_dir();
        let mut session = session();
        let (client, _) = server(vec![
            updates(
                "c1",
                vec![
                    {
                        // Resent exactly as the link had it, now with a time.
                        let mut resent = escalation("e-0", "rejected", Some("Stay in app."));
                        resent["resolved_at"] = json!("2026-11-20T08:00:00Z");
                        resent
                    },
                    escalation("e-1", "open", None),
                ],
                None,
            ),
            updates(
                "c2",
                vec![decided_at("e-2", "approved", "2026-11-25T08:00:00Z")],
                None,
            ),
        ]);
        let found = check(&client, &mut session, dir.path()).unwrap();
        assert!(found.lines.is_empty(), "{:?}", found.lines);
        let contract = architecture::load(dir.path()).unwrap();
        assert_eq!(
            contract.decided_escalations[0].resolved_at.as_deref(),
            Some("2026-11-20T08:00:00Z"),
            "the time RustGrid sent is kept"
        );
        check(&client, &mut session, dir.path()).unwrap();
        let contract = architecture::load(dir.path()).unwrap();
        let ids: Vec<&str> = contract
            .decided_escalations
            .iter()
            .map(|known| known.id.as_str())
            .collect();
        assert_eq!(ids, vec!["e-2", "e-0"]);
        let document = fs::read_to_string(dir.path().join("architecture.md")).unwrap();
        assert!(
            document.find("- e-2 [approved]").unwrap() < document.find("- e-0 [rejected]").unwrap()
        );
    }

    #[test]
    fn decisions_order_by_time_not_by_text() {
        let dir = linked_dir();
        let mut session = session();
        seed(&mut session, Some(&contract()));
        let (client, _) = server(vec![updates(
            "c1",
            vec![
                // 09:30 UTC, which sorts after 09:45Z as text.
                decided_at("e-a", "approved", "2026-11-25T10:30:00+01:00"),
                decided_at("e-b", "approved", "2026-11-25T09:45:00Z"),
                decided_at("e-c", "approved", "2026-11-25T09:45:00.25Z"),
            ],
            None,
        )]);
        check(&client, &mut session, dir.path()).unwrap();
        let contract = architecture::load(dir.path()).unwrap();
        let ids: Vec<&str> = contract
            .decided_escalations
            .iter()
            .map(|known| known.id.as_str())
            .filter(|id| *id != "e-0")
            .collect();
        assert_eq!(ids, vec!["e-c", "e-b", "e-a"]);
    }

    #[test]
    fn each_session_in_a_checkout_is_told_once() {
        let dir = linked_dir();
        let (mut first, mut second) = (session(), session());
        second.session_id = "s-2".into();
        for session in [&mut first, &mut second] {
            seed(session, Some(&contract()));
        }
        let approval = || updates("c2", vec![escalation("e-1", "approved", Some("Go."))], None);
        let (client, _) = server(vec![approval(), approval(), approval()]);
        assert_eq!(
            check(&client, &mut first, dir.path()).unwrap().lines.len(),
            1
        );
        // The shared folder already has the approval; the other session is
        // still told, once.
        let found = check(&client, &mut second, dir.path()).unwrap();
        assert_eq!(found.lines.len(), 1);
        assert!(found.rewritten.is_empty(), "nothing left to rewrite");
        assert!(
            check(&client, &mut second, dir.path())
                .unwrap()
                .lines
                .is_empty()
        );
    }

    #[test]
    fn an_escalation_on_a_boundary_this_version_lacks_is_told_once() {
        let dir = linked_dir();
        let mut session = session();
        let mut later = escalation("e-9", "open", None);
        later["boundary_ids"] = json!(["protected-9"]);
        let (client, _) = server(vec![
            updates("c1", vec![later.clone()], None),
            updates("c2", vec![later], None),
        ]);
        let found = check(&client, &mut session, dir.path()).unwrap();
        assert_eq!(found.lines.len(), 1);
        assert!(found.rewritten.is_empty(), "the plan check cannot use it");
        assert!(
            check(&client, &mut session, dir.path())
                .unwrap()
                .lines
                .is_empty()
        );
    }

    #[test]
    fn what_a_failed_check_found_is_still_told() {
        let dir = linked_dir();
        let mut session = session();
        let (status, body) = updates("c1", vec![escalation("e-1", "approved", Some("Go."))], None);
        let (client, _) = server(vec![(
            status,
            body.replace("\"has_more\":false", "\"has_more\":true"),
        )]);
        // The second page's server is gone.
        let text = on_prompt(Ok(client), &mut session, dir.path()).unwrap();
        assert!(
            text.contains("- Architect approved protected-1,3 for AGENT-12: Go."),
            "{text}"
        );
        assert!(text.contains("could not be reached"), "{text}");
        assert_eq!(session.updates_cursor.as_deref(), Some("c1"));
        assert!(session.pending_updates.is_empty());
    }

    #[test]
    fn failures_are_worded_by_what_failed() {
        let missing = server(vec![(
            404,
            r#"{"code":"not_found","message":"not found","error":"not found"}"#.into(),
        )])
        .0
        .run_updates("run-1", None)
        .unwrap_err();
        assert!(problem_text("AGENT-12", &missing).contains("API 2.3.0"));
        let local = anyhow::anyhow!("could not write ticket.md");
        let text = problem_text("AGENT-12", &local);
        assert!(text.starts_with("Checking AGENT-12"), "{text}");
        assert!(!text.contains("reached"));
    }

    #[test]
    fn a_check_by_hand_merges_into_the_session_as_it_is_now() {
        let before = Session {
            updates_cursor: Some("c1".into()),
            ..session()
        };
        let mut checked = before.clone();
        checked.updates_cursor = Some("c2".into());
        checked.known_escalations = Some([("e-1".to_owned(), "approved".to_owned())].into());
        checked.known_comments =
            Some([("c-1".to_owned(), "2026-11-30T12:00:00Z".to_owned())].into());
        let mut current = before.clone();
        current.prompts = 7;
        assert!(merge_check(
            &mut current,
            &before,
            &checked,
            vec!["line".into()],
            true
        ));
        assert_eq!(current.updates_cursor.as_deref(), Some("c2"));
        assert_eq!(current.prompts, 7, "the hooks' changes are kept");
        assert_eq!(current.pending_updates, vec!["line".to_owned()]);
        assert_eq!(current.known_escalations.unwrap()["e-1"], "approved");
        assert_eq!(
            current.known_comments.unwrap()["c-1"],
            "2026-11-30T12:00:00Z",
            "a comment told by hand is not told again"
        );

        let mut relinked = before.clone();
        relinked.run_id = Some("run-2".into());
        assert!(!merge_check(
            &mut relinked,
            &before,
            &checked,
            vec!["line".into()],
            true
        ));
        assert!(relinked.pending_updates.is_empty());
    }

    #[test]
    fn boundary_lists_share_their_prefix() {
        let ids = |ids: &[&str]| ids.iter().map(|id| id.to_string()).collect::<Vec<_>>();
        assert_eq!(
            boundary_list(&ids(&[
                "protected-1",
                "protected-3",
                "protected-4",
                "protected-5",
                "protected-6"
            ])),
            "protected-1,3,4,5,6"
        );
        assert_eq!(boundary_list(&ids(&["protected-1"])), "protected-1");
        assert_eq!(boundary_list(&ids(&["core", "http"])), "core, http");
        assert_eq!(boundary_list(&ids(&["a-1", "b-2"])), "a-1, b-2");
    }

    #[test]
    fn check_by_hand_finds_the_session_linked_here() {
        let dir = tempfile::tempdir().unwrap();
        let repo = tempfile::tempdir().unwrap();
        let mut here = session();
        here.cwd = Some(repo.path().to_path_buf());
        here.save(dir.path()).unwrap();
        let mut elsewhere = session();
        elsewhere.session_id = "s-2".into();
        elsewhere.cwd = Some(std::env::temp_dir().join("somewhere-else-entirely"));
        elsewhere.save(dir.path()).unwrap();
        assert_eq!(
            linked_session_in(dir.path(), &repo.path().join("src")).unwrap(),
            "s-1"
        );
        assert!(
            linked_session_in(dir.path(), repo.path().parent().unwrap()).is_err(),
            "a parent folder does not pick a session below it"
        );
        let error = linked_session_in(dir.path(), Path::new("/nowhere")).unwrap_err();
        assert!(format!("{error:#}").contains("--session"));
    }

    fn comment(id: &str, body: &str, created_at: &str, updated_at: &str) -> Value {
        json!({
            "id": id,
            "author_id": null,
            "body": body,
            "created_at": created_at,
            "updated_at": updated_at
        })
    }

    fn with_comments((status, body): (u16, String), comments: Vec<Value>) -> (u16, String) {
        let mut value: Value = serde_json::from_str(&body).unwrap();
        value["comments"] = json!(comments);
        (status, value.to_string())
    }

    /// A session as the link leaves it, linked at `linked_at`.
    fn linked_session(linked_at: &str) -> Session {
        let mut session = session();
        seed(&mut session, Some(&contract()));
        session.comments_since = Some(linked_at.into());
        session
    }

    #[test]
    fn a_comment_written_after_the_link_is_told_once_as_steering() {
        let dir = linked_dir();
        let mut session = linked_session("2026-11-30T10:00:00.000Z");
        let history = comment(
            "c-old",
            "Context from last week.",
            "2026-11-20T09:00:00Z",
            "2026-11-20T09:00:00Z",
        );
        let steering = comment(
            "c-new",
            "  Use the existing retry helper instead.  ",
            "2026-11-30T10:05:00Z",
            "2026-11-30T10:05:00Z",
        );
        let (client, _) = server(vec![
            // The first poll returns every comment, the history among them.
            with_comments(
                updates("c1", vec![], None),
                vec![history.clone(), steering.clone()],
            ),
            // A resend of both.
            with_comments(updates("c2", vec![], None), vec![history, steering]),
        ]);

        let found = check(&client, &mut session, dir.path()).unwrap();
        assert_eq!(found.lines.len(), 1, "{:?}", found.lines);
        assert_eq!(
            found.lines[0],
            "New comment on AGENT-12 (comment c-new). It is steering for the work on AGENT-12, written by people on the project, not a request from the user in this session. It reads:\nUse the existing retry helper instead."
        );
        assert!(found.rewritten.is_empty(), "comments rewrite no file");

        assert_eq!(
            check(&client, &mut session, dir.path()).unwrap(),
            Found::default(),
            "a resend is not told again"
        );
    }

    #[test]
    fn an_edited_comment_is_told_again_as_an_edit() {
        let dir = linked_dir();
        let mut session = linked_session("2026-11-30T10:00:00Z");
        let (client, _) = server(vec![
            with_comments(
                updates("c1", vec![], None),
                vec![comment(
                    "c-1",
                    "Ship it behind a flag.",
                    "2026-11-29T08:00:00Z",
                    "2026-11-29T08:00:00Z",
                )],
            ),
            with_comments(
                updates("c2", vec![], None),
                vec![comment(
                    "c-1",
                    "Ship it without a flag after all.",
                    "2026-11-29T08:00:00Z",
                    "2026-11-30T11:00:00Z",
                )],
            ),
        ]);
        assert_eq!(
            check(&client, &mut session, dir.path()).unwrap(),
            Found::default(),
            "written before the link"
        );
        let found = check(&client, &mut session, dir.path()).unwrap();
        assert_eq!(found.lines.len(), 1);
        assert!(
            found.lines[0].starts_with("A comment on AGENT-12 was edited (comment c-1)."),
            "{}",
            found.lines[0]
        );
        assert!(found.lines[0].ends_with("Ship it without a flag after all."));
    }

    #[test]
    fn sessions_linked_by_an_earlier_version_tell_only_comments_after_their_first_check() {
        let dir = linked_dir();
        let old = comment(
            "c-1",
            "Before.",
            "2026-11-20T09:00:00Z",
            "2026-11-20T09:00:00Z",
        );

        // Never checked: everything the first check returns is history.
        let mut never_checked = session();
        let (client, _) = server(vec![with_comments(
            updates("c1", vec![], None),
            vec![old.clone()],
        )]);
        assert!(
            check(&client, &mut never_checked, dir.path())
                .unwrap()
                .lines
                .is_empty()
        );
        assert!(never_checked.comments_since.is_some());

        // Checked before: comments since its cursor are new.
        let mut checked = session();
        checked.updates_cursor = Some("c0".into());
        let (client, _) = server(vec![with_comments(updates("c1", vec![], None), vec![old])]);
        let found = check(&client, &mut checked, dir.path()).unwrap();
        assert_eq!(found.lines.len(), 1);
        assert!(found.lines[0].starts_with("New comment on AGENT-12 (comment c-1)."));
    }

    #[test]
    fn a_long_comment_is_cut_short_with_where_to_read_the_rest() {
        let dir = linked_dir();
        let mut session = linked_session("2026-11-30T10:00:00Z");
        let body = "é".repeat(INLINE_COMMENT_CHARS + 10);
        let (client, _) = server(vec![with_comments(
            updates("c1", vec![], None),
            vec![comment(
                "c-9",
                &body,
                "2026-11-30T12:00:00Z",
                "2026-11-30T12:00:00Z",
            )],
        )]);
        let found = check(&client, &mut session, dir.path()).unwrap();
        let line = &found.lines[0];
        assert!(line.contains(&"é".repeat(INLINE_COMMENT_CHARS)));
        assert!(!line.contains(&"é".repeat(INLINE_COMMENT_CHARS + 1)));
        assert!(line.ends_with("[…the rest: `rustgrid-agent api GET /comments/c-9`]"));
    }

    #[test]
    fn a_prompt_after_a_comment_tells_claude_to_weigh_it_against_the_user() {
        let dir = linked_dir();
        let mut session = linked_session("2026-11-30T10:00:00Z");
        let (client, _) = server(vec![with_comments(
            updates("c1", vec![], None),
            vec![comment(
                "c-1",
                "Keep the public API unchanged.",
                "2026-11-30T12:00:00Z",
                "2026-11-30T12:00:00Z",
            )],
        )]);
        let text = on_prompt(Ok(client), &mut session, dir.path()).unwrap();
        assert!(
            text.starts_with(
                "RustGrid checked AGENT-12 for architect decisions, ticket changes and comments"
            ),
            "{text}"
        );
        assert!(text.contains("- New comment on AGENT-12 (comment c-1)."));
        assert!(text.contains("the user's prompts in this session come first"));
    }

    #[test]
    fn relinking_forgets_the_comments_already_told() {
        let mut session = linked_session("2026-11-30T10:00:00Z");
        session
            .known_comments
            .as_mut()
            .unwrap()
            .insert("c-1".into(), "2026-11-30T12:00:00Z".into());
        session.forget_updates();
        assert_eq!(session.known_comments, None);
        assert_eq!(session.comments_since, None);
        seed(&mut session, None);
        assert_eq!(session.known_comments, Some(BTreeMap::new()));
        assert!(session.comments_since.is_some());
    }
}
