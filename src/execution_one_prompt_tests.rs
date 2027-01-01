//! RUSTGRID-198 run fc9c143d: on a route that takes one prompt per run (the
//! OpenAI Agents API), a session that ends without complete evidence cannot
//! be restarted with a compact handoff. These run the real session loop with
//! a stub `codex` (the route switched to one prompt per run), then the real
//! worker gates and the check before the commit, in one checkout. RustGrid
//! is a loopback-only server, so nothing leaves the host.

use std::{os::unix::fs::PermissionsExt as _, sync::Arc};

use super::*;

/// A completion message that declares the implementation complete and says
/// nothing about focused validation.
const COMPLETE_WITHOUT_VALIDATION: &str = "Implemented the change.\nRUSTGRID_IMPLEMENTATION_COMPLETE: YES\nRUSTGRID_AGENT_STATUS: COMPLETED";
/// A later completion message that takes the declaration back.
const NOT_COMPLETE: &str =
    "Still unfinished.\nRUSTGRID_IMPLEMENTATION_COMPLETE: NO\nRUSTGRID_AGENT_STATUS: COMPLETED";

/// A stub `codex` that runs `edit` in the checkout, then reports each of
/// `messages` as an agent message, in order, and exits cleanly, or, when
/// `silent`, goes quiet until the worker's idle watchdog kills it.
fn stub_codex(directory: &Path, edit: &str, messages: &[&str], silent: bool) -> PathBuf {
    std::fs::create_dir_all(directory).unwrap();
    let path = directory.join("codex");
    let events = messages
        .iter()
        .enumerate()
        .map(|(index, text)| {
            json!({
                "type": "item.completed",
                "item": {"id": format!("stub-{index}"), "type": "agent_message", "text": text}
            })
            .to_string()
        })
        .collect::<Vec<_>>()
        .join("\n");
    std::fs::write(
        &path,
        format!(
            "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then echo 'codex-cli 0.0.0'; exit 0; fi\ncat >/dev/null\necho session >> .git/stub-sessions\n{edit}\ncat <<'AGENT_EVENTS'\n{events}\nAGENT_EVENTS\n{quiet}",
            quiet = if silent { QUIET } else { "" }
        ),
    )
    .unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
}

/// The stub's ending when it goes silent: long past the fixture's idle
/// timeout, never reached in a passing test.
const QUIET: &str = "sleep 60\n";

fn checkout() -> tempfile::TempDir {
    let directory = tempfile::tempdir().unwrap();
    let git = |args: &[&str]| command::checked("git", args, directory.path()).unwrap();
    git(&["init", "--quiet"]);
    // The worker commits the agent's change with `user.useConfigOnly`, so
    // the checkout needs its own identity: a CI runner has none, and must
    // not depend on the developer's global one.
    git(&["config", "user.name", "Test"]);
    git(&["config", "user.email", "test@example.com"]);
    git(&["config", "commit.gpgsign", "false"]);
    std::fs::write(directory.path().join("tracked.txt"), "one\n").unwrap();
    git(&["add", "tracked.txt"]);
    git(&["commit", "--quiet", "-m", "base"]);
    directory
}

/// How a one-prompt run of the stub ended.
#[derive(Debug)]
enum Ending {
    /// The change was committed.
    Committed,
    /// The run stopped for a person (`RunFailure::HumanIntervention`) with
    /// this message, and nothing was committed.
    Stopped(String),
    /// The run failed otherwise, with this message, and nothing was committed.
    Failed(String),
}

/// Runs `implement_and_commit` with the stub on a one-prompt route and
/// `gates` (policy JSON): the real session loop, worker gates, the check
/// before the commit and the commit.
fn run_one_prompt(edit: &str, messages: &[&str], gates: serde_json::Value) -> Ending {
    run_one_prompt_ending(edit, messages, gates, false)
}

/// As [`run_one_prompt`], but the stub goes silent after its messages and the
/// policy's idle timeout is one second.
fn run_one_prompt_silent(edit: &str, messages: &[&str], gates: serde_json::Value) -> Ending {
    run_one_prompt_ending(edit, messages, gates, true)
}

fn run_one_prompt_ending(
    edit: &str,
    messages: &[&str],
    gates: serde_json::Value,
    silent: bool,
) -> Ending {
    run_one_prompt_with_limits(
        edit,
        messages,
        gates,
        silent,
        Some(if silent { 1 } else { 600 }),
        600,
        None,
    )
}

