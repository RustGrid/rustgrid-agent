//! The recorded tests replay exchanges captured from the real RustGrid
//! backend (`tests/fixtures/standard_source/README.md`): the worker must send
//! exactly the requests that backend answered, and read its real answers.
use super::*;
use crate::{api::test_support::run_server, config::hosted_config};
use serde_json::json;
use std::sync::mpsc::Receiver;

mod modern_interop;

const ID: &str = "9d3d7ee6-0000-4000-8000-000000000001";
const RECORDED: &str = include_str!("../../tests/fixtures/standard_source/backend_exchanges.json");
const OPENAPI: &str = include_str!("../../tests/fixtures/standard_source/openapi_extract.json");
const RECIPE: &str = r#"{"format":1,"builder":"static","output":"site"}"#;
const HOME: &str = "<!doctype html><title>Corner Bakery</title><h1>Corner Bakery</h1><a href=\"https://booking.example/corner-bakery\">Book a table</a>\n";
const FIRST_SUMMARY: &str = "The bakery's first site, with its booking link";
const NOTES_SUMMARY: &str = "Notes for whoever changes the site next";
const SENTINEL: &str = "synthetic-restricted-sentinel";

fn hosted(run: &str) -> Config {
    hosted_config(
        "https://example.invalid",
        "6f1c1d4e-8a39-4c4d-9a3b-2d9a3b2d9a3b",
        run,
        "rustgrid-run",
        Path::new("."),
    )
    .unwrap()
}

fn policy() -> Value {
    json!({
        "policy_version": 2, "source_mode":"standard",
        "agent":{"provider":"codex","command":["codex","exec","--json"],"environment_allowlist":[]},
        "sandbox":{"mode":"workspace_write","network_access":true,"writable_roots":["."],"approval_policy":"never"},
        "timeout_seconds":60, "quality_gates":[]
    })
}

fn manifest(run: &str, policy: &Value, metadata: Value) -> ExecutionManifest {
    serde_json::from_value(json!({
        "manifest_version":2, "project_id":"project", "project_key":"P", "project_name":"Test",
        "ticket_id":"ticket", "ticket_key":"P-1", "ticket_title":"Synthetic",
        "run":{"id":run, "ticket_id":"ticket", "metadata":metadata},
        "execution_policy":policy, "execution_policy_sha256":hex::encode(Sha256::digest(policy.to_string()))
    })).unwrap()
}

thread_local! {
    /// The worker's opt-in, for a test that drives the runner's own entry.
    pub(crate) static ENABLED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// A step that always changes the site and names its change.
type TestStep<'a> = &'a mut dyn FnMut(&Path) -> Step<String>;

/// A Standard run on its own hosted VM, opted in, with `step`.
fn attempt(api: &RustGridClient, run_id: &str, step: Option<TestStep<'_>>) -> Step<Receipt> {
    let step = step.expect("a Standard run has a site step");
    attempt_with(api, run_id, &mut |folder| step(folder).map(Some))
        .map(|receipt| receipt.expect("the step changed the site"))
}

fn attempt_with(api: &RustGridClient, run_id: &str, step: SiteStep<'_>) -> Step<Option<Receipt>> {
    let manifest = manifest(run_id, &policy(), json!({}));
    manifest.validate(run_id, "ticket").unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let result = run(
        api,
        &hosted(run_id),
        &manifest,
        &manifest.policy().unwrap(),
        &AtomicBool::new(true),
        true,
        workspace.path(),
        step,
    )
    .map(|delivery| match delivery {
        Delivery::Submitted(receipt) => Some(receipt),
        Delivery::Recovered(_) | Delivery::Historical(_) => {
            panic!("legacy fixture cannot attest a recovered submission")
        }
        Delivery::Unchanged(_) => None,
    });
    assert!(
        !workspace.path().join("site").exists(),
        "the site folder outlived its attempt"
    );
    result
}

fn write(folder: &Path, path: &str, bytes: &str) {
    let target = folder.join(path);
    fs::create_dir_all(target.parent().unwrap()).unwrap();
    fs::write(target, bytes).unwrap();
}

/// The synthetic site: a recipe, one page with the booking link, and notes
/// outside the output folder.
fn first_site(folder: &Path) -> Step<String> {
    write(folder, "rustgrid-site.json", RECIPE);
    write(folder, "site/index.html", HOME);
    write(folder, "README.md", "Corner Bakery\n");
    Ok(FIRST_SUMMARY.into())
}

/// A change outside the output folder: the same release again.
fn notes_only(folder: &Path) -> Step<String> {
    write(
        folder,
        "README.md",
        "Corner Bakery\n\nOpening hours live in site/index.html.\n",
    );
    Ok(NOTES_SUMMARY.into())
}

/// A site with a file no site may keep.
fn site_with_env_file(folder: &Path) -> Step<String> {
    first_site(folder)?;
    write(folder, "site/.env", "SYNTHETIC=1\n");
    Ok(FIRST_SUMMARY.into())
}

fn never(_: &Path) -> Step<String> {
    panic!("the site step must not run")
}

fn listing(folder: &Path) -> Vec<String> {
    collect_tree(folder, Limits::CONSERVATIVE)
        .unwrap()
        .into_iter()
        .map(|(path, _)| path)
        .collect()
}

fn status_line(status: u64) -> &'static str {
    match status {
        200 => "200 OK",
        400 => "400 Bad Request",
        403 => "403 Forbidden",
        409 => "409 Conflict",
        other => panic!("no status line for a recorded {other}"),
    }
}

