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
    fn get(&self, path: &str) -> Result<ReadResponse, ToolError> {
        personal_api::mcp_request(&self.api_url, &self.key, "GET", path, None)
            .map(|(body, etag)| ReadResponse { body, etag })
            .map_err(|_| ToolError::Unavailable)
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
        .map_err(|_| ToolError::Unavailable)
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
}
