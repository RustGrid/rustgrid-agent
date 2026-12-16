//! Only validated mutations reach the scoped client. Each call issues one
//! request. A stale precondition must be resolved by the caller.
use super::Tool;
use crate::mcp::contracts::{
    Access, Client,
    ToolError::{self, InvalidArguments as Invalid},
};
use serde_json::{Value, json};
use uuid::Uuid;

#[derive(Clone, Copy, PartialEq, Debug)]
enum Action {
    Create,
    Update,
    Assign,
    Labels,
    Link,
    Comment,
}

macro_rules! mutation {
    ($action:ident,$name:literal,$description:literal) => {
        Tool {
            name: $name,
            description: $description,
            access: Access::Write,
            schema: || Action::$action.schema(),
            call: |client, args| Action::$action.execute(args, client),
        }
    };
}

pub(super) const TOOLS: &[Tool] = &[
    mutation!(
        Create,
        "create_ticket",
        "Create a ticket in an authorized project."
    ),
    mutation!(
        Update,
        "update_ticket",
        "Patch ticket fields with the exact current ETag."
    ),
    mutation!(
        Assign,
        "assign_ticket",
        "Assign a user or explicitly pass null to unassign."
    ),
    mutation!(
        Labels,
        "set_ticket_labels",
        "Replace the entire ticket label set."
    ),
    mutation!(Link, "link_tickets", "Create a directed ticket relation."),
    mutation!(
        Comment,
        "add_comment",
        "Comment as the authenticated caller."
    ),
];

fn uuid(v: &Value) -> Result<Uuid, ToolError> {
    let s = v.as_str().ok_or(Invalid)?;
    let id = Uuid::parse_str(s).map_err(|_| Invalid)?;
    if id.is_nil() || id.to_string() != s {
        return Err(Invalid);
    }
    Ok(id)
}

impl Action {
    fn versioned(self) -> bool {
        matches!(self, Self::Update | Self::Assign | Self::Labels)
    }
    fn schema(self) -> Value {
        let id = json!({"type":"string","format":"uuid"});
        let mut fields = json!({"idempotency_key":{"type":"string","format":"uuid","description":"Unique UUID for this logical change. Reuse unchanged on retry."}});
        let mut required = vec!["idempotency_key"];
        if self != Self::Create {
            fields["ticket_id"] = id.clone();
            required.push("ticket_id");
        }
        if self.versioned() {
            fields["if_match"] = json!({"type":"string","minLength":1,"maxLength":80,"description":"Exact quoted strong ticket ETag from get_ticket. Re-read on conflict and review changes before submitting a fresh request."});
            required.push("if_match");
        }
        match self {
            Self::Create | Self::Update => {
                if self == Self::Create {
                    fields["project_key"] =
                        json!({"type":"string","pattern":"^[A-Z][A-Z0-9_-]{0,31}$"});
                    required.extend(["project_key", "title"]);
                }
                fields["parent_id"] = json!({"type":["string","null"],"format":"uuid","description":"Parent epic UUID, or null to clear."});
                fields["title"] = json!({"type":"string","minLength":1,"maxLength":200});
                fields["description"] = json!({"type":"string","maxLength":16384});
                fields["priority"] =
                    json!({"type":"string","enum":["lowest","low","medium","high","highest"]});
                fields["type"] =
                    json!({"type":"string","enum":["bug","task","story","epic","incident"]});
                fields["status"] = json!({"type":"string","enum":["backlog","todo","in_progress","pr_opened","quality_gate_running","needs_refinement","awaiting_review","ready_for_review","blocked","done","cancelled"]});
            }
            Self::Assign => {
                fields["assignee_id"] = json!({"type":["string","null"],"format":"uuid"});
                required.push("assignee_id");
            }
            Self::Labels => {
                fields["label_ids"] = json!({"type":"array","items":id,"minItems":1,"maxItems":100,"uniqueItems":true});
                required.push("label_ids");
            }
            Self::Link => {
                fields["to_ticket_id"] = id;
                fields["relation_type"] = json!({"type":"string","enum":["BLOCKS","IS_BLOCKED_BY","DUPLICATES","IS_DUPLICATED_BY","RELATES_TO","PARENT_OF","CHILD_OF"]});
                required.extend(["to_ticket_id", "relation_type"]);
            }
            Self::Comment => {
                fields["body"] = json!({"type":"string","minLength":1,"maxLength":16384});
                required.push("body");
            }
        }
        json!({"type":"object","properties":fields,"required":required,"additionalProperties":false,"minProperties":required.len()+usize::from(self==Self::Update)})
    }

