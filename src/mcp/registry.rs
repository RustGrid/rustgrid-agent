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
        Ok(
            json!({"credentialsAvailable": client.has_credentials(), "readOnly":client.approved_tool().is_none()}),
        )
    },
};

// Re-evaluate on every call, even if the client previously discovered a tool.
// The status handler alone is public. A duplicate registration cannot inherit it.
fn enabled<'a>(
    client: &'a dyn Client,
    tools: impl Iterator<Item = &'static Tool> + 'a,
) -> impl Iterator<Item = &'static Tool> + 'a {
    let credentials = std::cell::OnceCell::new();
    std::iter::once(&STATUS).chain(tools.filter(move |tool| {
        tool.name != STATUS.name
            && client.offers(tool.name)
            && (auth::allowed(tool.access) || client.approved_tool() == Some(tool.name))
            && *credentials.get_or_init(|| client.has_credentials())
    }))
}

pub(super) fn list(client: &dyn Client) -> Value {
    let tools: Vec<_> = enabled(client, tools::all())
        .map(|tool| {
            json!({
                "name": tool.name,
                "description": tool.description,
                "inputSchema": (tool.schema)(),
                "annotations": {"readOnlyHint": tool.access == Access::Read}
            })
        })
        .collect();
    json!({"tools":tools})
}

pub(super) fn call(client: &dyn Client, params: &Value) -> Result<Value, ToolError> {
    let name = params["name"].as_str().ok_or(ToolError::InvalidArguments)?;
    let tool = enabled(client, tools::all())
        .find(|t| t.name == name)
        .ok_or(ToolError::InvalidArguments)?;
    let args = params
        .get("arguments")
        .cloned()
        .unwrap_or_else(|| json!({}));
    auth::validate_arguments(&args)?;
    if tool.access != Access::Read && !client.consume_approval(name, &args) {
        return Err(ToolError::InvalidArguments);
    }
    let result = (tool.call)(client, &args)?;
    let text = serde_json::to_string(&result).map_err(|_| ToolError::Unavailable)?;
    Ok(json!({"content":[{"type":"text","text":text}],"isError":false}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    struct Mock(Cell<bool>);
    impl Client for Mock {
        fn has_credentials(&self) -> bool {
            self.0.get()
        }
        fn get(&self, _: &str) -> Result<ReadResponse, ToolError> {
            panic!("authorization tests must not issue API requests")
        }
    }

    const fn fixture(name: &'static str, access: Access) -> Tool {
        Tool {
            name,
            access,
            description: "test",
            schema: || json!({}),
            call: |_, _| panic!("disabled tool ran"),
        }
    }

    #[test]
    fn only_status_survives_credential_loss_and_no_write_scope_is_granted() {
        static TOOLS: [Tool; 4] = [
            fixture("read", Access::Read),
            fixture("write", Access::Write),
            fixture("dispatch", Access::Dispatch),
            fixture("rustgrid_status", Access::Read),
        ];
        let client = Mock(Cell::new(true));
        let inventory = || {
            enabled(&client, TOOLS.iter())
                .map(|tool| tool.name)
                .collect::<Vec<_>>()
        };
        assert_eq!(inventory(), ["rustgrid_status", "read"]);
        client.0.set(false);
        assert_eq!(inventory(), ["rustgrid_status"]);
        assert_eq!(list(&client)["tools"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn caller_cannot_override_tenant_scope_or_approval() {
        for key in [
            "tenant_id",
            "tenantId",
            "X-Tenant-Id",
            "scopes",
            "approved",
            "approval_token",
            "headers",
        ] {
            assert!(auth::validate_arguments(&json!({(key):true})).is_err());
        }
        assert!(auth::validate_arguments(&json!({"project_id":"local"})).is_ok());
        let client = Mock(Cell::new(true));
        for name in ["create_ticket", "dispatch_agent_run"] {
            let params = json!({"name":name,"_meta":{"scopes":["admin"],"approved":true}});
            assert!(matches!(
                call(&client, &params),
                Err(ToolError::InvalidArguments)
            ));
        }
    }
}
