//! JSON response mode of MCP 2025-11-25 Streamable HTTP. A future HTTP layer
//! must authenticate before routing to an owner-bound instance, enforce the
//! body cap while reading and reject duplicate singleton headers.
use super::super::{contracts::Client, server::Session};
use reqwest::StatusCode as Status;
use serde_json::Value;
use uuid::Uuid;

const LIMIT: usize = 1024 * 1024;
const VERSION: &str = "2025-11-25";

#[derive(Clone, Copy)]
struct Request<'a> {
    method: &'a str,
    origin: Option<&'a str>,
    session: Option<&'a str>,
    version: Option<&'a str>,
    // Parsed media types, excluding zero-quality Accept entries.
    accept: &'a [&'a str],
    content_type: &'a str,
    body: &'a [u8],
}

#[derive(Debug)]
struct Response {
    status: Status,
    session: Option<String>,
    // Some means application/json. None means no body.
    json: Option<Value>,
}

struct Adapter<'a> {
    origin: &'a str,
    client: &'a dyn Client,
    session: Session,
    id: Option<String>,
}

impl Adapter<'_> {
    fn handle(&mut self, req: Request<'_>) -> Result<Response, Status> {
        if req.origin.is_some_and(|origin| origin != self.origin) {
            return Err(Status::FORBIDDEN);
        }
        if !matches!(req.method, "POST" | "DELETE") {
            return Err(Status::METHOD_NOT_ALLOWED);
        }
        if req.version.is_some_and(|v| v != VERSION) {
            return Err(Status::BAD_REQUEST);
        }
        match (self.id.as_deref(), req.session) {
            (Some(_), None) => return Err(Status::BAD_REQUEST),
            (id, Some(given)) if id != Some(given) => return Err(Status::NOT_FOUND),
            _ => {}
        }
        if req.method == "DELETE" {
            self.id.take().ok_or(Status::BAD_REQUEST)?;
            self.session = Session::New;
            return Ok(Response {
                status: Status::NO_CONTENT,
                session: None,
                json: None,
            });
        }
        if req.body.len() > LIMIT {
            return Err(Status::PAYLOAD_TOO_LARGE);
        }
        if !req.content_type.eq_ignore_ascii_case("application/json") {
            return Err(Status::UNSUPPORTED_MEDIA_TYPE);
        }
        for media in ["application/json", "text/event-stream"] {
            if !req.accept.iter().any(|v| v.eq_ignore_ascii_case(media)) {
                return Err(Status::NOT_ACCEPTABLE);
            }
        }
        let msg: Value = serde_json::from_slice(req.body).map_err(|_| Status::BAD_REQUEST)?;
        let method = msg["method"].as_str().ok_or(Status::BAD_REQUEST)?;
        if msg["jsonrpc"] != "2.0"
            || msg.get("result").is_some()
            || msg.get("error").is_some()
            || msg.get("params").is_some_and(|v| !v.is_object())
            || msg
                .get("id")
                .is_some_and(|id| !(id.is_string() || id.is_u64() || id.is_i64()))
            || (self.id.is_none() && method != "initialize")
            || (method == "initialize" && msg.get("id").is_none())
            || (method.starts_with("notifications/") && msg.get("id").is_some())
        {
            return Err(Status::BAD_REQUEST);
        }
        let json = self.session.handle(req.body, self.client);
        let session = if method == "initialize"
            && json
                .as_ref()
                .is_some_and(|v| v["result"]["protocolVersion"] == VERSION)
        {
            self.id = Some(Uuid::new_v4().to_string());
            self.id.clone()
        } else {
            None
        };
        Ok(Response {
            status: if json.is_some() {
                Status::OK
            } else {
                Status::ACCEPTED
            },
            session,
            json,
        })
    }
}

mod tests;
