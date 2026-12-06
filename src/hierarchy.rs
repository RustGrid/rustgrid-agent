//! A run's epic and dependency context: the parent epic, the ticket's direct
//! blockers and dependents, and sibling tickets, as RustGrid provides them in
//! the run manifest or ticket context. The prompt carries it so the agent
//! follows contracts set in other repositories instead of redefining them.

use serde::{Deserialize, Deserializer, Serialize};

use crate::trace::redact::redact;

/// Largest prompt section, in bytes, including its guidance and truncation note.
pub const MAX_SECTION_BYTES: usize = 4 * 1024;

const TRUNCATION_NOTE: &str =
    "[Epic and dependency context truncated at 4 KiB; open the linked tickets for the rest.]\n";

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct HierarchyContext {
    /// The parent epic; `None` when the ticket has no parent.
    #[serde(default, alias = "parent", alias = "parent_epic")]
    pub epic: Option<EpicContext>,
    /// Tickets this ticket depends on.
    #[serde(default, alias = "blocked_by")]
    pub blockers: Vec<RelatedTicket>,
    /// Tickets that depend on this ticket.
    #[serde(default, alias = "blocks")]
    pub dependents: Vec<RelatedTicket>,
    /// Other children of the parent epic.
    #[serde(default)]
    pub siblings: Vec<RelatedTicket>,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct EpicContext {
    #[serde(default)]
    pub key: Option<String>,
    #[serde(default)]
    pub title: String,
    #[serde(default, alias = "description")]
    pub summary: Option<String>,
    #[serde(default, deserialize_with = "text_or_list")]
    pub acceptance_criteria: Vec<String>,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct RelatedTicket {
    #[serde(default, alias = "ticket_key")]
    pub key: String,
    #[serde(default, alias = "project_key")]
    pub project: Option<String>,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub status: Option<String>,
    /// The pull request, when one is open or merged.
    #[serde(default, alias = "pull_request_url")]
    pub pr_url: Option<String>,
}

impl HierarchyContext {
    fn is_empty(&self) -> bool {
        self.epic.is_none()
            && self.blockers.is_empty()
            && self.dependents.is_empty()
            && self.siblings.is_empty()
    }

    /// The bounded, redacted "Epic and dependencies" prompt section, or
    /// `None` when the ticket has no parent and no relations.
    pub fn prompt_section(&self) -> Option<String> {
        if self.is_empty() {
            return None;
        }
        let mut details = String::new();
        if let Some(epic) = &self.epic {
            details.push_str(&format!(
                "Parent epic: {}\n",
                labelled(epic.key.as_deref(), &epic.title)
            ));
            if let Some(summary) = epic.summary.as_deref().map(str::trim)
                && !summary.is_empty()
            {
                details.push_str(&format!("Epic summary: {summary}\n"));
            }
            let criteria: Vec<&str> = epic
                .acceptance_criteria
                .iter()
                .map(|criterion| criterion.trim())
                .filter(|criterion| !criterion.is_empty())
                .collect();
            if !criteria.is_empty() {
                details.push_str("Epic acceptance criteria:\n");
                for criterion in criteria {
                    details.push_str(&format!("- {criterion}\n"));
                }
            }
        }
        push_tickets(
            &mut details,
            "Blockers (this ticket depends on them)",
            &self.blockers,
        );
        push_tickets(
            &mut details,
            "Dependents (they depend on this ticket)",
            &self.dependents,
        );
        push_tickets(
            &mut details,
            "Sibling tickets in the epic (out of scope here)",
            &self.siblings,
        );

        let mut section = String::from(
            "\nEpic and dependencies:\n\
             - Interfaces: contracts (APIs, schemas, events) set by merged blockers in other repositories must be followed, not redefined. If one looks wrong, say so in your final update instead of changing it.\n\
             - Scope: work belonging to sibling or dependent tickets stays out of scope; do not duplicate or contradict it.\n",
        );
        let details = redact(&details);
        let available = MAX_SECTION_BYTES.saturating_sub(section.len());
        if details.len() <= available {
            section.push_str(&details);
        } else {
            let budget = available.saturating_sub(TRUNCATION_NOTE.len());
            let mut cut = budget;
            while !details.is_char_boundary(cut) {
                cut -= 1;
            }
            // Prefer ending on a whole line so no entry is cut mid-word.
            let cut = details[..cut]
                .rfind('\n')
                .map_or(cut, |newline| newline + 1);
            section.push_str(&details[..cut]);
            if !section.ends_with('\n') {
                section.push('\n');
            }
            section.push_str(TRUNCATION_NOTE);
        }
        Some(section)
    }
}

fn push_tickets(details: &mut String, heading: &str, tickets: &[RelatedTicket]) {
    if tickets.is_empty() {
        return;
    }
    details.push_str(&format!("{heading}:\n"));
    for ticket in tickets {
        let mut line = format!("- {}", labelled(Some(&ticket.key), &ticket.title));
        let mut facts = Vec::new();
        if let Some(project) = non_empty(ticket.project.as_deref()) {
            facts.push(format!("project {project}"));
        }
        if let Some(status) = non_empty(ticket.status.as_deref()) {
            facts.push(format!("status {status}"));
        }
        if let Some(pr_url) = non_empty(ticket.pr_url.as_deref()) {
            facts.push(format!("PR {pr_url}"));
        }
        if !facts.is_empty() {
            line.push_str(&format!(" ({})", facts.join(", ")));
        }
        line.push('\n');
        details.push_str(&line);
    }
}

fn labelled(key: Option<&str>, title: &str) -> String {
    let title = single_line(title);
    match non_empty(key) {
        Some(key) if title.is_empty() => key.to_owned(),
        Some(key) => format!("{key}: {title}"),
        None if title.is_empty() => "(untitled)".to_owned(),
        None => title,
    }
}

fn non_empty(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|value| !value.is_empty())
}

fn single_line(value: &str) -> String {
    value.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Accepts acceptance criteria as one text block or a list of strings.
fn text_or_list<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<String>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum TextOrList {
        Text(String),
        List(Vec<String>),
    }
    Ok(match Option::<TextOrList>::deserialize(deserializer)? {
        None => Vec::new(),
        Some(TextOrList::Text(text)) => text
            .lines()
            .map(|line| line.trim().trim_start_matches(['-', '*']).trim().to_owned())
            .filter(|line| !line.is_empty())
            .collect(),
        Some(TextOrList::List(items)) => items,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn related(key: &str, project: &str, title: &str) -> RelatedTicket {
        RelatedTicket {
            key: key.into(),
            project: Some(project.into()),
            title: title.into(),
            status: None,
            pr_url: None,
        }
    }

    #[test]
    fn empty_context_adds_no_section() {
        assert_eq!(HierarchyContext::default().prompt_section(), None);
    }

    #[test]
    fn formats_epic_relations_and_guidance() {
        let context: HierarchyContext = serde_json::from_value(json!({
            "parent_epic": {
                "key": "SHOP-1",
                "title": "Checkout v2",
                "description": "One-page checkout.",
                "acceptance_criteria": "- Pay in one step\n- Keep the cart"
            },
            "blocked_by": [{
                "ticket_key": "API-7",
                "project_key": "API",
                "title": "Checkout endpoint",
                "status": "done",
                "pull_request_url": "https://github.com/acme/api/pull/9"
            }],
            "dependents": [{"key": "WEB-9", "title": "Checkout E2E"}],
            "siblings": [{"key": "WEB-8", "project": "WEB", "title": "Cart page"}]
        }))
        .unwrap();
        let section = context.prompt_section().unwrap();
        for expected in [
            "Epic and dependencies:",
            "Interfaces: contracts",
            "must be followed, not redefined",
            "Scope: work belonging to sibling",
            "Parent epic: SHOP-1: Checkout v2",
            "Epic summary: One-page checkout.",
            "- Pay in one step\n- Keep the cart\n",
            "- API-7: Checkout endpoint (project API, status done, PR https://github.com/acme/api/pull/9)",
            "Dependents (they depend on this ticket):\n- WEB-9: Checkout E2E\n",
            "Sibling tickets in the epic (out of scope here):\n- WEB-8: Cart page (project WEB)",
        ] {
            assert!(
                section.contains(expected),
                "missing {expected:?} in {section}"
            );
        }
        assert!(!section.contains("truncated"));
    }

    #[test]
    fn truncates_to_the_bound_with_a_note() {
        let context = HierarchyContext {
            siblings: (0..500)
                .map(|index| related(&format!("WEB-{index}"), "WEB", "A sibling ticket title"))
                .collect(),
            ..HierarchyContext::default()
        };
        let section = context.prompt_section().unwrap();
        assert!(section.len() <= MAX_SECTION_BYTES, "{}", section.len());
        assert!(section.ends_with(TRUNCATION_NOTE));
        assert!(section.contains("Interfaces:"));
        assert!(section.contains("- WEB-0: A sibling ticket title"));
        assert!(!section.contains("WEB-499"));
        // Only whole lines are kept before the note.
        let before_note = &section[..section.len() - TRUNCATION_NOTE.len()];
        assert!(before_note.ends_with("(project WEB)\n"));
    }

    #[test]
    fn truncation_respects_multibyte_characters() {
        let context = HierarchyContext {
            epic: Some(EpicContext {
                title: "Épopée".into(),
                summary: Some("é".repeat(5000)),
                ..EpicContext::default()
            }),
            ..HierarchyContext::default()
        };
        let section = context.prompt_section().unwrap();
        assert!(section.len() <= MAX_SECTION_BYTES);
        assert!(section.ends_with(TRUNCATION_NOTE));
    }

    #[test]
    fn redacts_secrets() {
        let secret = format!("ghp_{}", "a".repeat(30));
        let context = HierarchyContext {
            epic: Some(EpicContext {
                title: "Epic".into(),
                summary: Some(format!("Use token {secret} for the API")),
                ..EpicContext::default()
            }),
            ..HierarchyContext::default()
        };
        let section = context.prompt_section().unwrap();
        assert!(!section.contains(&secret));
        assert!(section.contains("[REDACTED]"));
    }
}
