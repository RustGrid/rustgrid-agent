//! Synthetic restart readback responses based on the draft GET contract.
use super::*;

/// Construct a GET submission using the existing recording's POST answer,
/// extended with the draft backend's timestamp field. No provider is used.
fn accepted_from(post: &Value) -> Value {
    let mut submission: Value =
        serde_json::from_str(post["response_body"].as_str().unwrap()).unwrap();
    submission.as_object_mut().unwrap().remove("replayed");
    submission["submitted_at"] = json!("2026-12-29T15:00:00.123456Z");
    submission
}

fn add_submission(get: &mut Value, submission: Value) {
    let mut source: Value = serde_json::from_str(get["response_body"].as_str().unwrap()).unwrap();
    source["submission"] = submission;
    get["response_body"] = json!(source.to_string());
}

#[test]
fn a_restart_reads_its_accepted_build_without_a_second_session_or_post() {
    let run = delivered_with(
        &["first_build", "retry_replays"],
        TITLE,
        |tools| stub_agent(tools, FIRST_SITE),
        |exchanges| {
            assert_eq!(exchanges.len(), 4);
            let submission = accepted_from(&exchanges[1]);
            add_submission(&mut exchanges[2], submission);
            exchanges.truncate(3);
        },
    );
    run.execute().unwrap();
    let summary = run.execute().unwrap();
    assert_eq!(
        summary,
        "RustGrid previously accepted this run's Standard site source and built a preview version; current preview status is unknown"
    );
    assert_eq!(run.sessions().len(), 1);
    assert_eq!(
        run.requests()
            .iter()
            .filter(|request| request.path.ends_with("/model-gateway-token"))
            .count(),
        1
    );
    run.assert_recorded_source_requests();
    assert_eq!(
        run.ending(),
        json!({"status":"succeeded","output_summary":summary})
    );
    assert_eq!(run.journal_phase(), "succeeded");
    assert!(!run.site_folder().exists());
    let last_step = run
        .requests()
        .into_iter()
        .rfind(|request| request.path.ends_with("/steps"))
        .unwrap();
    let step: Value = serde_json::from_str(&last_step.body).unwrap();
    assert_eq!(step["metadata"]["outcome"], "built");
    assert_eq!(step["metadata"]["recovered"], true);
    assert_eq!(step["metadata"]["submitted"], false);
    assert!(step["metadata"].get("replayed").is_none());
}

#[test]
fn an_accepted_unchanged_build_is_not_reported_as_a_new_preview() {
    let run = delivered_with(
        &["unchanged"],
        TITLE,
        |tools| stub_agent(tools, NOTES),
        |exchanges| {
            let submission = accepted_from(&exchanges[1]);
            add_submission(&mut exchanges[0], submission);
            exchanges.truncate(1);
        },
    );
    let summary = run.execute().unwrap();
    assert_eq!(
        summary,
        "RustGrid previously accepted this run's Standard site source without creating a new preview version"
    );
    assert!(run.sessions().is_empty());
    assert!(
        !run.requests()
            .iter()
            .any(|request| request.path.ends_with("/model-gateway-token"))
    );
    run.assert_recorded_source_requests();
    assert_eq!(run.journal_phase(), "succeeded");
    assert_eq!(run.ending()["status"], "succeeded");
}

