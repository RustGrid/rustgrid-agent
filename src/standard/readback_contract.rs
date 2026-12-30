//! Interim #612 (GH8235396891) wire qualification. Kept test-only until the
//! final schema and the recovered-run lifecycle are jointly reviewed. No
//! opt-in request or new receipt settlement is enabled by this module.
use super::*;

const GET_QUERY: &str = "?with_submission=true";

/// Exact interim contract fields. An absent value is a legacy response, not
/// a guarantee that a larger site is accepted by the legacy server.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
struct Limits {
    max_source_bytes: u64,
    max_files: u64,
    max_path_bytes: u64,
    max_request_bytes: u64,
    max_summary_chars: u64,
    max_idempotency_key_bytes: u64,
}

impl Limits {
    const CONSERVATIVE: Self = Self {
        max_source_bytes: 8 * 1024 * 1024,
        max_files: MAX_FILES as u64,
        max_path_bytes: MAX_PATH_BYTES as u64,
        max_request_bytes: 20 * 1024 * 1024,
        max_summary_chars: MAX_SUMMARY_CHARS as u64,
        max_idempotency_key_bytes: 200,
    };

    /// A response can narrow the worker's absolute limits, never grow them.
    /// No advertised number is used to reserve memory. Zero is malformed.
    fn bounded(self) -> Step<Self> {
        let cap = Self::CONSERVATIVE;
        let fields = [
            self.max_source_bytes,
            self.max_files,
            self.max_path_bytes,
            self.max_request_bytes,
            self.max_summary_chars,
            self.max_idempotency_key_bytes,
        ];
        if fields.contains(&0) {
            return Err(SOURCE_INVALID);
        }
        Ok(Self {
            max_source_bytes: self.max_source_bytes.min(cap.max_source_bytes),
            max_files: self.max_files.min(cap.max_files),
            max_path_bytes: self.max_path_bytes.min(cap.max_path_bytes),
            max_request_bytes: self.max_request_bytes.min(cap.max_request_bytes),
            max_summary_chars: self.max_summary_chars.min(cap.max_summary_chars),
            max_idempotency_key_bytes: self
                .max_idempotency_key_bytes
                .min(cap.max_idempotency_key_bytes),
        })
    }

    /// Check the exact serialized request length, not an approximation of
    /// its raw file bytes. The source and JSON caps are distinct.
    fn permits_request(self, bytes: u64, summary: &str, key: &str) -> bool {
        bytes <= self.max_request_bytes
            && summary.chars().count() as u64 <= self.max_summary_chars
            && key.len() as u64 <= self.max_idempotency_key_bytes
    }

    fn validate_files(self, files: &[WireFile]) -> Step<()> {
        if files.len() as u64 > self.max_files {
            return Err(SOURCE_INVALID);
        }
        let mut paths = BTreeSet::new();
        let mut bytes = 0u64;
        for file in files {
            if !is_site_path(&file.path)
                || file.path.len() as u64 > self.max_path_bytes
                || !paths.insert(file.path.as_str())
                || file.content_hex.len() % 2 != 0
                || !file
                    .content_hex
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            {
                return Err(SOURCE_INVALID);
            }
            bytes = bytes.saturating_add(file.content_hex.len() as u64 / 2);
            if bytes > self.max_source_bytes {
                return Err(SOURCE_INVALID);
            }
        }
        if paths.iter().any(|path| {
            path.match_indices('/')
                .any(|(at, _)| paths.contains(&path[..at]))
        }) {
            return Err(SOURCE_INVALID);
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
enum Preview {
    Current,
    Superseded,
    Unavailable,
    None,
}

/// A label is not a run verdict: in particular, historical evidence must
/// not drive the existing publishing/awaiting-review success path.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ReadbackClassification {
    CurrentPreview,
    SupersededPreview,
    UnavailablePreview,
    NoPreview,
    LegacyUnknown,
}

impl ReadbackClassification {
    fn message(self) -> &'static str {
        match self {
            Self::CurrentPreview => {
                "RustGrid previously accepted this run's source and reports its preview as current"
            }
            Self::SupersededPreview => {
                "RustGrid previously accepted this run's source; its preview has been superseded"
            }
            Self::UnavailablePreview => {
                "RustGrid previously accepted this run's source; its preview is unavailable"
            }
            Self::NoPreview => {
                "RustGrid previously accepted this run's source without creating a new preview"
            }
            Self::LegacyUnknown => {
                "RustGrid previously accepted this run's source; current preview status is unknown"
            }
        }
    }
}

#[derive(Debug, Deserialize)]
struct InterimSubmission {
    #[serde(flatten)]
    accepted: AcceptedSubmission,
    #[serde(default)]
    preview: Option<Preview>,
}

impl InterimSubmission {
    fn classification(&self, head: Option<&str>) -> Step<ReadbackClassification> {
        if !self.accepted.valid(head) {
            return Err(SOURCE_INVALID);
        }
        match (self.accepted.outcome, self.preview) {
            (_, None) => Ok(ReadbackClassification::LegacyUnknown),
            (BuildOutcome::Built, Some(Preview::Current)) => {
                Ok(ReadbackClassification::CurrentPreview)
            }
            (BuildOutcome::Built, Some(Preview::Superseded)) => {
                Ok(ReadbackClassification::SupersededPreview)
            }
            (BuildOutcome::Built, Some(Preview::Unavailable)) => {
                Ok(ReadbackClassification::UnavailablePreview)
            }
            (BuildOutcome::Unchanged, Some(Preview::None)) => Ok(ReadbackClassification::NoPreview),
            _ => Err(SOURCE_INVALID),
        }
    }
}

#[derive(Debug, Deserialize)]
struct InterimSource {
    #[serde(default)]
    head: Option<String>,
    files: Vec<WireFile>,
    #[serde(default)]
    submission: Option<InterimSubmission>,
    #[serde(default)]
    limits: Option<Limits>,
}

impl InterimSource {
    fn parse(body: &[u8]) -> Step<Self> {
        if body.len() as u64 > MAX_SOURCE_RESPONSE_BYTES {
            return Err(SOURCE_INVALID);
        }
        serde_json::from_slice(body).map_err(|_| SOURCE_INVALID)
    }

    fn validate(&self) -> Step<(Limits, Option<ReadbackClassification>)> {
        if self.head.as_deref().is_some_and(|head| !is_revision(head)) {
            return Err(SOURCE_INVALID);
        }
        let limits = self.limits.unwrap_or(Limits::CONSERVATIVE).bounded()?;
        limits.validate_files(&self.files)?;
        let classification = if let Some(submission) = &self.submission {
            // The new explicit receipt has no served tree. The interim
            // pre-opt-in receipt lacked both limits and preview and may
            // carry the admitted tree, but proves no current preview.
            if submission.preview.is_some() && !self.files.is_empty() {
                return Err(SOURCE_INVALID);
            }
            Some(submission.classification(self.head.as_deref())?)
        } else {
            None
        };
        Ok((limits, classification))
    }
}

fn source_body(submission: Value, limits: Value, files: Value) -> Value {
    serde_json::json!({"head": null, "files": files, "submission": submission, "limits": limits})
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
    InterimSource::parse(&serde_json::to_vec(&value).unwrap())?.validate()
}

fn bounds() -> Value {
    serde_json::to_value(Limits::CONSERVATIVE).unwrap()
}

#[test]
fn explicit_receipts_classify_only_the_server_reported_preview() {
    assert_eq!(GET_QUERY, "?with_submission=true");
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