/// One recorded scenario: the run it was captured for, and its exchanges
/// in order.
struct Recorded {
    run: String,
    exchanges: Vec<Value>,
}

fn recorded(name: &str) -> Recorded {
    let fixture: Value = serde_json::from_str(RECORDED).unwrap();
    let scenario = &fixture["scenarios"][name];
    Recorded {
        run: scenario["run_id"].as_str().unwrap().to_owned(),
        exchanges: scenario["exchanges"].as_array().unwrap().clone(),
    }
}

impl Recorded {
    /// A loopback server that gives the backend's recorded answers.
    fn serve(&self) -> (RustGridClient, Receiver<String>) {
        run_server(
            self.exchanges
                .iter()
                .map(|exchange| {
                    (
                        status_line(exchange["status"].as_u64().unwrap()),
                        exchange["response_body"].as_str().unwrap().to_owned(),
                    )
                })
                .collect(),
        )
    }

    /// The worker sent what the backend was sent when it gave these
    /// answers: the same calls on the same route, with the same bytes.
    fn assert_same_requests(&self, requests: &Receiver<String>) {
        let sent: Vec<String> = requests.try_iter().collect();
        assert_eq!(sent.len(), self.exchanges.len(), "{sent:?}");
        for (sent, exchange) in sent.iter().zip(&self.exchanges) {
            let path = exchange["path"].as_str().unwrap();
            assert_eq!(
                path,
                format!("/api/v1/agent-runs/{}/standard-source", self.run)
            );
            let method = exchange["method"].as_str().unwrap();
            let query = if method == "GET" {
                "?with_submission=true"
            } else {
                ""
            };
            let line = format!(
                "{method} {}{query} HTTP/1.1\r\n",
                path.strip_prefix("/api/v1").unwrap()
            );
            assert!(sent.starts_with(&line), "{sent}");
            assert!(sent.contains("authorization: bearer test-key\r\n"));
            let body = exchange["request_body"].as_str().unwrap();
            if body.is_empty() {
                assert!(!sent.contains("content-length:"), "{sent}");
            } else {
                assert!(sent.contains("content-type: application/json\r\n"));
                assert!(sent.ends_with(body), "{sent}\n!=\n{body}");
            }
        }
    }

    fn answer(&self, index: usize) -> Value {
        serde_json::from_str(self.exchanges[index]["response_body"].as_str().unwrap()).unwrap()
    }
}

#[test]
fn recorded_first_build_of_an_admitted_run_is_built() {
    let scenario = recorded("first_build");
    assert_eq!(scenario.answer(0), json!({"head": null, "files": []}));
    let (api, requests) = scenario.serve();
    let mut step = |folder: &Path| {
        assert!(listing(folder).is_empty(), "an unbuilt site has no files");
        first_site(folder)
    };
    let receipt = attempt(&api, &scenario.run, Some(&mut step)).unwrap();
    scenario.assert_same_requests(&requests);
    let answer = scenario.answer(1);
    assert_eq!(receipt.outcome, BuildOutcome::Built);
    assert!(!receipt.replayed);
    assert_eq!(receipt.revision, answer["revision"].as_str().unwrap());
    assert_eq!(receipt.release_id, answer["release_id"].as_str().unwrap());
    assert_eq!(
        receipt.version_id.unwrap().to_string(),
        answer["version_id"].as_str().unwrap()
    );
    assert_eq!(
        receipt.message(),
        "Submitted the Standard site source; a new preview version was built"
    );
}

