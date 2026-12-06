use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, HashSet};

pub const SCHEMA_VERSION: &str = "rustgrid.architecture.v1";
const MAX_CONTEXT_BYTES: usize = 256 * 1024;
const MAX_ESCALATION_TEXT: usize = 8_000;

/// Architecture contract delivered in the run manifest (`AgentArchitectureContext`).
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ArchitectureContext {
    pub version: i32,
    pub document: ArchitectureDocument,
    #[serde(default)]
    pub ticket_boundary_ids: Vec<String>,
    #[serde(default)]
    pub open_escalations: Vec<ArchitectureEscalation>,
    /// The ticket's approved and rejected escalations with the architect's
    /// resolution, newest first. An approved one lets this run make the
    /// crossing it names; a rejected one's resolution is the guidance for
    /// staying inside the boundaries. Older servers do not send it.
    #[serde(default)]
    pub decided_escalations: Vec<ArchitectureEscalation>,
    /// Guardrails at `block` or `ask`; guardrails that are off are left out.
    #[serde(default)]
    pub guardrails: Vec<ArchitectureGuardrail>,
    /// Boundaries whose paths are read-only or need an architect.
    #[serde(default)]
    pub protected_paths: Vec<ArchitectureProtectedPaths>,
    pub escalation_path: String,
    #[serde(default)]
    pub instructions: String,
}

/// `AgentArchitectureGuardrail`: a guardrail the agent must follow.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ArchitectureGuardrail {
    pub id: String,
    #[serde(default)]
    pub group: String,
    pub statement: String,
    #[serde(default)]
    pub description: Option<String>,
    /// `block` or `ask`.
    pub level: String,
    #[serde(default)]
    pub locked: bool,
}

/// `AgentArchitectureProtectedPaths`: paths of a protected boundary.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ArchitectureProtectedPaths {
    pub boundary_id: String,
    #[serde(default)]
    pub paths: Vec<String>,
    /// `read_only` or `ask`.
    pub access: String,
}

/// Where the agent works, which decides how an escalation reaches RustGrid.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PromptAudience {
    /// A worker runs the agent and raises the escalation itself.
    Worker,
    /// A person's Claude Code session, traced by the `rustgrid-agent` hook.
    IdeSession,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ArchitectureDocument {
    pub schema_version: String,
    #[serde(default)]
    pub boundaries: Vec<ArchitectureBoundary>,
    #[serde(default)]
    pub rules: Vec<ArchitectureRule>,
    #[serde(default)]
    pub decisions: Vec<ArchitectureDecision>,
    #[serde(default)]
    pub profile: Value,
    /// Fields this worker does not model, such as the standard and guardrail
    /// settings, kept so the agent sees the whole contract.
    #[serde(flatten)]
    pub extra: serde_json::Map<String, Value>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ArchitectureBoundary {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub may_depend_on: Vec<String>,
    #[serde(default)]
    pub paths: Vec<String>,
    /// Fields this worker does not model, such as `access`.
    #[serde(flatten)]
    pub extra: serde_json::Map<String, Value>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ArchitectureRule {
    pub id: String,
    pub kind: String,
    pub statement: String,
    pub enforcement: String,
    #[serde(default)]
    pub applies_to: Vec<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ArchitectureDecision {
    pub id: String,
    pub title: String,
    pub status: String,
    pub decision: String,
    #[serde(default)]
    pub rationale: String,
}

/// `ArchitectureEscalationResponse`.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ArchitectureEscalation {
    pub id: String,
    #[serde(default)]
    pub agent_run_id: Option<String>,
    pub architecture_version: i32,
    /// Boundaries to cross; empty when the escalation names only guardrails.
    pub boundary_ids: Vec<String>,
    /// Guardrails at level `ask` the work needs an architect for (RustGrid
    /// API 3.20.0). Older servers do not send it.
    #[serde(default)]
    pub guardrail_ids: Vec<String>,
    pub reason: String,
    pub source: String,
    pub status: String,
    /// The architect's decision text, once the escalation is decided.
    #[serde(default)]
    pub resolution: Option<String>,
    /// When it was decided (RFC 3339, from RustGrid).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_at: Option<String>,
}

/// `RaiseArchitectureEscalationRequest` body produced by the plan check.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct EscalationRequest {
    pub boundary_ids: Vec<String>,
    /// Guardrails at level `ask`. Left out when empty, so a boundary-only
    /// escalation is the request older servers accept.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub guardrail_ids: Vec<String>,
    pub reason: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub proposed_change: Option<String>,
}

/// What a session's output or diff requires before the run may continue.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PlanVerdict {
    WithinBoundaries,
    /// An open escalation already covers these boundaries; block without raising another.
    AwaitingEscalation(String),
    Escalate(EscalationRequest),
    /// The change touches read-only protected paths. No escalation can allow
    /// it; only an architect changing the contract can.
    Forbidden(String),
}