/// The same real claimed-run implementation/session/gate path with a
/// signed idle override or an omitted default. Captures reported idle without
/// waiting for an hour or making any provider request.
fn run_one_prompt_with_limits(
    edit: &str,
    messages: &[&str],
    gates: serde_json::Value,
    silent: bool,
    idle_timeout: Option<u64>,
    timeout: u64,
    expected_idle: Option<u64>,
) -> Ending {
    use crate::{
        api::test_support::run_server,
        credentials::{CredentialSource, CredentialStore},
        journal::RunJournal,
    };
    use std::sync::atomic::AtomicI64;

    let checkout = checkout();
    let tools = tempfile::tempdir().unwrap();
    let repo = Repo {
        root: checkout.path().to_path_buf(),
    };
    let program = stub_codex(&tools.path().join("bin"), edit, messages, silent);
    let local = "http://127.0.0.1:9".to_owned();
    let app = AppContext {
        config: serde_json::from_value(json!({})).unwrap(),
        config_path: tools.path().join("config.json"),
        instance_url: local.clone(),
        api_url: local.clone(),
        api_key: None,
        worker_id: None,
        tenant_id: None,
        worker_name: None,
        installation_id: "fixture".into(),
        credential_source: CredentialSource::Missing,
        credential_expires_at_unix: None,
        credential_store: CredentialStore::new(&local, "fixture").unwrap(),
        credentials_path: tools.path().join("no-credentials"),
        workspace_root: tools.path().to_path_buf(),
    };
    let token = json!({
        "sequence": 1,
        "data": {},
        "token": "rgmg_fixture",
        "expires_at": "2026-12-25T12:00:00Z",
        "provider": "openai",
        "model": "gpt-6.3-astra",
        "base_path": "/agent-gateway/openai"
    })
    .to_string();
    let (api, requests) = run_server(vec![("200 OK", token); 512]);
    let journal = RunJournal::create(
        &tools.path().join("journal.json"),
        "fixture-run",
        "fixture-ticket",
    )
    .unwrap();
    let reporter = Reporter::new(
        &api,
        "fixture-run",
        Arc::new(AtomicI64::new(1)),
        "fixture-ticket",
        1,
        journal,
        tools.path(),
    );
    reporter.set_phase(RunPhase::Preparing);
    reporter.set_phase(RunPhase::Executing);
    let run = AgentRun {
        id: "fixture-run".into(),
        ticket_id: "fixture-ticket".into(),
        row_version: 1,
    };
    let ticket: Ticket = serde_json::from_value(json!({
        "id": run.ticket_id, "key": "TEST-1", "title": "One-prompt route fixture"
    }))
    .unwrap();
    let manifest: ExecutionManifest = serde_json::from_value(json!({
        "manifest_version": 1,
        "run": {"id": run.id, "ticket_id": ticket.id},
        "project_id": "fixture-project", "project_key": "TEST", "project_name": "Fixture",
        "ticket_id": ticket.id, "ticket_key": ticket.key, "ticket_title": ticket.title,
        "repository_id": 1, "repository": "fixture/example",
        "clone_url": "https://example.invalid/fixture/example.git", "web_base_url": "https://example.invalid",
        "installation_id": 1, "execution_policy_sha256": "",
        "execution_policy": {
            "policy_version": 2,
            "agent": {
                "provider": "codex",
                "command": [program, "exec", "--json", "--model", "gpt-6.3-astra", "-"],
                "environment_allowlist": ["PATH"],
                "idle_timeout_seconds": idle_timeout
            },
            "quality_gates": gates,
            "timeout_seconds": timeout,
            "sandbox": {"mode": "workspace_write", "network_access": true, "writable_roots": ["."], "approval_policy": "never"}
        }
    }))
    .unwrap();
    manifest.policy().unwrap().validate().unwrap();
    let running = AtomicBool::new(true);
    let baseline = BTreeSet::new();
    let head = || command::checked("git", ["rev-parse", "HEAD"], &repo.root).unwrap();
    let base = head();
    TEST_ONE_PROMPT_ROUTE.with(|route| route.set(true));
    let result = implement_and_commit(ImplementationContext {
        app: &app,
        api: &api,
        run: &run,
        ticket: &ticket,
        reporter: &reporter,
        repo: &repo,
        baseline: &baseline,
        prompt: "Implement the ticket.",
        image_paths: &[],
        running: &running,
        manifest: &manifest,
        executor: &Executor::Local,
        executor_handle: &ExecutionHandle::Local,
    });
    TEST_ONE_PROMPT_ROUTE.with(|route| route.set(false));
    // One prompt per run: the agent ran exactly once, whatever happened.
    let sessions =
        std::fs::read_to_string(repo.root.join(".git/stub-sessions")).unwrap_or_default();
    assert_eq!(sessions.lines().count(), 1, "agent sessions");
    if let Some(expected_idle) = expected_idle {
        let observed = requests
            .try_iter()
            .filter(|request| {
                request
                    .lines()
                    .next()
                    .is_some_and(|line| line.contains("/steps"))
            })
            .filter_map(|request| {
                serde_json::from_str::<serde_json::Value>(request.lines().last()?).ok()
            })
            .find_map(|body| body.get("metadata")?.get("idle_timeout_seconds")?.as_u64());
        assert_eq!(
            observed,
            Some(expected_idle),
            "actual session step reports effective idle timeout"
        );
    }
    match result {
        Ok(ImplementationResult::Committed(commit, _)) => {
            assert_ne!(head(), base);
            assert!(head().trim().starts_with(commit.trim()), "{commit}");
            Ending::Committed
        }
        Ok(ImplementationResult::VerifiedUnchanged) => {
            panic!("the stub always changes or declares")
        }
        Err(error) => {
            // Nothing was committed.
            assert_eq!(head(), base);
            if matches!(
                error.downcast_ref::<RunFailure>(),
                Some(RunFailure::HumanIntervention { .. })
            ) {
                Ending::Stopped(format!("{error:#}"))
            } else {
                Ending::Failed(format!("{error:#}"))
            }
        }
    }
}

