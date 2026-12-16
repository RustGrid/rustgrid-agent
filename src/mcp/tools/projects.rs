use crate::mcp::contracts::{Access, Client, Tool, ToolError};
use ToolError::{InvalidArguments as Invalid, Unavailable};
use serde_json::{Value, json};
use uuid::Uuid;

pub(super) const TOOLS: &[Tool] = &[
    Tool {
        name: "list_projects",
        description: "List visible projects, optionally filtered by text.",
        access: Access::Read,
        schema: || schema(&["page", "size", "q"], &[]),
        call: |c, a| {
            validate(a, &["page", "size", "q"])?;
            read(c, &paged("/projects", a))
        },
    },
    Tool {
        name: "get_project",
        description: "Get a project by UUID.",
        access: Access::Read,
        schema: || schema(&["project_id"], &["project_id"]),
        call: |c, a| project(c, a, ""),
    },
    Tool {
        name: "list_project_members",
        description: "List project memberships by project UUID.",
        access: Access::Read,
        schema: || schema(&["project_id"], &["project_id"]),
        call: |c, a| project(c, a, "/memberships"),
    },
];

fn project(c: &dyn Client, a: &Value, suffix: &str) -> Result<Value, ToolError> {
    validate(a, &["project_id"])?;
    let id = uuid(&a["project_id"])?;
    read(c, &format!("/projects/{id}{suffix}"))
}

pub(super) fn uuid(v: &Value) -> Result<Uuid, ToolError> {
    Uuid::parse_str(v.as_str().ok_or(Invalid)?).map_err(|_| Invalid)
}

pub(super) fn schema(fields: &[&str], required: &[&str]) -> Value {
    let mut props = json!({});
    for f in fields {
        props[*f] = match *f {
            "page" => json!({"type":"integer","minimum":1,"maximum":50,"default":1}),
            "size" => json!({"type":"integer","minimum":1,"maximum":100,"default":20}),
            "q" => json!({"type":"string","minLength":1,"maxLength":256}),
            "ticket" => {
                json!({"type":"string","description":"Ticket UUID or exact key, e.g. AGENT-62"})
            }
            "status" => json!({"type":"string","enum":STATUS}),
            _ => json!({"type":"string","format":"uuid"}),
        }
    }
    json!({"type":"object","properties":props,"required":required,"additionalProperties":false})
}

const STATUS: &[&str] = &[
    "backlog",
    "todo",
    "in_progress",
    "pr_opened",
    "quality_gate_running",
    "needs_refinement",
    "awaiting_review",
    "ready_for_review",
    "blocked",
    "done",
    "cancelled",
];

pub(super) fn validate(a: &Value, fields: &[&str]) -> Result<(), ToolError> {
    for (k, v) in a.as_object().ok_or(Invalid)? {
        if !fields.contains(&k.as_str())
            || !match k.as_str() {
                "page" => matches!(v.as_u64(), Some(1..=50)),
                "size" => matches!(v.as_u64(), Some(1..=100)),
                "q" => v
                    .as_str()
                    .is_some_and(|s| !s.trim().is_empty() && s.chars().count() <= 256),
                "project_id" | "assignee_id" => uuid(v).is_ok(),
                "ticket" => v.is_string(),
                "status" => v.as_str().is_some_and(|s| STATUS.contains(&s)),
                _ => false,
            }
        {
            return Err(Invalid);
        }
    }
    Ok(())
}

pub(super) fn paged(route: &str, a: &Value) -> String {
    let mut url = reqwest::Url::parse(&format!(
        "https://localhost{route}?page={}&size={}",
        a["page"].as_u64().unwrap_or(1),
        a["size"].as_u64().unwrap_or(20)
    ))
    .expect("static route and validated numbers");
    for field in ["q", "project_id", "assignee_id", "status"] {
        if let Some(value) = a[field].as_str() {
            url.query_pairs_mut().append_pair(field, value);
        }
    }
    format!("{}?{}", url.path(), url.query().unwrap_or_default())
}

pub(super) fn read(c: &dyn Client, path: &str) -> Result<Value, ToolError> {
    let value = c.get(path)?.body;
    if value.to_string().len() > 256 * 1024 {
        return Err(Unavailable);
    }
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp::contracts::ReadResponse;
    struct Memberships;
    impl Client for Memberships {
        fn has_credentials(&self) -> bool {
            true
        }
        fn get(&self, path: &str) -> Result<ReadResponse, ToolError> {
            assert_eq!(
                path,
                "/projects/00000000-0000-4000-8000-000000000001/memberships"
            );
            Ok(ReadResponse {
                body: json!([]),
                etag: None,
            })
        }
    }

    #[test]
    fn membership_route_requires_project_uuid() {
        let call = TOOLS[2].call;
        assert!(call(&Memberships, &json!({})).is_err());
        assert!(call(&Memberships, &json!({"project_id":"AGENT"})).is_err());
        assert_eq!(
            call(
                &Memberships,
                &json!({"project_id":"00000000-0000-4000-8000-000000000001"})
            )
            .unwrap(),
            json!([])
        );
    }
}
