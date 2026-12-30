//! Synthetic qualification of the final readback wire contract.
use super::readback::{Limits, ReadbackClassification};
use super::*;

fn source_body(submission: Value, limits: Value, files: Value) -> Value {
    let head = if files.as_array().is_some_and(|files| !files.is_empty()) {
        serde_json::json!("c".repeat(40))
    } else {
        Value::Null
    };
    serde_json::json!({"head": head, "files": files, "submission": submission, "limits": limits})
}

fn receipt(outcome: &str, preview: Option<&str>) -> Value {
    let mut value = serde_json::json!({
        "revision": "a".repeat(40),
        "release_id": format!("rel_{}", "b".repeat(64)),
        "outcome": outcome,
        "version_id": if outcome == "built" {
            serde_json::json!("5c8d3fae-0710-4c9e-9a8b-389d88c0f11b")
        } else {
            Value::Null
        },
        "submitted_at": "2026-12-29T15:00:00.123456Z",
    });
    if let Some(preview) = preview {
        value["preview"] = serde_json::json!(preview);
    }
    value
}

fn validated(value: Value) -> Step<(Limits, Option<ReadbackClassification>)> {
    let source = decode_source(&serde_json::to_vec(&value).unwrap(), true)?;
    Ok((
        source.limits,
        source
            .submission
            .as_ref()
            .map(AcceptedSubmission::classification)
            .transpose()?,
    ))
}

fn bounds() -> Value {
    serde_json::to_value(Limits::CONSERVATIVE).unwrap()
}

#[test]
fn explicit_receipts_classify_only_the_server_reported_preview() {
    for (outcome, preview, expected, wording) in [
        (
            "built",
            "current",
            ReadbackClassification::CurrentPreview,
            "reports its preview as current",
        ),
        (
            "built",
            "superseded",
            ReadbackClassification::SupersededPreview,
            "preview has been superseded",
        ),
        (
            "built",
            "unavailable",
            ReadbackClassification::UnavailablePreview,
            "preview is unavailable",
        ),
        (
            "unchanged",
            "none",
            ReadbackClassification::NoPreview,
            "without creating a new preview",
        ),
    ] {
        let (_, found) = validated(source_body(
            receipt(outcome, Some(preview)),
            bounds(),
            serde_json::json!([]),
        ))
        .unwrap();
        assert_eq!(found, Some(expected));
        assert!(expected.message().contains(wording));
        assert!(
            expected
                .message()
                .starts_with("RustGrid previously accepted")
        );
    }
}

#[test]
fn legacy_absence_or_null_does_not_invent_preview_or_server_bounds() {
    assert_eq!(
        validated(serde_json::json!({"head":null,"files":[]})).unwrap(),
        (Limits::CONSERVATIVE, None)
    );
    assert_eq!(
        validated(source_body(Value::Null, Value::Null, serde_json::json!([]))).unwrap(),
        (Limits::CONSERVATIVE, None)
    );
    let (_, found) = validated(source_body(
        receipt("built", None),
        Value::Null,
        serde_json::json!([{"path":"site/index.html","content_hex":"61"}]),
    ))
    .unwrap();
    assert_eq!(found, Some(ReadbackClassification::LegacyUnknown));
    assert!(found.unwrap().message().contains("status is unknown"));
}

#[test]
fn malformed_or_inconsistent_receipt_is_not_evidence() {
    for (outcome, preview) in [
        ("built", "none"),
        ("unchanged", "current"),
        ("unchanged", "superseded"),
        ("unchanged", "unavailable"),
        ("built", "invented"),
    ] {
        assert_eq!(
            validated(source_body(
                receipt(outcome, Some(preview)),
                bounds(),
                serde_json::json!([])
            )),
            Err(SOURCE_INVALID)
        );
    }
    let built = receipt("built", Some("current"));
    let mut invalid_id = built.clone();
    invalid_id["version_id"] = Value::Null;
    assert_eq!(
        validated(source_body(invalid_id, bounds(), serde_json::json!([]))),
        Err(SOURCE_INVALID)
    );
    let mut same_head = source_body(built.clone(), bounds(), serde_json::json!([]));
    same_head["head"] = built["revision"].clone();
    assert_eq!(validated(same_head), Err(SOURCE_INVALID));
    assert_eq!(
        validated(source_body(
            built,
            bounds(),
            serde_json::json!([{"path":"site/a","content_hex":"61"}])
        )),
        Err(SOURCE_INVALID)
    );
}

