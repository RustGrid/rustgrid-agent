pub mod oauth;
mod permissions;
use super::contracts::{Client, ReadResponse, ToolError};
pub(super) use permissions::{allowed, validate_arguments};

pub(super) struct Local<'a>(pub &'a std::path::Path);

impl Client for Local<'_> {
    fn get(&self, path: &str) -> Result<ReadResponse, ToolError> {
        crate::config::AppContext::load(self.0)
            .and_then(|ctx| crate::personal_api::read_json(&ctx, path))
            .map(|(body, etag)| ReadResponse { body, etag })
            .map_err(crate::mcp::diagnostics::classify)
    }
    fn equilibrium_evidence(&self) -> Option<(String, Vec<u8>)> {
        let path = std::env::var_os("RUSTGRID_MCP_EQUILIBRIUM_EVIDENCE")?;
        let ctx = crate::config::AppContext::load(self.0).ok()?;
        Some((
            ctx.api_url,
            super::equilibrium::evidence::load(std::path::Path::new(&path))?,
        ))
    }
    fn project_scope(&self) -> Result<Option<uuid::Uuid>, ToolError> {
        crate::mcp::contracts::configured_project_scope()
    }
    fn has_credentials(&self) -> bool {
        crate::config::AppContext::load(self.0)
            .is_ok_and(|context| crate::personal_api::has_key(&context))
    }
}
