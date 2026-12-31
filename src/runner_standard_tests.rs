//! AGENT-114: delivered Standard runs through [`execute_claimed`], the entry
//! every claimed run goes through, on a hosted disposable-VM configuration.
//!
//! Real: the manifest read and its validation (the policy hash included),
//! the journal, the reporter, the supervisor's lease, the executor, the
//! agent session loop with its model gateway token and completion evidence,
//! the site folder, the submission and the run's ending. Stand-ins: the
//! agent is a stub `codex` script named by the policy (no model is called),
//! RustGrid is a loopback server whose Standard source answers are the ones
//! recorded from the real backend (`tests/fixtures/standard_source`), the
//! opt-in is set for the test's thread instead of the process environment,
//! and the run user is the account the test runs as (no `sudo`).
use std::{
    os::unix::fs::PermissionsExt as _,
    path::{Path, PathBuf},
    sync::Mutex,
};

use serde_json::Value;
use sha2::{Digest, Sha256};

use super::*;
use crate::{
    api::test_support::{Routed, routed_server},
    config::hosted_config,
    credentials::{CredentialSource, CredentialStore},
};

const RECORDED: &str = include_str!("../tests/fixtures/standard_source/backend_exchanges.json");
const TITLE: &str = "The bakery's first site, with its booking link";
const FIRST_SITE: &str = r#"mkdir -p site
printf '%s' '{"format":1,"builder":"static","output":"site"}' > rustgrid-site.json
printf '%s\n' '<!doctype html><title>Corner Bakery</title><h1>Corner Bakery</h1><a href="https://booking.example/corner-bakery">Book a table</a>' > site/index.html
printf 'Corner Bakery\n' > README.md
"#;
const DONE: &str = "The site has its first page.\nRUSTGRID_IMPLEMENTATION_COMPLETE: YES\nRUSTGRID_FOCUSED_VALIDATION: DEFERRED_TO_WORKER\nRUSTGRID_VALIDATION_REASON: RustGrid builds and previews the site after this session\nRUSTGRID_AGENT_STATUS: COMPLETED";

/// An agent's verified account of a site it left as it is: a passing check
/// and the no-change declaration.
const CHECKED: &str = r#"{"type":"item.completed","item":{"id":"stub-check","type":"command_execution","command":"test -d .","status":"completed","exit_code":0}}"#;
const NOTHING_TO_DO: &str = "Nothing in the site needs to change for this ticket.\nRUSTGRID_NO_CHANGE: ALREADY_SATISFIED\nRUSTGRID_FOCUSED_VALIDATION: PASSED\nRUSTGRID_AGENT_STATUS: COMPLETED";

fn stub_agent(tools: &Path, edit: &str) -> PathBuf {
    stub_agent_saying(tools, edit, "", DONE)
}

/// A stub agent that runs `edit`, reports `events` (JSON lines) and ends
/// with `message`.
fn stub_agent_saying(tools: &Path, edit: &str, events: &str, message: &str) -> PathBuf {
    let directory = tools.join("bin");
    std::fs::create_dir_all(&directory).unwrap();
    let path = directory.join("codex");
    let event = json!({
        "type": "item.completed",
        "item": {"id": "stub-0", "type": "agent_message", "text": message}
    });
    let log = tools.join("sessions.log");
    let environment = tools.join("environment.txt");
    std::fs::write(
        &path,
        format!(
            "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then echo 'codex-cli 0.0.0'; exit 0; fi\ncat > '{prompt}'\npwd >> '{log}'\nenv > '{environment}'\n{edit}\ncat <<'AGENT_EVENTS'\n{events}\n{event}\nAGENT_EVENTS\n",
            prompt = tools.join("prompt.txt").display(),
            log = log.display(),
            environment = environment.display(),
        ),
    )
    .unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
}

const WITH_ENV_FILE: &str = "printf 'SYNTHETIC=1\\n' > site/.env\n";
const NOTES: &str =
    "printf 'Corner Bakery\\n\\nOpening hours live in site/index.html.\\n' > README.md\n";

fn is_source_route(path: &str) -> bool {
    path.ends_with("/standard-source") || path.ends_with("/standard-source?with_submission=true")
}

