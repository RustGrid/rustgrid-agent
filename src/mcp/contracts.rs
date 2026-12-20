use serde_json::Value;

pub struct ReadResponse {
    pub body: Value,
    pub etag: Option<String>,
}

/// Paths are built by trusted tool handlers, never passed through from an MCP caller.
pub trait Client {
    fn get(&self, path: &str) -> Result<ReadResponse, ToolError>;
    fn has_credentials(&self) -> bool;
    // Only a trusted local operator can configure this source.
    fn equilibrium_evidence(&self) -> Option<(String, Vec<u8>)> {
        None
    }
    fn approved_tool(&self) -> Option<&str> {
        None
    }
    /// Whether this surface offers the named tool at all. Local STDIO offers every tool.
    fn offers(&self, _tool: &str) -> bool {
        true
    }
    /// The single project a project-scoped credential may read; `None` is tenant-wide.
    fn project_scope(&self) -> Result<Option<uuid::Uuid>, ToolError> {
        Ok(None)
    }
    fn consume_approval(&self, _name: &str, _args: &Value) -> bool {
        false
    }
    fn mutate(
        &self,
        _method: &str,
        _path: &str,
        _body: &Value,
        _idempotency_key: &str,
        _if_match: Option<&str>,
    ) -> Result<Value, ToolError> {
        Err(ToolError::Unavailable)
    }
}

/// Operator-configured project of a project-scoped key. A malformed value fails closed.
pub fn configured_project_scope() -> Result<Option<uuid::Uuid>, ToolError> {
    std::env::var("RUSTGRID_MCP_PROJECT_ID")
        .ok()
        .map(|id| uuid::Uuid::parse_str(id.trim()))
        .transpose()
        .map_err(|_| ToolError::Unavailable)
}

#[derive(Clone, Copy, PartialEq)]
pub enum Access {
    Read,
    Write,
    Dispatch,
}

pub struct Tool {
    pub name: &'static str,
    pub description: &'static str,
    pub access: Access,
    pub schema: fn() -> Value,
    pub call: fn(&dyn Client, &Value) -> Result<Value, ToolError>,
}

#[derive(Debug)]
pub enum ToolError {
    InvalidArguments,
    Http(u16, Option<&'static str>),
    Timeout,
    Transport,
    InvalidResponse,
    WorkerMissing,
    WorkerOffline,
    WorkerFull,
    Unavailable,
}
