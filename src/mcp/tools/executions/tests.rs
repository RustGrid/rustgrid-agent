use super::*;
use crate::mcp::contracts::ReadResponse;
const ID: &str = "01234567-89ab-cdef-8123-456789abcdef";
struct Fake;
impl Client for Fake {
    fn has_credentials(&self) -> bool {
        true
    }
    fn get(&self, path: &str) -> Result<ReadResponse, ToolError> {
        let row = json!({"id":ID,"status":"running","maximum_cost_usd":"1.20","maximum_duration_seconds":120,"stop_reason":null,"data":"secret","hostname":"secret","clone_url":"secret","input_prompt":"secret","total_tokens":12,"ticket_id":ID,"sequence":5,"event_type":"start","available_slots":2});
        let body = match path {
            "/agent-workers" => json!({"items":vec![row;51]}),
            "/agent-runs?project_id=01234567-89ab-cdef-8123-456789abcdef&page=1&size=20" => {
                json!({"items":[row],"total":1})
            }
            "/agent-runs/01234567-89ab-cdef-8123-456789abcdef/events?after_sequence=0&limit=21" => {
                json!({"items":[row],"next_sequence":5})
            }
            "/agent-runs/01234567-89ab-cdef-8123-456789abcdef/events?after_sequence=0&limit=2" => {
                json!({"items":[row,{"sequence":9,"event_type":"run.updated","data":"secret"}],"next_sequence":9})
            }
            "/agent-runs/01234567-89ab-cdef-8123-456789abcdef/events?after_sequence=5&limit=2" => {
                json!({"items":[{"sequence":9,"event_type":"run.updated","data":"secret"}],"next_sequence":9})
            }
            _ if ["", "/manifest", "/token-consumption"]
                .iter()
                .any(|s| path == format!("/agent-runs/{ID}{s}")) =>
            {
                row
            }
            _ => panic!("unexpected route"),
        };
        Ok(ReadResponse { body, etag: None })
    }
}
#[test]
fn read_tools_exclude_private_data() {
    for tool in super::super::all().filter(|t| {
        t.access == Access::Read && (t.name.contains("run") || t.name == "list_workers")
    }) {
        let args = match tool.name {
            "list_workers" => json!({}),
            "list_agent_runs" => json!({"project_id":ID}),
            _ => json!({"run_id":ID}),
        };
        let result = (tool.call)(&Fake, &args).unwrap();
        assert!(!result.to_string().contains("secret"));
        match tool.name {
            "list_workers" => {
                assert_eq!(result["items"].as_array().unwrap().len(), 50);
                assert_eq!(result["truncated"], true)
            }
            "get_agent_run" => {
                assert_eq!(result["status"], "running");
                assert_eq!(result["maximum_cost_usd"], "1.20");
                assert_eq!(result["maximum_duration_seconds"], 120);
                assert_eq!(result.get("stop_reason"), Some(&Value::Null));
            }
            "list_agent_runs" => assert_eq!(result["total"], 1),
            "get_run_events" => assert_eq!(result["next_sequence"], 5),
            "get_run_usage" => assert_eq!(result["total_tokens"], 12),
            "get_run_evidence" => assert_eq!(result["ticket_id"], ID),
            _ => panic!("unapproved tool"),
        }
    }
}
#[test]
fn invalid_filters_fail_before_network() {
    for args in [
        json!({"project_id":ID,"status":"running&size=99"}),
        json!({"project_id":ID,"size":51}),
        json!({"project_id":ID,"worker_id":null}),
        json!({"project_id":"../tickets"}),
    ] {
        assert!(matches!(
            list(&Fake, &args),
            Err(ToolError::InvalidArguments)
        ));
    }
    assert!(events(&Fake, &json!({"run_id":ID,"limit":0})).is_err());
    assert!(events(&Fake, &json!({"run_id":ID,"path":"/secret"})).is_err());
}

