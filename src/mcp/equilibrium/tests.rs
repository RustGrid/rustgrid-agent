use super::*;
use crate::mcp::contracts::ReadResponse;
const ID: &str = "11111111-2222-4333-8444-555555555555";
struct Fake(fn(&str) -> Option<Value>);
impl Client for Fake {
    fn has_credentials(&self) -> bool {
        true
    }
    fn get(&self, path: &str) -> Result<ReadResponse, ToolError> {
        Ok(ReadResponse {
            body: (self.0)(path).ok_or(ToolError::Unavailable)?,
            etag: None,
        })
    }
}
fn fixture(path: &str) -> Option<Value> {
    Some(if path.starts_with("/projects?q=") {
        json!({"total":1,"items":[{"key":"ADD","id":ID}]})
    } else if path.ends_with("/usage") {
        json!({"project_id":ID,"total_tokens":99,"cost_available":false})
    } else if path == "/agent-workers" {
        json!({"items":[{"status":"online","available_slots":2,"hostname":"secret"}]})
    } else {
        json!({"items":[],"total":0})
    })
}
#[test]
fn quiet_is_not_certified() {
    let r = report(&Fake(fixture), &json!({"projects":["ADD"]}), true).unwrap();
    assert_eq!(r["assessment"], "incomplete");
    assert_eq!(r["equilibrium"], false);
    assert_eq!(r["projects"][0]["usage"]["total_tokens"], 99);
    assert_eq!(r["workspace"]["online_slots"], 2);
    assert!(!r.to_string().contains("secret"));
}
#[test]
fn blocked_and_waiting_overlap() {
    let c = Fake(|path| {
        if path.starts_with("/tickets") {
            Some(
                json!({"items":[{"id":ID,"status":"blocked","waiting_on":true,"project_id":ID}],"total":1}),
            )
        } else {
            fixture(path)
        }
    });
    let r = report(&c, &json!({"project_id":ID}), false).unwrap();
    let t = &r["projects"][0]["tickets"];
    assert_eq!(t["open"], 1);
    assert_eq!(t["waiting_on_dependencies"], 1);
    assert_eq!(r["assessment"], "work_remaining");
}
#[test]
fn permission_failure_and_stale_pages_are_unknown() {
    let c = Fake(|_| None);
    let r = report(&c, &json!({"projects":[ID,"ADD"]}), true).unwrap();
    assert!(r["projects"][0]["queued"].is_null());
    assert_eq!(r["projects"][1]["unknown_indicators"], json!(["project"]));
    assert_eq!(r["assessment"], "incomplete");
    let repeated = Fake(|_| Some(json!({"total":2,"items":[{"id":ID}]})));
    assert!(pages(&repeated, "/projects?q=ADD").is_none());
}
#[test]
fn malformed_scope_never_reads() {
    let c = Fake(|_| panic!("unexpected request"));
    for a in [
        json!({"projects":["ADD","BAD&key"]}),
        json!({"projects":[]}),
        json!({"projects":["ADD","ADD"]}),
        json!({"projects":["ADD"],"approved":true}),
    ] {
        assert!(report(&c, &a, true).is_err());
    }
}

