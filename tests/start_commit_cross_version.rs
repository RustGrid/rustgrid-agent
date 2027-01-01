//! ADD-689 cross-version check: the manifest the previous RustGrid release
//! (main c5d61d1f, with migrations 0427/0428 applied) served for a run the
//! current release pinned to a reviewed commit. Captured from that release's
//! manifest handler: its policy has no `start_commit`, its metadata still
//! names `starting_point.commit`. `current_rustgrid_pinned_manifest.json` is
//! that manifest with the policy pinned too and rehashed, as the current
//! release serves the run.

use rustgrid_agent::{error::ManifestError, manifest::ExecutionManifest};

#[test]
fn a_pinned_run_served_by_a_rustgrid_release_without_start_commits_is_refused() {
    let manifest: ExecutionManifest = serde_json::from_str(include_str!(
        "fixtures/start_commit/previous_rustgrid_pinned_manifest.json"
    ))
    .expect("the previous release's manifest still parses");
    // The previous release hashed what it served, so the hash alone passes.
    assert!(manifest.execution_policy.get("start_commit").is_none());
    let error = manifest
        .validate(&manifest.run.id, &manifest.ticket_id)
        .expect_err("a pinned run without its start commit must not start");
    assert_eq!(error.kind, ManifestError::InvalidPolicy);
    assert!(
        error
            .to_string()
            .contains("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"),
        "{error}"
    );
}

#[test]
fn the_same_run_served_by_the_current_rustgrid_starts_from_its_commit() {
    // The same manifest as the current release serves it: the policy names
    // the commit too, and the hash covers it.
    let manifest: ExecutionManifest = serde_json::from_str(include_str!(
        "fixtures/start_commit/current_rustgrid_pinned_manifest.json"
    ))
    .unwrap();
    manifest
        .validate(&manifest.run.id, &manifest.ticket_id)
        .expect("a manifest pinned in both places is valid");
    assert_eq!(
        manifest.start_commit().unwrap().as_deref(),
        Some("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb")
    );
}