impl ArchitectureContext {
    pub fn validate(&self, run_id: &str) -> Result<()> {
        if self.document.schema_version != SCHEMA_VERSION {
            bail!(
                "unsupported architecture schema version {}",
                self.document.schema_version
            );
        }
        if self.version < 1 {
            bail!("architecture version must be at least 1");
        }
        if serde_json::to_vec(self)?.len() > MAX_CONTEXT_BYTES {
            bail!("architecture context exceeds {MAX_CONTEXT_BYTES} bytes");
        }
        let expected_path = format!("/api/v1/agent-runs/{run_id}/architecture-escalations");
        if self.escalation_path != expected_path {
            bail!("architecture escalation path does not belong to the claimed run");
        }
        let mut ids = HashSet::new();
        for boundary in &self.document.boundaries {
            if !valid_boundary_id(&boundary.id) || !ids.insert(boundary.id.as_str()) {
                bail!("architecture boundary IDs must be unique and match [A-Za-z0-9._-]{{1,64}}");
            }
            if boundary.paths.iter().any(|path| !valid_path_glob(path)) {
                bail!(
                    "architecture boundary {} contains an invalid path glob",
                    boundary.id
                );
            }
        }
        let references = self
            .document
            .boundaries
            .iter()
            .flat_map(|boundary| &boundary.may_depend_on)
            .chain(self.document.rules.iter().flat_map(|rule| &rule.applies_to))
            .chain(&self.ticket_boundary_ids)
            .chain(
                self.open_escalations
                    .iter()
                    .flat_map(|escalation| &escalation.boundary_ids),
            );
        for reference in references {
            if !ids.contains(reference.as_str()) {
                bail!("architecture references unknown boundary {reference}");
            }
        }
        // Decided escalations are not checked: one decided under an earlier
        // version may name a boundary this version removed, which is no
        // reason to refuse the run. `approved_boundaries` ignores those.
        Ok(())
    }

    /// Boundaries an architect approved crossing on this ticket that this
    /// version of the contract still defines.
    fn approved_boundaries(&self) -> BTreeSet<&str> {
        self.decided_escalations
            .iter()
            .filter(|escalation| escalation.status == "approved")
            .flat_map(|escalation| &escalation.boundary_ids)
            .map(String::as_str)
            .filter(|id| self.boundary(id).is_some())
            .collect()
    }

    fn boundary(&self, id: &str) -> Option<&ArchitectureBoundary> {
        self.document
            .boundaries
            .iter()
            .find(|boundary| boundary.id == id)
    }

    /// Boundaries owning `path`, in document order.
    pub fn owners(&self, path: &str) -> Vec<&str> {
        self.document
            .boundaries
            .iter()
            .filter(|boundary| boundary.paths.iter().any(|glob| glob_matches(glob, path)))
            .map(|boundary| boundary.id.as_str())
            .collect()
    }

