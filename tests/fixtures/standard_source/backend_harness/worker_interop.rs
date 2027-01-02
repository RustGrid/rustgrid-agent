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
//! AGENT114_DIR=<empty private folder> AGENT114_ADDR=127.0.0.1:<port> \
//! AGENT114_DISPOSABLE_DB=1 TEST_DATABASE_URL=<throwaway postgres> TEST_DB_PER_PROCESS=1 \
//! cargo test -p ticket-cmd --test it -- --ignored --exact \
//!   standard_sites_it::worker_interop::serve_the_source_route_for_the_worker
//! ```
//!
//! It writes `session.json` (synthetic run ids and worker credentials of the
//! throwaway database) and keeps `exchanges.json` up to date, and stops when a
//! `stop` file appears in the folder, or after thirty minutes.
#![allow(clippy::unwrap_used)]

use std::{
    fs::{self, OpenOptions},
    io::Write as _,
    os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _},
    sync::{Arc, Mutex},
};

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

/// Read only the fixed synthetic return site's durable state. The same
/// head/revision/build/version observations are used in source_return.rs.
async fn return_state(pool: &PgPool, tenant: Uuid, workspace: StandardWorkspaceId) -> Value {
    let (head, generation, returned_generation, draft, revisions, builds, versions): (Option<String>, i64, Option<i64>, Option<Uuid>, i64, i64, i64) = sqlx::query_as(
        "SELECT s.head_revision, s.generation, s.returned_generation, w.latest_preview_version_id, \
         (SELECT count(*) FROM standard_site_revisions WHERE tenant_id = $1 AND workspace_id = $2), \
         (SELECT count(*) FROM standard_site_builds WHERE tenant_id = $1 AND workspace_id = $2), \
         (SELECT count(*) FROM standard_workspace_versions WHERE tenant_id = $1 AND workspace_id = $2) \
         FROM standard_site_sources s JOIN standard_workspaces w ON w.tenant_id = s.tenant_id AND w.id = s.workspace_id \
         WHERE s.tenant_id = $1 AND s.workspace_id = $2")
        .bind(tenant).bind(workspace.into_uuid()).fetch_one(pool).await.unwrap();
    json!({"head":head,"generation":generation,"returned_generation":returned_generation,"draft":draft,"revisions":revisions,"builds":builds,"versions":versions})
}

/// The exact accepted version from a designated fixture run; no version
/// identifier is accepted from the worker or caller of the restore action.
async fn return_version(
    pool: &PgPool,
    tenant: Uuid,
    workspace: StandardWorkspaceId,
    run: Uuid,
) -> Uuid {
    let versions: Vec<Uuid> = sqlx::query_scalar(
        "SELECT version_id FROM standard_site_builds \
        WHERE tenant_id = $1 AND workspace_id = $2 AND run_id = $3 AND outcome = 'built'",
    )
    .bind(tenant)
    .bind(workspace.into_uuid())
    .bind(run)
    .fetch_all(pool)
    .await
    .unwrap();
    assert_eq!(
        versions.len(),
        1,
        "one accepted build per designated fixture run"
    );
    versions[0]
}

