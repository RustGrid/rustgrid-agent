//! Opt-in real backend readback capture. The checked-in December legacy
//! recording remains unchanged; this test is not a recorded modern proof.
use super::*;

fn fixture_base(url: &str, path: &str) -> Option<reqwest::Url> {
    let url = reqwest::Url::parse(url).ok()?;
    if url.scheme() != "http"
        || url.host_str() != Some("127.0.0.1")
        || url.port().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || url.path() != path
    {
        return None;
    }
    Some(url)
}

#[test]
fn modern_capture_requires_explicit_loopback_fixture_endpoints() {
    let local = "http://127.0.0.1:19876/api/v1";
    assert!(fixture_base(local, "/api/v1").is_some());
    assert!(RustGridClient::for_local_fixture(local, "synthetic-fixture").is_ok());
    for url in [
        "https://127.0.0.1:19876/api/v1",
        "http://localhost:19876/api/v1",
        "http://127.0.0.1/api/v1",
        "http://127.0.0.1:19876/fixture",
        "http://user@127.0.0.1:19876/api/v1",
        "http://127.0.0.1:19876/api/v1?x=y",
        "http://example.invalid:19876/api/v1",
    ] {
        assert!(fixture_base(url, "/api/v1").is_none());
        assert!(RustGridClient::for_local_fixture(url, "synthetic-fixture").is_err());
    }
}

/// The separate Standard source transport must also honor the fixture's
/// no-redirect boundary. Both listeners are ephemeral and local.
#[test]
fn modern_capture_source_transport_refuses_redirect() {
    use std::{
        io::{BufRead, BufReader, Write},
        net::TcpListener,
    };
    let source = TcpListener::bind("127.0.0.1:0").unwrap();
    let destination = TcpListener::bind("127.0.0.1:0").unwrap();
    destination.set_nonblocking(true).unwrap();
    let url = format!("http://{}/api/v1", source.local_addr().unwrap());
    let redirect = format!(
        "http://{}/should-not-be-requested",
        destination.local_addr().unwrap()
    );
    let server = std::thread::spawn(move || {
        let (mut stream, _) = source.accept().unwrap();
        stream
            .set_read_timeout(Some(std::time::Duration::from_secs(5)))
            .unwrap();
        let mut reader = BufReader::new(&stream);
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
                break;
            }
        }
        drop(reader);
        write!(stream, "HTTP/1.1 302 Found\r\nLocation: {redirect}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
    });
    let client = RustGridClient::for_local_fixture(&url, "synthetic-fixture").unwrap();
    let (status, _) = client
        .standard_source_call(Uuid::new_v4(), None, 1024, true)
        .unwrap();
    server.join().unwrap();
    assert_eq!(status, StatusCode::FOUND);
    assert_eq!(
        destination.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
}

#[cfg(unix)]
fn deliver(api: &RustGridClient, run_id: &str, step: SiteStep<'_>) -> Step<Delivery> {
    let manifest = manifest(run_id, &policy(), json!({}));
    manifest.validate(run_id, "ticket").unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let delivery = run(
        api,
        &hosted(run_id),
        &manifest,
        &manifest.policy().unwrap(),
        &AtomicBool::new(true),
        true,
        workspace.path(),
        step,
    );
    assert!(!workspace.path().join("site").exists());
    delivery
}

#[cfg(unix)]
fn expected_receipt(delivery: Delivery, receipt: &Receipt, preview: Preview) {
    let accepted = match (delivery, preview) {
        (Delivery::Recovered(accepted), Preview::Current) => accepted,
        (
            Delivery::Historical(historical),
            Preview::Superseded | Preview::Unavailable | Preview::None,
        ) => historical.receipt().clone(),
        _ => panic!("expected a typed receipt matching its current/historical standing"),
    };
    assert_eq!(accepted.revision, receipt.revision);
    assert_eq!(accepted.release_id, receipt.release_id);
    assert_eq!(accepted.outcome, receipt.outcome);
    assert_eq!(accepted.version_id, receipt.version_id);
    assert_eq!(accepted.preview, Some(preview));
}