struct Attested(Value, fn(&str) -> Option<Value>);
impl Client for Attested {
    fn has_credentials(&self) -> bool {
        true
    }
    fn get(&self, path: &str) -> Result<ReadResponse, ToolError> {
        Fake(self.1).get(path)
    }
    fn equilibrium_evidence(&self) -> Option<(String, Vec<u8>)> {
        Some((
            "https://example.test".into(),
            self.0.to_string().into_bytes(),
        ))
    }
}
fn complete(path: &str) -> Option<Value> {
    let mut data = fixture(path)?;
    if path.ends_with("/usage") {
        data["cost_available"] = json!(true);
        data["estimated_cost_micros"] = json!(0);
        data["cost_currency"] = json!("EUR");
    }
    Some(data)
}
fn bundle() -> Value {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let cycles = [1u64, 2].map(|n| {
        json!({
            "evidence_id":Uuid::new_v4(),"sequence":n,"observed_at_unix":now-90+n*30,
            "open_tickets":0,"queued":0,"running":0,"open_pull_requests":0,
            "failed_quality_gates":0,"pending_human_decisions":0,"production_alignment":true
        })
    });
    json!({"api_url":"https://example.test","project_ids":[ID],"cycles":cycles})
}
fn assess(v: Value, f: fn(&str) -> Option<Value>) -> Value {
    report(&Attested(v, f), &json!({"projects":[ID]}), true).unwrap()
}
#[test]
fn consecutive_clean_cycles_certify_with_live_data() {
    let v = bundle();
    let r = assess(v.clone(), complete);
    assert_eq!(r["assessment"], "equilibrium");
    assert_eq!(r["equilibrium"], true);
    assert_eq!(
        r["cycle_evidence"]["cycles"][1]["evidence_id"],
        v["cycles"][1]["evidence_id"]
    );
    assert_eq!(r["unknown_indicators"], json!([]));
}
#[test]
fn invalid_or_replayed_evidence_is_incomplete() {
    let v = bundle();
    for (field, bad) in [
        ("/cycles/0/observed_at_unix", json!(1)),
        ("/cycles/1/observed_at_unix", json!(u64::MAX)),
        (
            "/cycles/1/observed_at_unix",
            v["cycles"][0]["observed_at_unix"].clone(),
        ),
        ("/cycles/1/sequence", json!(3)),
        (
            "/cycles/1/evidence_id",
            v["cycles"][0]["evidence_id"].clone(),
        ),
        ("/cycles/1/production_alignment", Value::Null),
        ("/cycles", json!([v["cycles"][0]])),
        ("/project_ids", json!([Uuid::new_v4()])),
        ("/api_url", json!("https://other.test")),
    ] {
        let mut bad_bundle = v.clone();
        *bad_bundle.pointer_mut(field).unwrap() = bad;
        let r = assess(bad_bundle, complete);
        assert_eq!(r["assessment"], "incomplete", "{field}");
        assert_eq!(r["equilibrium"], false);
        assert!(r["cycle_evidence"].is_null());
    }
}
#[test]
fn any_dirty_cycle_prevents_certification() {
    for k in [
        "open_tickets",
        "queued",
        "running",
        "open_pull_requests",
        "failed_quality_gates",
        "pending_human_decisions",
        "production_alignment",
    ] {
        for i in 0..2 {
            let mut v = bundle();
            v["cycles"][i][k] = if k == "production_alignment" {
                json!(false)
            } else {
                json!(1)
            };
            let r = assess(v, complete);
            assert_eq!(r["equilibrium"], false);
            assert_eq!(
                r["assessment"],
                if i == 0 {
                    "incomplete"
                } else {
                    "work_remaining"
                }
            );
        }
    }
}
#[test]
fn live_blockers_or_missing_reads_override_attestations() {
    let blocked = assess(bundle(), |p| {
        if p.contains("status=queued") {
            Some(json!({"total":1,"items":[{"status":"queued"}]}))
        } else {
            complete(p)
        }
    });
    assert_eq!(blocked["assessment"], "work_remaining");
    for r in [
        assess(bundle(), fixture),
        assess(bundle(), |_| None),
        assess(bundle(), |p| {
            if p == "/agent-workers" {
                None
            } else {
                complete(p)
            }
        }),
    ] {
        assert_eq!(r["assessment"], "incomplete");
        assert_eq!(r["equilibrium"], false);
    }
}

#[test]
fn three_project_report_requires_the_exact_set() {
    let ids = json!([ID, Uuid::new_v4(), Uuid::new_v4()]);
    let mut v = bundle();
    v["project_ids"] = ids.clone();
    let client = Attested(v, |path| {
        if path.ends_with("/usage") {
            let id = path.split('/').nth(2)?;
            return Some(
                json!({"project_id":id,"total_tokens":0,"cost_available":true,"estimated_cost_micros":0,"cost_currency":"EUR"}),
            );
        }
        fixture(path)
    });
    let r = report(&client, &json!({"projects":[ids[2],ids[0],ids[1]]}), true).unwrap();
    assert_eq!(r["equilibrium"], true);
    let r = report(&client, &json!({"projects":[ids[0],ids[1]]}), true).unwrap();
    assert_eq!(r["equilibrium"], false);
    assert!(r["cycle_evidence"].is_null());
}

#[cfg(unix)]
#[test]
fn operator_file_must_be_private_regular_and_bounded() {
    use std::{
        fs,
        os::unix::fs::{PermissionsExt, symlink},
    };
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("proof.json");
    let link = dir.path().join("link");
    let contents = bundle().to_string();
    fs::write(&path, &contents).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    assert_eq!(evidence::load(&path).unwrap(), contents.as_bytes());
    symlink(&path, &link).unwrap();
    assert!(evidence::load(&link).is_none());
    fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
    assert!(evidence::load(&path).is_none());
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    fs::write(&path, vec![0; 16385]).unwrap();
    assert!(evidence::load(&path).is_none());
}

#[test]
fn health_accepts_exact_key_and_uuid() {
    let call = TOOLS[0].call;
    for project in ["ADD", ID] {
        let r = call(&Fake(fixture), &json!({"project_id":project})).unwrap();
        assert_eq!(r["projects"][0]["project_id"], ID);
    }
    assert!(call(&Fake(fixture), &json!({"project_id":"AD"})).is_err());
}
