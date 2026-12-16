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
type Sessions = Mutex<HashMap<(Identity, String), Arc<Mutex<(Instant, Option<Session>)>>>>;

struct Server {
    oauth: OAuth,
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
    let server = Arc::new(Server {
        origin,
        oauth,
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
        let owner = match self.oauth.verify(auth) {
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
}