#[test]
fn recorded_retry_of_the_same_work_replays_the_first_build() {
    let first = recorded("first_build");
    let scenario = recorded("retry_replays");
    assert_eq!(scenario.run, first.run);
    // The same work is the same request, key included.
    assert_eq!(
        scenario.exchanges[1]["request_body"],
        first.exchanges[1]["request_body"]
    );
    let (api, requests) = scenario.serve();
    let receipt = attempt(&api, &scenario.run, Some(&mut first_site)).unwrap();
    scenario.assert_same_requests(&requests);
    assert!(receipt.replayed);
    assert_eq!(receipt.outcome, BuildOutcome::Built);
    assert_eq!(
        receipt.revision,
        first.answer(1)["revision"].as_str().unwrap()
    );
    assert_eq!(
        receipt.message(),
        "The Standard site source was already submitted; its preview version stands"
    );
}

#[test]
fn recorded_change_outside_the_output_is_unchanged() {
    let built = recorded("first_build");
    let scenario = recorded("unchanged");
    let head = scenario.answer(0)["head"].as_str().unwrap().to_owned();
    assert_eq!(head, built.answer(1)["revision"].as_str().unwrap());
    let (api, requests) = scenario.serve();
    let mut step = |folder: &Path| {
        // The folder holds exactly the tree the earlier run submitted.
        assert_eq!(
            listing(folder),
            ["README.md", "rustgrid-site.json", "site/index.html"]
        );
        assert_eq!(
            fs::read_to_string(folder.join("site/index.html")).unwrap(),
            HOME
        );
        notes_only(folder)
    };
    let receipt = attempt(&api, &scenario.run, Some(&mut step)).unwrap();
    scenario.assert_same_requests(&requests);
    let sent: Value =
        serde_json::from_str(scenario.exchanges[1]["request_body"].as_str().unwrap()).unwrap();
    assert_eq!(sent["expected_head"], json!(head));
    assert_eq!(receipt.outcome, BuildOutcome::Unchanged);
    assert!(!receipt.replayed);
    assert_eq!(receipt.version_id, None);
    assert_ne!(receipt.revision, head);
    assert_eq!(
        receipt.release_id,
        built.answer(1)["release_id"].as_str().unwrap()
    );
}

#[test]
fn recorded_run_that_was_not_admitted_gets_no_source() {
    let scenario = recorded("denied_not_admitted");
    assert_eq!(scenario.exchanges.len(), 1);
    assert_eq!(scenario.exchanges[0]["status"], 409);
    let (api, requests) = scenario.serve();
    assert_eq!(
        attempt(&api, &scenario.run, Some(&mut never)),
        Err(NOT_ADMITTED)
    );
    scenario.assert_same_requests(&requests);
}

#[test]
fn recorded_worker_of_another_run_is_not_bound() {
    let scenario = recorded("denied_not_bound");
    assert_eq!(scenario.exchanges.len(), 1);
    assert_eq!(scenario.exchanges[0]["status"], 403);
    let (api, requests) = scenario.serve();
    assert_eq!(
        attempt(&api, &scenario.run, Some(&mut never)),
        Err(NOT_BOUND)
    );
    scenario.assert_same_requests(&requests);
}

#[test]
fn recorded_build_on_a_head_that_moved_is_refused() {
    let scenario = recorded("head_moved");
    assert_eq!(scenario.exchanges[1]["status"], 409);
    let (api, requests) = scenario.serve();
    assert_eq!(
        attempt(&api, &scenario.run, Some(&mut first_site)),
        Err(HEAD_MOVED)
    );
    scenario.assert_same_requests(&requests);
}

#[test]
fn recorded_build_the_builder_refuses_names_its_reason() {
    let scenario = recorded("build_refused");
    assert_eq!(scenario.exchanges[1]["status"], 400);
    let (api, requests) = scenario.serve();
    assert_eq!(
        attempt(&api, &scenario.run, Some(&mut site_with_env_file)),
        Err(build_refusal("forbidden_file"))
    );
    scenario.assert_same_requests(&requests);
}

#[test]
fn recorded_key_used_for_another_request_is_refused() {
    let scenario = recorded("key_reused");
    assert_eq!(scenario.exchanges[0]["status"], 409);
    let (api, requests) = scenario.serve();
    assert_eq!(
        resubmit_under_first_key(&api, &scenario.run),
        Err(KEY_REUSED)
    );
    scenario.assert_same_requests(&requests);
}

/// The first build's tree under the first build's key, with another
/// summary: a request the worker never makes by itself, since its key
/// follows the content.
fn resubmit_under_first_key(api: &RustGridClient, run_id: &str) -> Step<Receipt> {
    let folder = tempfile::tempdir().unwrap();
    first_site(folder.path()).unwrap();
    let tree = collect_tree(folder.path(), Limits::CONSERVATIVE).unwrap();
    let run = Uuid::parse_str(run_id).unwrap();
    let key = idempotency_key(run, None, &tree, FIRST_SUMMARY);
    let files: Vec<WireFile> = tree
        .iter()
        .map(|(path, bytes)| WireFile {
            path: path.clone(),
            content_hex: hex::encode(bytes),
        })
        .collect();
    post(
        api,
        run,
        &SubmitRequest {
            expected_head: None,
            files: &files,
            summary: "Another summary under the same key",
            idempotency_key: &key,
        },
        Limits::CONSERVATIVE,
    )
}

