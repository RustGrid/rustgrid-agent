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
        description: "Get a project by UUID or exact key.",
        access: Access::Read,
        schema: || schema(&["project_id"], &["project_id"]),
        call: |c, a| project(c, a, ""),
    },
    Tool {
        name: "list_project_members",
        description: "List project memberships by project UUID or exact key.",
        access: Access::Read,
        schema: || schema(&["project_id"], &["project_id"]),
        call: |c, a| project(c, a, "/memberships"),
    },
];

fn project(c: &dyn Client, a: &Value, suffix: &str) -> Result<Value, ToolError> {
    validate(a, &["project_id"])?;
    let id = resolve_project(c, a["project_id"].as_str().ok_or(Invalid)?)?;
    read(c, &format!("/projects/{id}{suffix}"))
}

/// Resolves a project UUID or exact key. Never uses a partial or ambiguous match.
pub(super) fn resolve_project(c: &dyn Client, project: &str) -> Result<Uuid, ToolError> {
    if let Ok(id) = Uuid::parse_str(project) {
        return Ok(id);
    }
    if !valid_key(project) {
        return Err(Invalid);
    }
    crate::mcp::equilibrium::resolve(c, project).ok_or(Unavailable)
}

fn valid_key(project: &str) -> bool {
    project.len() <= 64
        && project.starts_with(|x: char| x.is_ascii_uppercase())
        && project
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || matches!(b, b'_' | b'-'))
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
            "project_id" => {
                json!({"type":"string","description":"Project UUID or exact key, e.g. AGENT"})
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
                "assignee_id" => uuid(v).is_ok(),
                "project_id" => uuid(v).is_ok() || v.as_str().is_some_and(valid_key),
                "ticket" => v.as_str().is_some_and(|s| !s.is_empty() && s.len() <= 64),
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
    fn membership_route_requires_project() {
        let call = TOOLS[2].call;
        assert!(call(&Memberships, &json!({})).is_err());
        assert!(call(&Memberships, &json!({"project_id":"../x"})).is_err());
        assert_eq!(
            call(
                &Memberships,
                &json!({"project_id":"00000000-0000-4000-8000-000000000001"})
            )
            .unwrap(),
            json!([])
        );
    }

    struct Keys(Vec<Value>);
    impl Client for Keys {
        fn has_credentials(&self) -> bool {
            true
        }
        fn get(&self, _: &str) -> Result<ReadResponse, ToolError> {
            Ok(ReadResponse {
                body: json!({"items":self.0,"total":self.0.len()}),
                etag: None,
            })
        }
    }
    const ID: &str = "00000000-0000-4000-8000-000000000001";

    #[test]
    fn project_key_resolves_exactly() {
        let one = Keys(vec![
            json!({"key":"AGENT2","id":"00000000-0000-4000-8000-000000000002"}),
            json!({"key":"AGENT","id":ID}),
        ]);
        assert_eq!(resolve_project(&one, "AGENT").unwrap().to_string(), ID);
        assert_eq!(resolve_project(&one, ID).unwrap().to_string(), ID);
    }

    #[test]
    fn project_key_rejects_missing_and_ambiguous() {
        let missing = Keys(vec![json!({"key":"AGENT2","id":ID})]);
        assert!(matches!(
            resolve_project(&missing, "AGENT"),
            Err(Unavailable)
        ));
        let twice = Keys(vec![json!({"key":"AGENT","id":ID}); 2]);
        assert!(matches!(resolve_project(&twice, "AGENT"), Err(Unavailable)));
        assert!(matches!(resolve_project(&twice, "a&b"), Err(Invalid)));
    }
}