#[derive(Default)]
struct Control {
    offline: bool,
    budget_exhausted: bool,
    slots: u64,
    requests: std::cell::RefCell<Vec<Value>>,
}
impl Client for Control {
    fn has_credentials(&self) -> bool {
        true
    }
    fn get(&self, path: &str) -> Result<ReadResponse, ToolError> {
        assert_eq!(path, "/agent-workers");
        Ok(ReadResponse {
            body: json!({"items":[{"id":ID,"status":if self.offline {"offline"} else {"online"},"available_slots":self.slots}]}),
            etag: None,
        })
    }
    fn mutate(
        &self,
        method: &str,
        path: &str,
        body: &Value,
        key: &str,
        version: Option<&str>,
    ) -> Result<Value, ToolError> {
        assert_eq!(method, "POST");
        assert_eq!(key, ID);
        assert!(version.is_none());
        self.requests.borrow_mut().push(json!([path, body]));
        if self.budget_exhausted {
            return Err(ToolError::Unavailable);
        }
        let status = if path.ends_with("/cancel") {
            "cancelled"
        } else {
            "running"
        };
        Ok(json!({"id":ID,"status":status,"input_prompt":"private"}))
    }
}
#[test]
fn control_respects_capacity_limits_and_exact_wire_contract() {
    let mut client = Control {
        slots: 0,
        ..Control::default()
    };
    let dispatch = control::DISPATCH.call;
    let args = json!({"ticket_id":ID,"worker_id":ID,"idempotency_key":ID,"input_prompt":"do one task","maximum_cost_micros":1234567,"maximum_duration_seconds":120});
    assert!(matches!(
        dispatch(&client, &args),
        Err(ToolError::WorkerFull)
    ));
    client.slots = 1;
    for (field, val) in [
        ("maximum_cost_micros", json!(0)),
        ("maximum_duration_seconds", json!(59)),
        ("metadata", json!({})),
        ("idempotency_key", Value::Null),
    ] {
        let mut invalid = args.clone();
        invalid[field] = val;
        assert!(dispatch(&client, &invalid).is_err());
    }
    assert!(client.requests.borrow().is_empty());
    let out = dispatch(&client, &args).unwrap();
    assert!(out.get("input_prompt").is_none());
    let cancelled =
        (control::CANCEL.call)(&client, &json!({"run_id":ID,"idempotency_key":ID})).unwrap();
    assert_eq!(cancelled, json!({"id":ID,"status":"cancelled"}));
    let calls = client.requests.borrow();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0][0], format!("/tickets/{ID}/agent-runs"));
    assert_eq!(calls[0][1]["maximum_cost_usd"], "1.234567");
    assert_eq!(calls[0][1]["maximum_duration_seconds"], 120);
    assert_eq!(calls[1], json!([format!("/agent-runs/{ID}/cancel"), {}]));
}

#[test]
fn read_only_registry_denies_controls_even_with_budget_and_capacity() {
    let client = Control {
        slots: 1,
        ..Control::default()
    };
    let args = json!({"ticket_id":ID,"worker_id":ID,"idempotency_key":ID,"input_prompt":"do one task","maximum_cost_micros":1,"maximum_duration_seconds":60});
    for (name, arguments) in [
        ("dispatch_agent_run", args),
        (
            "cancel_agent_run",
            json!({"run_id":ID,"idempotency_key":ID}),
        ),
    ] {
        let params = json!({"name":name,"arguments":arguments});
        assert!(matches!(
            crate::mcp::registry::call(&client, &params),
            Err(ToolError::InvalidArguments)
        ));
    }
    assert!(client.requests.borrow().is_empty());
}

#[test]
fn repeated_dispatch_keeps_the_same_key_and_manual_create_body() {
    let client = Control {
        slots: 1,
        ..Control::default()
    };
    let args = json!({"ticket_id":ID,"worker_id":ID,"idempotency_key":ID,"input_prompt":"do one task","maximum_cost_micros":1,"maximum_duration_seconds":60});
    for _ in 0..2 {
        (control::DISPATCH.call)(&client, &args).unwrap();
    }
    let calls = client.requests.borrow();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0], calls[1]);
    assert_eq!(calls[0][1]["metadata"]["dispatch"], "manual");
}

#[test]
fn offline_capacity_and_rejected_budget_never_trigger_fallback_dispatch() {
    let args = json!({"ticket_id":ID,"worker_id":ID,"idempotency_key":ID,"input_prompt":"one task","maximum_cost_micros":1,"maximum_duration_seconds":60});
    let mut client = Control {
        offline: true,
        slots: 18,
        ..Control::default()
    };
    assert!(matches!(
        (control::DISPATCH.call)(&client, &args),
        Err(ToolError::WorkerOffline)
    ));
    assert!(client.requests.borrow().is_empty());
    client.offline = false;
    client.budget_exhausted = true;
    assert!((control::DISPATCH.call)(&client, &args).is_err());
    let calls = client.requests.borrow();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0][0], format!("/tickets/{ID}/agent-runs"));
    assert_eq!(calls[0][1]["maximum_cost_usd"], "0.000001");
}

#[test]
fn event_page_peeks_without_skipping_or_exposing_the_extra_row() {
    let first = events(&Fake, &json!({"run_id":ID,"limit":1})).unwrap();
    assert_eq!(first["truncated"], true);
    assert_eq!(first["items"].as_array().unwrap().len(), 1);
    assert_eq!(first["next_sequence"], 5);
    let last = events(
        &Fake,
        &json!({"run_id":ID,"limit":1,"after_sequence":first["next_sequence"]}),
    )
    .unwrap();
    assert_eq!(last["truncated"], false);
    assert_eq!(last["items"][0]["sequence"], 9);
    assert_eq!(last["next_sequence"], 9);
    assert!(!last.to_string().contains("secret"));
}
