//! AGENT-108: the agent session a real run starts runs the Codex CLI the
//! run's signed policy pins for its gateway route. Two harmless stub
//! `codex` scripts, one per version, record what ran; RustGrid is a
//! loopback-only server, so nothing leaves the host.

use std::{os::unix::fs::PermissionsExt as _, path::Path, sync::Arc};

use super::*;

/// A stub `codex` in `directory` that reports `version` and appends its
/// version and argv to `log` when it runs as the agent.
fn stub_codex(directory: &Path, version: &str, log: &Path) -> PathBuf {
    std::fs::create_dir_all(directory).unwrap();
    let path = directory.join("codex");
    std::fs::write(
        &path,
        format!(
            r#"#!/bin/sh
if [ "$1" = "--version" ]; then echo 'codex-cli {version}'; exit 0; fi
cat >/dev/null
echo "{version} $*" >> '{log}'
cat <<'AGENT_EVENTS'
{{"type":"item.completed","item":{{"id":"stub","type":"agent_message","text":"Nothing to change.\nRUSTGRID_AGENT_STATUS: COMPLETED"}}}}
AGENT_EVENTS
"#,
            log = log.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
}

fn checkout() -> tempfile::TempDir {
    let directory = tempfile::tempdir().unwrap();
    let git = |args: &[&str]| command::checked("git", args, directory.path()).unwrap();
    git(&["init", "--quiet"]);
    std::fs::write(directory.path().join("tracked.txt"), "one\n").unwrap();
    git(&["add", "tracked.txt"]);
    git(&[
        "-c",
        "user.name=Test",
        "-c",
        "user.email=test@example.com",
        "-c",
        "commit.gpgsign=false",
        "commit",
        "--quiet",
        "-m",
        "base",
    ]);
    directory
}

/// Runs one implementation session of a gateway Codex run on `vendor`'s
/// route whose policy starts `program` and pins `codex_version`, with
/// `extra` standing in for `RUSTGRID_CODEX_EXECUTABLES`.
fn run_pinned_session(
    program: &Path,
    vendor: &str,
    codex_version: Option<&str>,
    extra: &Path,
) -> Result<AgentSession> {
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
    let model = if vendor == "openai" {
        "gpt-6.3-astra"
    } else {
        "grok-4.7"
    };
    // Every call gets the same answer: the gateway token, which reporting
    // ignores, beside the envelope reporting reads.
    let token = json!({
        "sequence": 1,
        "data": {},
        "token": "rgmg_fixture",
        "expires_at": "2026-12-25T12:00:00Z",
        "provider": vendor,
        "model": model,
        "base_path": format!("/agent-gateway/{vendor}")
    })
    .to_string();
    let (api, _requests) = run_server(vec![("200 OK", token); 256]);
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
    let ticket: Ticket = serde_json::from_value(json!({
        "id": "fixture-ticket", "key": "TEST-1", "title": "Pinned Codex fixture"
    }))
    .unwrap();
    let mut agent = json!({
        "provider": "codex",
        "command": [program, "exec", "--json", "--model", model, "-"],
        "environment_allowlist": ["PATH"]
    });
    if let Some(version) = codex_version {
        agent["codex_version"] = version.into();
    }
    let manifest: ExecutionManifest = serde_json::from_value(json!({
        "manifest_version": 1,
        "run": {"id": "fixture-run", "ticket_id": ticket.id},
        "project_id": "fixture-project", "project_key": "TEST", "project_name": "Fixture",
        "ticket_id": ticket.id, "ticket_key": ticket.key, "ticket_title": ticket.title,
        "repository_id": 1, "repository": "fixture/example",
        "clone_url": "https://example.invalid/fixture/example.git", "web_base_url": "https://example.invalid",
        "installation_id": 1, "execution_policy_sha256": "",
        "execution_policy": {
            "policy_version": 2,
            "agent": agent,
            "quality_gates": [],
            "timeout_seconds": 600,
            "sandbox": {"mode": "workspace_write", "network_access": true, "writable_roots": ["."], "approval_policy": "never"}
        }
    }))
    .unwrap();
    manifest.policy().unwrap().validate().unwrap();
    let running = AtomicBool::new(true);
    let context = AgentContext {
        app: &app,
        api: &api,
        ticket: &ticket,
        reporter: &reporter,
        repo: &repo,
        running: &running,
        manifest: &manifest,
        executor: &Executor::Local,
        executor_handle: &ExecutionHandle::Local,
        mission_class: MissionClass::SingleFile,
        budget: MissionClass::SingleFile.budget(),
        baseline: &BTreeSet::new(),
    };
    crate::codex_cli::test_support::EXTRA_EXECUTABLES
        .with(|slot| *slot.borrow_mut() = Some(extra.as_os_str().to_owned()));
    let session = run_agent_session(
        &context,
        "Implement the ticket.",
        &[],
        "codex",
        "Running Codex",
        AgentSessionKind::Implementation,
    );
    crate::codex_cli::test_support::EXTRA_EXECUTABLES.with(|slot| slot.borrow_mut().take());
    session
}

/// How a session ended, for a failure message.
fn outcome(session: &Result<AgentSession>) -> String {
    match session {
        Ok(AgentSession::Delivered(_)) => "delivered".into(),
        Ok(AgentSession::DeliveredForWorkerGates) => "delivered for worker gates".into(),
        Ok(AgentSession::NoChangeNeeded { summary }) => format!("no change: {summary}"),
        Err(error) => format!("{error:#}"),
    }
}

fn ran(log: &Path) -> Vec<String> {
    std::fs::read_to_string(log)
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect()
}

/// The OpenAI route's pin runs the 0.180.0 CLI named beside `PATH`'s, and
/// the xAI route's pin runs the 0.144.4 CLI the policy names, through the
/// same entry point a claimed run uses.
#[test]
fn each_gateway_route_runs_the_codex_its_policy_pins() {
    let tools = tempfile::tempdir().unwrap();
    let log = tools.path().join("ran.log");
    let path_cli = stub_codex(&tools.path().join("path"), "0.144.4", &log);
    let openai_cli = stub_codex(&tools.path().join("openai"), "0.180.0", &log);

    let session = run_pinned_session(&path_cli, "openai", Some("0.180.0"), &openai_cli);
    let ran_openai = ran(&log);
    assert!(
        !ran_openai.is_empty(),
        "no Codex ran: {}",
        outcome(&session)
    );
    assert!(
        ran_openai
            .iter()
            .all(|line| line.starts_with("0.180.0 exec ")),
        "{ran_openai:?}"
    );

    std::fs::remove_file(&log).unwrap();
    let session = run_pinned_session(&path_cli, "xai", Some("0.144.4"), &openai_cli);
    let ran_xai = ran(&log);
    assert!(!ran_xai.is_empty(), "no Codex ran: {}", outcome(&session));
    assert!(
        ran_xai.iter().all(|line| line.starts_with("0.144.4 exec ")),
        "{ran_xai:?}"
    );
}

/// A pin no CLI on the host reports stops the run before any agent starts,
/// and a policy without a pin runs the command it signs.
#[test]
fn a_pin_the_host_lacks_runs_nothing_and_no_pin_runs_the_signed_command() {
    let tools = tempfile::tempdir().unwrap();
    let log = tools.path().join("ran.log");
    let path_cli = stub_codex(&tools.path().join("path"), "0.144.4", &log);
    let missing = tools.path().join("missing/codex");

    let Err(error) = run_pinned_session(&path_cli, "openai", Some("0.180.0"), &missing) else {
        panic!("a pin the host lacks must stop the run");
    };
    assert!(
        matches!(error.downcast_ref::<RunFailure>(),
            Some(RunFailure::HumanIntervention { action }) if action.contains("pins Codex CLI 0.180.0")),
        "{error:#}"
    );
    assert!(ran(&log).is_empty(), "{:?}", ran(&log));

    let _ = run_pinned_session(&path_cli, "openai", None, &missing);
    let ran_unpinned = ran(&log);
    assert!(!ran_unpinned.is_empty());
    assert!(
        ran_unpinned
            .iter()
            .all(|line| line.starts_with("0.144.4 exec "))
    );
}
