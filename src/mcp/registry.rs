use super::{auth, contracts::*, tools};
use serde_json::{Value, json};

const STATUS: Tool = Tool {
    name: "rustgrid_status",
    description: "Check local credential availability without contacting RustGrid. Does not verify access.",
    access: Access::Read,
    schema: || json!({"type":"object","properties":{},"additionalProperties":false}),
    call: |client, args| {
        if !args.as_object().is_some_and(|a| a.is_empty()) {
            return Err(ToolError::InvalidArguments);
        }
        Ok(json!({"credentialsAvailable": client.has_credentials(), "readOnly":true}))
    },
};

fn enabled() -> impl Iterator<Item = &'static Tool> {
    std::iter::once(&STATUS)
        .chain(tools::all())
        .filter(|t| auth::allowed(t.access))
}

pub(super) fn list() -> Value {
    let tools:Vec<_>=enabled().map(|t|json!({"name":t.name,"description":t.description,"inputSchema":(t.schema)(),"annotations":{"readOnlyHint":t.access==Access::Read}})).collect();
    json!({"tools":tools})
}

pub(super) fn call(client: &dyn Client, params: &Value) -> Result<Value, ToolError> {
    let name = params["name"].as_str().ok_or(ToolError::InvalidArguments)?;
    let tool = enabled()
        .find(|t| t.name == name)
        .ok_or(ToolError::InvalidArguments)?;
    let args = params
        .get("arguments")
        .cloned()
        .unwrap_or_else(|| json!({}));
    if !args.is_object() {
        return Err(ToolError::InvalidArguments);
    }
    let result = (tool.call)(client, &args)?;
    let text = serde_json::to_string(&result).map_err(|_| ToolError::Unavailable)?;
    Ok(json!({"content":[{"type":"text","text":text}],"isError":false}))
}