#[test]
fn invalid_accepted_submissions_fail_before_any_agent_or_post() {
    for mutate in [
        ("revision", json!("not-a-revision")),
        ("release_id", json!("untrusted")),
        ("outcome", json!("failed")),
        ("outcome", json!("unchanged")),
        ("version_id", Value::Null),
        ("version_id", json!("00000000-0000-0000-0000-000000000000")),
        ("submitted_at", Value::Null),
        ("submitted_at", json!("2026-02-30T00:00:00Z")),
        ("submitted_at", json!("2026-12-29T00:00:00.invalidZ")),
    ] {
        let run = delivered_with(
            &["first_build"],
            TITLE,
            |tools| stub_agent(tools, FIRST_SITE),
            |exchanges| {
                let mut submission = accepted_from(&exchanges[1]);
                submission[mutate.0] = mutate.1;
                add_submission(&mut exchanges[0], submission);
                exchanges.truncate(1);
            },
        );
        let error = run.execute().unwrap_err().to_string();
        assert_eq!(error, "Standard source answer was not a valid site tree");
        assert!(run.sessions().is_empty());
        assert!(
            !run.requests()
                .iter()
                .any(|request| request.path.ends_with("/model-gateway-token"))
        );
        run.assert_recorded_source_requests();
        assert_eq!(run.ending()["status"], "failed");
        assert_eq!(run.journal_phase(), "blocked");
        assert!(!run.site_folder().exists());
    }
}

#[test]
fn an_explicit_null_submission_still_runs_and_submits() {
    let run = delivered_with(
        &["first_build"],
        TITLE,
        |tools| stub_agent(tools, FIRST_SITE),
        |exchanges| {
            add_submission(&mut exchanges[0], Value::Null);
        },
    );
    assert!(
        run.execute()
            .unwrap()
            .contains("a new preview version was built")
    );
    assert_eq!(run.sessions().len(), 1);
    run.assert_recorded_source_requests();
}

/// A modern served source without an accepted receipt advertises the limits
/// even to a legacy/non-opt-in request.
fn add_limits(get: &mut Value, field: &str, value: u64) {
    let mut source: Value = serde_json::from_str(get["response_body"].as_str().unwrap()).unwrap();
    source["submission"] = Value::Null;
    source["limits"] = json!({
        "max_source_bytes": 8 * 1024 * 1024,
        "max_files": 10000,
        "max_path_bytes": 900,
        "max_request_bytes": 20 * 1024 * 1024,
        "max_summary_chars": 300,
        "max_idempotency_key_bytes": 200,
    });
    source["limits"][field] = json!(value);
    get["response_body"] = json!(source.to_string());
}

#[test]
fn an_impossible_advertised_key_bound_refuses_before_any_session() {
    let run = delivered_with(
        &["first_build"],
        TITLE,
        |tools| stub_agent(tools, FIRST_SITE),
        |exchanges| {
            add_limits(&mut exchanges[0], "max_idempotency_key_bytes", 1);
            exchanges.truncate(1);
        },
    );
    let error = run.execute().unwrap_err().to_string();
    assert!(error.contains("Standard site is larger than this worker submits"));
    assert!(run.sessions().is_empty());
    assert!(
        !run.requests()
            .iter()
            .any(|request| request.path.ends_with("/model-gateway-token"))
    );
    run.assert_recorded_source_requests();
    assert!(!run.site_folder().exists());
}

#[test]
fn over_bound_output_never_reaches_the_source_post() {
    let run = delivered_with(
        &["first_build"],
        TITLE,
        |tools| stub_agent(tools, FIRST_SITE),
        |exchanges| {
            add_limits(&mut exchanges[0], "max_source_bytes", 2);
            exchanges.truncate(1);
        },
    );
    let error = run.execute().unwrap_err().to_string();
    assert!(error.contains("Standard site is larger than this worker submits"));
    assert_eq!(run.sessions().len(), 1);
    run.assert_recorded_source_requests();
    assert!(!run.site_folder().exists());
}

/// Modern receipts never serve the admitted files (even for an existing
/// site's input head); the final #612 route advertises all six limits.
fn modern_receipt(exchanges: &mut Vec<Value>, preview: &str) {
    let mut submission = accepted_from(&exchanges[1]);
    submission["preview"] = json!(preview);
    add_limits(&mut exchanges[0], "max_source_bytes", 8 * 1024 * 1024);
    let mut source: Value =
        serde_json::from_str(exchanges[0]["response_body"].as_str().unwrap()).unwrap();
    source["files"] = json!([]);
    source["submission"] = submission;
    exchanges[0]["response_body"] = json!(source.to_string());
    exchanges.truncate(1);
}