/// Every recorded body has the shape the backend's OpenAPI gives it at the
/// same commit: the request's fields are exactly the allowed ones, and the
/// answers carry every required field.
#[test]
fn recorded_bodies_match_the_backend_openapi() {
    let fixture: Value = serde_json::from_str(RECORDED).unwrap();
    let openapi: Value = serde_json::from_str(OPENAPI).unwrap();
    assert_eq!(
        fixture["source"]["backend_commit"],
        openapi["source"]["backend_commit"]
    );
    let route = &openapi["paths"]["/api/v1/agent-runs/{run_id}/standard-source"];
    assert!(route["get"].is_object() && route["post"].is_object());
    let schema = |name: &str| &openapi["components"]["schemas"][name];
    let keys = |value: &Value| -> BTreeSet<String> {
        value.as_object().unwrap().keys().cloned().collect()
    };
    let names = |value: &Value| -> BTreeSet<String> {
        value
            .as_array()
            .unwrap()
            .iter()
            .map(|name| name.as_str().unwrap().to_owned())
            .collect()
    };
    let mut checked = 0;
    for scenario in fixture["scenarios"].as_object().unwrap().values() {
        for exchange in scenario["exchanges"].as_array().unwrap() {
            let answer: Value =
                serde_json::from_str(exchange["response_body"].as_str().unwrap()).unwrap();
            let ok = exchange["status"] == 200;
            if exchange["method"] == "POST" {
                let request: Value =
                    serde_json::from_str(exchange["request_body"].as_str().unwrap()).unwrap();
                let body = schema("SubmitStandardSourceRequest");
                assert_eq!(body["additionalProperties"], false);
                assert_eq!(keys(&request), keys(&body["properties"]));
                assert!(names(&body["required"]).is_subset(&keys(&request)));
                let file = schema("StandardSourceFileDto");
                for sent in request["files"].as_array().unwrap() {
                    assert_eq!(keys(sent), names(&file["required"]));
                }
                if ok {
                    let receipt = schema("SubmitStandardSourceResponse");
                    assert!(names(&receipt["required"]).is_subset(&keys(&answer)));
                    assert!(keys(&answer).is_subset(&keys(&receipt["properties"])));
                    assert!(
                        schema("StandardBuildOutcomeDto")["enum"]
                            .as_array()
                            .unwrap()
                            .contains(&answer["outcome"])
                    );
                }
            } else if ok {
                let source = schema("StandardSourceResponse");
                assert!(names(&source["required"]).is_subset(&keys(&answer)));
                assert!(keys(&answer).is_subset(&keys(&source["properties"])));
            }
            if !ok {
                let status = exchange["status"].to_string();
                let method = exchange["method"].as_str().unwrap().to_lowercase();
                // The backend's document at this commit lists no `409` for
                // the read, though the read answers one for a run that was
                // not admitted (its docs/standard_sites.md says so).
                let undocumented = method == "get" && status == "409";
                assert_eq!(
                    route[&method]["responses"][&status].is_object(),
                    !undocumented,
                    "{method} {status}"
                );
                let envelope = schema("ErrorEnvelope");
                assert!(names(&envelope["required"]).is_subset(&keys(&answer)));
                assert!(keys(&answer).is_subset(&keys(&envelope["properties"])));
                assert!(answer["code"].is_string());
            }
            checked += 1;
        }
    }
    assert!(checked >= 12, "{checked}");
}

#[test]
fn the_key_follows_the_work() {
    let run = Uuid::parse_str(ID).unwrap();
    let tree: Tree = vec![("a".into(), b"1".to_vec()), ("b".into(), b"2".to_vec())];
    let key = idempotency_key(run, None, &tree, "one");
    assert_eq!(key, idempotency_key(run, None, &tree.clone(), "one"));
    assert!(key.len() <= 200 && key.bytes().all(|b| b.is_ascii_graphic()));
    assert!(key.starts_with(&format!("standard-source-{ID}-")));
    let head = "a".repeat(40);
    let moved: Tree = vec![("a".into(), b"12".to_vec()), ("b".into(), Vec::new())];
    let renamed: Tree = vec![("a".into(), b"1".to_vec()), ("c".into(), b"2".to_vec())];
    for other in [
        idempotency_key(Uuid::nil(), None, &tree, "one"),
        idempotency_key(run, Some(&head), &tree, "one"),
        idempotency_key(run, None, &tree, "two"),
        idempotency_key(run, None, &moved, "one"),
        idempotency_key(run, None, &renamed, "one"),
    ] {
        assert_ne!(key, other);
    }
}

