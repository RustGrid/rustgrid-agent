//! Loopback only. The public TLS proxy must preserve the resource path and headers.
use super::{Adapter, Client, LIMIT, Request, Session, Status};
use crate::mcp::auth::oauth::{AuthError, Identity, OAuth};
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
                                let mut result =
                                    service.respond(request).await.unwrap_or_else(empty);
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
    })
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
        let mut adapter = Adapter {
            origin: &self.origin,
            client: &*client,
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
}
