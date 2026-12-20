//! The remote surface's own limits. The HTTP listener puts every client it is
//! handed behind `Surface`, so these hold whatever that client would allow:
//! nothing is written, only the listed tools exist, and every RustGrid read is
//! pinned to the one project the client is bound to. Anything else is refused
//! here, before RustGrid is asked.
use crate::mcp::contracts::{Client, ReadResponse, ToolError};
use ToolError::Unavailable;
use serde_json::Value;
use uuid::Uuid;

/// Every tool the remote surface offers besides `rustgrid_status`. A tool
/// joins this list only once each RustGrid path it reads is pinned below.
pub(in crate::mcp) const TOOLS: &[&str] = &[
    "get_project",
    "list_project_members",
    "list_tickets",
    "search_tickets",
    "get_ticket",
    "get_ticket_activity",
    "list_comments",
];

pub(in crate::mcp) struct Surface<'a> {
    inner: &'a dyn Client,
    project: Uuid,
}

fn id(text: &str) -> Option<Uuid> {
    Uuid::try_parse(text).ok().filter(|id| !id.is_nil())
}

impl<'a> Surface<'a> {
    /// `None` unless the client is bound to exactly one project.
    pub(in crate::mcp) fn new(inner: &'a dyn Client) -> Option<Self> {
        let project = inner.project_scope().ok().flatten()?;
        (!project.is_nil()).then_some(Self { inner, project })
    }

    // The ticket is read first and returned only if RustGrid places it in the
    // bound project. A ticket of another project or tenant yields no data.
    fn ticket(&self, ticket: &str) -> Result<ReadResponse, ToolError> {
        let ticket = id(ticket).ok_or(Unavailable)?;
        let response = self.inner.get(&format!("/tickets/{ticket}"))?;
        if response.body["project_id"].as_str().and_then(id) != Some(self.project) {
            return Err(Unavailable);
        }
        Ok(response)
    }

    // A listing names the bound project and no other.
    fn listing(&self, path: &str, query: Option<&str>) -> Result<ReadResponse, ToolError> {
        let url = reqwest::Url::parse(&format!("https://localhost/?{}", query.unwrap_or_default()))
            .map_err(|_| Unavailable)?;
        let mut named = false;
        for (name, value) in url.query_pairs() {
            if name == "project_id" {
                if id(&value) != Some(self.project) {
                    return Err(Unavailable);
                }
                named = true;
            }
        }
        if named {
            return self.inner.get(path);
        }
        let join = if query.is_some() { '&' } else { '?' };
        self.inner
            .get(&format!("{path}{join}project_id={}", self.project))
    }
}

