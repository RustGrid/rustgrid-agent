use super::workers::{page, project};
use crate::mcp::contracts::{Access, Client, Tool, ToolError};
use serde_json::{Value, json};
use uuid::Uuid;

const RUN: &[&str] = &[
    "id",
    "ticket_id",
    "worker_id",
    "status",
    "attempt",
    "started_at",
    "ended_at",
    "estimated_cost_micros",
    "maximum_cost_micros",
    "maximum_cost_usd",
    "maximum_duration_seconds",
    "stop_reason",
];
const STATES: [&str; 5] = ["queued", "running", "succeeded", "failed", "cancelled"];
fn schema(properties: Value, required: &str) -> Value {
    json!({"type":"object","properties":properties,"required":[required],"additionalProperties":false})
}
fn id_schema() -> Value {
    json!({"type":"string","format":"uuid"})
}
fn run_schema() -> Value {
    schema(json!({"run_id":id_schema()}), "run_id")
}
fn validate(args: &Value, allowed: &[&str]) -> Result<(), ToolError> {
    args.as_object()
        .filter(|o| o.keys().all(|k| allowed.contains(&k.as_str())))
        .map(|_| ())
        .ok_or(ToolError::InvalidArguments)
}
fn id(value: &Value) -> Result<Uuid, ToolError> {
    value
        .as_str()
        .and_then(|s| Uuid::parse_str(s).ok())
        .filter(|u| !u.is_nil())
        .ok_or(ToolError::InvalidArguments)
}
fn number(args: &Value, key: &str, default: u64, min: u64, max: u64) -> Result<u64, ToolError> {
    match args.get(key) {
        None => Ok(default),
        Some(v) => v
            .as_u64()
            .filter(|x| (min..=max).contains(x))
            .ok_or(ToolError::InvalidArguments),
    }
}
fn list(client: &dyn Client, args: &Value) -> Result<Value, ToolError> {
    validate(args, &["project_id", "worker_id", "status", "page", "size"])?;
    let project_id = id(&args["project_id"])?;
    let index = number(args, "page", 1, 1, 10000)?;
    let size = number(args, "size", 20, 1, 50)?;
    let mut path = format!("/agent-runs?project_id={project_id}&page={index}&size={size}");
    if let Some(worker) = args.get("worker_id") {
        path.push_str(&format!("&worker_id={}", id(worker)?));
    }
    if let Some(status) = args.get("status") {
        let state = status
            .as_str()
            .filter(|s| STATES.contains(s))
            .ok_or(ToolError::InvalidArguments)?;
        path.push_str(&format!("&status={state}"));
    }
    let body = client.get(&path)?.body;
    let mut result = page(&body, RUN, size as usize)?;
    result["page"] = json!(index);
    result["size"] = json!(size);
    result["total"] = json!(body["total"].as_u64());
    Ok(result)
}
fn detail(
    client: &dyn Client,
    args: &Value,
    suffix: &str,
    fields: &[&str],
) -> Result<Value, ToolError> {
    validate(args, &["run_id"])?;
    let run = id(&args["run_id"])?;
    project(
        &client.get(&format!("/agent-runs/{run}{suffix}"))?.body,
        fields,
    )
}
fn events(client: &dyn Client, args: &Value) -> Result<Value, ToolError> {
    validate(args, &["run_id", "after_sequence", "limit"])?;
    let run = id(&args["run_id"])?;
    let after = number(args, "after_sequence", 0, 0, i64::MAX as u64)?;
    let limit = number(args, "limit", 20, 1, 50)?;
    // The backend has no has_more flag. Peek one row ahead without advancing
    // the client cursor past any event that was not returned.
    let fetch = limit + 1;
    let body = client
        .get(&format!(
            "/agent-runs/{run}/events?after_sequence={after}&limit={fetch}"
        ))?
        .body;
    let mut out = page(
        &body,
        &["sequence", "event_type", "created_at"],
        limit as usize,
    )?;
    out["next_sequence"] = if out["truncated"] == true {
        json!(out["items"][limit as usize - 1]["sequence"].as_u64())
    } else {
        json!(body["next_sequence"].as_u64())
    };
    Ok(out)
}

mod control;
pub(super) const TOOLS: &[Tool] = &[
    control::DISPATCH,
    control::CANCEL,
    Tool {
        name: "list_agent_runs",
        description: "List project runs by page, worker or status.",
        access: Access::Read,
        schema: || {
            schema(
                json!({"project_id":id_schema(),"worker_id":id_schema(),"status":{"type":"string","enum":STATES},"page":{"type":"integer","minimum":1,"maximum":10000},"size":{"type":"integer","minimum":1,"maximum":50}}),
                "project_id",
            )
        },
        call: list,
    },
    Tool {
        name: "get_agent_run",
        description: "Read status, timestamps and cost limits for a run.",
        access: Access::Read,
        schema: run_schema,
        call: |c, a| detail(c, a, "", RUN),
    },
    Tool {
        name: "get_run_events",
        description: "Read event sequence, type and time without raw logs. Continue with next_sequence while truncated is true.",
        access: Access::Read,
        schema: || {
            schema(
                json!({"run_id":id_schema(),"after_sequence":{"type":"integer","minimum":0},"limit":{"type":"integer","minimum":1,"maximum":50}}),
                "run_id",
            )
        },
        call: events,
    },
    Tool {
        name: "get_run_usage",
        description: "Read recorded token counts. Unavailable usage does not imply zero consumption. For estimated cost use get_agent_run.",
        access: Access::Read,
        schema: run_schema,
        call: |c, a| {
            detail(
                c,
                a,
                "/token-consumption",
                &[
                    "run_id",
                    "input_tokens",
                    "cached_input_tokens",
                    "output_tokens",
                    "total_tokens",
                ],
            )
        },
    },
    Tool {
        name: "get_run_evidence",
        description: "Read execution manifest identifiers and policy digest only. This is not a verification verdict.",
        access: Access::Read,
        schema: run_schema,
        call: |c, a| {
            detail(
                c,
                a,
                "/manifest",
                &[
                    "manifest_version",
                    "project_id",
                    "ticket_id",
                    "execution_policy_sha256",
                ],
            )
        },
    },
];

#[cfg(test)]
mod tests;
