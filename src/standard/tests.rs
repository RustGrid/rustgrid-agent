use super::*;
use crate::{api::test_support::run_server, config::hosted_config};
use serde_json::json;
use std::path::Path;

const ID: &str = "9d3d7ee6-0000-4000-8000-000000000001";
const SITE: &str = "text <h1>\ninput TITLE\ntext </h1>";
const RESTRICTED: &str = "synthetic-restricted-input";
const REPOSITORY: &str = "synthetic-repository-sentinel";
const PROVIDER: &str = "synthetic-provider-sentinel";

fn hosted() -> Config {
    hosted_config(
        "https://example.invalid",
        "6f1c1d4e-8a39-4c4d-9a3b-2d9a3b2d9a3b",
        ID,
        "rustgrid-run",
        Path::new("."),
    )
    .unwrap()
}

fn policy(source: &str) -> Value {
    json!({
        "policy_version": 2, "source_mode":"standard",
        "agent":{"provider":"codex","command":["codex","exec","--json"],"environment_allowlist":[]},
        "sandbox":{"mode":"workspace_write","network_access":true,"writable_roots":["."],"approval_policy":"never"},
        "timeout_seconds":60, "quality_gates":[],
        "standard": {
            "run_id":ID, "admitted":true,
            "source_sha256":hex::encode(Sha256::digest(source)),
            "declared_inputs":["TITLE","PRIVATE"],
            "admitted_inputs":["TITLE","UNDECLARED"]
        }
    })
}

fn handover() -> Value {
    json!({"standard_inputs":{
        "TITLE":"Hello $(id)", "PRIVATE":RESTRICTED, "UNDECLARED":RESTRICTED,
        "GITHUB_TOKEN":REPOSITORY, "PROVIDER_KEY":PROVIDER
    }})
}

fn manifest(policy: &Value) -> ExecutionManifest {
    serde_json::from_value(json!({
        "manifest_version":2, "project_id":"project", "project_key":"P", "project_name":"Test",
        "ticket_id":"ticket", "ticket_key":"P-1", "ticket_title":"Synthetic",
        "run":{"id":ID, "ticket_id":"ticket", "metadata":handover()},
        "execution_policy":policy, "execution_policy_sha256":hex::encode(Sha256::digest(policy.to_string()))
    })).unwrap()
}

fn attempt(
    api: &RustGridClient,
    config: &Config,
    policy: &Value,
    shell: impl FnOnce(&str) -> Command,
) -> Step<()> {
    let manifest = manifest(policy);
    manifest.validate(ID, "ticket").unwrap();
    run(
        api,
        config,
        &manifest,
        &manifest.policy().unwrap(),
        &AtomicBool::new(true),
        true,
        shell,
    )
}

fn synthetic_shell(user: &str) -> Command {
    assert_eq!(user, "rustgrid-run");
    let mut shell = Command::new("/bin/sh");
    // Probe the actual process boundary before starting the fixed interpreter.
    shell
        .env("GITHUB_TOKEN", REPOSITORY)
        .env("PROVIDER_KEY", PROVIDER)
        .env("PRIVATE", RESTRICTED)
        .args([
            "-c",
            r#"
            test -z "$GITHUB_TOKEN$PROVIDER_KEY$PRIVATE" || exit 1
            test "$#" = 2 && test "$1" = -c || exit 1
            exec /bin/sh "$@"
        "#,
            "probe",
        ]);
    shell
}

#[test]
fn admitted_hosted_gateway_build_submits_only_rendered_output() {
    let (api, requests) = run_server(vec![
        ("200 OK", SITE.into()),
        ("201 Created", PROVIDER.into()),
    ]);
    let result = attempt(&api, &hosted(), &policy(SITE), synthetic_shell);
    assert_eq!(result, Ok(()));
    let requests: Vec<_> = requests.try_iter().collect();
    assert_eq!(requests.len(), 2);
    assert!(requests[0].starts_with(&format!("GET /agent-runs/{ID}/standard/source HTTP")));
    assert!(requests[1].starts_with(&format!("POST /agent-runs/{ID}/standard/build HTTP")));
    assert!(requests[1].contains(&format!("idempotency-key: standard-build-{ID}")));
    assert!(requests[1].ends_with("<h1>\nHello $(id)\n</h1>\n"));
    for sentinel in [RESTRICTED, REPOSITORY, PROVIDER] {
        assert!(!requests.join("").contains(sentinel));
    }
}