#[test]
fn advertised_bounds_narrow_never_expand_and_bad_shapes_fail_closed() {
    let huge = Limits {
        max_source_bytes: u64::MAX,
        max_files: u64::MAX,
        max_path_bytes: u64::MAX,
        max_request_bytes: u64::MAX,
        max_summary_chars: u64::MAX,
        max_idempotency_key_bytes: u64::MAX,
    };
    assert_eq!(huge.bounded(), Ok(Limits::CONSERVATIVE));
    let mut zero = bounds();
    zero["max_files"] = serde_json::json!(0);
    assert_eq!(
        validated(source_body(Value::Null, zero, serde_json::json!([]))),
        Err(SOURCE_INVALID)
    );
    let mut missing = bounds();
    missing.as_object_mut().unwrap().remove("max_request_bytes");
    assert_eq!(
        validated(source_body(Value::Null, missing, serde_json::json!([]))),
        Err(SOURCE_INVALID)
    );
    let mut wrong_type = bounds();
    wrong_type["max_source_bytes"] = serde_json::json!("8 MiB");
    assert_eq!(
        validated(source_body(Value::Null, wrong_type, serde_json::json!([]))),
        Err(SOURCE_INVALID)
    );
}

#[test]
fn tiny_limits_validate_raw_source_and_exact_serialized_body_independently() {
    let tiny = Limits {
        max_source_bytes: 2,
        max_files: 1,
        max_path_bytes: 8,
        max_request_bytes: 48,
        max_summary_chars: 2,
        max_idempotency_key_bytes: 4,
    };
    let value = serde_json::to_value(tiny).unwrap();
    let file = serde_json::json!([{"path":"site/a","content_hex":"6162"}]);
    assert_eq!(
        validated(source_body(Value::Null, value.clone(), file))
            .unwrap()
            .0,
        tiny
    );
    for files in [
        serde_json::json!([{"path":"site/a","content_hex":"616263"}]),
        serde_json::json!([{"path":"site/a","content_hex":"61"},{"path":"site/b","content_hex":"62"}]),
        serde_json::json!([{"path":"site/long","content_hex":"61"}]),
        serde_json::json!([{"path":"site/a","content_hex":"6"}]),
    ] {
        assert_eq!(
            validated(source_body(Value::Null, value.clone(), files)),
            Err(SOURCE_INVALID)
        );
    }
    assert!(tiny.permits_request(48, "éx", "key1"));
    assert!(!tiny.permits_request(49, "éx", "key1"));
    assert!(!tiny.permits_request(48, "abc", "key1"));
    assert!(!tiny.permits_request(48, "éx", "key12"));
}

#[test]
fn actual_opt_in_get_retains_each_typed_receipt_without_posting() {
    use crate::api::test_support::run_server;
    let run = Uuid::parse_str("9d3d7ee6-0000-4000-8000-000000000001").unwrap();
    for (outcome, preview, expected) in [
        ("built", "current", ReadbackClassification::CurrentPreview),
        (
            "built",
            "superseded",
            ReadbackClassification::SupersededPreview,
        ),
        (
            "built",
            "unavailable",
            ReadbackClassification::UnavailablePreview,
        ),
        ("unchanged", "none", ReadbackClassification::NoPreview),
    ] {
        let body = source_body(
            receipt(outcome, Some(preview)),
            bounds(),
            serde_json::json!([]),
        );
        let (api, requests) = run_server(vec![("200 OK", body.to_string())]);
        let read = read_source(&api, run, true).unwrap();
        assert!(read.tree.is_empty());
        let accepted = read.submission.unwrap();
        assert_eq!(accepted.classification(), Ok(expected));
        assert_eq!(accepted.message(), expected.message());
        let sent: Vec<_> = requests.try_iter().collect();
        assert_eq!(sent.len(), 1);
        assert!(sent[0].starts_with(&format!(
            "GET /agent-runs/{run}/standard-source?with_submission=true HTTP/1.1\r\n"
        )));
        // The adapter deliberately has no transition from a receipt to
        // a verdict. A historical receipt can never start a second POST.
    }
}

