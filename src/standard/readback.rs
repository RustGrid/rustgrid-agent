//! Typed source limits and preview status from the final #612 contract.
use super::*;

/// Exact interim contract fields. An absent value is a legacy response, not
/// a guarantee that a larger site is accepted by the legacy server.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(super) struct Limits {
    pub(super) max_source_bytes: u64,
    pub(super) max_files: u64,
    pub(super) max_path_bytes: u64,
    pub(super) max_request_bytes: u64,
    pub(super) max_summary_chars: u64,
    pub(super) max_idempotency_key_bytes: u64,
}

impl Limits {
    pub(super) const CONSERVATIVE: Self = Self {
        max_source_bytes: MAX_TREE_BYTES,
        max_files: MAX_FILES as u64,
        max_path_bytes: MAX_PATH_BYTES as u64,
        max_request_bytes: 20 * 1024 * 1024,
        max_summary_chars: MAX_SUMMARY_CHARS as u64,
        max_idempotency_key_bytes: 200,
    };

    /// A response can narrow the worker's absolute limits, never grow them.
    /// No advertised number is used to reserve memory. Zero is malformed.
    pub(super) fn bounded(self) -> Step<Self> {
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
    pub(super) fn permits_request(self, bytes: u64, summary: &str, key: &str) -> bool {
        bytes <= self.max_request_bytes
            && summary.chars().count() as u64 <= self.max_summary_chars
            && key.len() as u64 <= self.max_idempotency_key_bytes
    }

    pub(super) fn validate_files(self, files: &[WireFile]) -> Step<()> {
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

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Preview {
    Current,
    Superseded,
    Unavailable,
    None,
}

/// A label is not a run verdict: in particular, historical evidence must
/// not drive the existing publishing/awaiting-review success path.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum ReadbackClassification {
    CurrentPreview,
    SupersededPreview,
    UnavailablePreview,
    NoPreview,
    LegacyUnknown,
}

impl ReadbackClassification {
    pub(super) fn message(self) -> &'static str {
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

pub(super) fn classify_preview(
    outcome: BuildOutcome,
    preview: Option<Preview>,
) -> Step<ReadbackClassification> {
    match (outcome, preview) {
        (_, None) => Ok(ReadbackClassification::LegacyUnknown),
        (BuildOutcome::Built, Some(Preview::Current)) => Ok(ReadbackClassification::CurrentPreview),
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
