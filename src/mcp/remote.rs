//! Single-principal deployment. Only the dedicated, verified downstream key
//! may reach RustGrid. Never fall back to an operator's local credentials.
use super::{contracts::*, transport};
use crate::{config::AppContext, personal_api};
use anyhow::{Result, ensure};
use std::{env, path::Path, sync::Arc};
use zeroize::Zeroizing;

#[derive(Clone)]
struct ReadOnly {
    api_url: String,
    key: Arc<Zeroizing<String>>,
}

impl Client for ReadOnly {
    fn has_credentials(&self) -> bool {
        true
    }
    fn project_scope(&self) -> Result<Option<uuid::Uuid>, ToolError> {
        crate::mcp::contracts::configured_project_scope()
    }
    fn get(&self, path: &str) -> Result<ReadResponse, ToolError> {
        personal_api::mcp_request(&self.api_url, &self.key, "GET", path, None)
            .map(|(body, etag)| ReadResponse { body, etag })
            .map_err(crate::mcp::diagnostics::classify)
    }
}

fn identity_matches(me: &serde_json::Value, subject: &str, tenant: &str) -> bool {
    !subject.is_empty()
        && !tenant.is_empty()
        && me["user_id"] == subject
        && me["tenant_id"] == tenant
}

pub fn http(config: &Path, port: u16, origin: String) -> Result<()> {
    let api_url = AppContext::load(config)?.api_url;
    let url = reqwest::Url::parse(&api_url)?;
    ensure!(
        url.scheme() == "https"
            && url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none(),
        "Expected an HTTPS RustGrid API URL"
    );
    let subject = env::var("RUSTGRID_MCP_SUBJECT")?;
    let tenant = env::var("RUSTGRID_MCP_TENANT")?;
    let key = Arc::new(Zeroizing::new(env::var("RUSTGRID_MCP_READ_API_KEY")?));
    let client = ReadOnly { api_url, key };
    let me = client
        .get("/account/me")
        .map_err(|_| anyhow::anyhow!("Cannot verify dedicated RustGrid key"))?;
    ensure!(
        identity_matches(&me.body, &subject, &tenant),
        "Dedicated key identity mismatch"
    );
    transport::serve_http(port, origin, factory(subject, tenant, client))
}

// The dedicated key serves only the OAuth subject and tenant it was verified for.
fn factory(
    subject: String,
    tenant: String,
    client: ReadOnly,
) -> impl Fn(&str, &str) -> Option<Box<dyn Client>> + Send + Sync + 'static {
    move |user, workspace| {
        bound(&subject, &tenant, user, workspace)
            .then(|| Box::new(client.clone()) as Box<dyn Client>)
    }
}

fn bound(subject: &str, tenant: &str, user: &str, workspace: &str) -> bool {
    user == subject && workspace == tenant
}

/// The production factory over a dedicated key, for listener tests.
#[cfg(test)]
pub(super) fn test_factory(
    subject: &str,
    tenant: &str,
    api_url: String,
    key: String,
) -> impl Fn(&str, &str) -> Option<Box<dyn Client>> + Send + Sync + 'static {
    let key = Arc::new(Zeroizing::new(key));
    factory(subject.into(), tenant.into(), ReadOnly { api_url, key })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn exact_tenant_and_user() {
        let me = serde_json::json!({"user_id":"u","tenant_id":"t"});
        assert!(identity_matches(&me, "u", "t"));
        assert!(!identity_matches(&me, "other", "t"));
        assert!(!identity_matches(&me, "u", "other"));
        assert!(!identity_matches(&serde_json::Value::Null, "u", "t"));
    }
    #[test]
    fn other_subjects_and_tenants_get_no_client() {
        assert!(bound("u", "t", "u", "t"));
        assert!(!bound("u", "t", "u", "other"));
        assert!(!bound("u", "t", "other", "t"));
        assert!(!bound("u", "t", "t", "u"));
    }
}