    fn execute(self, args: &Value, client: &dyn Client) -> Result<Value, ToolError> {
        let fields = args.as_object().ok_or(Invalid)?;
        let schema = self.schema();
        for key in schema["required"].as_array().ok_or(Invalid)? {
            if args.get(key.as_str().ok_or(Invalid)?).is_none() {
                return Err(Invalid);
            }
        }
        for (k, v) in fields {
            let spec = schema["properties"].get(k).ok_or(Invalid)?;
            if matches!(k.as_str(), "parent_id" | "assignee_id") && v.is_null() {
                continue;
            }
            if spec["format"] == "uuid" {
                uuid(v)?;
                continue;
            }
            if k == "label_ids" {
                let labels = v.as_array().ok_or(Invalid)?;
                if !(1..=100).contains(&labels.len()) {
                    return Err(Invalid);
                }
                let mut seen = std::collections::HashSet::new();
                for label in labels {
                    if !seen.insert(uuid(label)?) {
                        return Err(Invalid);
                    }
                }
                continue;
            }
            let s = v.as_str().ok_or(Invalid)?;
            if spec["enum"]
                .as_array()
                .is_some_and(|values| !values.contains(v))
                || spec["minLength"].is_number() && s.trim().is_empty()
                || spec["maxLength"]
                    .as_u64()
                    .is_some_and(|limit| s.chars().count() > limit as usize)
                || k == "project_key"
                    && !(s.len() <= 32
                        && s.starts_with(|c: char| c.is_ascii_uppercase())
                        && s.bytes().all(|c| {
                            c.is_ascii_uppercase() || c.is_ascii_digit() || matches!(c, b'_' | b'-')
                        }))
            {
                return Err(Invalid);
            }
        }
        let mut body = args.clone();
        let data = body.as_object_mut().ok_or(Invalid)?;
        let idempotency_key = uuid(&data.remove("idempotency_key").ok_or(Invalid)?)?;
        let mut path = String::from("/tickets");
        let mut if_match = None;
        if let Some(ticket) = data.remove("ticket_id") {
            let id = uuid(&ticket)?;
            if args["to_ticket_id"] == ticket || args["parent_id"] == ticket {
                return Err(Invalid);
            }
            if self.versioned() {
                let tag = data.remove("if_match").ok_or(Invalid)?;
                let text = tag.as_str().ok_or(Invalid)?;
                let version = text
                    .strip_prefix(&format!("\"tickets:{id}:"))
                    .and_then(|v| v.strip_suffix('"'))
                    .ok_or(Invalid)?;
                if !version.bytes().all(|c| c.is_ascii_digit()) || version.parse::<i64>().is_err() {
                    return Err(Invalid);
                }
                if_match = Some(text.to_owned());
            }
            let suffix = match self {
                Self::Assign => "/assign",
                Self::Labels => "/labels",
                Self::Link => "/relations",
                Self::Comment => "/comments",
                Self::Update => "",
                Self::Create => return Err(Invalid),
            };
            path = format!("/tickets/{id}{suffix}");
        }
        if data.is_empty() {
            return Err(Invalid);
        }
        client.mutate(
            if self == Self::Update {
                "PATCH"
            } else {
                "POST"
            },
            &path,
            &body,
            &idempotency_key.to_string(),
            if_match.as_deref(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    const A: &str = "11111111-1111-4111-8111-111111111111";
    const B: &str = "22222222-2222-4222-8222-222222222222";
    #[derive(Debug, PartialEq)]
    struct Mutation {
        method: String,
        path: String,
        idempotency_key: String,
        if_match: Option<String>,
        body: Value,
    }
    #[derive(Default)]
    struct Mock(RefCell<Vec<Mutation>>);
    impl Client for Mock {
        fn has_credentials(&self) -> bool {
            true
        }
        fn get(&self, _: &str) -> Result<crate::mcp::contracts::ReadResponse, ToolError> {
            panic!("must never silently refresh an ETag")
        }
        fn mutate(
            &self,
            method: &str,
            path: &str,
            body: &Value,
            idempotency_key: &str,
            if_match: Option<&str>,
        ) -> Result<Value, ToolError> {
            self.0.borrow_mut().push(Mutation {
                method: method.to_owned(),
                path: path.to_owned(),
                body: body.clone(),
                idempotency_key: idempotency_key.to_owned(),
                if_match: if_match.map(str::to_owned),
            });
            Err(ToolError::Unavailable)
        }
    }
    #[test]
    fn exact_requests_preserve_retry_identity_and_never_auto_retry() {
        for (action, body, suffix) in [
            (
                Action::Create,
                json!({"project_key":"AGENT","title":"Test","parent_id":A}),
                "",
            ),
            (Action::Update, json!({"priority":"high"}), ""),
            (Action::Update, json!({"parent_id":null}), ""),
            (Action::Assign, json!({"assignee_id":null}), "/assign"),
            (Action::Labels, json!({"label_ids":[B]}), "/labels"),
            (
                Action::Link,
                json!({"to_ticket_id":B,"relation_type":"BLOCKS"}),
                "/relations",
            ),
            (Action::Comment, json!({"body":"text"}), "/comments"),
        ] {
            let mut args = body.clone();
            args["idempotency_key"] = json!(B);
            if action != Action::Create {
                args["ticket_id"] = json!(A)
            }
            let tag = format!("\"tickets:{A}:3\"");
            if action.versioned() {
                args["if_match"] = json!(tag)
            }
            let mock = Mock::default();
            for _ in 0..2 {
                assert!(matches!(
                    action.execute(&args, &mock),
                    Err(ToolError::Unavailable)
                ))
            }
            let calls = mock.0.borrow();
            assert_eq!(calls.len(), 2);
            assert_eq!(calls[0], calls[1]);
            assert_eq!(calls[0].idempotency_key, B);
            assert_eq!(calls[0].body, body);
            assert_eq!(calls[0].if_match, action.versioned().then_some(tag));
            assert_eq!(
                calls[0].method,
                if action == Action::Update {
                    "PATCH"
                } else {
                    "POST"
                }
            );
            assert_eq!(
                calls[0].path,
                if action == Action::Create {
                    "/tickets".to_owned()
                } else {
                    format!("/tickets/{A}{suffix}")
                }
            );
        }
    }
    #[test]
    fn rejects_invalid_changes_before_writer() {
        let mock = Mock::default();
        for (action, mut args) in [
            (
                Action::Assign,
                json!({"if_match":format!("\"tickets:{A}:3\"")}),
            ),
            (Action::Update, json!({"title":"x"})),
            (
                Action::Update,
                json!({"if_match":format!("\"tickets:{A}:3\""),"parent_id":A}),
            ),
            (
                Action::Update,
                json!({"if_match":format!("\"tickets:{B}:3\""),"title":"x"}),
            ),
            (
                Action::Update,
                json!({"if_match":format!("\"tickets:{A}:3\"")}),
            ),
            (
                Action::Labels,
                json!({"if_match":format!("\"tickets:{A}:3\""),"label_ids":[B,B]}),
            ),
            (Action::Comment, json!({"body":"text","author_id":B})),
            (Action::Comment, json!({"body":"  "})),
            (
                Action::Link,
                json!({"to_ticket_id":A,"relation_type":"BLOCKS"}),
            ),
        ] {
            args["ticket_id"] = json!(A);
            args["idempotency_key"] = json!(B);
            assert!(matches!(action.execute(&args, &mock), Err(Invalid)));
        }
        assert!(mock.0.borrow().is_empty());
        assert!(TOOLS.iter().all(|t| t.access == Access::Write));
    }
    #[test]
    fn registered_tool_passes_only_the_validated_body() {
        let mock = Mock::default();
        let tool = TOOLS.iter().find(|t| t.name == "add_comment").unwrap();
        let args = json!({"ticket_id":A,"idempotency_key":B,"body":"example"});
        assert!(matches!(
            (tool.call)(&mock, &args),
            Err(ToolError::Unavailable)
        ));
        let calls = mock.0.borrow();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].body, json!({"body":"example"}));
        assert_eq!(calls[0].path, format!("/tickets/{A}/comments"));
    }

    #[test]
    fn read_only_registry_denies_every_ticket_writer() {
        let mock = Mock::default();
        for tool in TOOLS {
            let params = json!({"name":tool.name,"arguments":{"ticket_id":A,"idempotency_key":B,"body":"example"}});
            assert!(matches!(
                crate::mcp::registry::call(&mock, &params),
                Err(Invalid)
            ));
        }
        assert!(mock.0.borrow().is_empty());
    }

    #[test]
    fn stale_version_failure_does_not_refresh_or_overwrite() {
        let mock = Mock::default();
        let stale = format!("\"tickets:{A}:1\"");
        let args = json!({"ticket_id":A,"if_match":stale,"idempotency_key":B,"title":"edit"});
        assert!(matches!(
            Action::Update.execute(&args, &mock),
            Err(ToolError::Unavailable)
        ));
        let calls = mock.0.borrow();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].if_match.as_deref(), Some(stale.as_str()));
    }
}