/// One run as RustGrid hands it over, on its own hosted VM.
struct Delivered {
    tools: tempfile::TempDir,
    app: AppContext,
    api: RustGridClient,
    received: Arc<Mutex<Vec<Routed>>>,
    run: AgentRun,
    ticket: Ticket,
    exchanges: Vec<Value>,
}

/// A delivered run whose Standard source route gives the answers recorded
/// in `scenarios`, in order, and whose agent runs `edit` in its folder.
fn delivered(scenarios: &[&str], title: &str, edit: &str) -> Delivered {
    delivered_to(scenarios, title, |tools| stub_agent(tools, edit))
}

/// As [`delivered`], with the agent command `agent` makes.
fn delivered_to(scenarios: &[&str], title: &str, agent: impl Fn(&Path) -> PathBuf) -> Delivered {
    delivered_with(scenarios, title, agent, |_| {})
}

/// Modify the recorded exchanges for a synthetic response of an additive
/// contract. Such an exchange is not itself a new backend recording.
fn delivered_with(
    scenarios: &[&str],
    title: &str,
    agent: impl Fn(&Path) -> PathBuf,
    transform: impl FnOnce(&mut Vec<Value>),
) -> Delivered {
    let fixture: Value = serde_json::from_str(RECORDED).unwrap();
    let run_id = fixture["scenarios"][scenarios[0]]["run_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let mut exchanges: Vec<Value> = scenarios
        .iter()
        .flat_map(|name| {
            let scenario = &fixture["scenarios"][*name];
            assert_eq!(scenario["run_id"], run_id.as_str());
            scenario["exchanges"].as_array().unwrap().clone()
        })
        .collect();
    transform(&mut exchanges);
    let tools = tempfile::tempdir().unwrap();
    let program = agent(tools.path());
    let policy = json!({
        "policy_version": 2, "source_mode": "standard",
        "agent": {"provider": "codex",
            "command": [program, "exec", "--json", "--model", "gpt-6.3-astra", "-"],
            "environment_allowlist": ["PATH"]},
        "sandbox": {"mode":"workspace_write","network_access":true,"writable_roots":["."],"approval_policy":"never"},
        "timeout_seconds": 3600, "quality_gates": []
    });
    // The hand-over as RustGrid signs it: the hash is of the policy that
    // names the mode.
    let manifest = json!({
        "manifest_version": 2, "project_id": "project", "project_key": "P", "project_name": "Test",
        "ticket_id": "ticket", "ticket_key": "P-1", "ticket_title": title,
        "run": {"id": run_id, "ticket_id": "ticket", "metadata": {}},
        "execution_policy": policy,
        "execution_policy_sha256": hex::encode(Sha256::digest(policy.to_string()))
    })
    .to_string();
    let token = json!({
        "sequence": 1, "data": {}, "token": "rgmg_fixture",
        "expires_at": "2099-01-01T00:00:00Z", "provider": "openai",
        "model": "gpt-6.3-astra", "base_path": "/agent-gateway/openai"
    })
    .to_string();
    let ticket_json = json!({"id": "ticket", "key": "P-1", "title": title, "status": "todo"});
    let run_json = json!({"id": run_id, "ticket_id": "ticket", "row_version": 2}).to_string();
    let next = Mutex::new(0usize);
    let (answers, ticket_answer) = (exchanges.clone(), ticket_json.to_string());
    let (api, received) = routed_server(move |request: &Routed| {
        let path = request.path.as_str();
        if is_source_route(path) {
            let mut next = next.lock().unwrap();
            let exchange = answers
                .get(*next)
                .expect("more Standard source requests than were recorded");
            *next += 1;
            let status = match exchange["status"].as_u64().unwrap() {
                200 => "200 OK",
                400 => "400 Bad Request",
                403 => "403 Forbidden",
                409 => "409 Conflict",
                other => panic!("no status line for a recorded {other}"),
            };
            return (
                status,
                exchange["response_body"].as_str().unwrap().to_owned(),
            );
        }
        let body = if path.ends_with("/manifest") {
            manifest.clone()
        } else if path.ends_with("/model-gateway-token") {
            token.clone()
        } else if path.ends_with("/lease")
            || (request.method == "PATCH" && path.starts_with("/agent-runs/"))
        {
            run_json.clone()
        } else if path.contains("/events?") {
            r#"{"items":[],"next_sequence":0}"#.to_owned()
        } else if path.ends_with("/events") {
            r#"{"sequence":1,"data":{}}"#.to_owned()
        } else if path == "/tickets/ticket" {
            ticket_answer.clone()
        } else {
            "{}".to_owned()
        };
        ("200 OK", body)
    });
    let local = "http://127.0.0.1:9".to_owned();
    let workspaces = tools.path().join("workspaces");
    std::fs::create_dir_all(&workspaces).unwrap();
    let installation = "6f1c1d4e-8a39-4c4d-9a3b-2d9a3b2d9a3b";
    let app = AppContext {
        config: hosted_config(&local, installation, &run_id, "rustgrid-run", &workspaces).unwrap(),
        config_path: tools.path().join("config.json"),
        instance_url: local.clone(),
        api_url: local.clone(),
        api_key: None,
        worker_id: Some("worker".into()),
        tenant_id: None,
        worker_name: None,
        installation_id: installation.into(),
        credential_source: CredentialSource::Missing,
        credential_expires_at_unix: None,
        credential_store: CredentialStore::new(&local, installation).unwrap(),
        credentials_path: tools.path().join("no-credentials"),
        workspace_root: workspaces,
    };
    let mut ticket: Ticket = serde_json::from_value(ticket_json).unwrap();
    ticket.row_version = 1;
    Delivered {
        tools,
        app,
        api,
        received,
        run: AgentRun {
            id: run_id,
            ticket_id: "ticket".into(),
            row_version: 1,
        },
        ticket,
        exchanges,
    }
}

impl Delivered {
    /// Runs the delivered run the way the watcher does, opted in.
    fn execute(&self) -> Result<String> {
        self.execute_opted(true)
    }

    fn execute_opted(&self, opted_in: bool) -> Result<String> {
        crate::standard::tests::ENABLED.with(|on| on.set(opted_in));
        crate::executor::test_support::RUN_USER_IS_THIS_ACCOUNT.with(|on| on.set(true));
        let result = execute_claimed(
            &self.app,
            &self.api,
            &connected_worker(&self.app, "worker"),
            &self.run,
            &self.ticket,
            Arc::new(AtomicBool::new(true)),
            false,
        );
        crate::standard::tests::ENABLED.with(|on| on.set(false));
        crate::executor::test_support::RUN_USER_IS_THIS_ACCOUNT.with(|on| on.set(false));
        result.map(|summary| summary.output_summary())
    }

    fn requests(&self) -> Vec<Routed> {
        self.received.lock().unwrap().clone()
    }

    /// The folders the agent was started in, one line a session.
    fn sessions(&self) -> Vec<String> {
        std::fs::read_to_string(self.tools.path().join("sessions.log"))
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    fn read(&self, name: &str) -> String {
        std::fs::read_to_string(self.tools.path().join(name)).unwrap()
    }

    /// The run's phase in its durable journal, read back from disk as a
    /// later worker process would read it.
    fn journal_phase(&self) -> String {
        let path = self
            .app
            .workspace_root
            .join(&self.run.id)
            .join("journal.json");
        let journal: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        assert_eq!(journal["run_id"], self.run.id.as_str());
        journal["phase"].as_str().unwrap().to_owned()
    }

    fn site_folder(&self) -> PathBuf {
        self.app.workspace_root.join(&self.run.id).join("site")
    }

    /// The worker asked the Standard source route exactly what the real
    /// backend was asked when it gave the recorded answers.
    fn assert_recorded_source_requests(&self) {
        let sent: Vec<Routed> = self
            .requests()
            .into_iter()
            .filter(|request| is_source_route(&request.path))
            .collect();
        assert_eq!(sent.len(), self.exchanges.len(), "{sent:?}");
        for (sent, recorded) in sent.iter().zip(&self.exchanges) {
            assert_eq!(sent.method, recorded["method"].as_str().unwrap());
            let query = if sent.method == "GET" {
                "?with_submission=true"
            } else {
                ""
            };
            assert_eq!(
                format!("/api/v1{}", sent.path),
                format!("{}{query}", recorded["path"].as_str().unwrap())
            );
            assert_eq!(sent.body, recorded["request_body"].as_str().unwrap());
        }
    }

    /// The run's step log as RustGrid received it: `(key, status, summary)`.
    fn steps(&self) -> Vec<(String, String, String)> {
        self.requests()
            .iter()
            .filter(|request| request.path.ends_with("/steps"))
            .map(|request| {
                let step: Value = serde_json::from_str(&request.body).unwrap();
                let text = |name: &str| step[name].as_str().unwrap().to_owned();
                (text("step_key"), text("status"), text("summary"))
            })
            .collect()
    }

    /// The run's phases, in the order its events carried them.
    fn phases(&self) -> Vec<String> {
        let mut phases = Vec::<String>::new();
        for request in self.requests() {
            if !request.path.ends_with("/events") {
                continue;
            }
            let event: Value = serde_json::from_str(&request.body).unwrap();
            let phase = event["data"]["phase"].as_str().unwrap().to_owned();
            if phases.last() != Some(&phase) {
                phases.push(phase);
            }
        }
        phases
    }

    /// How the run was ended at RustGrid: the last update of the run.
    fn ending(&self) -> Value {
        let run = format!("/agent-runs/{}", self.run.id);
        self.requests()
            .iter()
            .rev()
            .find(|request| request.method == "PATCH" && request.path == run)
            .map(|request| serde_json::from_str(&request.body).unwrap())
            .expect("the run was never ended at RustGrid")
    }

    /// A refused run: it failed with `words`, the failed step and the run's
    /// ending carry them, and nothing the route answered went anywhere.
    fn assert_refused_with(&self, result: &Result<String>, words: &str) {
        let error = format!("{:#}", result.as_ref().unwrap_err());
        assert!(error.contains(words), "{error}");
        assert!(
            self.steps().contains(&(
                "standard-build-failed".into(),
                "failed".into(),
                words.into()
            )),
            "{:?}",
            self.steps()
        );
        let ending = self.ending();
        assert_eq!(ending["status"], "failed");
        assert!(ending["error_message"].as_str().unwrap().contains(words));
        let refusal: Value = serde_json::from_str(
            self.exchanges.last().unwrap()["response_body"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        let server_words = [
            refusal["message"].as_str().unwrap(),
            refusal["request_id"].as_str().unwrap(),
        ];
        for request in self.requests() {
            // Where the fixed words say what RustGrid's own message says,
            // they are still the worker's: only the rest tells them apart.
            for server in server_words
                .iter()
                .filter(|server| !words.contains(**server))
            {
                assert!(!request.body.contains(server), "{request:?}");
            }
        }
        assert!(!self.site_folder().exists());
        // The journal ended where the run's last event did.
        assert_eq!(Some(&self.journal_phase()), self.phases().last());
        assert_eq!(self.journal_phase(), "blocked");
    }
}

fn step_keys(steps: &[(String, String, String)]) -> Vec<&str> {
    steps.iter().map(|(key, _, _)| key.as_str()).collect()
}

#[test]
fn an_admitted_run_has_its_agent_build_the_site_and_rustgrid_builds_it() {
    let run = delivered(&["first_build"], TITLE, FIRST_SITE);
    let summary = run.execute().unwrap();
    assert_eq!(
        summary,
        "Submitted the Standard site source; a new preview version was built"
    );
    // The agent ran once, in the run's site folder, as the policy's command.
    assert_eq!(
        run.sessions(),
        [run.site_folder()
            .canonicalize_parent()
            .display()
            .to_string()]
    );
    // It was given the ticket and the site's rules, and no worker credential.
    let prompt = run.read("prompt.txt");
    assert!(prompt.contains(TITLE) && prompt.contains("rustgrid-site.json"));
    let environment = run.read("environment.txt");
    assert!(environment.contains("RUSTGRID_MODEL_GATEWAY_TOKEN=rgmg_fixture"));
    for given in [&prompt, &environment] {
        assert!(!given.contains("test-key"), "{given}");
        assert!(!given.contains("RUSTGRID_API_KEY"), "{given}");
    }
    // The folder went to RustGrid as files: the bytes the backend was sent.
    run.assert_recorded_source_requests();
    let submitted = &run
        .requests()
        .into_iter()
        .rfind(|request| is_source_route(&request.path))
        .unwrap()
        .body;
    assert!(!submitted.contains(".git"), "{submitted}");
    // The run's states and its step log.
    assert_eq!(run.phases(), ["executing", "publishing"]);
    let steps = run.steps();
    assert_eq!(
        step_keys(&steps),
        [
            "codex-running",
            "codex-model-gateway-completed",
            "codex-completion-ready-completed",
            "codex-completed",
            "standard-build-completed",
        ],
        "{steps:?}"
    );
    assert_eq!(
        run.ending(),
        json!({"status": "succeeded", "output_summary": summary})
    );
    assert_eq!(run.journal_phase(), "succeeded");
    assert!(!run.site_folder().exists());
}

#[test]
fn an_admitted_run_changes_the_site_rustgrid_served() {
    let title = "Notes for whoever changes the site next";
    let run = delivered(&["unchanged"], title, NOTES);
    assert_eq!(
        run.execute().unwrap(),
        "Submitted the Standard site source; the latest preview already serves this release"
    );
    run.assert_recorded_source_requests();
    assert_eq!(run.sessions().len(), 1);
}

#[test]
fn a_restarted_run_does_the_same_work_and_rustgrid_replays_its_build() {
    let run = delivered(&["first_build", "retry_replays"], TITLE, FIRST_SITE);
    run.execute().unwrap();
    // The worker starts over with the same run: nothing of the first
    // attempt is in its memory, and the work is done again.
    assert_eq!(
        run.execute().unwrap(),
        "The Standard site source was already submitted; its preview version stands"
    );
    assert_eq!(run.sessions().len(), 2);
    // Both attempts sent the same request under the same key, so RustGrid
    // answered the second with the first one's build.
    run.assert_recorded_source_requests();
    let submissions: Vec<String> = run
        .requests()
        .into_iter()
        .filter(|request| request.method == "POST" && is_source_route(&request.path))
        .map(|request| request.body)
        .collect();
    assert_eq!(submissions.len(), 2);
    assert_eq!(submissions[0], submissions[1]);
    assert_eq!(run.ending()["status"], "succeeded");
}

#[test]
fn a_run_rustgrid_did_not_admit_never_starts_its_agent() {
    for (scenario, words) in [
        (
            "denied_not_admitted",
            "Standard source refused: the run was not admitted to its site (standard_run_not_admitted)",
        ),
        (
            "denied_not_bound",
            "Standard source refused: this worker is not the run's managed worker, or the run is not running on an approved model (standard_source_not_bound)",
        ),
    ] {
        let run = delivered(&[scenario], TITLE, FIRST_SITE);
        let result = run.execute();
        run.assert_refused_with(&result, words);
        run.assert_recorded_source_requests();
        assert!(run.sessions().is_empty(), "{scenario}");
        assert_eq!(step_keys(&run.steps())[0], "standard-build-failed");
        assert!(
            !run.requests()
                .iter()
                .any(|request| request.path.ends_with("/model-gateway-token")),
            "{scenario}"
        );
    }
}

#[test]
fn a_site_that_moved_under_the_run_is_refused_in_fixed_words() {
    let run = delivered(&["head_moved"], TITLE, FIRST_SITE);
    let result = run.execute();
    run.assert_refused_with(
        &result,
        "Standard build refused: the site's source moved since this run read it (source_head_moved)",
    );
    run.assert_recorded_source_requests();
    assert_eq!(run.sessions().len(), 1);
}

#[test]
fn a_site_the_builder_refuses_ends_the_run_with_the_reason_in_fixed_words() {
    let edit = format!("{FIRST_SITE}{WITH_ENV_FILE}");
    let run = delivered(&["build_refused"], TITLE, &edit);
    let result = run.execute();
    run.assert_refused_with(
        &result,
        "Standard build refused: credentials, keys, logs and dependency folders are not kept in a site (forbidden_file)",
    );
    run.assert_recorded_source_requests();
    assert_eq!(run.phases().first().map(String::as_str), Some("executing"));
}

/// A run whose agent verifiably changed nothing, on the site the first
/// recorded read of `scenario` serves.
fn left_as_it_was(scenario: &str) -> (Delivered, Result<String>) {
    let mut run = delivered_to(&[scenario], TITLE, |tools| {
        stub_agent_saying(tools, "", CHECKED, NOTHING_TO_DO)
    });
    // Only the read is expected: a submission would be answered, and seen.
    run.exchanges.truncate(1);
    let result = run.execute();
    assert_eq!(run.sessions().len(), 1);
    run.assert_recorded_source_requests();
    assert!(!run.site_folder().exists());
    (run, result)
}

#[test]
fn a_first_build_whose_agent_added_nothing_is_not_delivered() {
    let words = "The Standard site has no source yet and the agent session added none; nothing was built (standard_no_output)";
    let (run, result) = left_as_it_was("first_build");
    assert_eq!(
        run.exchanges[0]["response_body"],
        r#"{"head":null,"files":[]}"#
    );
    let error = format!("{:#}", result.unwrap_err());
    assert!(error.contains(words), "{error}");
    // The run ended failed, in the fixed words, from the check of the folder.
    assert_eq!(run.phases(), ["executing", "verifying", "blocked"]);
    let steps = run.steps();
    assert!(
        steps.contains(&(
            "standard-build-failed".into(),
            "failed".into(),
            words.into()
        )),
        "{steps:?}"
    );
    let ending = run.ending();
    assert_eq!(ending["status"], "failed");
    assert!(ending["error_message"].as_str().unwrap().contains(words));
    assert!(ending.get("output_summary").is_none(), "{ending}");
    assert_eq!(run.journal_phase(), "blocked");
    // Nothing anywhere says a site was delivered. The session's own
    // telemetry may say the session ended well: it did, with no change.
    assert!(!step_keys(&steps).contains(&"standard-build-completed"));
    for request in run.requests() {
        let session_telemetry = request.path.ends_with("/telemetry/batch");
        for claim in [
            "Submitted",
            "preview version",
            "awaiting_review",
            "publishing",
            "succeeded",
        ] {
            assert!(
                !request.body.contains(claim) || (claim == "succeeded" && session_telemetry),
                "{claim}: {request:?}"
            );
        }
    }
}

#[test]
fn a_served_site_its_agent_left_unchanged_stands_and_is_reported_unchanged() {
    let words = "The agent session left the Standard site unchanged; its existing source and preview stand, and nothing was submitted";
    let (run, result) = left_as_it_was("unchanged");
    assert!(
        run.exchanges[0]["response_body"]
            .as_str()
            .unwrap()
            .contains("site/index.html")
    );
    assert_eq!(result.unwrap(), words);
    // Checked, and neither published nor waiting for a review of anything.
    assert_eq!(run.phases(), ["executing", "verifying"]);
    let step = run
        .requests()
        .into_iter()
        .rfind(|request| request.path.ends_with("/steps"))
        .map(|request| serde_json::from_str::<Value>(&request.body).unwrap())
        .unwrap();
    assert_eq!(step["step_key"], "standard-build-completed");
    assert_eq!(step["summary"], words);
    assert_eq!(step["metadata"]["outcome"], "unchanged");
    assert_eq!(step["metadata"]["submitted"], false);
    assert_eq!(
        run.ending(),
        json!({"status": "succeeded", "output_summary": words})
    );
    // The durable journal agrees with what RustGrid was told.
    assert_eq!(run.journal_phase(), "succeeded");
    for request in run.requests() {
        for claim in [
            "Submitted",
            "was built",
            "awaiting_review",
            "publishing",
            "\"built\"",
        ] {
            assert!(!request.body.contains(claim), "{claim}: {request:?}");
        }
    }
}

#[test]
fn a_worker_without_the_opt_in_ends_the_run_before_any_site_request() {
    let run = delivered(&["first_build"], TITLE, FIRST_SITE);
    let error = format!("{:#}", run.execute_opted(false).unwrap_err());
    assert!(
        error.contains("Standard builds are disabled on this worker"),
        "{error}"
    );
    assert!(run.sessions().is_empty());
    assert!(
        !run.requests()
            .iter()
            .any(|request| is_source_route(&request.path))
    );
}

#[path = "runner_standard_readback_tests.rs"]
mod readback_tests;

/// The folder as the agent's `pwd` names it: temporary folders are reached
/// through a link on some systems.
trait CanonicalParent {
    fn canonicalize_parent(&self) -> PathBuf;
}

impl CanonicalParent for PathBuf {
    fn canonicalize_parent(&self) -> PathBuf {
        let parent = self.parent().unwrap().canonicalize().unwrap();
        parent.join(self.file_name().unwrap())
    }
}
