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
