use super::*;
use crate::mcp::contracts::{ReadResponse, ToolError};
struct Fake;
impl Client for Fake {
    fn has_credentials(&self) -> bool {
        false
    }
    fn get(&self, _: &str) -> Result<ReadResponse, ToolError> {
        panic!("unexpected API call")
    }
}
const ORIGIN: &str = "https://client.example";
fn adapter() -> Adapter<'static> {
    Adapter {
        origin: ORIGIN,
        client: &Fake,
        session: Session::New,
        id: None,
    }
}
fn init<'a>() -> Request<'a> {
    Request{method:"POST",origin:Some(ORIGIN),session:None,version:None,accept:&["application/json","text/event-stream"],content_type:"application/json",body:br#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"fixture","version":"1"}}}"#}
}
#[test]
fn handshake_notification_discovery_and_teardown() {
    let mut server = adapter();
    let start = server.handle(init()).unwrap();
    assert_eq!(start.status, Status::OK);
    assert_eq!(start.json.unwrap()["result"]["protocolVersion"], VERSION);
    let id = start.session.unwrap();
    let list = Request {
        session: Some(&id),
        version: Some(VERSION),
        body: br#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#,
        ..init()
    };
    assert_eq!(
        server.handle(list).unwrap().json.unwrap()["error"]["code"],
        -32002
    );
    let ready = server
        .handle(Request {
            body: br#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
            ..list
        })
        .unwrap();
    assert_eq!(ready.status, Status::ACCEPTED);
    assert!(ready.json.is_none() && ready.session.is_none());
    let reply = server.handle(list).unwrap().json.unwrap();
    assert_eq!(reply["id"], 2);
    assert!(reply["result"]["tools"].is_array());
    assert_eq!(
        server
            .handle(Request {
                method: "DELETE",
                body: b"",
                ..list
            })
            .unwrap()
            .status,
        Status::NO_CONTENT
    );
    assert_eq!(server.handle(list).unwrap_err(), Status::NOT_FOUND);
    assert_ne!(server.handle(init()).unwrap().session.unwrap(), id);
}
#[test]
fn invalid_transport_never_creates_a_session() {
    let mut server = adapter();
    let big = vec![b'a'; LIMIT + 1];
    for (req, status) in [
        (
            Request {
                origin: Some("https://client.example.evil"),
                ..init()
            },
            Status::FORBIDDEN,
        ),
        (
            Request {
                content_type: "text/plain",
                ..init()
            },
            Status::UNSUPPORTED_MEDIA_TYPE,
        ),
        (
            Request {
                accept: &["application/json"],
                ..init()
            },
            Status::NOT_ACCEPTABLE,
        ),
        (
            Request {
                method: "GET",
                ..init()
            },
            Status::METHOD_NOT_ALLOWED,
        ),
        (
            Request {
                version: Some("bad"),
                ..init()
            },
            Status::BAD_REQUEST,
        ),
        (
            Request {
                body: b"[]",
                ..init()
            },
            Status::BAD_REQUEST,
        ),
        (
            Request {
                body: b"{",
                ..init()
            },
            Status::BAD_REQUEST,
        ),
        (
            Request {
                body: &big,
                ..init()
            },
            Status::PAYLOAD_TOO_LARGE,
        ),
    ] {
        assert_eq!(server.handle(req).unwrap_err(), status);
    }
    assert!(server.id.is_none());
}
#[test]
fn missing_and_cross_session_ids_cannot_terminate_a_session() {
    let mut a = adapter();
    let mut b = adapter();
    let id = a.handle(init()).unwrap().session.unwrap();
    b.handle(Request {
        origin: None,
        ..init()
    })
    .unwrap();
    let delete = Request {
        method: "DELETE",
        body: b"",
        ..init()
    };
    assert_eq!(b.handle(delete).unwrap_err(), Status::BAD_REQUEST);
    assert_eq!(
        b.handle(Request {
            session: Some(&id),
            ..delete
        })
        .unwrap_err(),
        Status::NOT_FOUND
    );
    assert!(b.id.is_some());
}

#[test]
fn credentialed_read_only_session_discovers_and_reads_but_denies_writes() {
    struct Reader;
    impl Client for Reader {
        fn has_credentials(&self) -> bool {
            true
        }
        fn get(&self, path: &str) -> Result<ReadResponse, ToolError> {
            assert_eq!(path, "/tickets/00000000-0000-4000-8000-000000000001");
            Ok(ReadResponse {
                body: serde_json::json!({"project_key":"AGENT-62"}),
                etag: None,
            })
        }
    }
    let mut server = adapter();
    server.client = &Reader;
    let id = server.handle(init()).unwrap().session.unwrap();
    let mut send = |body: &[u8]| {
        server
            .handle(Request {
                session: Some(&id),
                version: Some(VERSION),
                body,
                ..init()
            })
            .unwrap()
            .json
    };
    assert!(send(br#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#).is_none());
    let list = send(br#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#).unwrap();
    let tools = list["result"]["tools"].as_array().unwrap();
    assert!(tools.iter().any(|t| t["name"] == "get_ticket"));
    assert!(
        tools
            .iter()
            .all(|t| t["annotations"]["readOnlyHint"] == true)
    );
    let ticket = send(br#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"get_ticket","arguments":{"ticket":"00000000-0000-4000-8000-000000000001"}}}"#).unwrap();
    assert_eq!(
        ticket["result"]["content"][0]["text"],
        r#"{"project_key":"AGENT-62"}"#
    );
    let denied = send(br#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"update_ticket","arguments":{"ticket_id":"00000000-0000-4000-8000-000000000001","status":"done"}}}"#).unwrap();
    assert_eq!(denied["error"]["code"], -32602);
}

#[test]
fn local_api_key_never_reaches_the_client() {
    const KEY: &str = "fixture-local-key-never-returned";
    struct Keyed(&'static str);
    impl Client for Keyed {
        fn has_credentials(&self) -> bool {
            !self.0.is_empty()
        }
        fn get(&self, _: &str) -> Result<ReadResponse, ToolError> {
            Err(ToolError::Http(401, None))
        }
    }
    let mut server = adapter();
    server.client = &Keyed(KEY);
    let id = server.handle(init()).unwrap().session.unwrap();
    let bodies: [&[u8]; 2] = [
        br#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#,
        br#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"get_ticket","arguments":{"ticket":"00000000-0000-4000-8000-000000000001"}}}"#,
    ];
    for body in bodies {
        let reply = server
            .handle(Request {
                session: Some(&id),
                version: Some(VERSION),
                body,
                ..init()
            })
            .unwrap();
        let text = serde_json::to_string(&reply.json).unwrap();
        assert!(!text.contains(KEY));
    }
}
