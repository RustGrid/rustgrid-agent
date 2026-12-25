//! AGENT-108 cross-version check: a hosted Codex run's manifest as RustGrid
//! serves it with per-route Codex pins (`agent.codex_version` in the signed
//! policy, covered by its hash), and the same run as a RustGrid release
//! without them serves it. This worker reads the pin from the first and
//! runs the command unchanged from the second.

use rustgrid_agent::manifest::ExecutionManifest;

fn manifest(fixture: &str) -> ExecutionManifest {
    let manifest: ExecutionManifest = serde_json::from_str(fixture).expect("the manifest parses");
    manifest
        .validate(&manifest.run.id, &manifest.ticket_id)
        .expect("the manifest is valid");
    manifest
}

#[test]
fn a_hosted_codex_run_names_the_cli_its_route_needs() {
    let manifest = manifest(include_str!(
        "fixtures/codex_version/hosted_openai_route_manifest.json"
    ));
    let policy = manifest.policy().unwrap();
    assert_eq!(policy.pinned_codex_version(), Some("0.180.0"));
    // The signed command is the one an older worker runs from PATH.
    assert_eq!(policy.agent.command[0], "codex");
}

#[test]
fn a_rustgrid_release_without_pins_keeps_the_single_cli() {
    let manifest = manifest(include_str!(
        "fixtures/codex_version/previous_rustgrid_manifest.json"
    ));
    let policy = manifest.policy().unwrap();
    assert_eq!(policy.pinned_codex_version(), None);
    let args = policy.agent_args(true, &[]);
    assert_eq!(args[0], "codex");
}

#[test]
fn a_pin_the_hash_does_not_cover_is_refused() {
    let mut value: serde_json::Value = serde_json::from_str(include_str!(
        "fixtures/codex_version/previous_rustgrid_manifest.json"
    ))
    .unwrap();
    value["execution_policy"]["agent"]["codex_version"] = "0.144.4".into();
    let manifest: ExecutionManifest = serde_json::from_value(value).unwrap();
    let error = manifest
        .validate(&manifest.run.id, &manifest.ticket_id)
        .expect_err("an unsigned pin is refused");
    assert!(error.to_string().contains("hash"), "{error}");
}