#[test]
fn a_lost_answer_is_asked_for_again_and_replays() {
    let scenario = recorded("retry_replays");
    let replay = scenario.exchanges[1]["response_body"]
        .as_str()
        .unwrap()
        .to_owned();
    let (api, requests) = run_server(vec![
        ("200 OK", r#"{"head":null,"files":[]}"#.into()),
        ("502 Bad Gateway", SENTINEL.into()),
        ("200 OK", replay),
    ]);
    let receipt = attempt(&api, &scenario.run, Some(&mut first_site)).unwrap();
    assert!(receipt.replayed);
    let requests: Vec<_> = requests.try_iter().collect();
    assert_eq!(requests.len(), 3);
    // The repeat is the same request: same body, same key.
    assert_eq!(requests[1], requests[2]);
}

/// One way a Standard run is refused before it asks RustGrid anything.
struct Refused<'a> {
    policy: &'a Value,
    metadata: Value,
    config: &'a Config,
    enabled: bool,
    running: bool,
    /// `None`: the policy itself does not validate, or is not dedicated.
    reason: Option<&'static str>,
}

#[test]
fn nothing_is_requested_without_opt_in_binding_policy_or_step() {
    let standard = policy();
    let mut gated = policy();
    gated["quality_gates"] = json!([{"id":"t","command":"true","required":true}]);
    let mut legacy = policy();
    legacy["policy_version"] = json!(1);
    legacy["codex"] = json!({"command":["codex","exec","--json"],"environment_allowlist":[]});
    legacy.as_object_mut().unwrap().remove("agent");
    let mut unselected = policy();
    unselected.as_object_mut().unwrap().remove("source_mode");
    let here = hosted(ID);
    let mut local = hosted(ID);
    local.executor = ExecutorConfig::Local;
    let other_run = hosted("9d3d7ee6-0000-4000-8000-000000000002");
    let admitted = || Refused {
        policy: &standard,
        metadata: json!({}),
        config: &here,
        enabled: true,
        running: true,
        reason: None,
    };
    let cases = [
        Refused {
            enabled: false,
            reason: Some(DISABLED),
            ..admitted()
        },
        Refused {
            policy: &gated,
            ..admitted()
        },
        Refused {
            config: &local,
            reason: Some(NOT_HOSTED),
            ..admitted()
        },
        Refused {
            config: &other_run,
            reason: Some(NOT_BOUND_HERE),
            ..admitted()
        },
        Refused {
            policy: &legacy,
            reason: Some(NOT_BOUND_HERE),
            ..admitted()
        },
        // Run metadata alone selects the path, and is refused on it.
        Refused {
            policy: &unselected,
            metadata: json!({"source_mode":"standard"}),
            reason: Some(NOT_SELECTED),
            ..admitted()
        },
        Refused {
            metadata: json!({"source_mode":"github"}),
            reason: Some(NOT_SELECTED),
            ..admitted()
        },
        Refused {
            running: false,
            reason: Some(STOPPED),
            ..admitted()
        },
    ];
    for case in cases {
        let manifest = manifest(ID, case.policy, case.metadata);
        assert!(manifest.is_standard());
        let Ok(execution) = manifest.policy() else {
            // A policy that does not validate never reaches the mode.
            assert_eq!(case.reason, None);
            continue;
        };
        let (api, requests) = run_server(vec![("200 OK", SENTINEL.into())]);
        let workspace = tempfile::tempdir().unwrap();
        let result = run(
            &api,
            case.config,
            &manifest,
            &execution,
            &AtomicBool::new(case.running),
            case.enabled,
            workspace.path(),
            &mut |folder| never(folder).map(Some),
        );
        assert_eq!(result.err(), Some(case.reason.unwrap_or(POLICY)));
        assert!(requests.try_recv().is_err(), "{:?} asked", case.reason);
    }
}

#[test]
fn a_worker_started_without_the_opt_in_makes_no_request() {
    // `execute` is what the runner calls: off unless the worker was started
    // with `RUSTGRID_STANDARD_ENABLED=1`.
    let manifest = manifest(ID, &policy(), json!({}));
    let (api, requests) = run_server(vec![("200 OK", SENTINEL.into())]);
    let workspace = tempfile::tempdir().unwrap();
    let result = execute(
        &api,
        &hosted(ID),
        &manifest,
        &manifest.policy().unwrap(),
        &AtomicBool::new(true),
        workspace.path(),
        &mut |folder| never(folder).map(Some),
    );
    assert_eq!(result.err(), Some(DISABLED));
    assert!(requests.try_recv().is_err());
}

