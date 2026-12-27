//! Continuing a run its time budget wound down while it was still making
//! progress (AGENT-52).
//!
//! When a run reaches its hard ceiling (or its cost ceiling) while still
//! progressing, and its checkpoint was pushed and its draft pull request
//! opened, the worker queues a continuation run of the same ticket that
//! starts from the checkpoint branch (RUSTGRID-86's `starting_point`). A
//! chain of runs continues at most [`DEFAULT_MAX_CONTINUATIONS`] times
//! (`max_continuations` in the configuration). A run that stalled, looped,
//! lost its lease, was cancelled, was stopped by a drain or a policy, or hit
//! a ceiling without progress ends for a person as before.

use anyhow::Result;
use serde::Serialize;
use serde_json::{Map, Value, json};

use crate::{
    api::RustGridClient, run_budget::CheckpointOutcome, starting_point, time_budget::WindDownReason,
};

/// Continuations of one chain when the configuration sets none.
pub const DEFAULT_MAX_CONTINUATIONS: u32 = 3;
/// Run metadata: the run this one continues.
pub const CONTINUATION_OF_KEY: &str = "continuation_of";
/// Run metadata: how many continuations the chain had, this one included.
pub const CONTINUATION_INDEX_KEY: &str = "continuation_index";
/// Run metadata: the run that started the chain.
pub const CONTINUATION_ROOT_KEY: &str = "continuation_root_run_id";
/// Longest summary section copied into a continuation's prompt.
const MAX_SECTION_CHARS: usize = 4_000;

/// Metadata keys never copied from the ending run to its continuation:
/// RustGrid's control keys, the ending run's own recovery choices and
/// lineage, and the model, which the request names in its own field.
const UNCOPIED_KEYS: &[&str] = &[
    "execution_group_run_id",
    "execution_isolation",
    "claude_session_id",
    starting_point::METADATA_KEY,
    "resume_from_run_id",
    "fresh_start",
    "codex_model",
    "failure_kind",
    CONTINUATION_OF_KEY,
    CONTINUATION_INDEX_KEY,
    CONTINUATION_ROOT_KEY,
];

/// The configured limit; unset is the default.
pub fn max_continuations(configured: Option<u32>) -> u32 {
    configured.unwrap_or(DEFAULT_MAX_CONTINUATIONS)
}

/// Where a run stands in its chain of continuations.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Lineage {
    /// Continuations before this run: 0 for a run nobody continued.
    pub index: u32,
    pub root_run_id: Option<String>,
}

impl Lineage {
    /// Reads the lineage from a run's metadata; malformed values count as
    /// absent.
    pub fn of(metadata: &Value) -> Self {
        Self {
            index: metadata
                .get(CONTINUATION_INDEX_KEY)
                .and_then(Value::as_u64)
                .and_then(|index| u32::try_from(index).ok())
                .unwrap_or(0),
            root_run_id: metadata
                .get(CONTINUATION_ROOT_KEY)
                .and_then(Value::as_str)
                .filter(|id| !id.trim().is_empty())
                .map(str::to_owned),
        }
    }
}

/// Everything the continuation decision is based on, logged with it.
#[derive(Clone, Debug, Serialize)]
pub struct ContinuationInputs {
    pub reason: WindDownReason,
    /// Whether the run was still progressing when it was wound down.
    pub progressing: bool,
    /// The checkpoint commit was pushed and the draft pull request opened.
    pub checkpointed: bool,
    pub lease_lost: bool,
    /// The worker is shutting down or draining.
    pub stopping: bool,
    /// The run ended on a policy, safety or authentication stop.
    pub policy_stop: bool,
    /// A hosted worker, or a single-ticket `run`, has no watcher to pick a
    /// continuation up.
    pub single_run: bool,
    pub lineage_index: u32,
    pub max_continuations: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "decision", rename_all = "snake_case")]
pub enum ContinuationDecision {
    /// Queue continuation number `index` of the chain.
    Continue {
        index: u32,
    },
    Skip {
        why: String,
    },
}