#[tokio::test]
#[ignore = "served by hand for rustgrid-agent's interoperability capture"]
async fn serve_the_source_route_for_the_worker() {
    let dir = PathBuf::from(std::env::var("AGENT114_DIR").unwrap());
    let meta = fs::symlink_metadata(&dir).expect("create a private empty capture directory first");
    assert!(
        meta.is_dir()
            && !meta.file_type().is_symlink()
            && meta.permissions().mode() & 0o777 == 0o700,
        "capture directory must be a real mode-0700 directory"
    );
    assert!(
        fs::read_dir(&dir).unwrap().next().is_none(),
        "capture directory must be empty"
    );
    // World::new truncates the test process's tables; require its canonical
    // throwaway database clone path, explicit operator opt-in, and a private
    // local server (not a default-port workstation or a remote database).
    assert_eq!(
        std::env::var("AGENT114_DISPOSABLE_DB").ok().as_deref(),
        Some("1")
    );
    assert_eq!(
        std::env::var("TEST_DB_PER_PROCESS").ok().as_deref(),
        Some("1")
    );
    let db_url =
        std::env::var("TEST_DATABASE_URL").expect("explicit disposable test database required");
    let opts: sqlx::postgres::PgConnectOptions = db_url
        .parse()
        .unwrap_or_else(|_| panic!("invalid disposable test database URL"));
    assert!(
        opts.get_host() == "127.0.0.1"
            && opts.get_socket().is_none()
            && opts.get_port() != 0
            && opts.get_port() != 5432
            && opts.get_database().is_some_and(|db| !db.is_empty()),
        "test database must be on an explicit non-default loopback port"
    );
    let addr: std::net::SocketAddr = std::env::var("AGENT114_ADDR").unwrap().parse().unwrap();
    assert!(
        addr.ip() == std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST) && addr.port() != 0,
        "fixture requires an explicit loopback port"
    );
    let modern = std::env::var_os("AGENT114_MODERN").as_deref() == Some("1".as_ref());
    let world = World::new().await;
    if modern {
        // Fixture-only exact allowance for the eleven distinct, synthetic
        // worker identities below. Keep normal route issuance, membership
        // scopes and entitlement enforcement; do not edit the Builder plan.
        tenancy::scoped(world.tenant, async {
            sqlx::query(
                "INSERT INTO tenant_entitlements \
                 (tenant_id, entitlement_key, limit_value, enabled, source, reason) \
                 VALUES ($1, 'api_keys.active', 11, true, 'test', 'AGENT-114 disposable fixture')",
            )
            .bind(world.tenant)
            .execute(world.pool())
            .await
            .unwrap();
        })
        .await;
    }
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
    let erasure = if modern {
        let a3 = world.another_run(&a).await;
        let token = world.worker_credential(a3.worker).await;
        workers.insert(
            "a3".to_owned(),
            json!({ "run_id": a3.run, "token": bare(&token) }),
        );
        // Independent synthetic workspace with the exact ADD-730 fixture
        // input shape; it must be recorded before the real admission.
        let e = world.site(&world.owner, "eee-interop").await;
        let upload = seed_input(&world, &e, "interop-erased-input").await;
        world.deliver(&e).await.unwrap();
        let token = world.worker_credential(e.worker).await;
        workers.insert(
            "erasure".to_owned(),
            json!({ "run_id": e.run, "token": bare(&token) }),
        );
        Some((e.workspace, upload))
    } else {
        None
    };
    let source_return = if modern {
        // Independent source generation race. Admission of all but the first
        // run happens on request, so the exact pre/post-return head is real.
        let first = world.site(&world.owner, "rrr-interop").await;
        let second = world.another_run(&first).await;
        let stale = world.another_run(&first).await;
        let fresh = world.another_run(&first).await;
        world.deliver(&first).await.unwrap();
        for (name, site) in [
            ("return_first", &first),
            ("return_second", &second),
            ("return_stale", &stale),
            ("return_fresh", &fresh),
        ] {
            let token = world.worker_credential(site.worker).await;
            workers.insert(
                name.to_owned(),
                json!({"run_id":site.run,"token":bare(&token)}),
            );
        }
        Some((first.workspace, first.run, second.run))
    } else {
        None
    };
    if modern {
        assert_eq!(workers.len(), 11);
        // Verify the actual issued credential bindings and persisted scopes,
        // without reading or recording key hashes or plaintext.
        let bindings: Vec<(Uuid, Uuid, Value)> = tenancy::scoped(world.tenant, async {
            sqlx::query_as(
                "SELECT c.worker_id, c.api_key_id, k.scopes FROM agent_worker_credentials c \
                 JOIN api_keys k ON k.tenant_id = c.tenant_id AND k.id = c.api_key_id \
                 WHERE c.tenant_id = $1 AND c.revoked_at IS NULL \
                 AND k.revoked_at IS NULL AND k.status = 'active'",
            )
            .bind(world.tenant)
            .fetch_all(world.pool())
            .await
            .unwrap()
        })
        .await;
        assert_eq!(bindings.len(), workers.len());
        let mut worker_ids = std::collections::BTreeSet::new();
        let mut key_ids = std::collections::BTreeSet::new();
        let expected: std::collections::BTreeSet<&str> =
            perms::WORKER_CREDENTIAL_SCOPES.iter().copied().collect();
        for (worker_id, key_id, scopes) in &bindings {
            assert!(worker_ids.insert(*worker_id));
            assert!(key_ids.insert(*key_id));
            let actual: std::collections::BTreeSet<&str> = scopes
                .as_array()
                .unwrap()
                .iter()
                .map(|scope| scope.as_str().unwrap())
                .collect();
            assert_eq!(actual, expected);
        }
    }
    let log: Log = Arc::default();
    let fixture = {
        let app = world.app.clone();
        let tenant = world.tenant;
        let marks = log.clone();
        let snapshot = log.clone();
        let owner_router = world.router.clone();
        let owner_auth = world.owner.auth.clone();
        let mut fixture = axum::Router::new()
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
            );
        if let Some((workspace, upload)) = erasure {
            // No caller-supplied workspace, upload, owner credential or key:
            // this action invokes the real owner's erasure route for just the
            // pre-seeded synthetic case. The real router, not a row edit or
            // a fixture response, decides whether the erasure succeeds.
            let uri = format!(
                "/api/v1/standard-workspaces/{workspace}/conversation/uploads/{upload}/erase"
            );
            fixture = fixture.route(
                "/fixture/erase-seeded-input",
                post(move || {
                    let router = owner_router.clone();
                    let auth = owner_auth.clone();
                    let uri = uri.clone();
                    async move {
                        let request = axum::http::Request::builder()
                            .method("POST")
                            .uri(uri)
                            .header("authorization", auth)
                            .header("content-type", "application/json")
                            .body(Body::from(
                                json!({"idempotency_key": "interop-erase-seeded-input"})
                                    .to_string(),
                            ))
                            .unwrap();
                        call(&router, request).await.status()
                    }
                }),
            );
        }
        if let Some((workspace, first, second)) = source_return {
            let pool = world.pool().clone();
            let state_pool = pool.clone();
            let router = world.router.clone();
            let auth = world.owner.auth.clone();
            fixture = fixture
                .route("/fixture/source-return-state", axum::routing::get(move || {
                    let pool = state_pool.clone();
                    async move { axum::Json(tenancy::scoped(tenant, return_state(&pool, tenant, workspace)).await) }
                }))
                .route("/fixture/restore-seeded-source", post(move || {
                    let pool = pool.clone();
                    let router = router.clone();
                    let auth = auth.clone();
                    async move {
                        let (version, expected) = tenancy::scoped(tenant, async {
                            (return_version(&pool, tenant, workspace, first).await,
                             return_version(&pool, tenant, workspace, second).await)
                        }).await;
                        assert_ne!(version, expected);
                        // Exact owner route from source_return.rs, not a row
                        // edit. It moves only the seeded fixture's draft.
                        let uri = format!("/api/v1/standard-workspaces/{workspace}/versions/{version}/restore-draft");
                        let request = axum::http::Request::builder()
                            .method("POST").uri(uri).header("authorization", auth)
                            .header("content-type", "application/json")
                            .body(Body::from(json!({"expected_draft_version_id":expected,"idempotency_key":"interop-restore-seeded-source"}).to_string())).unwrap();
                        call(&router, request).await.status()
                    }
                }));
        }
        fixture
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
    // Only the disposable credential file is sensitive. Create it with
    // mode 0600, fail if the scratch file already exists, then publish the
    // finished file atomically so the worker never reads a partial session.
    let pending = dir.join("session.json.pending");
    let mut session = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&pending)
        .unwrap();
    session
        .set_permissions(fs::Permissions::from_mode(0o600))
        .unwrap();
    session
        .write_all(
            json!({
                "api": format!("http://{addr}/api/v1"),
                "fixture": format!("http://{addr}/fixture"),
                "workers": workers,
                "contract": if modern { "receipt-v2" } else { "legacy" },
            })
            .to_string()
            .as_bytes(),
        )
        .unwrap();
    session.sync_all().unwrap();
    drop(session);
    fs::rename(pending, dir.join("session.json")).unwrap();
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
