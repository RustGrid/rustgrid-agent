//! Operator-only capability. Never accept approvals in JSON-RPC metadata.
use super::{contracts::*, tools};
use crate::{config::AppContext, personal_api};
use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use serde_json::Value;
use std::{cell::Cell, fs, path::Path};
use zeroize::Zeroizing;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Grant {
    name: String,
    arguments: Value,
}

pub(super) struct Approved {
    api_url: String,
    key: Zeroizing<String>,
    grant: Grant,
    consumed: Cell<bool>,
    sent: Cell<bool>,
}

impl Approved {
    pub fn load(config: &Path, file: &Path) -> Result<Self> {
        let ctx = AppContext::load(config)?;
        let key = Zeroizing::new(
            personal_api::store(&ctx)?
                .load()?
                .0
                .context("missing personal API key")?,
        );
        let meta = fs::symlink_metadata(file)?;
        ensure!(
            meta.is_file() && meta.len() <= 1024 * 1024,
            "expected a regular approval file up to 1 MiB"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            ensure!(
                meta.permissions().mode() & 0o077 == 0,
                "approval file must be private"
            );
        }
        let grant: Grant = serde_json::from_slice(&fs::read(file)?)
            .map_err(|_| anyhow::anyhow!("invalid approval file"))?;
        ensure!(
            grant.arguments.is_object()
                && tools::all().any(|t| t.name == grant.name && t.access != Access::Read),
            "unknown or invalid mutation"
        );
        fs::remove_file(file)?;
        Ok(Self {
            api_url: ctx.api_url,
            key,
            grant,
            consumed: Cell::new(false),
            sent: Cell::new(false),
        })
    }
}
impl Client for Approved {
    fn has_credentials(&self) -> bool {
        !self.key.is_empty()
    }
    fn approved_tool(&self) -> Option<&str> {
        (!self.consumed.get()).then_some(&self.grant.name)
    }
    fn consume_approval(&self, name: &str, args: &Value) -> bool {
        name == self.grant.name && *args == self.grant.arguments && !self.consumed.replace(true)
    }
    fn project_scope(&self) -> Result<Option<uuid::Uuid>, ToolError> {
        crate::mcp::contracts::configured_project_scope()
    }
    fn get(&self, path: &str) -> Result<ReadResponse, ToolError> {
        personal_api::mcp_request(&self.api_url, &self.key, "GET", path, None)
            .map(|(body, etag)| ReadResponse { body, etag })
            .map_err(crate::mcp::diagnostics::classify)
    }
    fn mutate(
        &self,
        method: &str,
        path: &str,
        body: &Value,
        id: &str,
        etag: Option<&str>,
    ) -> Result<Value, ToolError> {
        if !self.consumed.get() || self.sent.replace(true) {
            return Err(ToolError::InvalidArguments);
        }
        personal_api::mcp_request(
            &self.api_url,
            &self.key,
            method,
            path,
            Some((body, id, etag)),
        )
        .map(|v| v.0)
        .map_err(super::diagnostics::classify)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn exact_approval_is_single_use() {
        let c = Approved {
            api_url: String::new(),
            key: Zeroizing::new("mock".into()),
            grant: Grant {
                name: "create_ticket".into(),
                arguments: json!({"title":"allowed"}),
            },
            consumed: Cell::new(false),
            sent: Cell::new(false),
        };
        assert!(
            c.mutate("POST", "/tickets", &Value::Null, "id", None)
                .is_err()
        );
        assert!(!c.consume_approval("dispatch_agent_run", &c.grant.arguments));
        assert!(!c.consume_approval("create_ticket", &json!({"title":"other"})));
        assert!(c.consume_approval("create_ticket", &c.grant.arguments));
        assert!(c.approved_tool().is_none());
        assert!(!c.consume_approval("create_ticket", &c.grant.arguments));
    }

    #[test]
    fn versioned_writes_report_only_safe_conflict_details_and_consume_approval() {
        use crate::mcp::server::Session;
        let id = "11111111-2222-4333-8444-555555555555";
        let key = "11111111-2222-4333-8444-555555555556";
        let tag = format!("\"tickets:{id}:7\"");
        for (code, message) in [
            (409, "Conflict (409)"),
            (412, "Stale version (412)"),
            (403, "Forbidden"),
        ] {
            let (api_url, calls) = personal_api::tests::server(code, "private backend response");
            let args = json!({"ticket_id":id,"if_match":tag,"idempotency_key":key,"title":"edit"});
            let c = Approved {
                api_url,
                key: Zeroizing::new("mock".into()),
                grant: Grant {
                    name: "update_ticket".into(),
                    arguments: args.clone(),
                },
                consumed: Cell::new(false),
                sent: Cell::new(false),
            };
            let request = json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"update_ticket","arguments":args}}).to_string();
            let mut session = Session::Ready;
            let response = session.handle(request.as_bytes(), &c).unwrap();
            assert_eq!(response["result"]["isError"], true);
            assert!(
                response["result"]["content"][0]["text"]
                    .as_str()
                    .unwrap()
                    .starts_with(message)
            );
            assert!(!response.to_string().contains("private backend response"));
            let wire = calls
                .recv_timeout(std::time::Duration::from_secs(2))
                .unwrap()
                .to_ascii_lowercase();
            assert!(wire.contains(&format!("if-match: {tag}")));
            assert!(wire.contains(&format!("idempotency-key: {key}")));
            assert_eq!(
                session.handle(request.as_bytes(), &c).unwrap()["error"]["code"],
                -32602
            );
        }
    }

    #[test]
    fn one_shot_dispatch_checks_worker_then_creates_exactly_one_budgeted_run() {
        let ticket = "11111111-2222-4333-8444-555555555555";
        let worker = "11111111-2222-4333-8444-555555555556";
        let key = "11111111-2222-4333-8444-555555555557";
        let (api_url, calls) = personal_api::tests::replies(vec![
            (
                200,
                json!({"items":[{"id":worker,"available_slots":1,"status":"online"}]}).to_string(),
                None,
            ),
            (
                201,
                json!({"status":"running","worker_id":worker,"input_prompt":"private"}).to_string(),
                None,
            ),
        ]);
        let args = json!({"ticket_id":ticket,"worker_id":worker,"idempotency_key":key,"input_prompt":"one task","maximum_cost_micros":1234567,"maximum_duration_seconds":90});
        let c = Approved {
            api_url,
            key: Zeroizing::new("mock".into()),
            grant: Grant {
                name: "dispatch_agent_run".into(),
                arguments: args.clone(),
            },
            consumed: Cell::new(false),
            sent: Cell::new(false),
        };
        let params = json!({"name":"dispatch_agent_run","arguments":args});
        let mut changed = params.clone();
        changed["arguments"]["maximum_cost_micros"] = json!(9999999);
        let call = |p| crate::mcp::registry::call(&c, p);
        assert!(call(&changed).is_err());
        let reply = call(&params).unwrap();
        assert!(!reply.to_string().contains("private"));
        assert!(call(&params).is_err());
        let next = || {
            calls
                .recv_timeout(std::time::Duration::from_secs(2))
                .unwrap()
        };
        assert!(next().starts_with("GET /api/v1/agent-workers "));
        let wire = next();
        assert!(wire.starts_with(&format!("POST /api/v1/tickets/{ticket}/agent-runs ")));
        assert!(
            wire.to_ascii_lowercase()
                .contains(&format!("idempotency-key: {key}"))
        );
        assert!(wire.contains(r#""maximum_cost_usd":"1.234567""#));
        assert!(wire.contains(r#""maximum_duration_seconds":90"#));
        assert!(calls.try_recv().is_err());
    }

    #[test]
    fn rejected_dispatch_returns_safe_worker_code_and_consumes_grant() {
        use crate::mcp::server::Session;
        let worker = "11111111-2222-4333-8444-555555555556";
        let (api_url, calls) = personal_api::tests::replies(vec![
            (
                200,
                json!({"items":[{"id":worker,"available_slots":1,"status":"online"}]}).to_string(),
                None,
            ),
            (
                403,
                json!({"error":{"code":"worker_not_yours","message":"private response"}})
                    .to_string(),
                None,
            ),
        ]);
        let args = json!({"worker_id":worker,"ticket_id":"11111111-2222-4333-8444-555555555555",
            "idempotency_key":"11111111-2222-5333-8444-555555555557","maximum_cost_micros":100000,
            "maximum_duration_seconds":60,"input_prompt":"private prompt"});
        let c = Approved {
            api_url,
            key: Zeroizing::new("mock".into()),
            grant: Grant {
                name: "dispatch_agent_run".into(),
                arguments: args.clone(),
            },
            consumed: Cell::new(false),
            sent: Cell::new(false),
        };
        let req=json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"dispatch_agent_run","arguments":args}}).to_string();
        let mut session = Session::Ready;
        let resp = session.handle(req.as_bytes(), &c).unwrap();
        assert_eq!(resp["result"]["isError"], true);
        assert!(resp.to_string().contains("HTTP 403 (worker_not_yours)"));
        assert!(!resp.to_string().contains("private"));
        assert_eq!(
            session.handle(req.as_bytes(), &c).unwrap()["error"]["code"],
            -32602
        );
        let wire: Vec<_> = calls.try_iter().collect();
        assert_eq!(wire.len(), 2);
        assert!(wire[1].contains(r#""maximum_cost_usd":"0.100000""#));
        assert!(wire[1].contains(r#""maximum_duration_seconds":60"#));
    }

    fn refused_dispatch(status: u16, body: Value) -> (Value, Value, usize) {
        use crate::mcp::server::Session;
        let worker = "11111111-2222-4333-8444-555555555556";
        let (api_url, calls) = personal_api::tests::replies(vec![
            (
                200,
                json!({"items":[{"id":worker,"available_slots":1,"status":"online"}]}).to_string(),
                None,
            ),
            (status, body.to_string(), None),
        ]);
        let args = json!({"worker_id":worker,"ticket_id":"11111111-2222-4333-8444-555555555555",
            "idempotency_key":"11111111-2222-5333-8444-555555555557","maximum_cost_micros":100000,
            "maximum_duration_seconds":60,"input_prompt":"one task"});
        let c = Approved {
            api_url,
            key: Zeroizing::new("mock".into()),
            grant: Grant {
                name: "dispatch_agent_run".into(),
                arguments: args.clone(),
            },
            consumed: Cell::new(false),
            sent: Cell::new(false),
        };
        let req=json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"dispatch_agent_run","arguments":args}}).to_string();
        let mut session = Session::Ready;
        let first = session.handle(req.as_bytes(), &c).unwrap();
        let replay = session.handle(req.as_bytes(), &c).unwrap();
        (first, replay, calls.try_iter().count())
    }

    #[test]
    fn dispatch_route_refusal_codes_reach_caller_and_consume_grant() {
        for code in personal_api::SAFE_ERROR_CODES {
            let status = if code == "security_rate_limit_exceeded" {
                429
            } else {
                409
            };
            let (resp, replay, sent) =
                refused_dispatch(status, json!({"error":{"code":code,"message":"m"}}));
            assert_eq!(resp["result"]["isError"], true, "{code}");
            assert!(
                resp.to_string()
                    .contains(&format!("HTTP {status} ({code})")),
                "{code}: {resp}"
            );
            assert_eq!(replay["error"]["code"], -32602, "{code}");
            assert_eq!(sent, 2, "{code}");
        }
    }

    #[test]
    fn dispatch_refusal_drops_unknown_codes_and_never_leaks_body() {
        let secret = "backend-private-marker-7f3a";
        for code in [
            "run_budget_exhausted",
            "recursive_budget_exhausted",
            "ticket_blocked",
        ] {
            let (resp, replay, sent) = refused_dispatch(
                409,
                json!({"error":{"code":code,"message":secret,
                    "details":{"blockers":[secret],"branch":secret}}}),
            );
            let text = resp.to_string();
            assert_eq!(resp["result"]["isError"], true, "{code}");
            assert!(!text.contains(secret), "{code}: {text}");
            assert!(!text.contains("blockers"), "{code}: {text}");
            assert_eq!(
                text.contains(code),
                code == "ticket_blocked",
                "{code}: {text}"
            );
            assert_eq!(replay["error"]["code"], -32602, "{code}");
            assert_eq!(sent, 2, "{code}");
        }
    }
}

#[cfg(test)]
mod ticket_policy_tests {
    use super::*;
    use crate::mcp::server::Session;
    use serde_json::json;

    #[test]
    fn denied_ticket_writes_keep_identity_and_never_replay_or_leak_details() {
        let a = "11111111-2222-4333-8444-555555555555";
        let b = "11111111-2222-4333-8444-555555555556";
        let key = "11111111-2222-4333-8444-555555555557";
        for (name, mut args, path, status, expected) in [
            (
                "link_tickets",
                json!({"ticket_id":a,"to_ticket_id":b,"relation_type":"BLOCKS"}),
                format!("/tickets/{a}/relations"),
                409,
                "Conflict (409)",
            ),
            (
                "create_ticket",
                json!({"project_key":"PRIVATE","title":"Test"}),
                "/tickets".into(),
                403,
                "Forbidden",
            ),
            (
                "set_ticket_labels",
                json!({"ticket_id":a,"if_match":format!("\"tickets:{a}:1\""),"label_ids":[b]}),
                format!("/tickets/{a}/labels"),
                422,
                "Request rejected",
            ),
        ] {
            let (api_url, calls) = personal_api::tests::server(
                status,
                r#"{"details":{"reason":"blocker_cycle","path":"private audit data"}}"#,
            );
            args["idempotency_key"] = json!(key);
            let c = Approved {
                api_url,
                key: Zeroizing::new("mock".into()),
                grant: Grant {
                    name: name.into(),
                    arguments: args.clone(),
                },
                consumed: Cell::new(false),
                sent: Cell::new(false),
            };
            let request=json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":name,"arguments":args}}).to_string();
            let mut session = Session::Ready;
            let response = session.handle(request.as_bytes(), &c).unwrap();
            assert_eq!(response["result"]["isError"], true);
            assert!(
                response["result"]["content"][0]["text"]
                    .as_str()
                    .unwrap()
                    .starts_with(expected),
                "{response}"
            );
            assert!(!response.to_string().contains("private audit data"));
            let wire = calls
                .recv_timeout(std::time::Duration::from_secs(2))
                .unwrap()
                .to_ascii_lowercase();
            assert!(wire.starts_with(&format!("post /api/v1{path} ")));
            assert!(wire.contains("authorization: bearer mock"));
            assert!(wire.contains(&format!("idempotency-key: {key}")));
            assert!(!wire.contains("actor_id"));
            assert_eq!(
                session.handle(request.as_bytes(), &c).unwrap()["error"]["code"],
                -32602
            );
        }
    }
}
