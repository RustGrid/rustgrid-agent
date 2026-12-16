use crate::mcp::contracts::{Access, Tool, ToolError};
use serde_json::{Value, json};

pub(super) const TOOLS: &[Tool] = &[Tool {
    name: "list_workers",
    description: "List up to 50 workers with status and free slots. No hostnames or inventory.",
    access: Access::Read,
    schema: || json!({"type":"object","properties":{},"additionalProperties":false}),
    call: |client, args| {
        if !args.as_object().is_some_and(|o| o.is_empty()) {
            return Err(ToolError::InvalidArguments);
        }
        page(
            &client.get("/agent-workers")?.body,
            &[
                "id",
                "status",
                "active_runs",
                "max_concurrency",
                "available_slots",
                "last_seen_at",
            ],
            50,
        )
    },
}];

// Never forward arbitrary strings, nested blobs, logs, prompts or credential metadata.
pub(super) fn project(row: &Value, fields: &[&str]) -> Result<Value, ToolError> {
    let obj = row.as_object().ok_or(ToolError::Unavailable)?;
    let mut result = json!({});
    for &field in fields {
        if let Some(v) = obj.get(field) {
            match v {
                Value::Number(_) | Value::Null | Value::Bool(_) => (),
                Value::String(s)
                    if s.len() <= 96
                        && s.bytes()
                            .all(|c| c.is_ascii_alphanumeric() || b"-_.:+".contains(&c)) => {}
                _ => continue,
            }
            result[field] = v.clone();
        }
    }
    Ok(result)
}
pub(super) fn page(response: &Value, fields: &[&str], limit: usize) -> Result<Value, ToolError> {
    let rows = response["items"].as_array().ok_or(ToolError::Unavailable)?;
    let items = rows
        .iter()
        .take(limit)
        .map(|row| project(row, fields))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(json!({"items":items,"truncated":rows.len()>limit}))
}