    /// Checks paths against the protected paths alone, leaving the ticket's
    /// declared scope out. A person's IDE session uses it before each edit:
    /// the person steers the scope, but protected paths are the contract's
    /// hard rules.
    pub fn check_protected_paths<'a>(
        &self,
        paths: impl IntoIterator<Item = &'a str>,
    ) -> PlanVerdict {
        ArchitectureContext {
            ticket_boundary_ids: Vec::new(),
            ..self.clone()
        }
        .check_paths(paths)
    }

    /// Checks changed paths against the contract.
    ///
    /// Protected paths apply to every run, whatever scope the ticket declared:
    /// a change to a `read_only` path is forbidden, and a change to an `ask`
    /// path needs an architect's approved escalation for that boundary. Any
    /// other access value fails closed as `read_only`.
    ///
    /// Then, when the ticket declared boundaries, a path is in scope when it
    /// belongs to no boundary, to at least one declared one, or to one an
    /// architect approved crossing on an earlier escalation. Without declared
    /// boundaries the ticket has no path scope to enforce.
    pub fn check_paths<'a>(&self, paths: impl IntoIterator<Item = &'a str>) -> PlanVerdict {
        let paths = paths.into_iter().collect::<Vec<_>>();
        let approved = self.approved_boundaries();
        let mut read_only = BTreeMap::<&str, Vec<&str>>::new();
        let mut needs_architect = BTreeMap::<&str, Vec<&str>>::new();
        for &path in &paths {
            for protected in &self.protected_paths {
                if !protected.paths.iter().any(|glob| glob_matches(glob, path)) {
                    continue;
                }
                let boundary = protected.boundary_id.as_str();
                if protected.access == "ask" {
                    if !approved.contains(boundary) {
                        needs_architect.entry(boundary).or_default().push(path);
                    }
                } else {
                    read_only.entry(boundary).or_default().push(path);
                }
            }
        }
        if !read_only.is_empty() {
            return PlanVerdict::Forbidden(format!(
                "The agent changed read-only protected paths ({}). Revert those changes; only an architect changing the contract can allow them",
                crossing_detail(&read_only)
            ));
        }

        let mut crossings = BTreeMap::<&str, Vec<&str>>::new();
        if !self.ticket_boundary_ids.is_empty() {
            let declared = self
                .ticket_boundary_ids
                .iter()
                .map(String::as_str)
                .chain(approved.iter().copied())
                .collect::<BTreeSet<_>>();
            for &path in &paths {
                let owners = self.owners(path);
                if owners.is_empty() || owners.iter().any(|owner| declared.contains(owner)) {
                    continue;
                }
                for owner in owners {
                    crossings.entry(owner).or_default().push(path);
                }
            }
        }
        if crossings.is_empty() && needs_architect.is_empty() {
            return PlanVerdict::WithinBoundaries;
        }
        let mut reasons = Vec::new();
        if !crossings.is_empty() {
            reasons.push(format!(
                "The agent's changes leave the ticket's declared boundaries ({}). Changed paths outside them: {}.",
                self.ticket_boundary_ids.join(", "),
                crossing_detail(&crossings)
            ));
        }
        if !needs_architect.is_empty() {
            reasons.push(format!(
                "The agent changed protected paths that need an architect's approval: {}.",
                crossing_detail(&needs_architect)
            ));
        }
        let boundary_ids = crossings
            .keys()
            .chain(needs_architect.keys())
            .map(|id| (*id).to_owned())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        self.verdict(EscalationRequest {
            boundary_ids,
            guardrail_ids: Vec::new(),
            reason: truncate(&reasons.join(" "), MAX_ESCALATION_TEXT),
            proposed_change: None,
        })
    }

    /// Validates an escalation the agent requested and folds it into a verdict.
    ///
    /// Guardrails go in `guardrail_ids` and boundaries in `boundary_ids`. A
    /// guardrail the agent listed among the boundaries is moved to the
    /// guardrails. Whether a guardrail is at level `ask` is RustGrid's to
    /// check against the run's pinned version; it answers in plain codes.
    pub fn agent_escalation(&self, signal: AgentEscalationSignal) -> Result<PlanVerdict> {
        let mut boundary_ids = Vec::new();
        let mut guardrail_ids = Vec::new();
        let mut unknown = Vec::new();
        for id in signal.boundary_ids {
            if self.boundary(&id).is_some() {
                push_unique(&mut boundary_ids, id);
            } else if self.guardrail(&id).is_some() {
                push_unique(&mut guardrail_ids, id);
            } else {
                unknown.push(id);
            }
        }
        for id in signal.guardrail_ids {
            push_unique(&mut guardrail_ids, id);
        }
        if !unknown.is_empty() || (boundary_ids.is_empty() && guardrail_ids.is_empty()) {
            bail!(
                "The coding agent requested an architecture escalation without valid boundary or guardrail IDs (unknown: {})",
                if unknown.is_empty() {
                    "none given".to_owned()
                } else {
                    unknown.join(", ")
                }
            );
        }
        Ok(self.verdict(EscalationRequest {
            boundary_ids,
            guardrail_ids,
            reason: truncate(&signal.reason, MAX_ESCALATION_TEXT),
            proposed_change: signal
                .proposed_change
                .map(|change| truncate(&change, MAX_ESCALATION_TEXT)),
        }))
    }

    fn guardrail(&self, id: &str) -> Option<&ArchitectureGuardrail> {
        self.guardrails.iter().find(|guardrail| guardrail.id == id)
    }

    fn verdict(&self, request: EscalationRequest) -> PlanVerdict {
        let boundaries = request.boundary_ids.iter().collect::<BTreeSet<_>>();
        let guardrails = request.guardrail_ids.iter().collect::<BTreeSet<_>>();
        let existing = self.open_escalations.iter().find(|escalation| {
            escalation.status == "open"
                && boundaries.is_subset(&escalation.boundary_ids.iter().collect())
                && guardrails.is_subset(&escalation.guardrail_ids.iter().collect())
        });
        match existing {
            Some(escalation) => PlanVerdict::AwaitingEscalation(escalation.id.clone()),
            None => PlanVerdict::Escalate(request),
        }
    }

    /// One entry per decided escalation with the architect's resolution, or
    /// `(none)`.
    pub fn decision_lines(&self) -> String {
        if self.decided_escalations.is_empty() {
            "(none)".to_owned()
        } else {
            self.decided_escalations
                .iter()
                .map(|escalation| {
                    format!(
                        "- {} [{}] {}: {}\n  Architect's resolution: {}",
                        escalation.id,
                        escalation.status,
                        escalation.subject(),
                        escalation.reason,
                        escalation
                            .resolution
                            .as_deref()
                            .map(str::trim)
                            .filter(|resolution| !resolution.is_empty())
                            .unwrap_or("(none given)")
                    )
                })
                .collect::<Vec<_>>()
                .join("\n")
        }
    }

    /// The contract and plan check for a worker-run agent.
    pub fn prompt_section(&self) -> Result<String> {
        self.prompt_for(PromptAudience::Worker)
    }

    pub fn prompt_for(&self, audience: PromptAudience) -> Result<String> {
        let declared = if self.ticket_boundary_ids.is_empty() {
            "(none declared; stay consistent with every boundary's dependency rules)".to_owned()
        } else {
            self.ticket_boundary_ids.join(", ")
        };
        let open = if self.open_escalations.is_empty() {
            "(none)".to_owned()
        } else {
            self.open_escalations
                .iter()
                .map(|escalation| {
                    format!(
                        "- {} [{}] {}: {}",
                        escalation.id,
                        escalation.status,
                        escalation.subject(),
                        escalation.reason
                    )
                })
                .collect::<Vec<_>>()
                .join("\n")
        };
        let decided = self.decision_lines();
        Ok(format!(
            r#"
Project architecture contract (version {version}):
```json
{document}
```

Architect instructions:
{instructions}

Boundaries this ticket declared: {declared}

Open architecture escalations (do not make these crossings, or do the work these guardrails cover, while they are pending):
{open}

Architect decisions on this ticket's earlier escalations (newest first; they override the declared boundaries and ask guardrails above). Approved: you may make that crossing, or do the work the guardrail covers, within what the resolution allows; an approved boundary counts as declared in the plan check. Rejected: do not make that crossing or do that work; follow the resolution's guidance instead, and escalate again only for a different approach:
{decided}

Guardrails (block: never do it, and if the task needs it, stop and explain why instead; ask: do not do it until an architect approves, escalate it with the plan check's escalation lines below, naming the guardrail ID in RUSTGRID_ESCALATION_GUARDRAILS):
{guardrails}

Protected paths (read_only: never modify; ask: an architect must approve changes):
{protected}

Architecture plan check. Before editing any file, plan the change: list each file you intend to create or modify, the boundary that owns it (from the boundary `paths` globs), and every new dependency between boundaries. Check that plan against the contract:
1. Every changed file belongs to a declared boundary, to a boundary an approved decision allows, or to no boundary.
2. Every new cross-boundary dependency is listed in the depending boundary's `may_depend_on`.
3. No rule or accepted decision is contradicted.
4. Nothing the plan does is covered by an `ask` guardrail (for example a new dependency under `scope.dependencies`), unless an approved decision allows it.
If the plan passes, implement it and keep the implementation inside it. If any check fails and no compliant implementation exists, do not make the crossing or do the guarded work, and do not edit files for it. Instead end your final update with exactly:
RUSTGRID_AGENT_STATUS: ESCALATE
RUSTGRID_ESCALATION_BOUNDARIES: <comma-separated boundary IDs the work needs to cross, or empty>
RUSTGRID_ESCALATION_GUARDRAILS: <comma-separated ask guardrail IDs the work needs approved, or empty>
RUSTGRID_ESCALATION_REASON: <one line: why the plan cannot stay inside the declared boundaries and guardrails>
RUSTGRID_PROPOSED_CHANGE: <one line: what the change would look like if approved>
Name at least one boundary or guardrail. Guardrail IDs never go in the boundaries line.
{escalation_handling}
"#,
            guardrails = self.guardrail_lines(),
            protected = self.protected_path_lines(),
            escalation_handling = match audience {
                PromptAudience::Worker =>
                    "The worker raises the escalation for an architect, and the run then waits for the architect's decision, which a rerun receives; the worker also independently checks the final diff against the declared boundaries.",
                PromptAudience::IdeSession =>
                    "When a reply ends with these lines, RustGrid's session hook raises the escalation for an architect on this ticket, for a guardrail as for a boundary. Tell the person the work waits on an architect, and continue only with changes that stay inside the boundaries and guardrails. RustGrid passes the architect's decision on with a later prompt.",
            },
            version = self.version,
            document = serde_json::to_string_pretty(&self.document)?,
            instructions = if self.instructions.trim().is_empty() {
                "(none)"
            } else {
                self.instructions.trim()
            },
        ))
    }
}

