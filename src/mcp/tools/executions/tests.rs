use super::*;
use crate::mcp::contracts::ReadResponse;
const ID: &str = "01234567-89ab-cdef-8123-456789abcdef";
struct Fake;
impl Client for Fake {
    fn has_credentials(&self) -> bool {
        true
    }
    fn get(&self, path: &str) -> Result<ReadResponse, ToolError> {
        let row = json!({"id":ID,"status":"running","data":"secret","hostname":"secret","clone_url":"secret","input_prompt":"secret","total_tokens":12,"ticket_id":ID,"sequence":5,"event_type":"start","available_slots":2});
        let body = match path {
            "/agent-workers" => json!({"items":vec![row;51]}),
            "/agent-runs?project_id=01234567-89ab-cdef-8123-456789abcdef&page=1&size=20" => {
                json!({"items":[row],"total":1})
            }
            "/agent-runs/01234567-89ab-cdef-8123-456789abcdef/events?after_sequence=0&limit=20" => {
                json!({"items":[row],"next_sequence":5})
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
    for tool in super::super::all().filter(|t| t.name.contains("run") || t.name == "list_workers") {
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
            "get_agent_run" => assert_eq!(result["status"], "running"),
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

// Trusted approvals are action-specific and consumed on use. No network writer exists.
#[derive(PartialEq, Debug, Clone, Copy)]
enum Action {
    Dispatch {
        ticket: Uuid,
        worker: Uuid,
        maximum_micros: u64,
    },
    Cancel {
        run: Uuid,
    },
}
#[derive(Default)]
struct MockControl {
    approved: Option<Action>,
    slots: u32,
    remaining_micros: u64,
    requests: Vec<Action>,
}
impl MockControl {
    fn execute(&mut self, action: Action) -> bool {
        if self.approved != Some(action) {
            return false;
        }
        match action {
            Action::Dispatch {
                ticket,
                worker,
                maximum_micros,
            } => {
                if ticket.is_nil()
                    || worker.is_nil()
                    || maximum_micros == 0
                    || maximum_micros > self.remaining_micros
                    || self.slots == 0
                {
                    return false;
                }
                self.remaining_micros -= maximum_micros;
                self.slots -= 1;
            }
            Action::Cancel { run } if run.is_nil() => return false,
            Action::Cancel { .. } => (),
        }
        self.approved = None;
        self.requests.push(action);
        true
    }
}
#[test]
fn control_requires_bound_approval_capacity_and_budget() {
    let dispatch = Action::Dispatch {
        ticket: Uuid::new_v4(),
        worker: Uuid::new_v4(),
        maximum_micros: 500,
    };
    let cancel = Action::Cancel {
        run: Uuid::new_v4(),
    };
    let mut control = MockControl::default();
    assert!(!control.execute(dispatch));
    control.approved = Some(dispatch);
    assert!(!control.execute(cancel));
    assert!(!control.execute(dispatch));
    control.slots = 1;
    assert!(!control.execute(dispatch));
    control.remaining_micros = 500;
    assert!(control.execute(dispatch));
    assert!(!control.execute(dispatch));
    assert!(!control.execute(cancel));
    control.approved = Some(cancel);
    assert!(control.execute(cancel));
    assert_eq!(control.requests, [dispatch, cancel]);
    assert_eq!(control.remaining_micros, 0);
}
