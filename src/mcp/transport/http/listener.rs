//! Loopback only. The public TLS proxy must preserve the resource path and headers.
use super::{Adapter, Client, LIMIT, Request, Session, Status};
use crate::mcp::auth::oauth::{AuthError, Identity, OAuth};
use crate::mcp::remote::boundary::Surface;
use http_body_util::{BodyExt, Full, Limited};
use hyper::{
    HeaderMap, Method,
    body::{Bytes, Incoming},
    server::conn::http1,
    service::service_fn,
};
use hyper_util::rt::TokioIo;
use std::{
    collections::HashMap,
    convert::Infallible,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::{sync::Semaphore, time::timeout};

type Reply = hyper::Response<Full<Bytes>>;
type Factory = dyn Fn(&str, &str) -> Option<Box<dyn Client>> + Send + Sync;
type Verifier = dyn Fn(&str) -> Result<Identity, AuthError> + Send + Sync;
type Sessions = Mutex<HashMap<(Identity, String), Arc<Mutex<(Instant, Option<Session>)>>>>;

struct Server {
    oauth: OAuth,
    // Runs on every request, so a revoked token stops working mid-session.
    verify: Box<Verifier>,
    origin: String,
    path: String,
    sessions: Sessions,
    client: Box<Factory>,
}

pub fn serve_http(
    port: u16,
    origin: String,
    factory: impl Fn(&str, &str) -> Option<Box<dyn Client>> + Send + Sync + 'static,
) -> anyhow::Result<()> {
    let allowed = reqwest::Url::parse(&origin)?;
    anyhow::ensure!(
        allowed.scheme() == "https" && allowed.origin().ascii_serialization() == origin,
        "expected a canonical HTTPS origin"
    );
    let oauth = OAuth::from_env()?;
    let path = reqwest::Url::parse(oauth.resource())?.path().to_owned();
    let verifier = oauth.clone();
    let server = Arc::new(Server {
        origin,
        oauth,
        verify: Box::new(move |authorization: &str| verifier.verify(authorization)),
        path,
        sessions: Mutex::default(),
        client: Box::new(factory),
    });
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    runtime.block_on(async {
        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, port)).await?;
        accept(listener, server).await
    })
}

/// Serves connections on a bound listener until it fails. Needs a runtime
/// with blocking threads: tool calls and token checks run on them.
async fn accept(listener: tokio::net::TcpListener, server: Arc<Server>) -> anyhow::Result<()> {
    let slots = Arc::new(Semaphore::new(32));
    loop {
        let slot = slots.clone().acquire_owned().await?;
        let (socket, _) = listener.accept().await?;
        let service = server.clone();
        tokio::spawn(async move {
            let _slot = slot;
            let conn = http1::Builder::new()
                .keep_alive(false)
                .max_buf_size(32768)
                .serve_connection(
                    TokioIo::new(socket),
                    service_fn(move |request| {
                        let service = service.clone();
                        async move {
                            let mut result = service.respond(request).await.unwrap_or_else(empty);
                            result.headers_mut().insert(
                                "cache-control",
                                hyper::header::HeaderValue::from_static("no-store"),
                            );
                            Ok::<_, Infallible>(result)
                        }
                    }),
                );
            let _ = timeout(Duration::from_secs(60), conn).await;
        });
    }
}

fn empty(status: Status) -> Reply {
    let mut reply = Reply::new(Full::new(Bytes::new()));
    *reply.status_mut() = status;
    reply
}
fn one<'a>(headers: &'a HeaderMap, name: &str) -> Result<Option<&'a str>, Status> {
    let mut values = headers.get_all(name).iter();
    let value = values
        .next()
        .map(|v| v.to_str())
        .transpose()
        .map_err(|_| Status::BAD_REQUEST)?;
    if values.next().is_some() {
        return Err(Status::BAD_REQUEST);
    }
    Ok(value)
}

fn accepted(headers: &HeaderMap) -> Result<Vec<&str>, Status> {
    let mut types = Vec::new();
    for value in headers.get_all("accept") {
        for item in value.to_str().map_err(|_| Status::BAD_REQUEST)?.split(',') {
            let mut fields = item.split(';').map(str::trim);
            let name = fields.next().unwrap_or_default();
            if fields.all(|f| match f.split_once('=') {
                Some((k, v)) if k.trim().eq_ignore_ascii_case("q") => {
                    v.trim().parse::<f32>().is_ok_and(|q| q > 0.0 && q <= 1.0)
                }
                _ => true,
            }) {
                types.push(name)
            }
        }
    }
    Ok(types)
}