/// Whether a wound-down run is continued.
pub fn decide(inputs: &ContinuationInputs) -> ContinuationDecision {
    let skip = |why: &str| ContinuationDecision::Skip {
        why: why.to_owned(),
    };
    if inputs.lease_lost {
        return skip("the run lost its lease or was cancelled");
    }
    if inputs.stopping {
        return skip("the worker is shutting down or draining");
    }
    if inputs.policy_stop {
        return skip("the run ended on a policy or safety stop");
    }
    if inputs.single_run {
        return skip("this worker runs a single run and would not pick a continuation up");
    }
    if !matches!(
        inputs.reason,
        WindDownReason::HardCeiling | WindDownReason::CostCeiling
    ) {
        return skip(&format!(
            "the run was wound down because {}; a person decides how to go on",
            inputs.reason.as_str()
        ));
    }
    if !inputs.progressing {
        return skip("the run was no longer progressing at its ceiling");
    }
    if !inputs.checkpointed {
        return skip("the checkpoint was not pushed with a draft pull request");
    }
    if inputs.lineage_index >= inputs.max_continuations {
        return skip(&format!(
            "the chain already had {} of at most {} continuation(s)",
            inputs.lineage_index, inputs.max_continuations
        ));
    }
    ContinuationDecision::Continue {
        index: inputs.lineage_index + 1,
    }
}

/// The run being continued and the checkpoint it continues from.
pub struct ContinuationPlan<'a> {
    pub ticket_id: &'a str,
    pub source_run_id: &'a str,
    /// The ending run's metadata as RustGrid handed it out.
    pub source_metadata: &'a Value,
    pub index: u32,
    pub max_continuations: u32,
    pub checkpoint: &'a CheckpointOutcome,
    /// This worker, when it advertises `run_starting_point`.
    pub worker_id: Option<&'a str>,
    pub lease_seconds: u64,
}

fn bounded(text: &str) -> String {
    if text.chars().count() <= MAX_SECTION_CHARS {
        return text.to_owned();
    }
    let mut cut = text.chars().take(MAX_SECTION_CHARS).collect::<String>();
    cut.push_str("\n…");
    cut
}

/// The continuation's run prompt: what it continues, and the draft pull
/// request's done and left summary.
pub fn prompt(plan: &ContinuationPlan<'_>) -> String {
    let checkpoint = plan.checkpoint;
    format!(
        "Continue run {source} (continuation {index} of at most {max}). That run reached its \
         time budget while still making progress, so its work in progress was saved as a WIP \
         checkpoint commit on branch `{branch}` with draft pull request {url}. This run starts \
         from that branch: review the checkpoint, finish the ticket and keep what already \
         works.\n\nDone so far:\n{done}\n\nLeft to do:\n{remaining}\n\nQuality gates at the \
         checkpoint:\n{gates}",
        source = plan.source_run_id,
        index = plan.index,
        max = plan.max_continuations,
        branch = checkpoint.branch,
        url = checkpoint.checkpoint.pull_request_url,
        done = bounded(&checkpoint.done),
        remaining = bounded(&checkpoint.remaining),
        gates = bounded(&checkpoint.gate_status),
    )
}

/// The `POST /tickets/{id}/agent-runs` body of a continuation: the ending
/// run's model and execution settings, the checkpoint branch as its starting
/// point, and its lineage in the metadata.
pub fn request_body(plan: &ContinuationPlan<'_>) -> Value {
    let source = plan.source_metadata.as_object();
    let mut metadata = source
        .map(|object| {
            object
                .iter()
                .filter(|(key, _)| !UNCOPIED_KEYS.contains(&key.as_str()))
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect::<Map<_, _>>()
        })
        .unwrap_or_default();
    let root = Lineage::of(plan.source_metadata)
        .root_run_id
        .unwrap_or_else(|| plan.source_run_id.to_owned());
    metadata.insert(CONTINUATION_OF_KEY.into(), json!(plan.source_run_id));
    metadata.insert(CONTINUATION_INDEX_KEY.into(), json!(plan.index));
    metadata.insert(CONTINUATION_ROOT_KEY.into(), json!(root));
    let mut body = json!({
        "input_prompt": prompt(plan),
        "metadata": metadata,
        "lease_seconds": plan.lease_seconds.clamp(1, 86_400),
        "starting_point": {"branch": plan.checkpoint.branch},
    });
    if let Some(model) = plan
        .source_metadata
        .get("codex_model")
        .and_then(Value::as_str)
        .filter(|model| !model.trim().is_empty())
    {
        body["model"] = json!(model);
    }
    if let Some(worker_id) = plan.worker_id {
        body["worker_id"] = json!(worker_id);
    }
    body
}