fn gate(id: &str, command: &str, required: bool) -> serde_json::Value {
    json!({"id": id, "command": command, "required": required, "timeout_seconds": 60})
}

const EDIT: &str = "echo implemented >> tracked.txt";

#[test]
fn a_substantive_one_prompt_run_uses_the_hour_default_and_preserves_a_short_signed_idle() {
    for (idle, expected) in [(None, 3600), (Some(120), 120)] {
        let ending = run_one_prompt_with_limits(
            EDIT,
            &[COMPLETE_WITHOUT_VALIDATION],
            json!([gate("check", "grep -q implemented tracked.txt", true)]),
            false,
            idle,
            12_600,
            Some(expected),
        );
        assert!(matches!(ending, Ending::Committed), "{ending:?}");
    }
}

#[test]
fn a_complete_change_without_focused_validation_is_committed_only_after_a_gate_passes_on_it() {
    let ending = run_one_prompt(
        EDIT,
        &[COMPLETE_WITHOUT_VALIDATION],
        json!([gate("check", "grep -q implemented tracked.txt", true)]),
    );
    assert!(
        matches!(ending, Ending::Committed),
        "a gate that ran in full and passed validates the change: {ending:?}"
    );
}

#[test]
fn a_later_incomplete_declaration_ends_for_a_person_without_a_second_prompt() {
    // The first completion message would qualify; the latest takes it back.
    let ending = run_one_prompt(
        EDIT,
        &[COMPLETE_WITHOUT_VALIDATION, NOT_COMPLETE],
        json!([gate("check", "true", true)]),
    );
    let Ending::Stopped(error) = ending else {
        panic!("the latest declaration decides: {ending:?}");
    };
    assert!(
        error.contains("missing: implementation_complete_declaration"),
        "{error}"
    );
    assert!(error.contains("takes one prompt per run"), "{error}");
    assert!(
        !error.contains(crate::agents_api::REPAIR_UNSUPPORTED),
        "{error}"
    );
}

#[test]
fn no_gate_at_all_validates_nothing_and_nothing_is_committed() {
    let ending = run_one_prompt(EDIT, &[COMPLETE_WITHOUT_VALIDATION], json!([]));
    let Ending::Stopped(error) = ending else {
        panic!("no gate ran: {ending:?}");
    };
    assert!(
        error.contains("no worker quality gate ran in full and passed on the final tree"),
        "{error}"
    );
    assert!(error.contains("Nothing was committed"), "{error}");
}

#[test]
fn a_gate_that_does_not_apply_or_an_optional_gate_that_fails_validates_nothing() {
    // A JavaScript gate in a repository without package.json is skipped;
    // the only other gate is optional and fails. The required gates pass,
    // so the round succeeds, but nothing ran and passed.
    let ending = run_one_prompt(
        EDIT,
        &[COMPLETE_WITHOUT_VALIDATION],
        json!([gate("unit", "npm test", true), gate("lint", "false", false)]),
    );
    let Ending::Stopped(error) = ending else {
        panic!("no gate validated the change: {ending:?}");
    };
    assert!(
        error.contains("no worker quality gate ran in full and passed on the final tree"),
        "{error}"
    );
}

