//! Capture harness for rustgrid-agent AGENT-114 (kept in rustgrid-agent under
//! `tests/fixtures/standard_source/backend_harness/`; it is not part of this
//! repository). Serves the real router on loopback so the worker's own client
//! can be run against it, and records every exchange on the worker's Standard
//! source route: method, path, both bodies and the status. No header is
//! recorded, so no credential is.
//!
//! To run it: copy this file to
//! `apps/ticket-cmd/tests/it/standard_sites_it/worker_interop.rs`, add
//! `mod worker_interop;` beside the other modules at the end of
//! `standard_sites_it.rs`, then
//!
//! ```text
//! AGENT114_DIR=<empty folder> AGENT114_ADDR=127.0.0.1:<port> \
//! TEST_DATABASE_URL=<throwaway postgres> TEST_DB_PER_PROCESS=1 \
//! cargo test -p ticket-cmd --test it -- --ignored --exact \
//!   standard_sites_it::worker_interop::serve_the_source_route_for_the_worker
//! ```
//!
//! It writes `session.json` (synthetic run ids and worker credentials of the
//! throwaway database) and keeps `exchanges.json` up to date, and stops when a
//! `stop` file appears in the folder, or after thirty minutes.
#![allow(clippy::unwrap_used)]

use std::sync::{Arc, Mutex};

use axum::{
    extract::{Path as UrlPath, Request, State},
    middleware::Next,
    response::Response,
    routing::post,
};

use super::*;

type Log = Arc<Mutex<Vec<Value>>>;

async fn record(State(log): State<Log>, request: Request, next: Next) -> Response {
    let (parts, body) = request.into_parts();
    let sent = to_bytes(body, usize::MAX).await.unwrap();
    let method = parts.method.to_string();
    let path = parts.uri.path().to_owned();
    let query = parts.uri.query().map(str::to_owned);
    let response = next
        .run(Request::from_parts(parts, Body::from(sent.clone())))
        .await;
    let (parts, body) = response.into_parts();
    let answered = to_bytes(body, usize::MAX).await.unwrap();
    if path.ends_with("/standard-source") {
        log.lock().unwrap().push(json!({
            "method": method,
            "path": path,
            "query": query,
            "request_body": String::from_utf8_lossy(&sent),
            "status": parts.status.as_u16(),
            "response_body": String::from_utf8_lossy(&answered),
        }));
    }
    Response::from_parts(parts, Body::from(answered))
}

#[tokio::test]
#[ignore = "served by hand for rustgrid-agent's interoperability capture"]
async fn serve_the_source_route_for_the_worker() {
    let dir = PathBuf::from(std::env::var("AGENT114_DIR").unwrap());
    let addr: std::net::SocketAddr = std::env::var("AGENT114_ADDR").unwrap().parse().unwrap();
    assert!(
        addr.ip() == std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST) && addr.port() != 0,
        "fixture requires an explicit loopback port"
    );
    let modern = std::env::var_os("AGENT114_MODERN").as_deref() == Some("1".as_ref());
    let world = World::new().await;
    // FIXTURE, as everywhere in `standard_sites_it`: each run is a row born
    // running on a hosted worker with a running hosted session, and its
    // admission is the one the real hand-over makes (queue assignment,
    // ADD-739), called directly. `a`, `c1` and `c2` are admitted now, `c1`
    // and `c2` on the same empty head; `b` never is; `a2` is admitted when
    // the worker's test asks, after `a` has built.
    let a = world.site(&world.owner, "aaa-interop").await;
    let a2 = world.another_run(&a).await;
    let b = world.site(&world.owner, "bbb-interop").await;
    let c1 = world.site(&world.owner, "ccc-interop").await;
    let c2 = world.another_run(&c1).await;
    world.deliver(&a).await.unwrap();
    world.deliver(&c1).await.unwrap();
    world.deliver(&c2).await.unwrap();
    let bare = |bearer: &str| bearer.trim_start_matches("Bearer ").to_owned();
    let mut workers = serde_json::Map::new();
    for (name, site) in [("a", &a), ("a2", &a2), ("b", &b), ("c1", &c1), ("c2", &c2)] {
        let token = world.worker_credential(site.worker).await;
        workers.insert(
            name.to_owned(),
            json!({ "run_id": site.run, "token": bare(&token) }),
        );
    }
    if modern {
        let a3 = world.another_run(&a).await;
        let token = world.worker_credential(a3.worker).await;
        workers.insert(
            "a3".to_owned(),
            json!({ "run_id": a3.run, "token": bare(&token) }),
        );
    }
    let log: Log = Arc::default();
    let fixture = {
        let app = world.app.clone();
        let tenant = world.tenant;
        let marks = log.clone();
        let snapshot = log.clone();
        axum::Router::new()
            .route(
                "/fixture/admit/{run}",
                post(move |UrlPath(run): UrlPath<Uuid>| {
                    let app = app.clone();
                    async move {
                        let admitted = tenancy::scoped(
                            tenant,
                            app.standard_sites().admit_at_delivery(
                                TenantId::from_uuid(tenant),
                                AgentRunId::from_uuid(run),
                            ),
                        )
                        .await;
                        match admitted {
                            Ok(mode) => (StatusCode::OK, format!("{mode:?}").to_lowercase()),
                            Err(e) => (StatusCode::CONFLICT, e.code().to_owned()),
                        }
                    }
                }),
            )
            .route(
                "/fixture/exchanges",
                axum::routing::get(move || {
                    let snapshot = snapshot.clone();
                    async move { axum::Json(snapshot.lock().unwrap().clone()) }
                }),
            )
            .route(
                "/fixture/scenario/{name}",
                post(move |UrlPath(name): UrlPath<String>| {
                    let marks = marks.clone();
                    async move {
                        marks.lock().unwrap().push(json!({ "scenario": name }));
                        StatusCode::NO_CONTENT
                    }
                }),
            )
    };
    let router = world
        .router
        .clone()
        .layer(axum::middleware::from_fn_with_state(log.clone(), record))
        .merge(fixture);
    let listener = tokio::net::TcpListener::bind(addr).await.unwrap();
    tokio::spawn(async move {
        axum::serve(
            listener,
            router.into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .await
        .unwrap();
    });
    std::fs::write(
        dir.join("session.json"),
        json!({
            "api": format!("http://{addr}/api/v1"),
            "fixture": format!("http://{addr}/fixture"),
            "workers": workers,
            "contract": if modern { "receipt-v2" } else { "legacy" },
        })
        .to_string(),
    )
    .unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(1_800);
    while !dir.join("stop").exists() && std::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(200)).await;
        let exchanges = log.lock().unwrap().clone();
        std::fs::write(
            dir.join("exchanges.json"),
            serde_json::to_string_pretty(&exchanges).unwrap(),
        )
        .unwrap();
    }
}
