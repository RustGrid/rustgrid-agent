use super::{
    contracts::{Client, ToolError},
    registry,
};
use serde_json::{Value, json};

#[derive(Default)]
pub(super) enum Session {
    #[default]
    New,
    Negotiated,
    Ready,
}
fn error(id: &Value, code: i32, message: &str) -> Value {
    json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":message}})
}

impl Session {
    pub(super) fn handle(&mut self, line: &[u8], client: &dyn Client) -> Option<Value> {
        let Ok(req) = serde_json::from_slice::<Value>(line) else {
            return Some(error(&Value::Null, -32700, "Parse error"));
        };
        let invalid = || Some(error(&Value::Null, -32600, "Invalid request"));
        let Some(method) = req["method"].as_str() else {
            return invalid();
        };
        if req["jsonrpc"] != "2.0" || req.get("result").is_some() || req.get("error").is_some() {
            return invalid();
        }
        let params = &req["params"];
        let Some(id) = req.get("id") else {
            if method == "notifications/initialized"
                && matches!(self, Self::Negotiated)
                && (req.get("params").is_none() || params.is_object())
            {
                *self = Self::Ready;
            }
            // No outstanding async work in this synchronous local adapter.
            return None;
        };
        if !(id.is_string() || id.is_i64() || id.is_u64()) {
            return invalid();
        }
        let bad = || Some(error(id, -32602, "Invalid params"));
        if req.get("params").is_some() && !params.is_object() {
            return bad();
        }
        let result = match method {
            "ping" => json!({}),
            "initialize" if matches!(self, Self::New) => {
                let info = &params["clientInfo"];
                if !info["name"].is_string()
                    || !info["version"].is_string()
                    || !params["capabilities"].is_object()
                    || !params["protocolVersion"].is_string()
                {
                    return bad();
                }
                *self = Self::Negotiated;
                json!({"protocolVersion":"2025-11-25","capabilities":{"tools":{"listChanged":false}},
                "serverInfo":{"name":"rustgrid-agent","version":env!("CARGO_PKG_VERSION")}})
            }
            "initialize" => return Some(error(id, -32600, "Already initialized")),
            _ if !matches!(self, Self::Ready) => {
                return Some(error(id, -32002, "Server not initialized"));
            }
            "tools/list" => registry::list(client),
            "tools/call" => match registry::call(client, params) {
                Ok(result) => result,
                Err(e) => {
                    let text = match e {
                        ToolError::InvalidArguments => return bad(),
                        ToolError::Unavailable => "Tool unavailable",
                        ToolError::Conflict => {
                            "Conflict (409). Review the current state before requesting fresh approval."
                        }
                        ToolError::StaleVersion => {
                            "Stale version (412). Read the ticket again and review the new ETag before requesting fresh approval."
                        }
                    };
                    json!({"isError":true,"content":[{"type":"text","text":text}]})
                }
            },
            _ => return Some(error(id, -32601, "Method not found")),
        };
        Some(json!({"jsonrpc":"2.0","id":id,"result":result}))
    }
}