impl Client for Surface<'_> {
    fn has_credentials(&self) -> bool {
        self.inner.has_credentials()
    }
    fn offers(&self, tool: &str) -> bool {
        TOOLS.contains(&tool)
    }
    fn project_scope(&self) -> Result<Option<Uuid>, ToolError> {
        Ok(Some(self.project))
    }
    fn get(&self, path: &str) -> Result<ReadResponse, ToolError> {
        if path
            .chars()
            .any(|c| c == '#' || c.is_control() || c.is_whitespace())
        {
            return Err(Unavailable);
        }
        let (route, query) = match path.split_once('?') {
            Some((route, query)) => (route, Some(query)),
            None => (path, None),
        };
        // Only plain segments: no empty, dot or encoded segment reaches RustGrid.
        let segments: Vec<&str> = route
            .strip_prefix('/')
            .ok_or(Unavailable)?
            .split('/')
            .collect();
        if segments.iter().any(|part| {
            part.is_empty() || !part.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        }) {
            return Err(Unavailable);
        }
        match segments.as_slice() {
            ["tickets"] | ["tickets", "search"] => self.listing(path, query),
            ["tickets", ticket] if query.is_none() => self.ticket(ticket),
            ["tickets", ticket, "activity" | "comments"] => {
                self.ticket(ticket)?;
                self.inner.get(path)
            }
            ["projects", project] | ["projects", project, "memberships"]
                if query.is_none() && id(project) == Some(self.project) =>
            {
                self.inner.get(path)
            }
            _ => Err(Unavailable),
        }
    }
    // Written out, not inherited: a later change to the trait's defaults or to
    // the wrapped client cannot open a write, an approval or a local file here.
    fn approved_tool(&self) -> Option<&str> {
        None
    }
    fn consume_approval(&self, _: &str, _: &Value) -> bool {
        false
    }
    fn equilibrium_evidence(&self) -> Option<(String, Vec<u8>)> {
        None
    }
    fn mutate(
        &self,
        _: &str,
        _: &str,
        _: &Value,
        _: &str,
        _: Option<&str>,
    ) -> Result<Value, ToolError> {
        Err(Unavailable)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp::{contracts::Access, registry, tools};
    use serde_json::json;
    use std::cell::{Cell, RefCell};

    const OWN: Uuid = Uuid::from_u128(0xA);
    const OTHER: Uuid = Uuid::from_u128(0xB);
    const TICKET: Uuid = Uuid::from_u128(0x1);
    const FOREIGN: Uuid = Uuid::from_u128(0x2);
    const SECRET: &str = "foreign ticket text";

    /// A client that would allow everything: every write is approved and
    /// every path is answered. `FOREIGN` belongs to the other project.
    struct Eager {
        approved: &'static str,
        scope: Result<Option<Uuid>, ()>,
        reads: RefCell<Vec<String>>,
        writes: Cell<usize>,
    }
    fn eager(approved: &'static str) -> Eager {
        Eager {
            approved,
            scope: Ok(Some(OWN)),
            reads: RefCell::default(),
            writes: Cell::new(0),
        }
    }
    impl Client for Eager {
        fn has_credentials(&self) -> bool {
            true
        }
        fn project_scope(&self) -> Result<Option<Uuid>, ToolError> {
            self.scope.map_err(|()| Unavailable)
        }
        fn get(&self, path: &str) -> Result<ReadResponse, ToolError> {
            self.reads.borrow_mut().push(path.to_owned());
            let body = if path == format!("/tickets/{TICKET}") {
                json!({"id":TICKET,"project_id":OWN,"title":"own"})
            } else if path == format!("/tickets/{FOREIGN}") {
                json!({"id":FOREIGN,"project_id":OTHER,"title":SECRET})
            } else {
                json!({"items":[{"title":SECRET}],"total":1})
            };
            Ok(ReadResponse {
                body,
                etag: Some("\"7\"".into()),
            })
        }
        fn approved_tool(&self) -> Option<&str> {
            Some(self.approved)
        }
        fn consume_approval(&self, _: &str, _: &Value) -> bool {
            true
        }
        fn equilibrium_evidence(&self) -> Option<(String, Vec<u8>)> {
            Some((String::new(), Vec::new()))
        }
        fn mutate(
            &self,
            _: &str,
            _: &str,
            _: &Value,
            _: &str,
            _: Option<&str>,
        ) -> Result<Value, ToolError> {
            self.writes.set(self.writes.get() + 1);
            Ok(json!({}))
        }
    }
    fn names(client: &dyn Client) -> Vec<String> {
        registry::list(client)["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|tool| tool["name"].as_str().unwrap().to_owned())
            .collect()
    }

    #[test]
    fn the_offered_tools_are_registered_and_read_only() {
        for name in TOOLS {
            let tool = tools::all()
                .find(|tool| tool.name == *name)
                .unwrap_or_else(|| panic!("{name} is not a registered tool"));
            assert!(tool.access == Access::Read, "{name} is not a read tool");
        }
    }

    #[test]
    fn no_write_or_dispatch_tool_is_listed_or_callable_even_when_the_client_approves_it() {
        let writers: Vec<_> = tools::all()
            .filter(|tool| tool.access != Access::Read)
            .map(|tool| tool.name)
            .collect();
        assert!(writers.contains(&"create_ticket") && writers.contains(&"dispatch_agent_run"));
        for name in writers {
            let client = eager(name);
            // Without the boundary this client does reach the tool.
            assert!(names(&client).iter().any(|listed| listed == name), "{name}");
            let surface = Surface::new(&client).unwrap();
            let mut expected = vec!["rustgrid_status"];
            expected.extend(TOOLS);
            let mut listed = names(&surface);
            listed.sort();
            expected.sort();
            assert_eq!(listed, expected, "{name}");
            for arguments in [json!({}), json!({"ticket_id":TICKET,"status":"done"})] {
                let call = json!({"name":name,"arguments":arguments});
                assert!(
                    matches!(
                        registry::call(&surface, &call),
                        Err(ToolError::InvalidArguments)
                    ),
                    "{name}"
                );
            }
            assert!(surface.approved_tool().is_none());
            assert!(!surface.consume_approval(name, &json!({})));
            assert!(surface.equilibrium_evidence().is_none());
            assert!(
                surface
                    .mutate("POST", "/tickets", &json!({}), "key", None)
                    .is_err()
            );
            assert_eq!(client.writes.get(), 0, "{name}");
            assert!(client.reads.borrow().is_empty(), "{name}");
        }
    }

    #[test]
    fn a_client_without_exactly_one_project_gets_no_surface() {
        for scope in [Ok(None), Err(()), Ok(Some(Uuid::nil()))] {
            let client = Eager {
                scope,
                ..eager("create_ticket")
            };
            assert!(Surface::new(&client).is_none(), "{scope:?}");
        }
    }

    fn call(surface: &Surface<'_>, name: &str, arguments: Value) -> Result<String, ToolError> {
        registry::call(surface, &json!({"name":name,"arguments":arguments}))
            .map(|reply| reply["content"][0]["text"].as_str().unwrap().to_owned())
    }

    #[test]
    fn a_ticket_of_another_project_yields_no_data_and_no_related_read() {
        let client = eager("");
        let surface = Surface::new(&client).unwrap();
        let own = call(&surface, "get_ticket", json!({"ticket":TICKET})).unwrap();
        assert!(own.contains("\"title\":\"own\"") && own.contains("etag"));
        for tool in ["get_ticket", "get_ticket_activity", "list_comments"] {
            client.reads.borrow_mut().clear();
            let refused = call(&surface, tool, json!({"ticket":FOREIGN}));
            assert!(matches!(refused, Err(Unavailable)), "{tool}");
            // Only the ownership read was made; activity and comments were never asked for.
            assert_eq!(*client.reads.borrow(), [format!("/tickets/{FOREIGN}")]);
        }
        client.reads.borrow_mut().clear();
        call(&surface, "list_comments", json!({"ticket":TICKET})).unwrap();
        assert_eq!(
            *client.reads.borrow(),
            [
                format!("/tickets/{TICKET}"),
                format!("/tickets/{TICKET}/comments?page=1&size=20")
            ]
        );
    }

    #[test]
    fn a_ticket_that_names_no_project_is_refused() {
        struct Bare;
        impl Client for Bare {
            fn has_credentials(&self) -> bool {
                true
            }
            fn project_scope(&self) -> Result<Option<Uuid>, ToolError> {
                Ok(Some(OWN))
            }
            fn get(&self, _: &str) -> Result<ReadResponse, ToolError> {
                Ok(ReadResponse {
                    body: json!({"id":TICKET,"title":SECRET}),
                    etag: None,
                })
            }
        }
        let surface = Surface::new(&Bare).unwrap();
        let refused = call(&surface, "get_ticket", json!({"ticket":TICKET}));
        assert!(matches!(refused, Err(Unavailable)));
    }

    #[test]
    fn listings_name_the_bound_project_and_no_other() {
        let client = eager("");
        let surface = Surface::new(&client).unwrap();
        call(&surface, "list_tickets", json!({})).unwrap();
        call(&surface, "search_tickets", json!({"q":"a&project_id=x"})).unwrap();
        call(&surface, "list_tickets", json!({"project_id":OWN})).unwrap();
        assert_eq!(
            *client.reads.borrow(),
            [
                format!("/tickets?page=1&size=20&project_id={OWN}"),
                format!("/tickets/search?page=1&size=20&q=a%26project_id%3Dx&project_id={OWN}"),
                format!("/tickets?page=1&size=20&project_id={OWN}"),
            ]
        );
        client.reads.borrow_mut().clear();
        for tool in ["list_tickets", "search_tickets"] {
            let refused = call(&surface, tool, json!({"q":"a","project_id":OTHER}));
            assert!(matches!(refused, Err(Unavailable)), "{tool}");
        }
        for path in [
            format!("/tickets?project_id={OWN}&project_id={OTHER}"),
            format!("/tickets?project_id={OTHER}&project_id={OWN}"),
            "/tickets?project_id=".to_owned(),
            "/tickets?project_id=AGENT".to_owned(),
        ] {
            assert!(surface.get(&path).is_err(), "{path}");
        }
        assert!(client.reads.borrow().is_empty());
    }

    #[test]
    fn only_the_bound_project_is_readable() {
        let client = eager("");
        let surface = Surface::new(&client).unwrap();
        for tool in ["get_project", "list_project_members"] {
            call(&surface, tool, json!({"project_id":OWN})).unwrap();
        }
        assert_eq!(
            *client.reads.borrow(),
            [
                format!("/projects/{OWN}"),
                format!("/projects/{OWN}/memberships")
            ]
        );
        client.reads.borrow_mut().clear();
        for tool in ["get_project", "list_project_members"] {
            let refused = call(&surface, tool, json!({"project_id":OTHER}));
            assert!(matches!(refused, Err(Unavailable)), "{tool}");
            // A project key would need the tenant-wide project list.
            let refused = call(&surface, tool, json!({"project_id":"AGENT"}));
            assert!(matches!(refused, Err(Unavailable)), "{tool}");
        }
        assert!(client.reads.borrow().is_empty());
    }

    #[test]
    fn every_other_path_is_refused_before_rustgrid_is_asked() {
        let client = eager("");
        let surface = Surface::new(&client).unwrap();
        for path in [
            "/projects".to_owned(),
            "/projects?q=AGENT&page=1&size=100".to_owned(),
            format!("/projects/{OWN}/usage"),
            format!("/projects/{OWN}?expand=all"),
            "/agent-workers".to_owned(),
            format!("/agent-runs?project_id={OWN}&page=1&size=20"),
            format!("/agent-runs/{TICKET}"),
            format!("/agent-runs/{TICKET}/events?after_sequence=0&limit=10"),
            "/account/me".to_owned(),
            "/api-keys".to_owned(),
            format!("/tickets/{TICKET}/relations"),
            format!("/tickets/{TICKET}/comments/extra"),
            format!("/tickets/{TICKET}?project_id={OWN}"),
            "/tickets/AGENT-1".to_owned(),
            format!("/tickets/{}", Uuid::nil()),
            format!("/tickets/../projects/{OTHER}"),
            format!("/tickets/%2E%2E/projects/{OTHER}"),
            format!("/projects/{OWN}/../{OTHER}"),
            format!("//tickets/{TICKET}"),
            format!("/tickets/{TICKET}/"),
            format!("tickets/{TICKET}"),
            format!("/tickets/{TICKET}#x"),
            format!("/tickets/{TICKET} "),
            format!("https://elsewhere.example/tickets/{TICKET}"),
            String::new(),
        ] {
            assert!(matches!(surface.get(&path), Err(Unavailable)), "{path}");
        }
        assert!(client.reads.borrow().is_empty());
        for tool in tools::all().filter(|tool| !TOOLS.contains(&tool.name)) {
            let call = json!({"name":tool.name,"arguments":{}});
            assert!(registry::call(&surface, &call).is_err(), "{}", tool.name);
        }
        assert!(client.reads.borrow().is_empty());
    }
}