#[test]
fn incompatible_modern_receipts_or_omitted_members_fail_closed() {
    let modern = source_body(
        receipt("built", Some("current")),
        bounds(),
        serde_json::json!([]),
    );
    let body = serde_json::to_vec(&modern).unwrap();
    assert!(matches!(decode_source(&body, false), Err(SOURCE_INVALID)));
    for field in ["head", "submission", "limits"] {
        let mut incomplete = modern.clone();
        incomplete.as_object_mut().unwrap().remove(field);
        // Missing submission and modern bounds means no accepted receipt
        // would be evidenced; a modern omission must still not start work.
        assert!(matches!(
            decode_source(&serde_json::to_vec(&incomplete).unwrap(), true),
            Err(SOURCE_INVALID)
        ));
    }
    let missing_preview = source_body(receipt("built", None), bounds(), serde_json::json!([]));
    assert_eq!(validated(missing_preview), Err(SOURCE_INVALID));
    let mut bad_head = source_body(
        Value::Null,
        bounds(),
        serde_json::json!([{"path":"site/a","content_hex":"61"}]),
    );
    bad_head["head"] = Value::Null;
    assert_eq!(validated(bad_head), Err(SOURCE_INVALID));
}

#[test]
fn actual_post_checks_exact_json_body_cap_before_request() {
    use crate::api::test_support::run_server;
    let run = Uuid::parse_str("9d3d7ee6-0000-4000-8000-000000000001").unwrap();
    let files = vec![WireFile {
        path: "site/index.html".into(),
        content_hex: "61".into(),
    }];
    let request = SubmitRequest {
        expected_head: None,
        files: &files,
        summary: "éx",
        idempotency_key: "test-key-not-a-credential",
    };
    let body = serde_json::to_vec(&request).unwrap();
    let mut limits = Limits::CONSERVATIVE;
    limits.max_request_bytes = body.len() as u64 - 1;
    let (api, requests) = run_server(Vec::new());
    assert_eq!(post(&api, run, &request, limits), Err(TREE_LIMIT));
    assert_eq!(requests.try_iter().count(), 0);

    limits.max_request_bytes = body.len() as u64;
    let answer = serde_json::json!({
        "revision": "a".repeat(40),
        "release_id": format!("rel_{}", "b".repeat(64)),
        "outcome": "unchanged",
        "version_id": null,
        "replayed": false
    });
    let (api, requests) = run_server(vec![("200 OK", answer.to_string())]);
    assert!(post(&api, run, &request, limits).is_ok());
    let sent: Vec<_> = requests.try_iter().collect();
    assert_eq!(sent.len(), 1);
    assert!(sent[0].starts_with(&format!(
        "POST /agent-runs/{run}/standard-source HTTP/1.1\r\n"
    )));
    assert!(sent[0].ends_with(std::str::from_utf8(&body).unwrap()));
}

#[test]
fn tree_collection_refuses_actual_bytes_files_and_paths_over_negotiated_limits() {
    let folder = tempfile::tempdir().unwrap();
    fs::write(folder.path().join("a"), b"12").unwrap();
    let limits = Limits {
        max_source_bytes: 2,
        max_files: 1,
        max_path_bytes: 1,
        ..Limits::CONSERVATIVE
    };
    assert_eq!(
        collect_tree(folder.path(), limits).unwrap(),
        vec![("a".into(), b"12".to_vec())]
    );
    fs::write(folder.path().join("a"), b"123").unwrap();
    assert_eq!(collect_tree(folder.path(), limits), Err(TREE_LIMIT));
    fs::write(folder.path().join("a"), b"1").unwrap();
    fs::write(folder.path().join("b"), b"2").unwrap();
    assert_eq!(collect_tree(folder.path(), limits), Err(TREE_LIMIT));
    fs::remove_file(folder.path().join("b")).unwrap();
    fs::rename(folder.path().join("a"), folder.path().join("ab")).unwrap();
    assert_eq!(collect_tree(folder.path(), limits), Err(TREE_LIMIT));
}

#[test]
fn new_backend_refusals_are_fixed_words_and_never_receipts() {
    for (status, code, expected) in [
        (
            StatusCode::CONFLICT,
            "export_input_erased",
            EXPORT_INPUT_ERASED,
        ),
        (
            StatusCode::CONFLICT,
            "standard_submission_exists",
            SUBMISSION_EXISTS,
        ),
        (
            StatusCode::PAYLOAD_TOO_LARGE,
            "standard_source_too_large",
            TOO_LARGE,
        ),
        (
            StatusCode::SERVICE_UNAVAILABLE,
            "standard_source_unavailable",
            SOURCE_UNAVAILABLE,
        ),
    ] {
        let body = serde_json::json!({"code":code,"message":"synthetic-private-sentinel","details":{"revision":"synthetic-private-sentinel"}});
        assert_eq!(
            refusal(status, &serde_json::to_vec(&body).unwrap(), SOURCE),
            expected
        );
        assert!(!expected.contains("synthetic-private-sentinel"));
    }
}
