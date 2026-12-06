//! The project's architecture contract, made available to the IDE session.
//!
//! RustGrid returns the contract a session works under when the session
//! starts its run, pinned to the version current then, as a dispatched run's
//! manifest does. The link hook writes it next to `ticket.md`, gives Claude
//! its guardrails and protected paths inline, and points it to the full
//! contract and plan check. When a reply ends with the escalation lines the
//! plan check asks for, the flush hook raises the escalation for an architect,
//! for an `ask` guardrail as for a boundary. When it cannot, the next prompt
//! says why.

use std::{
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result};
use serde_json::Value;

use crate::{
    api::{self, RustGridClient},
    architecture::{ArchitectureContext, PlanVerdict, PromptAudience, escalation_from_feedback},
};

const CONTEXT_FILE: &str = "architecture.json";
const DOCUMENT_FILE: &str = "architecture.md";
const PROBLEM_FILE: &str = "architecture.error";

/// Writes the session's contract into the ticket's directory and returns the
/// context Claude gets about it; `None` when the project defines none, in
/// which case a contract left from an earlier link is removed.
pub(crate) fn prepare(dir: &Path, run_id: &str, architecture: Option<&Value>) -> Option<String> {
    let Some(value) = architecture.filter(|value| !value.is_null()) else {
        for file in [CONTEXT_FILE, DOCUMENT_FILE, PROBLEM_FILE] {
            let _ = fs::remove_file(dir.join(file));
        }
        return None;
    };
    Some(match write(dir, run_id, value) {
        Ok((context, path)) => context_text(&context, &path),
        Err(error) => format!(
            "Architecture: RustGrid sent this project's architecture contract, but it could not be used ({error:#}). Tell the user, and do not change code across module boundaries until they confirm the contract."
        ),
    })
}

fn write(dir: &Path, run_id: &str, value: &Value) -> Result<(ArchitectureContext, PathBuf)> {
    let context: ArchitectureContext =
        serde_json::from_value(value.clone()).context("the contract is malformed")?;
    context.validate(run_id)?;
    fs::create_dir_all(dir).with_context(|| format!("could not create {}", dir.display()))?;
    let path = rewrite(dir, &context)?;
    let _ = fs::remove_file(dir.join(PROBLEM_FILE));
    Ok((context, path))
}

/// Saves the session's contract and the `architecture.md` made from it, as
/// after an architect decided one of the ticket's escalations. Returns the
/// document's path.
pub(super) fn rewrite(dir: &Path, context: &ArchitectureContext) -> Result<PathBuf> {
    super::ticket::write_private(
        &dir.join(CONTEXT_FILE),
        serde_json::to_string_pretty(context)?.as_bytes(),
    )?;
    let path = dir.join(DOCUMENT_FILE);
    let document = format!(
        "# Architecture contract (version {})\n{}",
        context.version,
        context.prompt_for(PromptAudience::IdeSession)?
    );
    super::ticket::write_private(&path, document.as_bytes())?;
    Ok(path)
}

fn context_text(context: &ArchitectureContext, path: &Path) -> String {
    let declared = if context.ticket_boundary_ids.is_empty() {
        "none".to_owned()
    } else {
        context.ticket_boundary_ids.join(", ")
    };
    format!(
        "Architecture: this project has an architecture contract (version {version}), which the session works under. Before planning any code change, read {path} and follow its plan check. The ticket declared these boundaries: {declared}.\nGuardrails (block: never do it; ask: do not do it until an architect approves; end your reply with the plan check's escalation lines naming the guardrail in RUSTGRID_ESCALATION_GUARDRAILS, tell the user it waits on an architect, and wait):\n{guardrails}\nProtected paths (read_only: never modify; ask: an architect must approve changes):\n{protected}\nArchitect decisions on this ticket's earlier escalations (approved: that crossing, or the work that guardrail covers, is allowed as the resolution says; rejected: follow the resolution instead):\n{decisions}\n\n",
        version = context.version,
        path = path.display(),
        guardrails = context.guardrail_lines(),
        protected = context.protected_path_lines(),
        decisions = context.decision_lines(),
    )
}

