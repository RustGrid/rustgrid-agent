//! Single-principal deployment. Only the dedicated, verified downstream key
//! may reach RustGrid. Never fall back to an operator's local credentials.
pub(super) mod boundary;
use super::{contracts::*, transport};
use crate::{config::AppContext, personal_api};
use anyhow::{Result, ensure};
use std::{env, path::Path, sync::Arc};
use uuid::Uuid;
use zeroize::Zeroizing;

#[derive(Clone)]
struct ReadOnly {
    api_url: String,
    project_id: Uuid,
    key: Arc<Zeroizing<String>>,
}

impl Client for ReadOnly {
    fn has_credentials(&self) -> bool {
        true
    }
    fn project_scope(&self) -> Result<Option<Uuid>, ToolError> {
        Ok(Some(self.project_id))
    }
    fn get(&self, path: &str) -> Result<ReadResponse, ToolError> {
        personal_api::mcp_request(&self.api_url, &self.key, "GET", path, None)
            .map(|(body, etag)| ReadResponse { body, etag })
            .map_err(crate::mcp::diagnostics::classify)
    }
}

fn verify_key_identity(client: &ReadOnly, subject: &str, tenant: &str) -> Result<()> {
    let path = format!("/api-keys/self?project_id={}", client.project_id);
    let response = client.get(&path).map_err(identity_error)?;
    let identity = response.body;
    ensure!(
        !subject.is_empty()
            && !tenant.is_empty()
            && identity["user_id"] == subject
            && identity["tenant_id"] == tenant
            && identity["project_id"]
                .as_str()
                .and_then(|id| Uuid::try_parse(id).ok())
                == Some(client.project_id),
        "Dedicated RustGrid key identity or project mismatch"
    );
    Ok(())
}

/// Why the startup identity check failed, without any backend response body.
fn identity_error(error: ToolError) -> anyhow::Error {
    match error {
        ToolError::Http(404, _) => anyhow::anyhow!(
            "Cannot verify dedicated RustGrid project key: HTTP 404, the RustGrid backend has no /api-keys/self yet (deploy RUSTGRID-170 first)"
        ),
        ToolError::Http(401, _) => anyhow::anyhow!(
            "Cannot verify dedicated RustGrid project key: HTTP 401, the key is invalid or revoked"
        ),
        ToolError::Http(403, _) => anyhow::anyhow!(
            "Cannot verify dedicated RustGrid project key: HTTP 403, the key is not bound to RUSTGRID_MCP_PROJECT_ID or lacks tickets:read"
        ),
        ToolError::Http(status, _) => {
            anyhow::anyhow!("Cannot verify dedicated RustGrid project key: HTTP {status}")
        }
        _ => anyhow::anyhow!(
            "Cannot verify dedicated RustGrid project key: RustGrid could not be reached"
        ),
    }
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
    let project_id = configured_project_scope().ok().flatten().ok_or_else(|| {
        anyhow::anyhow!("RUSTGRID_MCP_PROJECT_ID must be a project UUID for HTTP MCP")
    })?;
    let key = Arc::new(Zeroizing::new(env::var("RUSTGRID_MCP_READ_API_KEY")?));
    let client = ReadOnly {
        api_url,
        project_id,
        key,
    };
    verify_key_identity(&client, &subject, &tenant)?;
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
    factory(
        subject.into(),
        tenant.into(),
        ReadOnly {
            api_url,
            project_id: Uuid::from_u128(1),
            key,
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_a_verified_project_identity_can_start_remote_mcp() {
        let project_id = Uuid::from_u128(15);
        let other_project = Uuid::from_u128(42);
        let identity = |user, tenant, project| serde_json::json!({"user_id":user, "tenant_id":tenant, "project_id":project});
        let success = identity("alice", "fixture", project_id);
        let key = format!("rgk_{}", "k".repeat(32));
        let (api_url, calls) = crate::personal_api::tests::replies(vec![
            (200, success.to_string(), None),
            (
                200,
                identity("alice", "foreign", project_id).to_string(),
                None,
            ),
            (
                200,
                identity("other", "fixture", project_id).to_string(),
                None,
            ),
            (
                200,
                identity("alice", "fixture", other_project).to_string(),
                None,
            ),
            (
                200,
                serde_json::json!({"user_id":"alice","tenant_id":"fixture"}).to_string(),
                None,
            ),
            (403, "{}".into(), None),
            (401, "{}".into(), None),
            (404, "{}".into(), None),
        ]);
        let client = ReadOnly {
            api_url,
            project_id,
            key: Arc::new(Zeroizing::new(key.clone())),
        };
        assert_eq!(client.project_scope().expect("scope"), Some(project_id));
        verify_key_identity(&client, "alice", "fixture").expect("matching identity");
        for _ in 0..4 {
            let error = verify_key_identity(&client, "alice", "fixture").unwrap_err();
            assert!(error.to_string().contains("mismatch"), "{error}");
        }
        for status in ["HTTP 403", "HTTP 401", "HTTP 404"] {
            let error = verify_key_identity(&client, "alice", "fixture")
                .unwrap_err()
                .to_string();
            assert!(error.contains(status), "{error}");
            assert!(
                !error.contains(&key),
                "the key must never reach the message"
            );
        }
        let calls: Vec<_> = calls.try_iter().collect();
        assert_eq!(calls.len(), 8, "one request per attempt; no fallback");
        for call in calls {
            assert!(
                call.starts_with(&format!(
                    "GET /api/v1/api-keys/self?project_id={project_id} "
                )),
                "dedicated key identity path did not match"
            );
            assert!(call.contains(&key));
        }
    }
    #[test]
    fn other_subjects_and_tenants_get_no_client() {
        assert!(bound("u", "t", "u", "t"));
        assert!(!bound("u", "t", "u", "other"));
        assert!(!bound("u", "t", "other", "t"));
        assert!(!bound("u", "t", "t", "u"));
    }
}
