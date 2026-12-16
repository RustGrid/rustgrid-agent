//! Local MCP adapter. No worker login or billable action at startup.
mod approval;
mod auth;
pub mod contracts;
mod diagnostics;
mod equilibrium;
mod registry;
mod remote;
pub use remote::http;
mod server;
mod tools;
mod transport;

pub fn serve(path: &std::path::Path, approve_once: Option<&std::path::Path>) -> anyhow::Result<()> {
    if let Some(file) = approve_once {
        let client = approval::Approved::load(path, file)?;
        transport::stdio::run(std::io::stdin().lock(), std::io::stdout().lock(), &client)?;
        return Ok(());
    }
    transport::stdio::run(
        std::io::stdin().lock(),
        std::io::stdout().lock(),
        &auth::Local(path),
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use contracts::{Access, Client};
    struct MockClient;
    impl Client for MockClient {
        fn get(&self, path: &str) -> Result<contracts::ReadResponse, contracts::ToolError> {
            match path {
                "/projects" => Ok(contracts::ReadResponse {
                    body: serde_json::json!({"items":[]}),
                    etag: None,
                }),
                _ => Err(contracts::ToolError::Unavailable),
            }
        }
        fn has_credentials(&self) -> bool {
            true
        }
    }
    #[test]
    fn permission_boundary() {
        assert!(MockClient.get("/projects").is_ok());
        assert!(MockClient.get("/unknown").is_err());
        assert!(auth::allowed(Access::Read));
        assert!(!auth::allowed(Access::Write));
        assert!(!auth::allowed(Access::Dispatch));
        let result = registry::call(&MockClient, &serde_json::json!({"name":"rustgrid_status"}))
            .unwrap_or_else(|_| panic!("missing status"));
        assert!(
            result["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("\"credentialsAvailable\":true")
        );
    }
    #[test]
    fn oversized_frame_stops_without_reply() {
        let mut out = Vec::new();
        let bytes = vec![b'a'; 1024 * 1024 + 1];
        assert_eq!(
            transport::stdio::run(bytes.as_slice(), &mut out, &MockClient)
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::InvalidData
        );
        assert!(out.is_empty());
    }
}