#[test]
fn denied_missing_mismatched_or_unbound_never_fetch_or_execute() {
    for (field, value) in [
        ("admitted", json!(false)),
        ("admitted", Value::Null),
        ("run_id", json!(Uuid::nil())),
        ("source_sha256", json!("")),
        ("admitted_inputs", json!(["TITLE\nPRIVATE"])),
    ] {
        let mut p = policy(SITE);
        p["standard"][field] = value;
        if field == "admitted_inputs" {
            p["standard"]["declared_inputs"] = p["standard"][field].clone();
        }
        let (api, requests) = run_server(vec![("403 Forbidden", RESTRICTED.into())]);
        assert_eq!(attempt(&api, &hosted(), &p, |_| panic!()), Err(DENIED));
        assert!(requests.try_recv().is_err());
    }
    let mut local = hosted();
    local.executor = ExecutorConfig::Local;
    let mut legacy = policy(SITE);
    legacy["policy_version"] = json!(1);
    legacy["codex"] = json!({"command":["codex","exec","--json"],"environment_allowlist":[]});
    legacy.as_object_mut().unwrap().remove("agent");
    for (config, policy) in [(local, policy(SITE)), (hosted(), legacy)] {
        let (api, requests) = run_server(vec![("403 Forbidden", RESTRICTED.into())]);
        assert!(attempt(&api, &config, &policy, |_| panic!()).is_err());
        assert!(requests.try_recv().is_err());
    }
}

#[test]
fn restricted_inputs_files_and_commands_are_unavailable() {
    let private = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(private.path(), REPOSITORY).unwrap();
    for source in [
        "input UNDECLARED",
        "input PRIVATE",
        "input PROVIDER_KEY",
        "input GITHUB_TOKEN",
        &format!("cat {}", private.path().display()),
        "env",
        "input PATH",
    ] {
        let (api, requests) = run_server(vec![("200 OK", source.into())]);
        assert_eq!(
            attempt(&api, &hosted(), &policy(source), synthetic_shell),
            Err(BUILD)
        );
        assert_eq!(requests.try_iter().count(), 1);
    }
}

#[test]
fn failures_return_only_fixed_stage_diagnostics() {
    for (responses, reason) in [
        (vec![("403 Forbidden", REPOSITORY.into())], SOURCE),
        (vec![("200 OK", RESTRICTED.into())], SOURCE),
        (
            vec![
                ("200 OK", SITE.into()),
                ("500 Internal Server Error", PROVIDER.into()),
            ],
            SUBMIT,
        ),
    ] {
        let count = responses.len();
        let (api, requests) = run_server(responses);
        let result = attempt(&api, &hosted(), &policy(SITE), synthetic_shell);
        assert_eq!(result, Err(reason));
        assert_eq!(requests.try_iter().count(), count);
    }
}

#[test]
fn ordinary_sources_keep_the_repository_path() {
    for p in [
        json!({}),
        json!({"source_mode":"github"}),
        json!({"source_mode":"git"}),
    ] {
        assert!(!selected(&p, &json!({})));
    }
    assert!(selected(&policy(SITE), &json!({})));
    assert!(selected(&json!({}), &json!({"source_mode":"standard"})));
}

#[test]
fn no_opt_in_or_modified_admission_cannot_build() {
    let mut manifest = manifest(&policy(SITE));
    manifest.validate(ID, "ticket").unwrap();
    let (api, requests) = run_server(vec![("403 Forbidden", REPOSITORY.into())]);
    assert_eq!(
        run(
            &api,
            &hosted(),
            &manifest,
            &manifest.policy().unwrap(),
            &AtomicBool::new(true),
            false,
            |_| panic!()
        ),
        Err("Standard builds are disabled on this worker")
    );
    assert!(requests.try_recv().is_err());
    manifest.execution_policy["standard"]["admitted_inputs"] = json!(["PRIVATE"]);
    assert!(manifest.validate(ID, "ticket").is_err());
}