/// Escalation fields the coding agent reported in its final update.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AgentEscalationSignal {
    pub boundary_ids: Vec<String>,
    pub guardrail_ids: Vec<String>,
    pub reason: String,
    pub proposed_change: Option<String>,
}

pub fn escalation_from_feedback(message: &str) -> Option<AgentEscalationSignal> {
    let mut status = None;
    let mut boundaries = None;
    let mut guardrails = None;
    let mut reason = None;
    let mut proposed = None;
    for line in message.lines() {
        let Some((label, value)) = line.split_once(':') else {
            continue;
        };
        let value = value.trim();
        match label.trim().to_ascii_uppercase().as_str() {
            "RUSTGRID_AGENT_STATUS" => status = Some(value.to_ascii_uppercase()),
            "RUSTGRID_ESCALATION_BOUNDARIES" => boundaries = Some(value),
            "RUSTGRID_ESCALATION_GUARDRAILS" => guardrails = Some(value),
            "RUSTGRID_ESCALATION_REASON" => reason = Some(value),
            "RUSTGRID_PROPOSED_CHANGE" => proposed = Some(value),
            _ => {}
        }
    }
    if status.as_deref() != Some("ESCALATE") {
        return None;
    }
    Some(AgentEscalationSignal {
        boundary_ids: id_list(boundaries),
        guardrail_ids: id_list(guardrails),
        reason: reason
            .filter(|reason| !reason.is_empty())
            .unwrap_or("The coding agent reported that the plan cannot stay inside the declared boundaries and guardrails")
            .to_owned(),
        proposed_change: proposed
            .filter(|change| !change.is_empty())
            .map(str::to_owned),
    })
}

/// Comma-separated ids; `none` or `-` alone stands for no ids.
fn id_list(value: Option<&str>) -> Vec<String> {
    let value = value.unwrap_or_default();
    if matches!(
        value.to_ascii_lowercase().as_str(),
        "none" | "(none)" | "-" | "n/a" | "empty"
    ) {
        return Vec::new();
    }
    value
        .split(',')
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
        .collect()
}

fn push_unique(ids: &mut Vec<String>, id: String) {
    if !ids.contains(&id) {
        ids.push(id);
    }
}

impl ArchitectureEscalation {
    /// What the escalation asks for: `boundaries a, b`, `guardrails x`, or
    /// both.
    pub fn subject(&self) -> String {
        escalation_subject(&self.boundary_ids, &self.guardrail_ids)
    }
}

impl EscalationRequest {
    /// What the escalation asks for, as [`ArchitectureEscalation::subject`].
    pub fn subject(&self) -> String {
        escalation_subject(&self.boundary_ids, &self.guardrail_ids)
    }
}

fn escalation_subject(boundary_ids: &[String], guardrail_ids: &[String]) -> String {
    let mut parts = Vec::new();
    if !boundary_ids.is_empty() {
        parts.push(format!("boundaries {}", boundary_ids.join(", ")));
    }
    if !guardrail_ids.is_empty() {
        parts.push(format!("guardrails {}", guardrail_ids.join(", ")));
    }
    if parts.is_empty() {
        "(nothing named)".to_owned()
    } else {
        parts.join(" and ")
    }
}

