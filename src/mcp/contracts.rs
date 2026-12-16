use serde_json::Value;

pub struct ReadResponse {
    pub body: Value,
    pub etag: Option<String>,
}

/// Paths are built by trusted tool handlers, never passed through from an MCP caller.
pub trait Client {
    fn get(&self, path: &str) -> Result<ReadResponse, ToolError>;
    fn has_credentials(&self) -> bool;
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
    Unavailable,
}
