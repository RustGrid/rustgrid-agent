//! Optional operator attestations. Never load a path from tool arguments.
use super::*;
use serde::Deserialize;
use std::{fs, io::Read, path::Path};

const MAX_AGE_SECONDS: u64 = 900;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Bundle {
    api_url: String,
    project_ids: Vec<Uuid>,
    cycles: [Cycle; 2],
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Cycle {
    evidence_id: Uuid,
    sequence: u64,
    observed_at_unix: u64,
    open_tickets: u64,
    queued: u64,
    running: u64,
    open_pull_requests: u64,
    failed_quality_gates: u64,
    pending_human_decisions: u64,
    production_alignment: bool,
}

impl Cycle {
    fn clean(&self) -> bool {
        self.open_tickets == 0
            && self.queued == 0
            && self.running == 0
            && self.open_pull_requests == 0
            && self.failed_quality_gates == 0
            && self.pending_human_decisions == 0
            && self.production_alignment
    }
}

pub(in crate::mcp) fn load(path: &Path) -> Option<Vec<u8>> {
    if !path.is_absolute() || !fs::symlink_metadata(path).ok()?.is_file() {
        return None;
    }
    let file = fs::File::open(path).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() > 16384 {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if meta.permissions().mode() & 0o077 != 0 {
            return None;
        }
    }
    let mut bytes = vec![];
    file.take(16385).read_to_end(&mut bytes).ok()?;
    (bytes.len() <= 16384).then_some(bytes)
}

pub(super) struct Evidence {
    pub clean: bool,
    pub current_blocker: bool,
    pub summary: Value,
}

pub(super) fn check(source: (String, Vec<u8>), ids: &HashSet<Uuid>, now: u64) -> Option<Evidence> {
    let (api, bytes) = source;
    let bundle: Bundle = serde_json::from_slice(&bytes).ok()?;
    let [a, b] = &bundle.cycles;
    if api.is_empty()
        || bundle.api_url != api
        || ids.is_empty()
        || bundle.project_ids.len() != ids.len()
        || bundle.project_ids.into_iter().collect::<HashSet<_>>() != *ids
        || a.evidence_id == b.evidence_id
        || a.evidence_id.is_nil()
        || b.evidence_id.is_nil()
        || a.sequence.checked_add(1)? != b.sequence
        || a.observed_at_unix >= b.observed_at_unix
        || b.observed_at_unix > now
        || now.checked_sub(a.observed_at_unix)? > MAX_AGE_SECONDS
    {
        return None;
    }
    Some(Evidence {
        clean: a.clean() && b.clean(),
        current_blocker: !b.clean(),
        summary: json!({
            "source":"operator_attestation",
            "cycles":bundle.cycles.iter().map(|c|json!({"evidence_id":c.evidence_id,
                "sequence":c.sequence,"observed_at_unix":c.observed_at_unix,"clean":c.clean()})).collect::<Vec<_>>(),
            "open_pull_requests":b.open_pull_requests,"failed_quality_gates":b.failed_quality_gates,
            "pending_human_decisions":b.pending_human_decisions,"production_alignment":b.production_alignment
        }),
    })
}