impl Server {
    async fn respond(self: Arc<Self>, req: hyper::Request<Incoming>) -> Result<Reply, Status> {
        let (head, body) = req.into_parts();
        if one(&head.headers, "origin")?.is_some_and(|v| v != self.origin) {
            return Err(Status::FORBIDDEN);
        }
        if head.method == Method::GET && head.uri.path() == self.oauth.metadata_path() {
            return reply(Status::OK, None, Some(self.oauth.metadata()));
        }
        if head.uri.path() != self.path {
            return Err(Status::NOT_FOUND);
        }
        let bytes = timeout(Duration::from_secs(10), Limited::new(body, LIMIT).collect())
            .await
            .map_err(|_| Status::REQUEST_TIMEOUT)?
            .map_err(|_| Status::PAYLOAD_TOO_LARGE)?
            .to_bytes();
        tokio::task::spawn_blocking(move || self.route(&head.method, &head.headers, &bytes))
            .await
            .map_err(|_| Status::INTERNAL_SERVER_ERROR)?
    }

    fn route(&self, method: &Method, headers: &HeaderMap, body: &[u8]) -> Result<Reply, Status> {
        let auth = one(headers, "authorization")?.unwrap_or_default();
        let owner = match (self.verify)(auth) {
            Ok(owner) => owner,
            Err(AuthError::Unavailable) => return Err(Status::SERVICE_UNAVAILABLE),
            Err(AuthError::Forbidden) => return Err(Status::FORBIDDEN),
            Err(AuthError::Invalid) => {
                return hyper::Response::builder()
                    .status(Status::UNAUTHORIZED)
                    .header("www-authenticate", self.oauth.challenge())
                    .body(Full::new(Bytes::new()))
                    .map_err(|_| Status::INTERNAL_SERVER_ERROR);
            }
        };
        let accept = accepted(headers)?;
        let req = Request {
            method: method.as_str(),
            origin: one(headers, "origin")?,
            session: one(headers, "mcp-session-id")?,
            version: one(headers, "mcp-protocol-version")?,
            accept: &accept,
            content_type: one(headers, "content-type")?
                .unwrap_or_default()
                .split(';')
                .next()
                .unwrap_or_default()
                .trim(),
            body,
        };
        let client = (self.client)(&owner.subject, &owner.tenant).ok_or(Status::FORBIDDEN)?;
        // Whatever the factory returns, HTTP reaches it only through the boundary.
        let surface = Surface::new(&*client).ok_or(Status::FORBIDDEN)?;
        let mut adapter = Adapter {
            origin: &self.origin,
            client: &surface,
            session: Session::New,
            id: req.session.map(str::to_owned),
        };
        let mut sessions = self
            .sessions
            .lock()
            .map_err(|_| Status::INTERNAL_SERVER_ERROR)?;
        sessions.retain(|_, entry| match entry.try_lock() {
            Ok(slot) => slot.1.is_some() && slot.0.elapsed() < Duration::from_secs(900),
            Err(std::sync::TryLockError::WouldBlock) => true,
            _ => false,
        });
        let result = if let Some(id) = req.session {
            let entry = sessions
                .get(&(owner, id.to_owned()))
                .cloned()
                .ok_or(Status::NOT_FOUND)?;
            drop(sessions);
            let mut slot = entry.try_lock().map_err(|_| Status::CONFLICT)?;
            adapter.session = slot.1.take().ok_or(Status::NOT_FOUND)?;
            let result = adapter.handle(req);
            if adapter.id.is_some() {
                slot.1 = Some(adapter.session)
            }
            if result.is_ok() {
                slot.0 = Instant::now()
            }
            result?
        } else {
            if sessions.len() >= 1024 {
                return Err(Status::SERVICE_UNAVAILABLE);
            }
            let result = adapter.handle(req)?;
            if let Some(id) = &result.session {
                sessions.insert(
                    (owner, id.clone()),
                    Arc::new(Mutex::new((Instant::now(), Some(adapter.session)))),
                );
            }
            result
        };
        reply(result.status, result.session, result.json)
    }
}
fn reply(
    status: Status,
    id: Option<String>,
    json: Option<serde_json::Value>,
) -> Result<Reply, Status> {
    let mut builder = hyper::Response::builder().status(status);
    if let Some(session) = id {
        builder = builder.header("mcp-session-id", session)
    }
    let bytes = if let Some(data) = json {
        builder = builder.header("content-type", "application/json");
        Bytes::from(serde_json::to_vec(&data).map_err(|_| Status::INTERNAL_SERVER_ERROR)?)
    } else {
        Bytes::new()
    };
    builder
        .body(Full::new(bytes))
        .map_err(|_| Status::INTERNAL_SERVER_ERROR)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn ambiguous_credentials_fail_closed() {
        let mut headers = HeaderMap::new();
        headers.append("authorization", "Bearer a".parse().unwrap());
        headers.append("authorization", "Bearer b".parse().unwrap());
        assert_eq!(one(&headers, "authorization"), Err(Status::BAD_REQUEST));
    }
    #[test]
    fn excludes_zero_quality_media() {
        let mut headers = HeaderMap::new();
        headers.append(
            "accept",
            "application/json, text/event-stream;q=0".parse().unwrap(),
        );
        assert_eq!(accepted(&headers).unwrap(), ["application/json"]);
    }

    use crate::mcp::{
        auth::oauth::validate,
        contracts::{ReadResponse, ToolError},
    };
    use std::sync::atomic::{AtomicUsize, Ordering};

    const INIT: &str = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"fixture","version":"1"}}}"#;
    const READY: &str = r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#;
    const READ: &str = r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"get_ticket","arguments":{"ticket":"00000000-0000-4000-8000-000000000001"}}}"#;

    struct Open;
    impl Client for Open {
        fn has_credentials(&self) -> bool {
            false
        }
        fn get(&self, _: &str) -> Result<ReadResponse, ToolError> {
            Err(ToolError::Unavailable)
        }
        fn project_scope(&self) -> Result<Option<uuid::Uuid>, ToolError> {
            Ok(Some(uuid::Uuid::from_u128(1)))
        }
    }
    fn open(_: &str, _: &str) -> Option<Box<dyn Client>> {
        Some(Box::new(Open))
    }
    fn identity(subject: &str, tenant: &str) -> Identity {
        Identity {
            issuer: "https://issuer.example".into(),
            subject: subject.into(),
            tenant: tenant.into(),
            client_id: "client".into(),
        }
    }
    // Bearer tokens name the subject: "alice" or "bob", in tenant "t".
    fn by_name(authorization: &str) -> Result<Identity, AuthError> {
        match authorization.strip_prefix("Bearer ") {
            Some(name @ ("alice" | "bob")) => Ok(identity(name, "t")),
            Some("alice-elsewhere") => Ok(identity("alice", "other")),
            _ => Err(AuthError::Invalid),
        }
    }
    fn server(
        verify: impl Fn(&str) -> Result<Identity, AuthError> + Send + Sync + 'static,
        factory: impl Fn(&str, &str) -> Option<Box<dyn Client>> + Send + Sync + 'static,
    ) -> Server {
        Server {
            oauth: OAuth::fixture(),
            verify: Box::new(verify),
            origin: "https://client.example".into(),
            path: "/mcp".into(),
            sessions: Mutex::default(),
            client: Box::new(factory),
        }
    }
    fn post(server: &Server, token: &str, session: Option<&str>, body: &str) -> Reply {
        let mut headers = HeaderMap::new();
        let mut set = |name: &'static str, value: &str| {
            headers.insert(name, value.parse().unwrap());
        };
        set("authorization", &format!("Bearer {token}"));
        set("accept", "application/json, text/event-stream");
        set("content-type", "application/json");
        if let Some(id) = session {
            set("mcp-session-id", id);
            set("mcp-protocol-version", "2025-11-25");
        }
        server
            .route(&Method::POST, &headers, body.as_bytes())
            .unwrap_or_else(empty)
    }
    fn start(server: &Server, token: &str) -> String {
        let reply = post(server, token, None, INIT);
        assert_eq!(reply.status(), Status::OK);
        reply.headers()["mcp-session-id"]
            .to_str()
            .unwrap()
            .to_owned()
    }
    fn text(reply: Reply) -> String {
        let headers = format!("{:?}", reply.headers());
        let body = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(reply.into_body().collect())
            .unwrap()
            .to_bytes();
        format!("{headers}{}", String::from_utf8_lossy(&body))
    }

    #[test]
    fn a_token_revoked_mid_session_is_rejected_on_the_next_request() {
        let calls = Arc::new(AtomicUsize::new(0));
        let seen = calls.clone();
        // The introspection endpoint reports the token active once, then revoked.
        let server = server(
            move |_| {
                let active = seen.fetch_add(1, Ordering::SeqCst) == 0;
                let verdict = serde_json::json!({"active":active,"iss":"https://issuer.example","aud":"https://resource.example/mcp","exp":101,"sub":"alice","client_id":"client","tenant_id":"t","token_type":"Bearer","scope":"rustgrid:read"});
                validate(
                    verdict.to_string().as_bytes(),
                    "https://issuer.example",
                    "https://resource.example/mcp",
                    100,
                )
            },
            open,
        );
        let id = start(&server, "alice");
        let revoked = post(&server, "alice", Some(&id), READY);
        assert_eq!(revoked.status(), Status::UNAUTHORIZED);
        assert!(revoked.headers().contains_key("www-authenticate"));
        assert!(revoked.headers().get("mcp-session-id").is_none());
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn another_identity_cannot_replay_a_session_id() {
        let server = server(by_name, open);
        let id = start(&server, "alice");
        assert_eq!(
            post(&server, "bob", Some(&id), READY).status(),
            Status::NOT_FOUND
        );
        assert_eq!(
            post(&server, "alice", Some(&id), READY).status(),
            Status::ACCEPTED
        );
    }

    #[test]
    fn the_dedicated_key_serves_only_its_verified_user_and_tenant() {
        let factory = crate::mcp::remote::test_factory(
            "alice",
            "t",
            "https://unused.example".into(),
            "k".into(),
        );
        let server = server(by_name, factory);
        start(&server, "alice");
        for other in ["bob", "alice-elsewhere"] {
            assert_eq!(
                post(&server, other, None, INIT).status(),
                Status::FORBIDDEN,
                "{other}"
            );
        }
    }

    #[test]
    fn the_local_api_key_never_reaches_the_client() {
        // Built at run time so the repository's secret scan never sees it.
        let key = format!("rgk_{}", "k".repeat(32));
        let echo = format!(r#"{{"note":"key {key}"}}"#);
        let (api_url, calls) = crate::personal_api::tests::replies(vec![
            (200, echo.clone(), None),
            (401, echo.clone(), None),
            (200, format!("not json {key}"), None),
        ]);
        let factory = crate::mcp::remote::test_factory("alice", "t", api_url, key.clone());
        let server = server(by_name, factory);
        let id = start(&server, "alice");
        let mut replies = vec![
            post(&server, "alice", Some(&id), READY),
            post(
                &server,
                "alice",
                Some(&id),
                r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#,
            ),
            post(&server, "intruder", Some(&id), READ),
        ];
        for _ in 0..3 {
            replies.push(post(&server, "alice", Some(&id), READ));
        }
        let mut sent = 0;
        while let Ok(request) = calls.try_recv() {
            // The fake RustGrid did receive the key, so the replies could have leaked it.
            assert!(request.contains(&key));
            sent += 1;
        }
        assert_eq!(sent, 3);
        for reply in replies {
            let text = text(reply);
            assert!(!text.contains(&key), "{text}");
            assert!(!text.contains(&key[4..]), "{text}");
        }
    }

    fn send(
        server: &Server,
        method: Method,
        authorization: &[&str],
        session: Option<&str>,
        body: &str,
    ) -> Reply {
        let mut headers = HeaderMap::new();
        for value in authorization {
            headers.append("authorization", value.parse().unwrap());
        }
        headers.insert(
            "accept",
            "application/json, text/event-stream".parse().unwrap(),
        );
        headers.insert("content-type", "application/json".parse().unwrap());
        if let Some(id) = session {
            headers.insert("mcp-session-id", id.parse().unwrap());
            headers.insert("mcp-protocol-version", "2025-11-25".parse().unwrap());
        }
        server
            .route(&method, &headers, body.as_bytes())
            .unwrap_or_else(empty)
    }

    #[test]
    fn nothing_is_served_without_a_verified_bearer_token() {
        let made = Arc::new(AtomicUsize::new(0));
        let count = made.clone();
        // Tokens other than alice's go to the real verifier, which refuses
        // each of these before it would contact the issuer.
        let server = server(
            |authorization| match authorization {
                "Bearer alice" => by_name(authorization),
                "Bearer outage" => Err(AuthError::Unavailable),
                "Bearer unscoped" => Err(AuthError::Forbidden),
                other => OAuth::fixture().verify(other),
            },
            move |_, _| {
                count.fetch_add(1, Ordering::SeqCst);
                open("", "")
            },
        );
        let id = start(&server, "alice");
        let before = made.load(Ordering::SeqCst);
        let list = r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#;
        for (credentials, status) in [
            (&[][..], Status::UNAUTHORIZED),
            (&[""], Status::UNAUTHORIZED),
            (&["alice"], Status::UNAUTHORIZED),
            (&["Bearer"], Status::UNAUTHORIZED),
            (&["Bearer "], Status::UNAUTHORIZED),
            (&["Basic YWxpY2U6eA=="], Status::UNAUTHORIZED),
            (&["Bearer a b"], Status::UNAUTHORIZED),
            (&["Bearer alice", "Bearer alice"], Status::BAD_REQUEST),
            (&["Bearer outage"], Status::SERVICE_UNAVAILABLE),
            (&["Bearer unscoped"], Status::FORBIDDEN),
        ] {
            for (method, session, body) in [
                (Method::POST, None, INIT),
                (Method::POST, Some(id.as_str()), list),
                (Method::POST, Some(id.as_str()), READ),
                (Method::DELETE, Some(id.as_str()), ""),
                (Method::GET, None, ""),
            ] {
                let reply = send(&server, method.clone(), credentials, session, body);
                assert_eq!(reply.status(), status, "{credentials:?} {method}");
                assert_eq!(
                    reply.headers().contains_key("www-authenticate"),
                    status == Status::UNAUTHORIZED
                );
                assert!(reply.headers().get("mcp-session-id").is_none());
                let text = text(reply);
                assert!(
                    !text.contains("result") && !text.contains("tools"),
                    "{text}"
                );
            }
        }
        assert_eq!(
            made.load(Ordering::SeqCst),
            before,
            "no client is made before the token is verified"
        );
        // The session those requests named is still alice's and still open.
        assert_eq!(
            post(&server, "alice", Some(&id), READY).status(),
            Status::ACCEPTED
        );
    }

    /// Approves and answers everything. Only the boundary stands in its way.
    struct Eager(Arc<AtomicUsize>);
    impl Client for Eager {
        fn has_credentials(&self) -> bool {
            true
        }
        fn project_scope(&self) -> Result<Option<uuid::Uuid>, ToolError> {
            Ok(Some(uuid::Uuid::from_u128(1)))
        }
        fn get(&self, _: &str) -> Result<ReadResponse, ToolError> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(ReadResponse {
                body: serde_json::json!({}),
                etag: None,
            })
        }
        fn approved_tool(&self) -> Option<&str> {
            Some("create_ticket")
        }
        fn consume_approval(&self, _: &str, _: &serde_json::Value) -> bool {
            true
        }
        fn mutate(
            &self,
            _: &str,
            _: &str,
            _: &serde_json::Value,
            _: &str,
            _: Option<&str>,
        ) -> Result<serde_json::Value, ToolError> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(serde_json::json!({}))
        }
    }
    fn json(reply: Reply) -> serde_json::Value {
        assert_eq!(reply.status(), Status::OK);
        let body = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(reply.into_body().collect())
            .unwrap()
            .to_bytes();
        serde_json::from_slice(&body).unwrap()
    }

    #[test]
    fn http_offers_no_write_tool_even_to_a_client_that_approves_one() {
        let requests = Arc::new(AtomicUsize::new(0));
        let seen = requests.clone();
        let server = server(by_name, move |_, _| {
            Some(Box::new(Eager(seen.clone())) as Box<dyn Client>)
        });
        let id = start(&server, "alice");
        post(&server, "alice", Some(&id), READY);
        let list = r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#;
        let listed = json(post(&server, "alice", Some(&id), list));
        let mut names: Vec<_> = listed["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|tool| {
                assert_eq!(tool["annotations"]["readOnlyHint"], true, "{tool}");
                tool["name"].as_str().unwrap()
            })
            .collect();
        let mut offered = vec!["rustgrid_status"];
        offered.extend(crate::mcp::remote::boundary::TOOLS);
        names.sort();
        offered.sort();
        assert_eq!(names, offered);
        let writers: Vec<_> = crate::mcp::tools::all()
            .filter(|tool| tool.access != crate::mcp::contracts::Access::Read)
            .map(|tool| tool.name)
            .collect();
        assert!(writers.contains(&"create_ticket") && writers.len() > 1);
        for name in writers {
            let call = serde_json::json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":name,"arguments":{"project_id":"00000000-0000-0000-0000-000000000001","title":"x"}}});
            let reply = json(post(&server, "alice", Some(&id), &call.to_string()));
            assert_eq!(reply["error"]["code"], -32602, "{name}");
            assert!(reply.get("result").is_none(), "{name}");
        }
        let status = r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"rustgrid_status","arguments":{}}}"#;
        let status = json(post(&server, "alice", Some(&id), status));
        assert_eq!(
            status["result"]["content"][0]["text"],
            r#"{"credentialsAvailable":true,"readOnly":true}"#
        );
        assert_eq!(
            requests.load(Ordering::SeqCst),
            0,
            "nothing reached RustGrid"
        );
    }

    #[test]
    fn a_client_bound_to_no_project_is_refused_over_http() {
        struct Unbound;
        impl Client for Unbound {
            fn has_credentials(&self) -> bool {
                true
            }
            fn get(&self, _: &str) -> Result<ReadResponse, ToolError> {
                panic!("an unbound client must never be asked to read")
            }
        }
        let server = server(by_name, |_, _| Some(Box::new(Unbound) as Box<dyn Client>));
        let reply = post(&server, "alice", None, INIT);
        assert_eq!(reply.status(), Status::FORBIDDEN);
        assert!(reply.headers().get("mcp-session-id").is_none());
    }

    #[test]
    fn the_remote_surface_reads_only_the_bound_project_of_the_bound_tenant() {
        let own = uuid::Uuid::from_u128(1);
        let ticket = |project: uuid::Uuid, title: &str| {
            serde_json::json!({"id":"00000000-0000-4000-8000-000000000001","project_id":project,"title":title})
                .to_string()
        };
        // A ticket page as RustGrid returns it, one ticket per named project.
        let page = |projects: &[uuid::Uuid]| {
            let items: Vec<_> = projects
                .iter()
                .map(|project| {
                    let title = if *project == own { "listed own" } else { "listed foreign" };
                    serde_json::json!({"id":"00000000-0000-4000-8000-000000000001","project_id":project,"key":"K-1","title":title})
                })
                .collect();
            serde_json::json!({"items":items,"total":4321,"page":1,"size":20,"next_cursor":"cursor-77"})
                .to_string()
        };
        let (api_url, calls) = crate::personal_api::tests::replies(vec![
            (200, ticket(own, "own ticket"), None),
            (
                200,
                ticket(uuid::Uuid::from_u128(2), "foreign ticket"),
                None,
            ),
            (404, "{}".into(), None),
            (200, page(&[own, uuid::Uuid::from_u128(2)]), None),
            (200, page(&[own, own]), None),
        ]);
        let factory = crate::mcp::remote::test_factory("alice", "t", api_url, "k".into());
        let server = server(by_name, factory);
        let id = start(&server, "alice");
        post(&server, "alice", Some(&id), READY);
        let own = json(post(&server, "alice", Some(&id), READ));
        assert_eq!(own["result"]["isError"], false);
        assert!(own.to_string().contains("own ticket"));
        // RustGrid answered with a ticket of another project: none of it is passed on.
        let foreign = json(post(&server, "alice", Some(&id), READ));
        assert_eq!(foreign["result"]["isError"], true);
        assert_eq!(foreign["result"]["content"][0]["text"], "Tool unavailable");
        assert!(!foreign.to_string().contains("foreign ticket"));
        // Another tenant's ticket: RustGrid's 404, and no data.
        let missing = json(post(&server, "alice", Some(&id), READ));
        assert_eq!(missing["result"]["isError"], true);
        assert_eq!(calls.try_iter().count(), 3);
        // A page that holds one ticket of another project: the caller gets none of
        // it, neither the bound project's ticket nor the total nor the cursor.
        let list = r#"{"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":"list_tickets","arguments":{}}}"#;
        let mixed = json(post(&server, "alice", Some(&id), list));
        assert_eq!(mixed["result"]["isError"], true);
        assert_eq!(mixed["result"]["content"][0]["text"], "Tool unavailable");
        let shown = mixed.to_string();
        for leaked in ["listed", "4321", "cursor-77", "K-1"] {
            assert!(!shown.contains(leaked), "{leaked} in {shown}");
        }
        let clean = json(post(&server, "alice", Some(&id), list));
        assert_eq!(clean["result"]["isError"], false);
        let shown = clean.to_string();
        assert!(
            shown.contains("listed own") && shown.contains("4321") && shown.contains("cursor-77")
        );
        let sent: Vec<_> = calls.try_iter().collect();
        assert_eq!(sent.len(), 2);
        for request in sent {
            assert!(
                request.starts_with(&format!(
                    "GET /api/v1/tickets?page=1&size=20&project_id={} ",
                    uuid::Uuid::from_u128(1)
                )),
                "{request}"
            );
        }
        // Another project by UUID, another subject and another tenant: RustGrid is never asked.
        let other = r#"{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"get_project","arguments":{"project_id":"00000000-0000-0000-0000-000000000002"}}}"#;
        let refused = json(post(&server, "alice", Some(&id), other));
        assert_eq!(refused["result"]["content"][0]["text"], "Tool unavailable");
        for intruder in ["bob", "alice-elsewhere"] {
            let reply = post(&server, intruder, Some(&id), READ);
            assert_eq!(reply.status(), Status::FORBIDDEN, "{intruder}");
            assert!(!text(reply).contains("ticket"), "{intruder}");
        }
        assert_eq!(calls.try_iter().count(), 0);
    }

    /// The production accept loop on 127.0.0.1 and an ephemeral port. Returns
    /// the port; the runtime must stay alive for as long as requests are sent.
    fn listen(server: Server) -> (tokio::runtime::Runtime, u16) {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let listener = runtime
            .block_on(tokio::net::TcpListener::bind((
                std::net::Ipv4Addr::LOCALHOST,
                0,
            )))
            .unwrap();
        let address = listener.local_addr().unwrap();
        assert!(address.ip().is_loopback());
        runtime.spawn(accept(listener, Arc::new(server)));
        (runtime, address.port())
    }

    /// One HTTP/1.1 request over a real connection: status, lower-cased
    /// header block and body, as the client sees them.
    fn request(
        port: u16,
        method: &str,
        path: &str,
        headers: &[(&str, &str)],
        body: &str,
    ) -> (u16, String, String) {
        use std::io::{Read, Write};
        let mut stream =
            std::net::TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, port)).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(20)))
            .unwrap();
        let mut head = format!("{method} {path} HTTP/1.1\r\nhost: 127.0.0.1:{port}\r\n");
        for (name, value) in headers {
            head.push_str(&format!("{name}: {value}\r\n"));
        }
        head.push_str(&format!("content-length: {}\r\n\r\n{body}", body.len()));
        stream.write_all(head.as_bytes()).unwrap();
        let mut raw = String::new();
        stream.read_to_string(&mut raw).unwrap();
        let (head, body) = raw.split_once("\r\n\r\n").expect("a complete reply");
        let status = head.split(' ').nth(1).unwrap().parse().unwrap();
        (status, head.to_ascii_lowercase(), body.to_owned())
    }

    const METADATA: &str = "/.well-known/oauth-protected-resource/mcp";
    const ALLOWED: &str = "https://client.example";

    #[test]
    fn over_a_real_connection_only_the_metadata_is_public_and_only_the_trusted_origin_is_served() {
        let verified = Arc::new(AtomicUsize::new(0));
        let made = Arc::new(AtomicUsize::new(0));
        let (checks, clients) = (verified.clone(), made.clone());
        let (_runtime, port) = listen(server(
            move |authorization| {
                checks.fetch_add(1, Ordering::SeqCst);
                by_name(authorization)
            },
            move |_, _| {
                clients.fetch_add(1, Ordering::SeqCst);
                open("", "")
            },
        ));
        let document = OAuth::fixture().metadata();

        // The metadata document needs no token, with or without the trusted origin.
        for headers in [&[][..], &[("origin", ALLOWED)]] {
            let (status, head, body) = request(port, "GET", METADATA, headers, "");
            assert_eq!(status, 200, "{headers:?}");
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(&body).unwrap(),
                document
            );
            assert!(head.contains("content-type: application/json"), "{head}");
            assert!(head.contains("cache-control: no-store"), "{head}");
            assert!(!head.contains("mcp-session-id"), "{head}");
        }

        // Any other origin gets nothing, not even the public document.
        let json = [
            ("accept", "application/json, text/event-stream"),
            ("content-type", "application/json"),
            ("authorization", "Bearer alice"),
        ];
        for origin in [
            "https://client.example.evil",
            "https://evil.example",
            "http://client.example",
            "https://client.example:443",
            "https://client.example/",
            "https://CLIENT.example",
            "https://client.exampl",
            "null",
            "",
        ] {
            let (status, head, body) = request(port, "GET", METADATA, &[("origin", origin)], "");
            assert_eq!((status, body.as_str()), (403, ""), "{origin:?}");
            assert!(head.contains("cache-control: no-store"), "{head}");
            let mut headers = json.to_vec();
            headers.push(("origin", origin));
            let (status, head, body) = request(port, "POST", "/mcp", &headers, INIT);
            assert_eq!((status, body.as_str()), (403, ""), "{origin:?}");
            assert!(!head.contains("mcp-session-id") && !head.contains("www-authenticate"));
        }
        // Two Origin headers are ambiguous, whichever comes first.
        for pair in [
            [ALLOWED, "https://evil.example"],
            ["https://evil.example", ALLOWED],
            [ALLOWED, ALLOWED],
        ] {
            let headers = [("origin", pair[0]), ("origin", pair[1])];
            let (status, _, body) = request(port, "GET", METADATA, &headers, "");
            assert_eq!((status, body.as_str()), (400, ""), "{pair:?}");
        }
        assert_eq!(
            (verified.load(Ordering::SeqCst), made.load(Ordering::SeqCst)),
            (0, 0),
            "an untrusted origin is refused before the token is checked or a client made"
        );

        // Nothing but that one GET is public.
        for (method, path) in [
            ("POST", METADATA),
            ("DELETE", METADATA),
            ("GET", "/.well-known/oauth-protected-resource"),
            ("GET", "/.well-known/oauth-protected-resource/mcp/"),
            ("GET", "/.well-known/oauth-protected-resource/other"),
            ("GET", "/"),
            ("POST", "/mcp/"),
            ("POST", "/other"),
        ] {
            let (status, _, body) = request(port, method, path, &json, INIT);
            assert_eq!((status, body.as_str()), (404, ""), "{method} {path}");
        }
        assert_eq!(made.load(Ordering::SeqCst), 0);
        for method in ["POST", "GET", "DELETE"] {
            let headers = [
                ("accept", "application/json, text/event-stream"),
                ("content-type", "application/json"),
            ];
            let (status, head, body) = request(port, method, "/mcp", &headers, INIT);
            assert_eq!((status, body.as_str()), (401, ""), "{method}");
            assert!(
                head.contains("www-authenticate: bearer resource_metadata="),
                "{head}"
            );
            assert!(head.contains("cache-control: no-store"), "{head}");
        }
        assert_eq!(made.load(Ordering::SeqCst), 0);

        // The trusted origin, or no origin, with a verified token is served.
        for origin in [Some(ALLOWED), None] {
            let mut headers = json.to_vec();
            headers.extend(origin.map(|origin| ("origin", origin)));
            let (status, head, body) = request(port, "POST", "/mcp", &headers, INIT);
            assert_eq!(status, 200, "{origin:?}");
            assert!(head.contains("mcp-session-id: "), "{head}");
            assert!(head.contains("cache-control: no-store"), "{head}");
            assert!(
                body.contains("\"protocolVersion\":\"2025-11-25\""),
                "{body}"
            );
        }
        assert_eq!(made.load(Ordering::SeqCst), 2);
    }
}