fn valid_boundary_id(id: &str) -> bool {
    (1..=64).contains(&id.len())
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
}

fn valid_path_glob(glob: &str) -> bool {
    !glob.trim().is_empty()
        && !glob.starts_with('/')
        && !glob.contains('\\')
        && glob.split('/').all(|segment| segment != "..")
}

/// Matches repository-relative paths against `*`, `?`, and `**` globs. A trailing
/// `/` matches everything below the directory.
pub fn glob_matches(glob: &str, path: &str) -> bool {
    let glob = glob.strip_prefix("./").unwrap_or(glob);
    let owned;
    let glob = if let Some(directory) = glob.strip_suffix('/') {
        owned = format!("{directory}/**");
        owned.as_str()
    } else {
        glob
    };
    let pattern = glob.split('/').collect::<Vec<_>>();
    let segments = path.split('/').collect::<Vec<_>>();
    match_segments(&pattern, &segments)
}

fn match_segments(pattern: &[&str], path: &[&str]) -> bool {
    match pattern.split_first() {
        None => path.is_empty(),
        Some((&"**", rest)) => (0..=path.len()).any(|skip| match_segments(rest, &path[skip..])),
        Some((first, rest)) => path.split_first().is_some_and(|(segment, tail)| {
            match_segment(first.as_bytes(), segment.as_bytes()) && match_segments(rest, tail)
        }),
    }
}

fn match_segment(pattern: &[u8], text: &[u8]) -> bool {
    match pattern.split_first() {
        None => text.is_empty(),
        Some((b'*', rest)) => (0..=text.len()).any(|skip| match_segment(rest, &text[skip..])),
        Some((b'?', rest)) => !text.is_empty() && match_segment(rest, &text[1..]),
        Some((byte, rest)) => text.first() == Some(byte) && match_segment(rest, &text[1..]),
    }
}

impl ArchitectureContext {
    /// One line per guardrail, block before ask, for the prompt.
    pub fn guardrail_lines(&self) -> String {
        let mut lines = self
            .guardrails
            .iter()
            .filter(|guardrail| guardrail.level == "block")
            .chain(
                self.guardrails
                    .iter()
                    .filter(|guardrail| guardrail.level != "block"),
            )
            .map(|guardrail| {
                format!(
                    "- [{}] {} ({})",
                    guardrail.level, guardrail.statement, guardrail.id
                )
            })
            .collect::<Vec<_>>();
        if lines.is_empty() {
            lines.push("(none)".to_owned());
        }
        lines.join("\n")
    }

    /// One line per protected boundary, for the prompt.
    pub fn protected_path_lines(&self) -> String {
        if self.protected_paths.is_empty() {
            return "(none)".to_owned();
        }
        self.protected_paths
            .iter()
            .map(|protected| {
                format!(
                    "- [{}] {}: {}",
                    protected.access,
                    protected.boundary_id,
                    protected.paths.join(", ")
                )
            })
            .collect::<Vec<_>>()
            .join("\n")
    }
}

/// `boundary: path, path; boundary: path` for an escalation reason.
fn crossing_detail(crossings: &BTreeMap<&str, Vec<&str>>) -> String {
    crossings
        .iter()
        .map(|(boundary, paths)| format!("{boundary}: {}", paths.join(", ")))
        .collect::<Vec<_>>()
        .join("; ")
}