#[test]
fn modern_receipts_settle_without_a_second_model_or_publication() {
    for (scenario, preview, outcome, expected, phase) in [
        (
            "first_build",
            "current",
            "built",
            "RustGrid previously accepted this run's source and reports its preview as current",
            "publishing",
        ),
        (
            "first_build",
            "superseded",
            "built",
            "RustGrid previously accepted this run's source; its preview has been superseded",
            "preparing",
        ),
        (
            "first_build",
            "unavailable",
            "built",
            "RustGrid previously accepted this run's source; its preview is unavailable",
            "preparing",
        ),
        (
            "unchanged",
            "none",
            "unchanged",
            "RustGrid previously accepted this run's source without creating a new preview",
            "preparing",
        ),
    ] {
        let run = delivered_with(
            &[scenario],
            TITLE,
            |tools| stub_agent(tools, FIRST_SITE),
            |exchanges| modern_receipt(exchanges, preview),
        );
        assert_eq!(run.execute().unwrap(), expected, "{preview}");
        assert!(run.sessions().is_empty(), "{preview}");
        assert!(
            !run.requests()
                .iter()
                .any(|request| request.path.ends_with("/model-gateway-token")
                    || (request.method == "POST" && is_source_route(&request.path))
                    || (request.method == "PATCH" && request.path.starts_with("/tickets/"))),
            "{preview}: readback must not start a session, POST source or change ticket status"
        );
        run.assert_recorded_source_requests();
        assert_eq!(run.phases(), [phase], "{preview}");
        assert_eq!(run.journal_phase(), "succeeded", "{preview}");
        assert_eq!(
            run.ending(),
            json!({"status":"succeeded","output_summary":expected}),
            "{preview}"
        );
        assert!(!run.site_folder().exists(), "{preview}");

        let steps: Vec<Value> = run
            .requests()
            .into_iter()
            .filter(|request| request.path.ends_with("/steps"))
            .map(|request| serde_json::from_str(&request.body).unwrap())
            .collect();
        assert_eq!(steps.len(), 1, "{preview}");
        assert_eq!(steps[0]["step_key"], "standard-build-completed");
        assert_eq!(steps[0]["metadata"]["outcome"], outcome);
        assert_eq!(steps[0]["metadata"]["preview"], preview);
        assert_eq!(steps[0]["metadata"]["recovered"], true);
        assert_eq!(steps[0]["metadata"]["submitted"], false);
        assert!(steps[0]["metadata"].get("replayed").is_none());
    }
}

#[test]
fn invalid_modern_receipt_never_gets_a_completed_verdict() {
    let run = delivered_with(
        &["first_build"],
        TITLE,
        |tools| stub_agent(tools, FIRST_SITE),
        |exchanges| modern_receipt(exchanges, "none"),
    );
    let error = run.execute().unwrap_err().to_string();
    assert_eq!(error, "Standard source answer was not a valid site tree");
    assert!(run.sessions().is_empty());
    assert!(
        !run.requests()
            .iter()
            .any(|request| request.path.ends_with("/model-gateway-token"))
    );
    run.assert_recorded_source_requests();
    assert_eq!(run.ending()["status"], "failed");
    assert_eq!(run.journal_phase(), "blocked");
}

#[test]
fn modern_null_submission_processes_source_and_posts_once() {
    let run = delivered_with(
        &["first_build"],
        TITLE,
        |tools| stub_agent(tools, FIRST_SITE),
        |exchanges| add_limits(&mut exchanges[0], "max_source_bytes", 8 * 1024 * 1024),
    );
    assert!(
        run.execute()
            .unwrap()
            .contains("a new preview version was built")
    );
    assert_eq!(run.sessions().len(), 1);
    run.assert_recorded_source_requests();
}