#[test]
fn a_passing_gate_that_does_not_cover_a_changed_rust_file_is_not_enough() {
    let ending = run_one_prompt(
        "mkdir -p src && echo 'fn main() {}' > src/main.rs",
        &[COMPLETE_WITHOUT_VALIDATION],
        json!([gate("check", "true", true)]),
    );
    let Ending::Stopped(error) = ending else {
        panic!("a Rust change needs a cargo gate: {ending:?}");
    };
    assert!(error.contains("covers `src/main.rs`"), "{error}");
}

#[test]
fn a_session_with_no_change_ends_for_a_person() {
    let ending = run_one_prompt(
        ":",
        &[COMPLETE_WITHOUT_VALIDATION],
        json!([gate("check", "true", true)]),
    );
    let Ending::Stopped(error) = ending else {
        panic!("no diff: {ending:?}");
    };
    assert!(error.contains("committable_diff"), "{error}");
}

#[test]
fn a_gate_validates_only_a_full_available_pass_on_its_tree() {
    let mut history = GateHistory::default();
    history.record_validation("full", "tree-1", true, false, false);
    // Unavailable (no tools, no time), parts skipped, or failed: no.
    history.record_validation("unavailable", "tree-1", true, true, false);
    history.record_validation("partial", "tree-1", true, false, true);
    history.record_validation("failed", "tree-1", false, false, false);
    // A pass on an earlier tree does not validate the final one.
    history.record_validation("earlier", "tree-0", true, false, false);
    assert_eq!(history.validated_on("tree-1"), ["full"]);
    assert_eq!(history.validated_on("tree-0"), ["earlier"]);
    assert!(history.validated_on("tree-2").is_empty());
}

#[test]
fn a_silent_session_after_complete_evidence_but_no_validation_goes_to_the_worker_gates_once() {
    // An idle timeout on a one-prompt route is never retried: the session's
    // turn was cancelled. The latest completion decides.
    let ending = run_one_prompt_silent(
        EDIT,
        &[COMPLETE_WITHOUT_VALIDATION],
        json!([gate("check", "grep -q implemented tracked.txt", true)]),
    );
    assert!(matches!(ending, Ending::Committed), "{ending:?}");
}

#[test]
fn a_silent_session_whose_gates_validate_nothing_commits_nothing() {
    let ending = run_one_prompt_silent(EDIT, &[COMPLETE_WITHOUT_VALIDATION], json!([]));
    let Ending::Stopped(error) = ending else {
        panic!("no gate ran: {ending:?}");
    };
    assert!(
        error.contains("no worker quality gate ran in full and passed on the final tree"),
        "{error}"
    );
}

#[test]
fn a_silent_session_after_an_incomplete_declaration_ends_for_a_person() {
    let ending = run_one_prompt_silent(
        EDIT,
        &[COMPLETE_WITHOUT_VALIDATION, NOT_COMPLETE],
        json!([gate("check", "true", true)]),
    );
    let Ending::Stopped(error) = ending else {
        panic!("the latest declaration decides: {ending:?}");
    };
    assert!(
        error.contains("produced no output for 1 seconds"),
        "{error}"
    );
    assert!(
        error.contains("implementation_complete_declaration"),
        "{error}"
    );
    assert!(
        !error.contains(crate::agents_api::REPAIR_UNSUPPORTED),
        "{error}"
    );
    assert!(!error.contains("retained workspace holds"), "{error}");
}

#[test]
fn a_silent_session_before_any_completion_fails_without_a_refused_retry() {
    let ending = run_one_prompt_silent(EDIT, &[], json!([gate("check", "true", true)]));
    let Ending::Failed(error) = ending else {
        panic!("an idle timeout with no completion fails the run: {ending:?}");
    };
    assert!(
        !error.contains(crate::agents_api::REPAIR_UNSUPPORTED),
        "{error}"
    );
}

#[test]
fn a_one_prompt_idle_timeout_decides_from_the_latest_completion() {
    assert_eq!(one_prompt_silent_action(None), OnePromptSilentAction::Fail);
    assert_eq!(
        one_prompt_silent_action(Some(&[])),
        OnePromptSilentAction::Deliver
    );
    assert_eq!(
        one_prompt_silent_action(Some(&[
            "current_focused_validation_or_not_applicable_reason"
        ])),
        OnePromptSilentAction::WorkerGates
    );
    assert_eq!(
        one_prompt_silent_action(Some(&[
            "implementation_complete_declaration",
            "current_focused_validation_or_not_applicable_reason"
        ])),
        OnePromptSilentAction::EndForPerson(vec![
            "implementation_complete_declaration",
            "current_focused_validation_or_not_applicable_reason"
        ])
    );
}