fn truncate(value: &str, max: usize) -> String {
    if value.len() <= max {
        return value.to_owned();
    }
    let mut end = max;
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &value[..end])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn context() -> ArchitectureContext {
        serde_json::from_value(serde_json::json!({
            "version": 3,
            "document": {
                "schema_version": SCHEMA_VERSION,
                "boundaries": [
                    {"id": "api", "name": "API", "paths": ["crates/api/**"], "may_depend_on": ["security-authz"]},
                    {"id": "security-authz", "name": "Authorization", "paths": ["crates/ticket-service/src/security/**"]},
                    {"id": "storage", "name": "Storage", "paths": ["crates/storage/", "migrations/*.sql"]}
                ],
                "rules": [{"id": "authz-location", "kind": "cross_cutting", "statement": "Authorization checks live in security::authz.", "enforcement": "agent_check", "applies_to": ["api"]}],
                "decisions": [],
                "profile": {"style": "modular_monolith"}
            },
            "ticket_boundary_ids": ["api"],
            "open_escalations": [],
            "escalation_path": "/api/v1/agent-runs/run-1/architecture-escalations",
            "instructions": "Escalate instead of crossing a boundary."
        }))
        .unwrap()
    }

    #[test]
    fn validates_contract_references_and_run_scoped_path() {
        let valid = context();
        assert!(valid.validate("run-1").is_ok());
        assert!(valid.validate("run-2").is_err());

        let mut unknown = context();
        unknown.ticket_boundary_ids = vec!["billing".into()];
        assert!(unknown.validate("run-1").is_err());

        let mut duplicate = context();
        duplicate
            .document
            .boundaries
            .push(duplicate.document.boundaries[0].clone());
        assert!(duplicate.validate("run-1").is_err());

        let mut escaping = context();
        escaping.document.boundaries[0].paths = vec!["../outside/**".into()];
        assert!(escaping.validate("run-1").is_err());

        let mut schema = context();
        schema.document.schema_version = "rustgrid.architecture.v2".into();
        assert!(schema.validate("run-1").is_err());
    }

    #[test]
    fn matches_path_globs() {
        assert!(glob_matches("crates/api/**", "crates/api/src/lib.rs"));
        assert!(glob_matches("crates/api/**", "crates/api"));
        assert!(glob_matches("crates/storage/", "crates/storage/src/db.rs"));
        assert!(glob_matches("migrations/*.sql", "migrations/001_init.sql"));
        assert!(!glob_matches(
            "migrations/*.sql",
            "migrations/nested/001.sql"
        ));
        assert!(glob_matches("**/*.proto", "a/b/c.proto"));
        assert!(glob_matches("src/?.rs", "src/a.rs"));
        assert!(!glob_matches("crates/api/**", "crates/apix/src/lib.rs"));
    }

    #[test]
    fn diff_inside_declared_or_unowned_paths_passes() {
        let context = context();
        assert_eq!(
            context.check_paths(["crates/api/src/routes.rs", "README.md"]),
            PlanVerdict::WithinBoundaries
        );
    }

    #[test]
    fn diff_crossing_undeclared_boundaries_escalates() {
        let PlanVerdict::Escalate(request) = context().check_paths([
            "crates/api/src/routes.rs",
            "crates/ticket-service/src/security/authz.rs",
            "migrations/002_roles.sql",
        ]) else {
            panic!("expected an escalation");
        };
        assert_eq!(request.boundary_ids, ["security-authz", "storage"]);
        assert!(request.reason.contains("migrations/002_roles.sql"));
    }

    #[test]
    fn undeclared_ticket_scope_does_not_restrict_paths() {
        let mut context = context();
        context.ticket_boundary_ids.clear();
        assert_eq!(
            context.check_paths(["migrations/002_roles.sql"]),
            PlanVerdict::WithinBoundaries
        );
    }

    #[test]
    fn open_escalation_for_same_boundaries_is_not_raised_again() {
        let mut context = context();
        context.open_escalations.push(ArchitectureEscalation {
            id: "esc-1".into(),
            agent_run_id: Some("run-0".into()),
            architecture_version: 3,
            boundary_ids: vec!["storage".into(), "security-authz".into()],
            guardrail_ids: Vec::new(),
            reason: "needs a roles table".into(),
            source: "agent".into(),
            status: "open".into(),
            resolution: None,
            resolved_at: None,
        });
        assert_eq!(
            context.check_paths(["migrations/002_roles.sql"]),
            PlanVerdict::AwaitingEscalation("esc-1".into())
        );
    }

    fn decided(
        id: &str,
        status: &str,
        boundaries: &[&str],
        resolution: &str,
    ) -> ArchitectureEscalation {
        ArchitectureEscalation {
            id: id.into(),
            agent_run_id: Some("run-0".into()),
            architecture_version: 3,
            boundary_ids: boundaries.iter().map(|id| (*id).to_owned()).collect(),
            guardrail_ids: Vec::new(),
            reason: "needs a roles table".into(),
            source: "agent".into(),
            status: status.into(),
            resolution: Some(resolution.into()),
            resolved_at: None,
        }
    }

    #[test]
    fn an_approved_escalation_lets_a_later_run_cross_its_boundaries() {
        let mut context = context();
        context.decided_escalations.push(decided(
            "esc-1",
            "approved",
            &["storage"],
            "Allowed by ADR-7; add the roles table.",
        ));
        assert_eq!(
            context.check_paths(["crates/api/src/routes.rs", "migrations/002_roles.sql"]),
            PlanVerdict::WithinBoundaries
        );
        // The approval covers only the boundaries it names.
        let PlanVerdict::Escalate(request) =
            context.check_paths(["crates/ticket-service/src/security/authz.rs"])
        else {
            panic!("expected an escalation");
        };
        assert_eq!(request.boundary_ids, ["security-authz"]);
    }

    #[test]
    fn a_rejected_escalation_does_not_allow_the_crossing() {
        let mut context = context();
        context.decided_escalations.push(decided(
            "esc-1",
            "rejected",
            &["storage"],
            "Keep roles in the existing table.",
        ));
        assert!(matches!(
            context.check_paths(["migrations/002_roles.sql"]),
            PlanVerdict::Escalate(_)
        ));
    }

    #[test]
    fn a_decision_on_a_removed_boundary_is_ignored_not_refused() {
        let mut context = context();
        context.decided_escalations.push(decided(
            "esc-1",
            "approved",
            &["billing"],
            "Approved under v2.",
        ));
        assert!(context.validate("run-1").is_ok());
        assert!(matches!(
            context.check_paths(["migrations/002_roles.sql"]),
            PlanVerdict::Escalate(_)
        ));
    }

    #[test]
    fn decided_escalations_default_to_none_from_older_servers() {
        let context = context();
        assert!(context.decided_escalations.is_empty());
        assert!(
            context
                .prompt_section()
                .unwrap()
                .contains("Architect decisions on this ticket's earlier escalations")
        );
    }

    #[test]
    fn prompt_carries_the_architects_resolution() {
        let mut context = context();
        context.decided_escalations.push(decided(
            "esc-1",
            "rejected",
            &["storage"],
            "Keep roles in the existing table.",
        ));
        for audience in [PromptAudience::Worker, PromptAudience::IdeSession] {
            let prompt = context.prompt_for(audience).unwrap();
            assert!(
                prompt.contains("- esc-1 [rejected] boundaries storage"),
                "{prompt}"
            );
            assert!(prompt.contains("Architect's resolution: Keep roles in the existing table."));
        }
    }

    #[test]
    fn parses_agent_escalation_signal() {
        let message = "Plan crosses storage.\nRUSTGRID_AGENT_STATUS: ESCALATE\nRUSTGRID_ESCALATION_BOUNDARIES: storage, security-authz\nRUSTGRID_ESCALATION_REASON: Roles need a new table.\nRUSTGRID_PROPOSED_CHANGE: Add migrations/002_roles.sql.";
        let signal = escalation_from_feedback(message).unwrap();
        assert_eq!(signal.boundary_ids, ["storage", "security-authz"]);
        assert_eq!(signal.reason, "Roles need a new table.");
        assert_eq!(
            signal.proposed_change.as_deref(),
            Some("Add migrations/002_roles.sql.")
        );
        assert!(escalation_from_feedback("RUSTGRID_AGENT_STATUS: COMPLETED").is_none());

        assert!(matches!(
            context().agent_escalation(signal),
            Ok(PlanVerdict::Escalate(_))
        ));
        let unknown = escalation_from_feedback(
            "RUSTGRID_AGENT_STATUS: ESCALATE\nRUSTGRID_ESCALATION_BOUNDARIES: billing",
        )
        .unwrap();
        assert!(context().agent_escalation(unknown).is_err());
    }

    #[test]
    fn prompt_section_carries_contract_and_escalation_protocol() {
        let section = context().prompt_section().unwrap();
        assert!(section.contains("Boundaries this ticket declared: api"));
        assert!(section.contains("security::authz"));
        assert!(section.contains("RUSTGRID_AGENT_STATUS: ESCALATE"));
    }

    fn protected(context: &mut ArchitectureContext, boundary: &str, glob: &str, access: &str) {
        context.protected_paths.push(ArchitectureProtectedPaths {
            boundary_id: boundary.into(),
            paths: vec![glob.into()],
            access: access.into(),
        });
    }

    #[test]
    fn read_only_protected_paths_are_forbidden_without_declared_scope() {
        let mut context = context();
        context.ticket_boundary_ids.clear();
        protected(&mut context, "storage", "migrations/*.sql", "read_only");
        let PlanVerdict::Forbidden(action) =
            context.check_paths(["README.md", "migrations/002_roles.sql"])
        else {
            panic!("expected the change to be forbidden");
        };
        assert!(action.contains("storage: migrations/002_roles.sql"));
    }

    #[test]
    fn read_only_protected_paths_stay_forbidden_inside_declared_boundaries_and_after_approval() {
        let mut context = context();
        protected(&mut context, "api", "crates/api/src/auth.rs", "read_only");
        context
            .decided_escalations
            .push(decided("esc-1", "approved", &["api"], "Fine."));
        assert!(matches!(
            context.check_paths(["crates/api/src/auth.rs"]),
            PlanVerdict::Forbidden(_)
        ));
    }

    #[test]
    fn unknown_protected_access_fails_closed() {
        let mut context = context();
        protected(&mut context, "storage", "migrations/*.sql", "append_only");
        assert!(matches!(
            context.check_paths(["migrations/002_roles.sql"]),
            PlanVerdict::Forbidden(_)
        ));
    }

    #[test]
    fn ask_protected_paths_escalate_until_an_architect_approves() {
        let mut context = context();
        context.ticket_boundary_ids.clear();
        protected(
            &mut context,
            "security-authz",
            "crates/ticket-service/src/security/**",
            "ask",
        );
        let PlanVerdict::Escalate(request) =
            context.check_paths(["crates/ticket-service/src/security/authz.rs"])
        else {
            panic!("expected an escalation");
        };
        assert_eq!(request.boundary_ids, ["security-authz"]);
        assert!(request.reason.contains("need an architect's approval"));

        context.decided_escalations.push(decided(
            "esc-1",
            "approved",
            &["security-authz"],
            "Allowed by ADR-7.",
        ));
        assert_eq!(
            context.check_paths(["crates/ticket-service/src/security/authz.rs"]),
            PlanVerdict::WithinBoundaries
        );
    }

    #[test]
    fn ask_paths_and_declared_scope_crossings_share_one_escalation() {
        let mut context = context();
        protected(&mut context, "api", "crates/api/src/routes.rs", "ask");
        let PlanVerdict::Escalate(request) =
            context.check_paths(["crates/api/src/routes.rs", "migrations/002_roles.sql"])
        else {
            panic!("expected an escalation");
        };
        assert_eq!(request.boundary_ids, ["api", "storage"]);
    }

    fn with_guardrails(mut context: ArchitectureContext) -> ArchitectureContext {
        context.guardrails = serde_json::from_value(serde_json::json!([
            {"id": "scope.dependencies", "group": "scope", "statement": "Ask before adding dependencies.", "level": "ask"},
            {"id": "secrets.no_commit", "group": "secrets", "statement": "Never commit secrets.", "level": "block", "locked": true}
        ]))
        .unwrap();
        context
    }

    #[test]
    fn parses_guardrails_from_the_escalation_lines() {
        let message = "RUSTGRID_AGENT_STATUS: ESCALATE\nRUSTGRID_ESCALATION_BOUNDARIES: none\nRUSTGRID_ESCALATION_GUARDRAILS: scope.dependencies\nRUSTGRID_ESCALATION_REASON: The importer needs the csv crate.\nRUSTGRID_PROPOSED_CHANGE: Add csv 1.3.";
        let signal = escalation_from_feedback(message).unwrap();
        assert!(signal.boundary_ids.is_empty());
        assert_eq!(signal.guardrail_ids, ["scope.dependencies"]);

        let PlanVerdict::Escalate(request) =
            with_guardrails(context()).agent_escalation(signal).unwrap()
        else {
            panic!("expected an escalation");
        };
        assert!(request.boundary_ids.is_empty());
        assert_eq!(request.guardrail_ids, ["scope.dependencies"]);
        let body = serde_json::to_value(&request).unwrap();
        assert_eq!(
            body["guardrail_ids"],
            serde_json::json!(["scope.dependencies"])
        );
        assert_eq!(body["boundary_ids"], serde_json::json!([]));
        assert_eq!(request.subject(), "guardrails scope.dependencies");
    }

    #[test]
    fn a_guardrail_named_among_the_boundaries_goes_in_guardrail_ids() {
        let signal = escalation_from_feedback(
            "RUSTGRID_AGENT_STATUS: ESCALATE\nRUSTGRID_ESCALATION_BOUNDARIES: storage, scope.dependencies\nRUSTGRID_ESCALATION_GUARDRAILS: scope.dependencies",
        )
        .unwrap();
        let PlanVerdict::Escalate(request) =
            with_guardrails(context()).agent_escalation(signal).unwrap()
        else {
            panic!("expected an escalation");
        };
        assert_eq!(request.boundary_ids, ["storage"]);
        assert_eq!(request.guardrail_ids, ["scope.dependencies"]);
        assert_eq!(
            request.subject(),
            "boundaries storage and guardrails scope.dependencies"
        );
    }

    #[test]
    fn boundary_only_requests_leave_guardrail_ids_out() {
        let PlanVerdict::Escalate(request) = context().check_paths(["migrations/002_roles.sql"])
        else {
            panic!("expected an escalation");
        };
        let body = serde_json::to_value(&request).unwrap();
        assert!(body.get("guardrail_ids").is_none(), "{body}");
    }

    #[test]
    fn an_escalation_naming_nothing_known_is_refused() {
        let nothing = escalation_from_feedback(
            "RUSTGRID_AGENT_STATUS: ESCALATE\nRUSTGRID_ESCALATION_BOUNDARIES:\nRUSTGRID_ESCALATION_GUARDRAILS: none",
        )
        .unwrap();
        let error = with_guardrails(context())
            .agent_escalation(nothing)
            .unwrap_err();
        assert!(error.to_string().contains("none given"), "{error}");
        // An id that is neither a boundary nor a listed guardrail on the
        // boundaries line stays an unknown boundary.
        let unknown = escalation_from_feedback(
            "RUSTGRID_AGENT_STATUS: ESCALATE\nRUSTGRID_ESCALATION_BOUNDARIES: scope.made_up",
        )
        .unwrap();
        assert!(
            with_guardrails(context())
                .agent_escalation(unknown)
                .is_err()
        );
    }

    #[test]
    fn an_open_guardrail_escalation_is_not_raised_again() {
        let mut context = with_guardrails(context());
        let mut open = decided("esc-2", "open", &[], "");
        open.guardrail_ids = vec!["scope.dependencies".into()];
        open.resolution = None;
        context.open_escalations.push(open);
        let signal = AgentEscalationSignal {
            boundary_ids: Vec::new(),
            guardrail_ids: vec!["scope.dependencies".into()],
            reason: "csv".into(),
            proposed_change: None,
        };
        assert_eq!(
            context.agent_escalation(signal.clone()).unwrap(),
            PlanVerdict::AwaitingEscalation("esc-2".into())
        );
        // A boundary the open escalation does not name needs a new one.
        let wider = AgentEscalationSignal {
            boundary_ids: vec!["storage".into()],
            ..signal
        };
        assert!(matches!(
            context.agent_escalation(wider).unwrap(),
            PlanVerdict::Escalate(_)
        ));
    }

    #[test]
    fn guardrail_ids_default_to_none_from_older_servers() {
        let escalation: ArchitectureEscalation = serde_json::from_value(serde_json::json!({
            "id": "esc-1",
            "architecture_version": 3,
            "boundary_ids": ["storage"],
            "reason": "needs a table",
            "source": "agent",
            "status": "open"
        }))
        .unwrap();
        assert!(escalation.guardrail_ids.is_empty());
        assert_eq!(escalation.subject(), "boundaries storage");
    }

    #[test]
    fn prompt_renders_guardrail_decisions_beside_boundary_decisions() {
        let mut context = with_guardrails(context());
        let mut approved = decided("esc-3", "approved", &[], "Add csv 1.3; nothing else.");
        approved.guardrail_ids = vec!["scope.dependencies".into()];
        context.decided_escalations.push(approved);
        context.decided_escalations.push(decided(
            "esc-1",
            "rejected",
            &["storage"],
            "Keep roles in the existing table.",
        ));
        for audience in [PromptAudience::Worker, PromptAudience::IdeSession] {
            let prompt = context.prompt_for(audience).unwrap();
            assert!(
                prompt.contains("- esc-3 [approved] guardrails scope.dependencies"),
                "{prompt}"
            );
            assert!(prompt.contains("Architect's resolution: Add csv 1.3; nothing else."));
            assert!(prompt.contains("- esc-1 [rejected] boundaries storage"));
            assert!(prompt.contains("RUSTGRID_ESCALATION_GUARDRAILS:"));
            assert!(prompt.contains("[ask] Ask before adding dependencies. (scope.dependencies)"));
        }
    }
}