#[test]
fn a_step_that_changed_nothing_submits_nothing() {
    // An existing site stays as it is.
    let served =
        json!({"head":"a".repeat(40),"files":[{"path":"site/index.html","content_hex":"3c703e"}]});
    let (api, requests) = run_server(vec![
        ("200 OK", served.to_string()),
        ("200 OK", SENTINEL.into()),
    ]);
    assert_eq!(attempt_with(&api, ID, &mut |_| Ok(None)), Ok(None));
    assert_eq!(requests.try_iter().count(), 1);
    // A site without source and a step that added none: no site at all.
    let served = r#"{"head":null,"files":[]}"#.to_owned();
    let (api, requests) = run_server(vec![("200 OK", served), ("200 OK", SENTINEL.into())]);
    assert_eq!(attempt_with(&api, ID, &mut |_| Ok(None)), Err(NO_OUTPUT));
    assert_eq!(requests.try_iter().count(), 1);
}

#[test]
fn what_an_earlier_attempt_left_in_the_folder_is_not_submitted() {
    let manifest = manifest(ID, &policy(), json!({}));
    let workspace = tempfile::tempdir().unwrap();
    write(workspace.path(), "site/site/stale.html", "left behind");
    let receipt = json!({"revision":"a".repeat(40),"release_id":"b".repeat(64),"outcome":"built",
        "version_id":null,"replayed":false});
    let (api, requests) = run_server(vec![
        ("200 OK", r#"{"head":null,"files":[]}"#.to_owned()),
        ("200 OK", receipt.to_string()),
    ]);
    run(
        &api,
        &hosted(ID),
        &manifest,
        &manifest.policy().unwrap(),
        &AtomicBool::new(true),
        true,
        workspace.path(),
        &mut |folder| first_site(folder).map(Some),
    )
    .unwrap();
    let sent = requests.try_iter().nth(1).unwrap();
    assert!(sent.contains("site/index.html") && !sent.contains("stale.html"));
    assert!(!workspace.path().join("site").exists());
}

#[test]
fn a_changed_policy_no_longer_validates() {
    let mut manifest = manifest(ID, &policy(), json!({}));
    manifest.validate(ID, "ticket").unwrap();
    manifest.execution_policy["source_mode"] = json!("github");
    assert!(manifest.validate(ID, "ticket").is_err());
}

#[test]
fn ordinary_sources_keep_the_repository_path() {
    for p in [
        json!({}),
        json!({"source_mode":"github"}),
        json!({"source_mode":"git"}),
        json!({"standard":{"admitted":true}}),
    ] {
        assert!(!selected(&p, &json!({})));
    }
    assert!(selected(&policy(), &json!({})));
    assert!(selected(&json!({}), &json!({"source_mode":"standard"})));
}

#[test]
fn refusals_are_fixed_words_and_never_the_servers() {
    // The backend's envelope, where `error` is the message's old name.
    let body = |code: &str| {
        json!({"code":code,"error":SENTINEL,"message":SENTINEL,"request_id":null}).to_string()
    };
    for (status, answer, expected) in [
        ("401 Unauthorized", body("unauthorized"), UNAUTHORIZED),
        ("403 Forbidden", SENTINEL.into(), NOT_BOUND),
        ("404 Not Found", body("not_found"), NOT_FOUND),
        ("302 Found", SENTINEL.into(), REDIRECT),
        (
            "409 Conflict",
            body("standard_source_lineage_unknown"),
            LINEAGE_UNKNOWN,
        ),
        (
            "503 Service Unavailable",
            body("standard_builds_unavailable"),
            UNAVAILABLE,
        ),
    ] {
        // A `503` is asked again before it is believed.
        let times = if status.starts_with('5') { 3 } else { 1 };
        let (api, requests) = run_server(vec![(status, answer); times]);
        assert_eq!(attempt(&api, ID, Some(&mut never)), Err(expected));
        assert_eq!(requests.try_iter().count(), times);
        assert!(!expected.contains(SENTINEL));
    }
    let empty = r#"{"head":null,"files":[]}"#;
    for (status, answer, expected) in [
        ("409 Conflict", body("build_input_erased"), INPUT_ERASED),
        ("400 Bad Request", body("validation_failed"), INVALID),
        ("413 Payload Too Large", SENTINEL.into(), TOO_LARGE),
        ("200 OK", SENTINEL.into(), RECEIPT),
        (
            "200 OK",
            json!({"revision":"main","release_id":"rel_x","outcome":"built","replayed":false})
                .to_string(),
            RECEIPT,
        ),
        (
            "200 OK",
            json!({"revision":"a".repeat(40),"release_id":"rel_x","outcome":"deployed","replayed":false})
                .to_string(),
            RECEIPT,
        ),
        (
            "400 Bad Request",
            json!({"code":"site_build_refused","details":{"reason":SENTINEL}}).to_string(),
            build_refusal(""),
        ),
        (
            "409 Conflict",
            json!({"error":{"code":"source_head_moved","message":SENTINEL}}).to_string(),
            HEAD_MOVED,
        ),
    ] {
        let (api, requests) = run_server(vec![("200 OK", empty.into()), (status, answer)]);
        assert_eq!(attempt(&api, ID, Some(&mut first_site)), Err(expected));
        assert_eq!(requests.try_iter().count(), 2);
        assert!(!expected.contains(SENTINEL));
    }
    // Unreachable, or failing every time: the stage, and no more.
    let (api, requests) = run_server(Vec::new());
    assert_eq!(attempt(&api, ID, Some(&mut never)), Err(SOURCE));
    assert!(requests.try_recv().is_err());
    let failing = vec![("500 Internal Server Error", SENTINEL.to_owned()); 3];
    let mut answers = vec![("200 OK", empty.to_owned())];
    answers.extend(failing);
    let (api, requests) = run_server(answers);
    assert_eq!(attempt(&api, ID, Some(&mut first_site)), Err(SUBMIT));
    assert_eq!(requests.try_iter().count(), 4);
}

#[test]
fn a_served_tree_that_is_not_a_site_tree_is_never_written() {
    let file = |path: &str, hex: &str| json!({"path":path,"content_hex":hex});
    let head = "b".repeat(40);
    for (head, files) in [
        (json!(head), json!([file("../escape", "00")])),
        (json!(head), json!([file("/etc/passwd", "00")])),
        (json!(head), json!([file("site/../../escape", "00")])),
        (json!(head), json!([file("site\\index.html", "00")])),
        (json!(head), json!([file(".git/config", "00")])),
        (json!(head), json!([file("site/", "00")])),
        (json!(head), json!([file("a", "00"), file("a", "01")])),
        (json!(head), json!([file("a", "00"), file("a/b", "01")])),
        (
            json!(head),
            json!([file("a.txt", "00"), file("a", "00"), file("a/b", "01")]),
        ),
        (json!(head), json!([file("a", "zz")])),
        (json!(head), json!([file("a", "0")])),
        (json!("main"), json!([])),
        (json!(head), json!({"a": "00"})),
    ] {
        let answer = json!({"head": head, "files": files}).to_string();
        let (api, requests) = run_server(vec![("200 OK", answer.clone())]);
        assert_eq!(
            attempt(&api, ID, Some(&mut never)),
            Err(SOURCE_INVALID),
            "{answer}"
        );
        assert_eq!(requests.try_iter().count(), 1);
    }
}

#[test]
fn the_folder_is_submitted_whole_or_not_at_all() {
    let empty = || ("200 OK", r#"{"head":null,"files":[]}"#.to_owned());
    let submitted = |step: TestStep<'_>| {
        let (api, requests) = run_server(vec![empty(), ("200 OK", SENTINEL.into())]);
        let result = attempt(&api, ID, Some(step));
        (result, requests.try_iter().count())
    };
    // The worker's own credential never leaves in a site.
    let mut leaking = |folder: &Path| {
        first_site(folder)?;
        write(folder, "site/config.js", "const key = 'test-key';\n");
        Ok(FIRST_SUMMARY.to_owned())
    };
    assert_eq!(submitted(&mut leaking), (Err(CREDENTIAL), 1));
    let mut leaking = |folder: &Path| first_site(folder).map(|_| "Signed in with test-key".into());
    assert_eq!(submitted(&mut leaking), (Err(CREDENTIAL), 1));
    // A link is not a site file, wherever it points.
    #[cfg(unix)]
    {
        let outside = tempfile::NamedTempFile::new().unwrap();
        fs::write(outside.path(), SENTINEL).unwrap();
        let mut linking = |folder: &Path| {
            first_site(folder)?;
            std::os::unix::fs::symlink(outside.path(), folder.join("site/link.html")).unwrap();
            Ok(FIRST_SUMMARY.to_owned())
        };
        assert_eq!(submitted(&mut linking), (Err(TREE), 1));
    }
    let mut misnamed = |folder: &Path| {
        first_site(folder)?;
        write(folder, "site/what?.html", "x");
        Ok(FIRST_SUMMARY.to_owned())
    };
    assert_eq!(submitted(&mut misnamed), (Err(TREE), 1));
    // A step that fails, or says nothing usable, submits nothing.
    let mut failing = |_: &Path| Err("Synthetic site step failure");
    assert_eq!(
        submitted(&mut failing),
        (Err("Synthetic site step failure"), 1)
    );
    for summary in ["", "  \n", "line\nbreak", &"x".repeat(301)] {
        let mut step = |folder: &Path| first_site(folder).map(|_| summary.to_owned());
        assert_eq!(submitted(&mut step), (Err(SUMMARY), 1));
    }
    // Files are sent sorted by path, each once, as lowercase hexadecimal.
    let (api, requests) = run_server(vec![empty(), ("200 OK", SENTINEL.into())]);
    let mut step = |folder: &Path| {
        write(folder, "b/2.txt", "two");
        write(folder, "a.txt", "\u{0}\u{ff}");
        write(folder, "b/1.txt", "");
        fs::create_dir_all(folder.join("empty/folder")).unwrap();
        Ok("  Three files  ".to_owned())
    };
    assert_eq!(attempt(&api, ID, Some(&mut step)), Err(RECEIPT));
    let request = requests.try_iter().nth(1).unwrap();
    let body: Value = serde_json::from_str(&request[request.find('{').unwrap()..]).unwrap();
    assert_eq!(
        body["files"],
        json!([
            {"path":"a.txt","content_hex":"00c3bf"},
            {"path":"b/1.txt","content_hex":""},
            {"path":"b/2.txt","content_hex":"74776f"}
        ])
    );
    assert_eq!(body["summary"], "Three files");
    assert_eq!(body["expected_head"], Value::Null);
}

/// By hand, against the real backend (`tests/fixtures/standard_source/README.md`):
/// runs this worker's own client and mode against RustGrid's real router,
/// which records the exchanges the tests above replay. `AGENT114_SESSION` is
/// the `session.json` the backend harness wrote.
#[test]
#[ignore = "needs the backend harness of tests/fixtures/standard_source"]
fn live_backend_interoperability() {
    let session: Value = serde_json::from_str(
        &fs::read_to_string(std::env::var("AGENT114_SESSION").unwrap()).unwrap(),
    )
    .unwrap();
    let http = reqwest::blocking::Client::new();
    let fixture = |action: &str| {
        let url = format!("{}/{action}", session["fixture"].as_str().unwrap());
        assert!(
            http.post(url).send().unwrap().status().is_success(),
            "{action}"
        );
    };
    let run_of = |name: &str| {
        session["workers"][name]["run_id"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let worker = |name: &str| {
        RustGridClient::for_tests_with_key(
            session["api"].as_str().unwrap(),
            session["workers"][name]["token"].as_str().unwrap(),
        )
    };

    fixture("scenario/denied_not_admitted");
    assert_eq!(
        attempt(&worker("b"), &run_of("b"), Some(&mut never)),
        Err(NOT_ADMITTED)
    );
    fixture("scenario/denied_not_bound");
    assert_eq!(
        attempt(&worker("a"), &run_of("b"), Some(&mut never)),
        Err(NOT_BOUND)
    );

    fixture("scenario/first_build");
    let first = attempt(&worker("a"), &run_of("a"), Some(&mut first_site)).unwrap();
    assert_eq!(
        (first.outcome, first.replayed),
        (BuildOutcome::Built, false)
    );
    assert!(first.version_id.is_some());
    fixture("scenario/retry_replays");
    let again = attempt(&worker("a"), &run_of("a"), Some(&mut first_site)).unwrap();
    assert_eq!(
        again,
        Receipt {
            replayed: true,
            ..first.clone()
        }
    );
    fixture("scenario/key_reused");
    assert_eq!(
        resubmit_under_first_key(&worker("a"), &run_of("a")),
        Err(KEY_REUSED)
    );

    // A later run of the same site, admitted on the head the first built.
    fixture(&format!("admit/{}", run_of("a2")));
    fixture("scenario/unchanged");
    let unchanged = attempt(&worker("a2"), &run_of("a2"), Some(&mut notes_only)).unwrap();
    assert_eq!(
        (unchanged.outcome, unchanged.replayed, unchanged.version_id),
        (BuildOutcome::Unchanged, false, None)
    );
    assert_eq!(unchanged.release_id, first.release_id);
    assert_ne!(unchanged.revision, first.revision);

    // Two runs admitted on the same empty head: the second finds it moved.
    fixture("scenario/head_moved_setup");
    attempt(&worker("c1"), &run_of("c1"), Some(&mut first_site)).unwrap();
    fixture("scenario/head_moved");
    assert_eq!(
        attempt(&worker("c2"), &run_of("c2"), Some(&mut first_site)),
        Err(HEAD_MOVED)
    );
    fixture("scenario/build_refused");
    assert_eq!(
        attempt(&worker("c2"), &run_of("c2"), Some(&mut site_with_env_file)),
        Err(build_refusal("forbidden_file"))
    );
    fixture("scenario/end");
}