/// Creates the continuation run and returns its id.
pub fn create(api: &RustGridClient, plan: &ContinuationPlan<'_>) -> Result<String> {
    let run = api.create_ticket_run(
        plan.ticket_id,
        request_body(plan),
        &format!("continuation-{}-{}", plan.source_run_id, plan.index),
    )?;
    Ok(run.id)
}

/// The ending run's message once a continuation was queued.
pub fn continued_message(run_id: &str, checkpoint: &CheckpointOutcome) -> String {
    format!(
        "timed out with checkpoint; continued as run {run_id}: {} {}",
        checkpoint.branch, checkpoint.checkpoint.pull_request_url
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{api::test_support::run_server, time_budget::Checkpoint};

    fn inputs(reason: WindDownReason) -> ContinuationInputs {
        ContinuationInputs {
            reason,
            progressing: true,
            checkpointed: true,
            lease_lost: false,
            stopping: false,
            policy_stop: false,
            single_run: false,
            lineage_index: 0,
            max_continuations: DEFAULT_MAX_CONTINUATIONS,
        }
    }

    fn outcome() -> CheckpointOutcome {
        CheckpointOutcome {
            branch: "agent/rg-1-fix".into(),
            checkpoint: Checkpoint {
                commit: "abc".into(),
                wip_committed: true,
                skipped_paths: Vec::new(),
                pull_request_number: 9,
                pull_request_url: "https://github.com/o/r/pull/9".into(),
                draft: true,
            },
            done: "40 changed line(s) in 2 file(s), 1 commit(s) on the branch.".into(),
            remaining: "The agent estimated 20 more minute(s).".into(),
            gate_status: "- `test`: failed (5 passed, 2 failed)".into(),
        }
    }

    fn plan<'a>(
        checkpoint: &'a CheckpointOutcome,
        metadata: &'a Value,
        index: u32,
    ) -> ContinuationPlan<'a> {
        ContinuationPlan {
            ticket_id: "t-1",
            source_run_id: "run-1",
            source_metadata: metadata,
            index,
            max_continuations: 3,
            checkpoint,
            worker_id: Some("w-1"),
            lease_seconds: 900,
        }
    }

    #[test]
    fn a_progressing_run_at_its_ceiling_is_continued() {
        assert_eq!(
            decide(&inputs(WindDownReason::HardCeiling)),
            ContinuationDecision::Continue { index: 1 }
        );
        assert_eq!(
            decide(&inputs(WindDownReason::CostCeiling)),
            ContinuationDecision::Continue { index: 1 }
        );
        let third = ContinuationInputs {
            lineage_index: 2,
            ..inputs(WindDownReason::HardCeiling)
        };
        assert_eq!(decide(&third), ContinuationDecision::Continue { index: 3 });
    }

    #[test]
    fn stalled_looping_or_stopped_runs_are_not_continued() {
        for reason in [
            WindDownReason::Stalled,
            WindDownReason::Looping,
            WindDownReason::EstimateGrowing,
            WindDownReason::DeadlineReached,
        ] {
            assert!(
                matches!(decide(&inputs(reason)), ContinuationDecision::Skip { .. }),
                "{reason:?}"
            );
        }
        let base = inputs(WindDownReason::HardCeiling);
        for stopped in [
            ContinuationInputs {
                lease_lost: true,
                ..base.clone()
            },
            ContinuationInputs {
                stopping: true,
                ..base.clone()
            },
            ContinuationInputs {
                policy_stop: true,
                ..base.clone()
            },
            ContinuationInputs {
                single_run: true,
                ..base.clone()
            },
            ContinuationInputs {
                progressing: false,
                ..base.clone()
            },
            ContinuationInputs {
                checkpointed: false,
                ..base.clone()
            },
            ContinuationInputs {
                progressing: false,
                ..inputs(WindDownReason::CostCeiling)
            },
        ] {
            assert!(
                matches!(decide(&stopped), ContinuationDecision::Skip { .. }),
                "{stopped:?}"
            );
        }
    }

    #[test]
    fn a_chain_stops_after_max_continuations() {
        let last = ContinuationInputs {
            lineage_index: 3,
            ..inputs(WindDownReason::HardCeiling)
        };
        assert_eq!(
            decide(&last),
            ContinuationDecision::Skip {
                why: "the chain already had 3 of at most 3 continuation(s)".into()
            }
        );
        let off = ContinuationInputs {
            max_continuations: 0,
            ..inputs(WindDownReason::HardCeiling)
        };
        assert!(matches!(decide(&off), ContinuationDecision::Skip { .. }));
        assert_eq!(max_continuations(None), 3);
        assert_eq!(max_continuations(Some(0)), 0);
    }

    #[test]
    fn lineage_is_read_from_run_metadata() {
        assert_eq!(Lineage::of(&json!({})), Lineage::default());
        assert_eq!(
            Lineage::of(&json!({"continuation_index": 2, "continuation_root_run_id": "run-0"})),
            Lineage {
                index: 2,
                root_run_id: Some("run-0".into())
            }
        );
        assert_eq!(
            Lineage::of(&json!({"continuation_index": "x"})).index,
            0,
            "malformed counts as absent"
        );
    }

    #[test]
    fn the_continuation_request_starts_from_the_checkpoint_branch() {
        let checkpoint = outcome();
        let metadata = json!({
            "runner": "rustgrid-agent",
            "codex_model": "claude-opus-5-5",
            "starting_point": {"branch": "old"},
            "resume_from_run_id": "run-0",
            "failure_kind": "human_intervention",
            "continuation_index": 1,
            "continuation_root_run_id": "run-0",
        });
        let (client, requests) = run_server(vec![(
            "201 Created",
            r#"{"id":"run-2","ticket_id":"t-1","row_version":1}"#.into(),
        )]);

        let id = create(&client, &plan(&checkpoint, &metadata, 2)).unwrap();
        assert_eq!(id, "run-2");
        assert_eq!(
            continued_message(&id, &checkpoint),
            "timed out with checkpoint; continued as run run-2: agent/rg-1-fix https://github.com/o/r/pull/9"
        );

        let request = requests.recv().unwrap();
        assert!(
            request.starts_with("POST /tickets/t-1/agent-runs "),
            "{request}"
        );
        assert!(
            request.contains("idempotency-key: continuation-run-1-2"),
            "{request}"
        );
        let body: Value = serde_json::from_str(&request[request.find('{').unwrap()..]).unwrap();
        assert_eq!(body["starting_point"], json!({"branch": "agent/rg-1-fix"}));
        assert_eq!(body["worker_id"], "w-1");
        assert_eq!(body["model"], "claude-opus-5-5");
        assert_eq!(body["lease_seconds"], 900);
        assert_eq!(
            body["metadata"],
            json!({
                "runner": "rustgrid-agent",
                "continuation_of": "run-1",
                "continuation_index": 2,
                "continuation_root_run_id": "run-0",
            })
        );
        let prompt = body["input_prompt"].as_str().unwrap();
        assert!(prompt.starts_with("Continue run run-1 (continuation 2 of at most 3)."));
        assert!(prompt.contains("branch `agent/rg-1-fix`"));
        assert!(prompt.contains("https://github.com/o/r/pull/9"));
        assert!(prompt.contains("40 changed line(s)"));
        assert!(prompt.contains("20 more minute(s)"));
        assert!(prompt.contains("5 passed, 2 failed"));
    }

    #[test]
    fn a_first_continuation_roots_the_chain_at_the_ending_run() {
        let checkpoint = outcome();
        let metadata = json!({});
        let body = request_body(&ContinuationPlan {
            worker_id: None,
            ..plan(&checkpoint, &metadata, 1)
        });
        assert_eq!(body["metadata"]["continuation_root_run_id"], "run-1");
        assert!(body.get("worker_id").is_none(), "queued normally");
        assert!(body.get("model").is_none());
    }

    #[test]
    fn a_refused_create_is_an_error_the_caller_reports() {
        let checkpoint = outcome();
        let metadata = json!({});
        let (client, _requests) = run_server(vec![(
            "403 Forbidden",
            r#"{"code":"forbidden","error":"agent worker credential requires worker_id"}"#.into(),
        )]);
        assert!(create(&client, &plan(&checkpoint, &metadata, 1)).is_err());
    }
}