/// The contract the linked session works under, if the link wrote one.
pub(super) fn load(dir: &Path) -> Option<ArchitectureContext> {
    let bytes = fs::read(dir.join(CONTEXT_FILE)).ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// Why Claude may not edit `path` (repository-relative) under the linked
/// session's contract, or `None` when it may. Only protected paths are
/// checked; without a contract every edit is allowed.
pub(crate) fn guard_edit(dir: &Path, path: &str) -> Option<String> {
    let context = load(dir)?;
    match context.check_protected_paths([path]) {
        PlanVerdict::WithinBoundaries => None,
        PlanVerdict::Forbidden(_) => Some(format!(
            "RustGrid architecture contract: {path} is a read-only protected path, so this edit was blocked. Do not change it, by this or any other tool. Tell the user; only an architect changing the contract can allow it."
        )),
        PlanVerdict::Escalate(request) => Some(format!(
            "RustGrid architecture contract: {path} is a protected path in boundary {boundaries}, and changing it needs an architect's approval, so this edit was blocked. If the change is needed, stop and end your reply with the plan check's escalation lines for {boundaries}, then wait. Once an architect approves, RustGrid passes the decision on with the user's next prompt.",
            boundaries = request.boundary_ids.join(", ")
        )),
        PlanVerdict::AwaitingEscalation(id) => Some(format!(
            "RustGrid architecture contract: {path} is a protected path, and architecture escalation {id} for it is still open, so this edit was blocked. Wait for an architect to decide; RustGrid passes the decision on with the user's next prompt."
        )),
    }
}

/// Raises the escalation a reply asks for, if it asks for one. A failure is
/// recorded in the ticket's directory instead of holding up the trace, and
/// the next prompt tells it ([`take_problem`]); RustGrid deduplicates retries
/// of the same escalation. A guardrail RustGrid would not take, for example
/// on a server that predates guardrail escalations, is recorded in plain
/// terms.
pub(crate) fn escalate_from_reply(client: &RustGridClient, dir: &Path, run_id: &str, reply: &str) {
    let Some(signal) = escalation_from_feedback(reply) else {
        return;
    };
    let outcome = load(dir)
        .context("the session has no architecture contract to escalate against")
        .and_then(|context| context.agent_escalation(signal))
        .and_then(|verdict| match verdict {
            PlanVerdict::Escalate(request) => client
                .raise_architecture_escalation(run_id, &request)
                .map(|_| ())
                .map_err(
                    |error| match api::guardrail_escalation_refusal(&error, &request) {
                        Some(refusal) => anyhow::anyhow!(refusal),
                        None => error,
                    },
                ),
            // `agent_escalation` never forbids; only the worker's diff check does.
            PlanVerdict::WithinBoundaries
            | PlanVerdict::AwaitingEscalation(_)
            | PlanVerdict::Forbidden(_) => Ok(()),
        });
    let problem = dir.join(PROBLEM_FILE);
    match outcome {
        Ok(()) => {
            let _ = fs::remove_file(problem);
        }
        Err(error) => {
            let _ = super::ticket::write_private(&problem, format!("{error:#}\n").as_bytes());
        }
    }
}

/// Why the last escalation a reply asked for was not raised, once: the file
/// is removed as it is read, so the next prompt tells it and later ones do
/// not.
pub(super) fn take_problem(dir: &Path) -> Option<String> {
    let path = dir.join(PROBLEM_FILE);
    let problem = fs::read_to_string(&path).ok()?;
    let _ = fs::remove_file(path);
    let problem = problem.trim();
    (!problem.is_empty()).then(|| problem.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn contract(run_id: &str) -> Value {
        json!({
            "version": 2,
            "document": {
                "schema_version": crate::architecture::SCHEMA_VERSION,
                "standard": "rustgrid",
                "boundaries": [
                    {"id": "core", "name": "Core", "paths": ["crates/core/**"], "access": "read_only"},
                    {"id": "http", "name": "HTTP", "paths": ["crates/http/**"], "may_depend_on": ["core"]}
                ],
                "rules": [],
                "decisions": []
            },
            "ticket_boundary_ids": ["http"],
            "standard": "rustgrid",
            "guardrails": [
                {"id": "scope.dependencies", "group": "scope", "statement": "Ask before adding dependencies.", "level": "ask", "locked": false},
                {"id": "secrets.commit", "group": "secrets", "statement": "Never commit secrets.", "level": "block", "locked": true}
            ],
            "protected_paths": [{"boundary_id": "core", "paths": ["crates/core/**"], "access": "read_only"}],
            "open_escalations": [],
            "escalation_path": format!("/api/v1/agent-runs/{run_id}/architecture-escalations"),
            "instructions": "Escalate instead of crossing a boundary."
        })
    }

    #[test]
    fn writes_the_contract_and_summarizes_its_guardrails() {
        let dir = tempfile::tempdir().unwrap();
        let text = prepare(dir.path(), "run-1", Some(&contract("run-1"))).unwrap();
        assert!(text.contains("architecture contract (version 2)"));
        assert!(text.contains(&dir.path().join(DOCUMENT_FILE).display().to_string()));
        assert!(text.contains("declared these boundaries: http"));
        let block = text.find("[block] Never commit secrets.").unwrap();
        let ask = text.find("[ask] Ask before adding dependencies.").unwrap();
        assert!(block < ask, "block guardrails come first: {text}");
        assert!(text.contains("[read_only] core: crates/core/**"));

        let document = fs::read_to_string(dir.path().join(DOCUMENT_FILE)).unwrap();
        assert!(document.contains("RUSTGRID_AGENT_STATUS: ESCALATE"));
        assert!(document.contains("RustGrid's session hook raises the escalation"));
        // Fields the worker does not model still reach the agent.
        assert!(document.contains("\"access\": \"read_only\""));
        assert!(document.contains("\"standard\": \"rustgrid\""));
        assert_eq!(load(dir.path()).unwrap().version, 2);
    }

    #[test]
    fn a_project_without_a_contract_clears_an_earlier_one() {
        let dir = tempfile::tempdir().unwrap();
        prepare(dir.path(), "run-1", Some(&contract("run-1"))).unwrap();
        assert!(prepare(dir.path(), "run-2", Some(&Value::Null)).is_none());
        assert!(prepare(dir.path(), "run-2", None).is_none());
        assert!(!dir.path().join(CONTEXT_FILE).exists());
        assert!(!dir.path().join(DOCUMENT_FILE).exists());
    }

    #[test]
    fn a_contract_for_another_run_is_not_used() {
        let dir = tempfile::tempdir().unwrap();
        let text = prepare(dir.path(), "run-1", Some(&contract("run-9"))).unwrap();
        assert!(text.contains("could not be used"), "{text}");
        assert!(load(dir.path()).is_none());
    }

    #[test]
    fn edits_to_protected_paths_are_blocked_and_others_allowed() {
        let dir = tempfile::tempdir().unwrap();
        let mut value = contract("run-1");
        value["document"]["boundaries"]
            .as_array_mut()
            .unwrap()
            .push(
                json!({"id": "auth", "name": "Auth", "paths": ["crates/auth/**"], "access": "ask"}),
            );
        value["protected_paths"]
            .as_array_mut()
            .unwrap()
            .push(json!({"boundary_id": "auth", "paths": ["crates/auth/**"], "access": "ask"}));
        prepare(dir.path(), "run-1", Some(&value)).unwrap();

        let read_only = guard_edit(dir.path(), "crates/core/src/lib.rs").unwrap();
        assert!(
            read_only.contains("read-only protected path"),
            "{read_only}"
        );
        let ask = guard_edit(dir.path(), "crates/auth/src/token.rs").unwrap();
        assert!(ask.contains("needs an architect's approval"), "{ask}");
        assert!(ask.contains("escalation lines for auth"), "{ask}");
        // The ticket declared only http, but declared scope stays advisory
        // in an IDE session: only protected paths are blocked.
        assert_eq!(guard_edit(dir.path(), "crates/other/src/lib.rs"), None);
        assert_eq!(guard_edit(dir.path(), "crates/http/src/routes.rs"), None);
    }

    #[test]
    fn edits_are_allowed_without_a_contract() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(guard_edit(dir.path(), "crates/core/src/lib.rs"), None);
    }

    const GUARDRAIL_REPLY: &str = "The importer needs a CSV parser.\nRUSTGRID_AGENT_STATUS: ESCALATE\nRUSTGRID_ESCALATION_BOUNDARIES:\nRUSTGRID_ESCALATION_GUARDRAILS: scope.dependencies\nRUSTGRID_ESCALATION_REASON: Adding the csv crate is a new dependency.\nRUSTGRID_PROPOSED_CHANGE: Add csv 1.3.";

    #[test]
    fn a_reply_escalating_an_ask_guardrail_raises_it_with_guardrail_ids() {
        let dir = tempfile::tempdir().unwrap();
        let text = prepare(dir.path(), "run-1", Some(&contract("run-1"))).unwrap();
        assert!(text.contains("RUSTGRID_ESCALATION_GUARDRAILS"), "{text}");
        let document = fs::read_to_string(dir.path().join(DOCUMENT_FILE)).unwrap();
        assert!(
            document.contains("RUSTGRID_ESCALATION_GUARDRAILS:"),
            "{document}"
        );

        let (client, requests) = crate::api::test_support::run_server(vec![(
            "201 Created",
            r#"{"id":"esc-1","agent_run_id":"run-1","architecture_version":2,"boundary_ids":[],"guardrail_ids":["scope.dependencies"],"reason":"csv","source":"agent","status":"open"}"#.into(),
        )]);
        escalate_from_reply(&client, dir.path(), "run-1", GUARDRAIL_REPLY);
        let request = requests.recv().unwrap();
        assert!(request.starts_with("POST /agent-runs/run-1/architecture-escalations "));
        let body: Value = serde_json::from_str(&request[request.find('{').unwrap()..]).unwrap();
        assert_eq!(body["guardrail_ids"], json!(["scope.dependencies"]));
        assert_eq!(body["boundary_ids"], json!([]));
        assert_eq!(take_problem(dir.path()), None);
    }

    #[test]
    fn an_older_server_refusing_guardrail_ids_is_told_with_the_next_prompt() {
        let dir = tempfile::tempdir().unwrap();
        prepare(dir.path(), "run-1", Some(&contract("run-1"))).unwrap();
        let (client, _) = crate::api::test_support::run_server(vec![(
            "422 Unprocessable Entity",
            "Failed to deserialize the JSON body into the target type: unknown field `guardrail_ids`".into(),
        )]);
        escalate_from_reply(&client, dir.path(), "run-1", GUARDRAIL_REPLY);
        let problem = take_problem(dir.path()).unwrap();
        assert!(
            problem.contains("Could not escalate guardrail scope.dependencies"),
            "{problem}"
        );
        assert!(
            problem.contains("does not accept guardrail escalations yet"),
            "{problem}"
        );
        // Told once.
        assert_eq!(take_problem(dir.path()), None);
    }

    #[test]
    fn a_guardrail_refused_by_rustgrid_is_explained() {
        for (body, expected) in [
            (
                r#"{"code":"architecture_guardrail_unknown","details":{"guardrail_id":"scope.dependencies"}}"#,
                "not a guardrail it knows",
            ),
            (
                r#"{"code":"architecture_guardrail_not_ask","details":{"guardrail_id":"scope.dependencies","level":"block"}}"#,
                "is at level block",
            ),
        ] {
            let dir = tempfile::tempdir().unwrap();
            prepare(dir.path(), "run-1", Some(&contract("run-1"))).unwrap();
            let (client, _) =
                crate::api::test_support::run_server(vec![("400 Bad Request", body.into())]);
            escalate_from_reply(&client, dir.path(), "run-1", GUARDRAIL_REPLY);
            let problem = take_problem(dir.path()).unwrap();
            assert!(problem.contains(expected), "{problem}");
        }
    }
}
