//! Registry approval binds a single action to all arguments. Never automatically
//! repeat a dispatch or follow up with another run, even on transport errors.
use super::*;

pub(super) const DISPATCH: Tool = Tool {
    name: "dispatch_agent_run",
    description: "Start a run for one ticket on an available worker. Requires explicit approval, a stable UUID retry key and per-run limits in USD millionths and seconds.",
    access: Access::Dispatch,
    schema: || {
        json!({"type":"object","additionalProperties":false,
 "required":["ticket_id","worker_id","idempotency_key","input_prompt","maximum_cost_micros","maximum_duration_seconds"],
 "properties":{"ticket_id":id_schema(),"worker_id":id_schema(),"idempotency_key":id_schema(),
 "input_prompt":{"type":"string","minLength":1,"maxLength":16000},
 "maximum_cost_micros":{"type":"integer","minimum":1,"maximum":1000000000},
 "maximum_duration_seconds":{"type":"integer","minimum":60,"maximum":86400}}})
    },
    call: dispatch,
};
pub(super) const CANCEL: Tool = Tool {
    name: "cancel_agent_run",
    description: "Request cancellation of one worker or hosted run with explicit approval. Already finished runs retain their status.",
    access: Access::Dispatch,
    schema: || json!({"type":"object","additionalProperties":false,"required":["run_id","idempotency_key"],"properties":{"run_id":id_schema(),"idempotency_key":id_schema()}}),
    call: cancel,
};
fn dispatch(client: &dyn Client, args: &Value) -> Result<Value, ToolError> {
    validate(
        args,
        &[
            "ticket_id",
            "worker_id",
            "idempotency_key",
            "input_prompt",
            "maximum_cost_micros",
            "maximum_duration_seconds",
        ],
    )?;
    let ticket = id(&args["ticket_id"])?;
    let worker = id(&args["worker_id"])?;
    let key = id(&args["idempotency_key"])?;
    let prompt = args["input_prompt"]
        .as_str()
        .filter(|s| !s.trim().is_empty() && s.chars().count() <= 16000)
        .ok_or(ToolError::InvalidArguments)?;
    let micros = args["maximum_cost_micros"]
        .as_u64()
        .filter(|v| (1..=1_000_000_000).contains(v))
        .ok_or(ToolError::InvalidArguments)?;
    let duration = args["maximum_duration_seconds"]
        .as_u64()
        .filter(|v| (60..=86400).contains(v))
        .ok_or(ToolError::InvalidArguments)?;
    // The server rechecks eligibility and applies project policy atomically at creation time.
    let workers = client.get("/agent-workers")?.body;
    let rows = workers["items"]
        .as_array()
        .ok_or(ToolError::InvalidResponse)?;
    let row = rows
        .iter()
        .find(|row| id(&row["id"]).ok() == Some(worker))
        .ok_or(ToolError::WorkerMissing)?;
    if !matches!(row["status"].as_str(), Some("online" | "busy")) {
        return Err(ToolError::WorkerOffline);
    }
    if row["available_slots"]
        .as_u64()
        .ok_or(ToolError::InvalidResponse)?
        == 0
    {
        return Err(ToolError::WorkerFull);
    }
    let cost = format!("{}.{:06}", micros / 1_000_000, micros % 1_000_000);
    let body = json!({"worker_id":worker,"input_prompt":prompt,"maximum_cost_usd":cost,"maximum_duration_seconds":duration,"metadata":{"source":"rustgrid-mcp","dispatch":"manual"}});
    let result = client.mutate(
        "POST",
        // Personal keys use runs:create. The /claim route is reserved for workers.
        &format!("/tickets/{ticket}/agent-runs"),
        &body,
        &key.to_string(),
        None,
    )?;
    project(&result, RUN)
}
fn cancel(client: &dyn Client, args: &Value) -> Result<Value, ToolError> {
    validate(args, &["run_id", "idempotency_key"])?;
    let run = id(&args["run_id"])?;
    let key = id(&args["idempotency_key"])?;
    let result = client.mutate(
        "POST",
        &format!("/agent-runs/{run}/cancel"),
        &json!({}),
        &key.to_string(),
        None,
    )?;
    project(&result, RUN)
}
