use super::super::contracts::Access;

pub(crate) fn allowed(access: Access) -> bool {
    matches!(access, Access::Read)
}

/// Only the configured API identity can supply tenant membership, scopes and
/// approval. Tool arguments are data, never a source of authority. The server
/// remains responsible for authorization on every resource read.
pub(crate) fn validate_arguments(args: &serde_json::Value) -> Result<(), super::ToolError> {
    let fields = args.as_object().ok_or(super::ToolError::InvalidArguments)?;
    for key in fields.keys() {
        let normalized = key.replace(['_', '-'], "").to_ascii_lowercase();
        if matches!(
            normalized.as_str(),
            "tenant"
                | "tenantid"
                | "xtenantid"
                | "scope"
                | "scopes"
                | "approval"
                | "approved"
                | "approvaltoken"
                | "authorization"
                | "apikey"
                | "headers"
        ) {
            return Err(super::ToolError::InvalidArguments);
        }
    }
    Ok(())
}