/// The real router must see exactly one opted-in GET on every restart; a
/// synthetic step that panics proves no second builder callback ran.
#[cfg(unix)]
#[test]
#[ignore = "needs a disposable real backend harness in modern receipt mode"]
fn live_modern_backend_interoperability() {
    use std::os::unix::fs::PermissionsExt as _;
    let path = PathBuf::from(std::env::var("AGENT114_SESSION").unwrap());
    let meta = fs::symlink_metadata(&path).unwrap();
    assert!(
        meta.is_file()
            && !meta.file_type().is_symlink()
            && meta.permissions().mode() & 0o777 == 0o600,
        "fixture session must be a real mode-0600 file"
    );
    let session: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    assert_eq!(session["contract"], "receipt-v2");
    let api = fixture_base(session["api"].as_str().unwrap(), "/api/v1")
        .expect("only a disposable loopback router is supported");
    let fixture = fixture_base(session["fixture"].as_str().unwrap(), "/fixture")
        .expect("only a disposable loopback fixture is supported");
    assert_eq!(api.origin(), fixture.origin());
    let http = reqwest::blocking::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(std::time::Duration::from_secs(5))
        .build()
        .unwrap();
    let fixture = fixture.as_str().to_owned();
    let action = |name: &str| {
        let response = http.post(format!("{fixture}/{name}")).send().unwrap();
        assert!(response.status().is_success(), "fixture action failed");
    };
    let snapshot = || -> Vec<Value> {
        http.get(format!("{fixture}/exchanges"))
            .send()
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .unwrap()
    };
    let run_of = |name: &str| {
        Uuid::parse_str(session["workers"][name]["run_id"].as_str().unwrap())
            .unwrap()
            .to_string()
    };
    let worker = |name: &str| {
        RustGridClient::for_local_fixture(
            api.as_str(),
            session["workers"][name]["token"].as_str().unwrap(),
        )
        .unwrap()
    };
    let recovered = |name: &str, scenario: &str, receipt: &Receipt, preview: Preview| {
        action(&format!("scenario/{scenario}"));
        let before = snapshot().len();
        let got = deliver(&worker(name), &run_of(name), &mut |_| {
            panic!("a recovered run must not build again")
        })
        .unwrap();
        expected_receipt(got, receipt, preview);
        let after = snapshot();
        let calls = &after[before..];
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0]["method"], "GET");
        assert_eq!(
            calls[0]["path"],
            format!("/api/v1/agent-runs/{}/standard-source", run_of(name))
        );
        assert_eq!(calls[0]["query"], "with_submission=true");
        assert_eq!(calls[0]["status"], 200);
        let body: Value =
            serde_json::from_str(calls[0]["response_body"].as_str().unwrap()).unwrap();
        assert_eq!(body["files"], json!([]));
        assert!(body["limits"].is_object());
    };

    action("scenario/denied_not_admitted");
    assert_eq!(
        attempt(&worker("b"), &run_of("b"), Some(&mut never)),
        Err(NOT_ADMITTED)
    );
    action("scenario/denied_not_bound");
    assert_eq!(
        attempt(&worker("a"), &run_of("b"), Some(&mut never)),
        Err(NOT_BOUND)
    );
    action("scenario/first_build");
    let first = attempt(&worker("a"), &run_of("a"), Some(&mut first_site)).unwrap();
    assert_eq!(first.outcome, BuildOutcome::Built);
    recovered("a", "receipt_current", &first, Preview::Current);

    action(&format!("admit/{}", run_of("a2")));
    action("scenario/unchanged");
    let unchanged = attempt(&worker("a2"), &run_of("a2"), Some(&mut notes_only)).unwrap();
    assert_eq!(unchanged.outcome, BuildOutcome::Unchanged);
    assert_eq!(unchanged.release_id, first.release_id);
    recovered("a2", "receipt_none", &unchanged, Preview::None);

    action(&format!("admit/{}", run_of("a3")));
    action("scenario/newer_preview");
    let newer = attempt(
        &worker("a3"),
        &run_of("a3"),
        Some(&mut |folder| {
            write(
                folder,
                "site/index.html",
                "<!doctype html><h1>Newer bakery</h1>",
            );
            Ok("A newer preview".into())
        }),
    )
    .unwrap();
    assert_eq!(newer.outcome, BuildOutcome::Built);
    assert_ne!(newer.release_id, first.release_id);
    recovered("a", "receipt_superseded", &first, Preview::Superseded);
    recovered("a3", "receipt_newer_current", &newer, Preview::Current);

    // Erasure wins over an already accepted receipt. Another workspace's
    // draft must remain readable after the owner's real erasure route.
    action("scenario/erasure_first_build");
    let erased = attempt(
        &worker("erasure"),
        &run_of("erasure"),
        Some(&mut first_site),
    )
    .unwrap();
    assert_eq!(erased.outcome, BuildOutcome::Built);
    recovered("erasure", "erasure_before", &erased, Preview::Current);
    action("erase-seeded-input");
    action("scenario/erasure_refused");
    let before = snapshot().len();
    let result = deliver(&worker("erasure"), &run_of("erasure"), &mut |_| {
        panic!("a run whose admitted input was erased must not build again")
    });
    assert_eq!(result, Err(EXPORT_INPUT_ERASED));
    let exchanges = snapshot();
    let calls = &exchanges[before..];
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0]["method"], "GET");
    assert_eq!(
        calls[0]["path"],
        format!("/api/v1/agent-runs/{}/standard-source", run_of("erasure"))
    );
    assert_eq!(calls[0]["query"], "with_submission=true");
    assert_eq!(calls[0]["status"], 409);
    let response = calls[0]["response_body"].as_str().unwrap();
    let refusal: Value = serde_json::from_str(response).unwrap();
    assert_eq!(refusal["code"], "export_input_erased");
    assert!(refusal.get("files").is_none());
    assert!(refusal.get("submission").is_none());
    assert!(!response.contains(&erased.revision));
    assert!(!response.contains(&erased.release_id));
    assert!(!response.contains(&erased.version_id.unwrap().to_string()));
    recovered("a3", "erasure_neighbor_current", &newer, Preview::Current);

    // Same-head source return: a run admitted on the first revision reads
    // it and begins its callback. The owner restores that revision after a
    // second build, before the stale run POSTs. Expected head matches the
    // returned revision exactly; only the real generation fence refuses it.
    let return_state = || -> Value {
        http.get(format!("{fixture}/source-return-state"))
            .send()
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .unwrap()
    };
    action("scenario/source_return_first");
    let first = attempt(
        &worker("return_first"),
        &run_of("return_first"),
        Some(&mut first_site),
    )
    .unwrap();
    assert_eq!(first.outcome, BuildOutcome::Built);
    assert_eq!(return_state()["generation"], 1);
    action(&format!("admit/{}", run_of("return_stale")));
    action(&format!("admit/{}", run_of("return_second")));
    action("scenario/source_return_second");
    let second = attempt(
        &worker("return_second"),
        &run_of("return_second"),
        Some(&mut |folder| {
            write(
                folder,
                "site/index.html",
                "<!doctype html><h1>Before restore</h1>",
            );
            Ok("Second version".into())
        }),
    )
    .unwrap();
    assert_eq!(second.outcome, BuildOutcome::Built);
    assert_ne!(first.revision, second.revision);
    let before = return_state();
    assert_eq!(before["head"], second.revision);
    assert_eq!(before["generation"], 2);
    assert!(before["returned_generation"].is_null());
    assert_eq!(before["revisions"], 2);
    assert_eq!(before["builds"], 2);
    assert_eq!(before["versions"], 2);
    assert_eq!(before["draft"], json!(second.version_id));

    action("scenario/source_return_stale");
    let start = snapshot().len();
    let mut returned = None;
    let mut callbacks = 0;
    let refused = deliver(
        &worker("return_stale"),
        &run_of("return_stale"),
        &mut |folder| {
            callbacks += 1;
            assert_eq!(
                fs::read_to_string(folder.join("site/index.html")).unwrap(),
                HOME
            );
            assert_eq!(return_state(), before);
            // Real owner route is invoked while the worker's callback is in
            // progress, after GET but before POST. No timing sleeps or row edits.
            let response = http
                .post(format!("{fixture}/restore-seeded-source"))
                .send()
                .unwrap();
            assert_eq!(response.status(), StatusCode::ACCEPTED);
            let state = return_state();
            assert_eq!(state["head"], first.revision);
            assert_eq!(state["generation"], 3);
            assert_eq!(state["returned_generation"], 3);
            assert_eq!(state["revisions"], before["revisions"]);
            assert_eq!(state["builds"], before["builds"]);
            assert_eq!(state["versions"], 3);
            assert_ne!(state["draft"], json!(first.version_id));
            assert_ne!(state["draft"], json!(second.version_id));
            returned = Some(state);
            write(
                folder,
                "site/index.html",
                "<!doctype html><h1>Stale worker must not win</h1>",
            );
            Ok(Some("Stale edit".into()))
        },
    );
    assert_eq!(callbacks, 1);
    assert_eq!(refused, Err(HEAD_MOVED));
    let returned = returned.expect("owner restore completed before submission");
    assert_eq!(return_state(), returned);
    let exchanges = snapshot();
    let calls = &exchanges[start..];
    assert_eq!(calls.len(), 2);
    let stale_path = format!(
        "/api/v1/agent-runs/{}/standard-source",
        run_of("return_stale")
    );
    assert_eq!(calls[0]["path"], stale_path);
    assert_eq!(calls[0]["method"], "GET");
    assert_eq!(calls[0]["query"], "with_submission=true");
    assert_eq!(calls[0]["status"], 200);
    let read: Value = serde_json::from_str(calls[0]["response_body"].as_str().unwrap()).unwrap();
    assert_eq!(read["head"], first.revision);
    assert!(read["submission"].is_null());
    assert_eq!(calls[1]["path"], stale_path);
    assert_eq!(calls[1]["method"], "POST");
    assert_eq!(calls[1]["status"], 409);
    let sent: Value = serde_json::from_str(calls[1]["request_body"].as_str().unwrap()).unwrap();
    assert_eq!(sent["expected_head"], returned["head"]);
    let refused: Value = serde_json::from_str(calls[1]["response_body"].as_str().unwrap()).unwrap();
    assert_eq!(refused["code"], "source_head_moved");

    // A genuinely new admission on the restored source is allowed to build.
    action(&format!("admit/{}", run_of("return_fresh")));
    action("scenario/source_return_fresh");
    let fresh = attempt(
        &worker("return_fresh"),
        &run_of("return_fresh"),
        Some(&mut |folder| {
            assert_eq!(
                fs::read_to_string(folder.join("site/index.html")).unwrap(),
                HOME
            );
            write(
                folder,
                "site/index.html",
                "<!doctype html><h1>Fresh worker after restore</h1>",
            );
            Ok("Fresh edit".into())
        }),
    )
    .unwrap();
    assert_eq!(fresh.outcome, BuildOutcome::Built);
    let state = return_state();
    assert_eq!(state["head"], fresh.revision);
    assert_eq!(state["generation"], 4);
    assert_eq!(state["returned_generation"], 3);
    assert_eq!(state["revisions"], 3);
    assert_eq!(state["builds"], 3);
    assert_eq!(state["versions"], 4);
    assert_eq!(state["draft"], json!(fresh.version_id));
    recovered(
        "return_fresh",
        "source_return_fresh_current",
        &fresh,
        Preview::Current,
    );
    action("scenario/end");
}
