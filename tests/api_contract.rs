use std::{
    io::{Read, Write},
    net::TcpListener,
    path::PathBuf,
    sync::mpsc,
    thread,
    time::Duration,
};

use rustgrid_agent::{
    api::RustGridClient,
    config::{AppContext, Config, RepoConfig},
    lifecycle::{LifecycleEvent, RunPhase},
    telemetry::{
        ExecutionSnapshot, ExecutionStatus, TelemetryBatch, TelemetryEvent, TelemetryPayload,
    },
    token_consumption::TokenConsumption,
};
use serde_json::json;
use uuid::Uuid;

#[test]
fn openapi_snapshot_contains_dedicated_verification_endpoints_and_server_clocks() {
    let spec: serde_json::Value =
        serde_json::from_str(include_str!("../openapi.current.json")).expect("valid OpenAPI JSON");
    for (path, method) in [
        ("/api/v1/agent-workers/{id}/verifications", "get"),
        ("/api/v1/agent-workers/{id}/verifications/claim", "post"),
        (
            "/api/v1/agent-workers/{id}/verifications/{verification_id}/github-token",
            "post",
        ),
        (
            "/api/v1/agent-workers/{id}/verifications/{verification_id}/result",
            "post",
        ),
    ] {
        assert!(
            spec["paths"][path][method].is_object(),
            "missing {method} {path}"
        );
    }
    let schemas = &spec["components"]["schemas"];
    for (schema, fields) in [
        (
            "WorkerVerificationJobResponse",
            &["lease_expires_at_unix", "server_time_unix"][..],
        ),
        (
            "WorkerVerificationJobsResponse",
            &["items", "server_time_unix"][..],
        ),
    ] {
        let required = schemas[schema]["required"]
            .as_array()
            .expect("required fields");
        for field in fields {
            assert!(
                required.iter().any(|value| value == field),
                "{schema} must require {field}"
            );
            assert!(schemas[schema]["properties"][*field].is_object());
        }
    }
    assert_eq!(
        schemas["WorkerVerificationCommandResult"]["properties"]["exit_code"]["type"],
        "integer"
    );
    assert!(schemas["WorkerVerificationReportRequest"]["properties"]["error"].is_object());
}

#[test]
fn model_call_usage_contract_exposes_sanitized_component_metadata() {
    let spec: serde_json::Value =
        serde_json::from_str(include_str!("../openapi.current.json")).expect("valid OpenAPI JSON");
    let schema = &spec["components"]["schemas"]["ModelCallUsageResponse"];
    assert!(schema["properties"]["provider_usage_payload"].is_object());
    assert!(
        schema["required"]
            .as_array()
            .expect("required fields")
            .iter()
            .any(|field| field == "provider_usage_payload")
    );
}

#[test]
fn openapi_snapshot_contains_the_architecture_escalation_contract() {
    let spec: serde_json::Value =
        serde_json::from_str(include_str!("../openapi.current.json")).expect("valid OpenAPI JSON");
    assert!(
        spec["paths"]["/api/v1/agent-runs/{run_id}/architecture-escalations"]["post"].is_object(),
        "missing run-scoped architecture escalation path"
    );
    let schemas = &spec["components"]["schemas"];
    assert!(
        schemas["AgentExecutionManifestResponse"]["properties"]["architecture"].is_object(),
        "run manifest must carry the optional architecture contract"
    );
    let request = &schemas["RaiseArchitectureEscalationRequest"];
    let required = request["required"]
        .as_array()
        .expect("escalation request required fields");
    assert!(required.iter().any(|value| value == "reason"));
    // RustGrid API 3.20.0: guardrails at level `ask` are escalated in
    // `guardrail_ids`, and `boundary_ids` may be left out.
    for field in ["boundary_ids", "guardrail_ids"] {
        assert!(
            request["properties"][field]["type"] == "array",
            "escalation request must accept {field}"
        );
        assert!(!required.iter().any(|value| value == field), "{field}");
    }
    let response = schemas["ArchitectureEscalationResponse"]["required"]
        .as_array()
        .expect("escalation response required fields");
    for field in ["boundary_ids", "guardrail_ids"] {
        assert!(response.iter().any(|value| value == field), "{field}");
    }
}

#[test]
fn openapi_snapshot_contains_the_run_updates_contract() {
    let spec: serde_json::Value =
        serde_json::from_str(include_str!("../openapi.current.json")).expect("valid OpenAPI JSON");
    let get = &spec["paths"]["/api/v1/agent-runs/{run_id}/updates"]["get"];
    assert!(get.is_object(), "missing the run updates path");
    assert!(
        get["responses"]["304"].is_object(),
        "nothing changed must answer 304"
    );
    assert!(
        get["parameters"]
            .as_array()
            .expect("parameters")
            .iter()
            .any(|parameter| parameter["name"] == "since" && parameter["in"] == "query")
    );
    let schemas = &spec["components"]["schemas"];
    let response = schemas["AgentRunUpdatesResponse"]["required"]
        .as_array()
        .expect("updates response required fields");
    for field in ["cursor", "has_more", "architecture", "escalations"] {
        assert!(response.iter().any(|value| value == field), "{field}");
    }
    let ticket = schemas["AgentRunTicketUpdate"]["required"]
        .as_array()
        .expect("ticket update required fields");
    for field in ["key", "title", "status"] {
        assert!(ticket.iter().any(|value| value == field), "{field}");
    }
    let escalation = &schemas["ArchitectureEscalationResponse"]["properties"];
    assert!(escalation["resolution"].is_object());
    assert!(escalation["status"].is_object());
}

#[test]
fn openapi_snapshot_documents_provider_tagged_agent_policies() {
    let spec: serde_json::Value =
        serde_json::from_str(include_str!("../openapi.current.json")).expect("valid OpenAPI JSON");
    let schemas = &spec["components"]["schemas"];
    let policy = &schemas["AgentExecutionPolicyResponse"];
    assert!(policy["properties"]["codex"].is_object());
    assert!(policy["properties"]["agent"].is_object());
    assert!(
        !policy["required"]
            .as_array()
            .unwrap()
            .iter()
            .any(|field| field == "codex"),
        "version 2 policies omit the codex block"
    );
    let providers = schemas["AgentCommandPolicyResponse"]["properties"]["provider"]["enum"]
        .as_array()
        .expect("documented provider names");
    // The control plane may support additional providers. This worker still
    // rejects unsupported providers when decoding its execution manifest.
    for supported in ["codex", "claude"] {
        assert!(providers.iter().any(|provider| provider == supported));
    }
}

fn context(base_url: String) -> AppContext {
    AppContext {
        config: Config {
            instance_url: Some(base_url.clone()),
            installation_id: Some("00000000-0000-4000-8000-000000000099".into()),
            worker_id: Some("00000000-0000-4000-8000-000000000001".into()),
            tenant_id: Some("00000000-0000-4000-8000-000000000002".into()),
            worker_name: Some("contract-worker".into()),
            credential_store: Some("private_file_fallback".into()),
            credential_expires_at_unix: None,
            project_id: None,
            project_key: None,
            repo: Some(RepoConfig {
                owner: "RustGrid".into(),
                name: "example".into(),
            }),
            default_base_branch: "main".into(),
            quality_gate_command: None,
            codex_command: None,
            heartbeat_interval_seconds: 15,
            max_concurrency: 1,
            executor: rustgrid_agent::config::ExecutorConfig::Local,
            lease_seconds: 900,
            workspace_root: None,
            command_timeout_seconds: 1800,
            run_timeout_seconds: 7200,
            failed_workspace_retention_hours: 72,
            max_command_output_bytes: 8 * 1024 * 1024,
            max_workspace_bytes: 5 * 1024 * 1024 * 1024,
            max_child_memory_bytes: 8 * 1024 * 1024 * 1024,
            max_child_file_bytes: 1024 * 1024 * 1024,
            max_child_open_files: 1024,
            provision_gate_tools: true,
            run_ceiling_seconds: None,
            playwright_install_timeout_seconds: None,
            sandbox_guest_platform: None,
            playwright_templates: Vec::new(),
            run_extension_step_seconds: None,
            run_sample_interval_seconds: None,
            max_continuations: None,
            hosted_run_id: None,
        },
        config_path: PathBuf::from("test.json"),
        instance_url: base_url.clone(),
        api_url: base_url.clone(),
        api_key: Some("rgk_test".into()),
        worker_id: Some("00000000-0000-4000-8000-000000000001".into()),
        tenant_id: Some("00000000-0000-4000-8000-000000000002".into()),
        worker_name: Some("contract-worker".into()),
        installation_id: "00000000-0000-4000-8000-000000000099".into(),
        credential_source: rustgrid_agent::credentials::CredentialSource::FallbackFile,
        credential_expires_at_unix: None,
        credential_store: rustgrid_agent::credentials::CredentialStore::new(
            &base_url,
            "00000000-0000-4000-8000-000000000099",
        )
        .unwrap(),
        credentials_path: PathBuf::from("test.json.credentials"),
        workspace_root: PathBuf::from("/tmp/rustgrid-agent-tests"),
    }
}

fn server(response_body: serde_json::Value) -> Option<(String, mpsc::Receiver<String>)> {
    let listener = match TcpListener::bind("127.0.0.1:0") {
        Ok(listener) => listener,
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => return None,
        Err(error) => panic!("could not bind contract-test server: {error}"),
    };
    let address = listener.local_addr().unwrap();
    let (sender, receiver) = mpsc::channel();
    thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut bytes = Vec::new();
        let mut buffer = [0u8; 4096];
        loop {
            let read = stream.read(&mut buffer).unwrap();
            if read == 0 {
                break;
            }
            bytes.extend_from_slice(&buffer[..read]);
            let text = String::from_utf8_lossy(&bytes);
            let Some(header_end) = text.find("\r\n\r\n") else {
                continue;
            };
            let content_length = text[..header_end]
                .lines()
                .find_map(|line| {
                    line.to_ascii_lowercase()
                        .strip_prefix("content-length: ")
                        .and_then(|v| v.parse::<usize>().ok())
                })
                .unwrap_or(0);
            if bytes.len() >= header_end + 4 + content_length {
                break;
            }
        }
        sender
            .send(String::from_utf8_lossy(&bytes).into_owned())
            .unwrap();
        let body = response_body.to_string();
        write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body).unwrap();
    });
    Some((format!("http://{address}"), receiver))
}

fn retrying_server(
    response_body: serde_json::Value,
) -> Option<(String, mpsc::Receiver<Vec<String>>)> {
    let listener = match TcpListener::bind("127.0.0.1:0") {
        Ok(listener) => listener,
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => return None,
        Err(error) => panic!("could not bind retry contract-test server: {error}"),
    };
    let address = listener.local_addr().unwrap();
    let (sender, receiver) = mpsc::channel();
    thread::spawn(move || {
        let mut requests = Vec::new();
        for attempt in 0..2 {
            let (mut stream, _) = listener.accept().unwrap();
            let mut bytes = Vec::new();
            let mut buffer = [0u8; 4096];
            loop {
                let read = stream.read(&mut buffer).unwrap();
                if read == 0 {
                    break;
                }
                bytes.extend_from_slice(&buffer[..read]);
                if String::from_utf8_lossy(&bytes).contains("\r\n\r\n") {
                    break;
                }
            }
            requests.push(String::from_utf8_lossy(&bytes).into_owned());
            if attempt == 0 {
                write!(
                    stream,
                    "HTTP/1.1 504 Gateway Timeout\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                )
                .unwrap();
            } else {
                let body = response_body.to_string();
                write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body).unwrap();
            }
        }
        sender.send(requests).unwrap();
    });
    Some((format!("http://{address}"), receiver))
}

fn header_value<'a>(request: &'a str, name: &str) -> Option<&'a str> {
    request.lines().find_map(|line| {
        let (header, value) = line.split_once(':')?;
        header.eq_ignore_ascii_case(name).then_some(value.trim())
    })
}

#[test]
fn retrieves_the_run_manifest_contract() {
    let Some((url, request)) = server(json!({
        "manifest_version": 2,
        "run": {
            "id": "run-1", "ticket_id": "ticket-1", "attempt": 2,
            "input_prompt": "Use the attached screenshot.",
            "metadata": {"resume_from_run_id": "run-previous"}
        },
        "attachments": [{
            "id": "11111111-1111-4111-8111-111111111111",
            "ticket_id": "ticket-1",
            "filename": "failure.png",
            "mime": "image/png",
            "media_family": "image",
            "size_bytes": 4,
            "sha256": "07".repeat(32),
            "status": "ready",
            "virus_status": "clean",
            "variants": []
        }],
        "project_id": "project-1", "project_key": "RG", "project_name": "RustGrid",
        "ticket_id": "ticket-1", "ticket_key": "RG-1", "ticket_title": "Task",
        "repository_id": 7, "repository": "RustGrid/example",
        "clone_url": "https://github.com/RustGrid/example.git", "web_base_url": "https://github.com",
        "installation_id": 42, "default_branch": "main",
        "required_workflows": [], "required_permissions": {},
        "execution_policy": {
          "policy_version": 1,
          "codex": {"command":["codex","exec","--json"],"environment_allowlist":["PATH","HOME"]},
          "quality_gates": [], "timeout_seconds": 3600,
          "sandbox":{"mode":"workspace_write","network_access":true,"writable_roots":["."],"approval_policy":"never"}
        },
        "execution_policy_sha256": "unused-by-deserialization-test"
    })) else {
        return;
    };
    let manifest = RustGridClient::new(&context(url))
        .unwrap()
        .execution_manifest("run-1")
        .unwrap();
    assert_eq!(manifest.repository, "RustGrid/example");
    assert_eq!(manifest.attachments[0].filename, "failure.png");
    assert_eq!(manifest.resume_from_run_id().unwrap(), Some("run-previous"));
    assert!(
        request
            .recv()
            .unwrap()
            .starts_with("GET /agent-runs/run-1/manifest HTTP/1.1")
    );
}

#[test]
fn accepts_a_signed_claude_code_manifest() {
    use sha2::{Digest, Sha256};

    let policy = json!({
      "policy_version": 2,
      "agent": {
        "provider": "claude",
        "command": ["claude","-p","--output-format","stream-json","--verbose","--model","claude-opus-5-5"],
        "environment_allowlist": ["PATH","HOME"]
      },
      "quality_gates": [{"id":"gate-1","command":"cargo test","timeout_seconds":900,"required":true}],
      "timeout_seconds": 3600,
      "sandbox":{"mode":"workspace_write","network_access":true,"writable_roots":["."],"approval_policy":"never"}
    });
    let policy_sha256 = hex::encode(Sha256::digest(policy.to_string().as_bytes()));
    let Some((url, _request)) = server(json!({
        "manifest_version": 2,
        "run": {"id": "run-1", "ticket_id": "ticket-1", "attempt": 1, "input_prompt": "Fix the parser.", "metadata": {"codex_model": "claude-opus-5-5"}},
        "attachments": [],
        "project_id": "project-1", "project_key": "RG", "project_name": "RustGrid",
        "ticket_id": "ticket-1", "ticket_key": "RG-1", "ticket_title": "Task",
        "repository_id": 7, "repository": "RustGrid/example",
        "clone_url": "https://github.com/RustGrid/example.git", "web_base_url": "https://github.com",
        "installation_id": 42, "default_branch": "main",
        "required_workflows": [], "required_permissions": {},
        "execution_policy": policy,
        "execution_policy_sha256": policy_sha256
    })) else {
        return;
    };
    let manifest = RustGridClient::new(&context(url))
        .unwrap()
        .execution_manifest("run-1")
        .unwrap();
    manifest.validate("run-1", "ticket-1").unwrap();
    let policy = manifest.policy().unwrap();
    assert_eq!(
        policy.agent.provider,
        rustgrid_agent::agent::AgentProvider::Claude
    );
    let args = policy.agent_args(true, &[]);
    assert!(
        args.windows(2)
            .any(|pair| pair == ["--model", "claude-opus-5-5"])
    );
}

#[test]
fn issues_a_run_scoped_model_gateway_token() {
    let Some((url, request)) = server(json!({
        "token": "rgmg_0123456789abcdefghijklmnopqrstuvwxyzABCDEFG",
        "expires_at": "2026-10-23T12:00:00Z",
        "provider": "anthropic",
        "model": "claude-opus-5-5",
        "base_path": "/agent-gateway/anthropic"
    })) else {
        return;
    };
    let client = RustGridClient::new(&context(url.clone())).unwrap();
    let token = client.issue_model_gateway_token("run-1").unwrap();
    assert_eq!(token.model, "claude-opus-5-5");
    assert_eq!(
        client.model_gateway_base_url(&token),
        format!("{}/agent-gateway/anthropic", url.trim_end_matches('/'))
    );
    assert!(!format!("{token:?}").contains("rgmg_"));
    let request = request.recv().unwrap();
    assert!(request.starts_with("POST /agent-runs/run-1/model-gateway-token HTTP/1.1"));
    assert!(
        header_value(&request, "idempotency-key")
            .is_some_and(|key| key.starts_with("model-gateway-token-run-1-"))
    );
}

#[test]
fn rejects_gateway_tokens_with_unsafe_base_paths() {
    let Some((url, _request)) = server(json!({
        "token": "rgmg_0123456789abcdefghijklmnopqrstuvwxyzABCDEFG",
        "expires_at": "2026-10-23T12:00:00Z",
        "provider": "anthropic",
        "model": "claude-opus-5-5",
        "base_path": "@evil.example/anthropic"
    })) else {
        return;
    };
    assert!(
        RustGridClient::new(&context(url))
            .unwrap()
            .issue_model_gateway_token("run-1")
            .is_err()
    );
}

#[test]
fn heartbeat_advertises_configured_capacity() {
    let Some((url, request)) = server(json!({})) else {
        return;
    };
    RustGridClient::new(&context(url))
        .unwrap()
        .heartbeat("worker-1")
        .unwrap();
    let request = request.recv().unwrap();
    assert!(request.starts_with("POST /agent-workers/worker-1/heartbeat HTTP/1.1"));
    assert!(request.contains("\"max_concurrency\":1"));
}

#[test]
fn heartbeat_advertises_verification_starting_point_and_both_approved_gate_capabilities() {
    let Some((url, request)) = server(json!({})) else {
        return;
    };
    let client = RustGridClient::new(&context(url)).unwrap();
    assert!(client.advertises(rustgrid_agent::verification::CAPABILITY));
    assert!(client.advertises(rustgrid_agent::starting_point::CAPABILITY));
    assert!(client.advertises(rustgrid_agent::starting_point::START_COMMIT_CAPABILITY));
    assert!(client.advertises(rustgrid_agent::manifest::QUALITY_GATE_POLICY_CAPABILITY));
    assert!(client.advertises(rustgrid_agent::manifest::LOCAL_GATES_ONLY_COMPLETION_CAPABILITY));
    client.heartbeat("worker-1").unwrap();
    assert!(request.recv().unwrap().contains(
        "\"capabilities\":[\"verification\",\"run_starting_point\",\"run_start_commit\",\"quality_gate_policy\",\"local_gates_only_completion\"]"
    ));

    let Some((url, request)) = server(json!({})) else {
        return;
    };
    let client = RustGridClient::new(&context(url))
        .unwrap()
        .with_capabilities(Vec::new());
    assert!(!client.advertises(rustgrid_agent::verification::CAPABILITY));
    assert!(!client.advertises(rustgrid_agent::starting_point::CAPABILITY));
    assert!(!client.advertises(rustgrid_agent::manifest::QUALITY_GATE_POLICY_CAPABILITY));
    client.heartbeat("worker-1").unwrap();
    assert!(request.recv().unwrap().contains("\"capabilities\":[]"));
}

#[test]
fn recovers_verifications_from_dedicated_worker_namespace() {
    let payload = json!({
        "repository": "acme/widget", "pull_request": 7,
        "head_sha": "0123456789abcdef0123456789abcdef01234567",
        "commands": ["cargo test"], "environment": {"postgres": false}
    });
    let Some((url, request)) = server(json!({"server_time_unix":900, "items": [{
        "verification_id": "job-1", "kind": "verification", "ticket_id": "ticket-1",
        "payload": payload, "lease_expires_at": "2026-12-09T12:10:00Z",
        "lease_expires_at_unix": 1000, "server_time_unix": 900
    }]})) else {
        return;
    };
    let jobs = RustGridClient::new(&context(url))
        .unwrap()
        .running_verifications("worker-1")
        .unwrap();
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].id, "job-1");
    assert_eq!(jobs[0].payload, payload);
    assert!(
        jobs[0]
            .deadline
            .saturating_duration_since(std::time::Instant::now())
            <= Duration::from_secs(98)
    );
    assert!(
        request
            .recv()
            .unwrap()
            .starts_with("GET /agent-workers/worker-1/verifications HTTP/1.1")
    );
}

#[test]
fn claims_verifications_and_requests_job_scoped_checkout_token() {
    let Some((url, request)) = server(json!({
        "verification_id":"job-1", "kind":"verification", "payload":{},
        "lease_expires_at_unix":1000, "server_time_unix":900
    })) else {
        return;
    };
    let job = RustGridClient::new(&context(url))
        .unwrap()
        .claim_verification("worker-1")
        .unwrap()
        .unwrap();
    assert_eq!(job.id, "job-1");
    assert!(
        request
            .recv()
            .unwrap()
            .starts_with("POST /agent-workers/worker-1/verifications/claim HTTP/1.1")
    );
    let Some((url, request)) = server(
        json!({"token":"checkout-only", "repository":"acme/widget", "expires_at":"2026-12-09T13:00:00Z"}),
    ) else {
        return;
    };
    let token = RustGridClient::new(&context(url))
        .unwrap()
        .issue_verification_github_token("worker-1", "job-1")
        .unwrap();
    assert_eq!(token.repository, "acme/widget");
    assert!(
        request
            .recv()
            .unwrap()
            .starts_with("POST /agent-workers/worker-1/verifications/job-1/github-token HTTP/1.1")
    );
}

#[test]
fn rejects_expired_or_misclassified_claims_and_skips_unadvertised_claims() {
    for (kind, expiry) in [("coding", 1000), ("verification", 900)] {
        let Some((url, _request)) = server(
            json!({"verification_id":"job-1", "kind":kind, "payload":{}, "lease_expires_at_unix":expiry, "server_time_unix":900}),
        ) else {
            return;
        };
        assert!(
            RustGridClient::new(&context(url))
                .unwrap()
                .claim_verification("worker-1")
                .is_err()
        );
    }
    let client = RustGridClient::new(&context("http://127.0.0.1:9".into()))
        .unwrap()
        .with_capabilities(vec![]);
    assert!(client.claim_verification("worker-1").unwrap().is_none());
    assert!(client.running_verifications("worker-1").unwrap().is_empty());
}

#[test]
fn reports_verification_results_idempotently() {
    let Some((url, request)) = server(json!({})) else {
        return;
    };
    let result: rustgrid_agent::verification::VerificationResult = serde_json::from_value(json!({
        "head_sha": "0123456789abcdef0123456789abcdef01234567",
        "commands": [{
            "command": "cargo test", "exit_code": null, "duration_ms": 1200,
            "log_sha256": "ab".repeat(32), "log_tail": "test failed"
        }],
        "passed": false,
        "agent_version": "1.17.0",
        "worker_id": "worker-1", "error": "preparation failed"
    }))
    .unwrap();
    RustGridClient::new(&context(url))
        .unwrap()
        .report_verification_result("job-1", &result)
        .unwrap();
    let request = request.recv().unwrap();
    assert!(
        request.starts_with("POST /agent-workers/worker-1/verifications/job-1/result HTTP/1.1")
    );
    assert!(
        header_value(&request, "idempotency-key")
            .is_some_and(|key| key.starts_with("verification-result-job-1-"))
    );
    assert!(request.contains("\"exit_code\":-1"));
    assert!(request.contains("\"passed\":false"));
}

#[test]
fn reports_final_run_token_consumption() {
    let Some((url, request)) = server(json!({})) else {
        return;
    };
    RustGridClient::new(&context(url))
        .unwrap()
        .report_token_consumption(
            "run-1",
            "codex",
            TokenConsumption {
                input_tokens: 100,
                cached_input_tokens: 40,
                output_tokens: 25,
            },
        )
        .unwrap();
    let request = request.recv().unwrap();
    assert!(request.starts_with("PUT /agent-runs/run-1/token-consumption HTTP/1.1"));
    assert!(request.contains("\"provider\":\"codex\""));
    assert!(request.contains("\"input_tokens\":100"));
    assert!(request.contains("\"cached_input_tokens\":40"));
    assert!(request.contains("\"output_tokens\":25"));
    assert!(request.contains("\"total_tokens\":125"));
    assert_eq!(
        header_value(&request, "idempotency-key"),
        Some("token-consumption-run-1")
    );
}

#[test]
fn reports_detailed_run_telemetry_to_the_ingestion_endpoint() {
    let Some((url, request)) = server(json!({
        "accepted": 1, "duplicates": 0, "stale": 0, "latest_sequence": 1
    })) else {
        return;
    };
    let execution_id = Uuid::parse_str("00000000-0000-4000-8000-000000000010").unwrap();
    let batch = TelemetryBatch::new(vec![TelemetryEvent {
        event_id: Uuid::parse_str("00000000-0000-4000-8000-000000000011").unwrap(),
        entity_revision: 1,
        occurred_at: "2026-07-20T12:00:00.000Z".into(),
        event_type: "execution.started".into(),
        payload: TelemetryPayload::Execution {
            execution: ExecutionSnapshot {
                id: execution_id,
                agent_id: None,
                agent_name: Some("Codex".into()),
                role: Some("implementation".into()),
                started_at: "2026-07-20T12:00:00.000Z".into(),
                completed_at: None,
                status: ExecutionStatus::Running,
            },
        },
    }]);
    RustGridClient::new(&context(url))
        .unwrap()
        .report_telemetry_batch("run-1", &batch)
        .unwrap();

    let request = request.recv().unwrap();
    assert!(request.starts_with("POST /agent-runs/run-1/telemetry/batch HTTP/1.1"));
    assert!(request.contains("\"telemetry_version\":\"1.0\""));
    assert!(request.contains("\"type\":\"execution.started\""));
    assert!(request.contains("\"execution\":"));
    assert!(header_value(&request, "idempotency-key").is_some());
}

#[test]
fn replays_the_durable_worker_queue_contract() {
    let Some((url, request)) = server(json!({
      "worker": {"id":"00000000-0000-4000-8000-000000000001","status":"online","max_concurrency":2,"active_runs":1,"available_slots":1},
      "items": [{
        "sequence":7,
        "event_type":"work_claimed",
        "run_id":"00000000-0000-4000-8000-000000000003",
        "project_id":"00000000-0000-4000-8000-000000000004",
        "ticket_id":"00000000-0000-4000-8000-000000000002",
        "worker_id":"00000000-0000-4000-8000-000000000001",
        "data":{},
        "created_at":"2026-07-13T12:00:00Z"
      }],
      "next_sequence": 7
    })) else {
        return;
    };
    let queue = RustGridClient::new(&context(url))
        .unwrap()
        .queue_events("worker-1", 3)
        .unwrap();
    assert_eq!(queue.next_sequence, 7);
    assert_eq!(queue.worker.available_slots, 1);
    assert_eq!(queue.items[0].event_type.as_str(), "work_claimed");
    assert_eq!(
        queue.items[0].run_id.as_deref(),
        Some("00000000-0000-4000-8000-000000000003")
    );
    assert_eq!(
        queue.items[0].project_id.as_deref(),
        Some("00000000-0000-4000-8000-000000000004")
    );
    assert!(
        request
            .recv()
            .unwrap()
            .starts_with("GET /agent-workers/worker-1/queue?after_sequence=3&limit=500 HTTP/1.1")
    );
}

#[test]
fn queue_stream_keepalive_wakes_the_coordinator_without_an_error() {
    let listener = match TcpListener::bind("127.0.0.1:0") {
        Ok(listener) => listener,
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => return,
        Err(error) => panic!("could not bind keepalive contract-test server: {error}"),
    };
    let address = listener.local_addr().unwrap();
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut request = [0u8; 4096];
        let _ = stream.read(&mut request).unwrap();
        let body = ": keepalive\n\n";
        write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        )
        .unwrap();
    });

    let event = RustGridClient::new(&context(format!("http://{address}")))
        .unwrap()
        .wait_for_queue_event("worker-1", 0, Duration::from_secs(1))
        .unwrap();

    server.join().unwrap();
    assert_eq!(event, None);
}

#[test]
fn issues_a_bodyless_github_token_request() {
    let Some((url, request)) = server(json!({
        "token": "ghs_secret", "expires_at": "2026-07-11T12:00:00Z",
        "repository": "RustGrid/example", "permissions": {"contents": "write"}
    })) else {
        return;
    };
    let token = RustGridClient::new(&context(url))
        .unwrap()
        .issue_github_token("run-1")
        .unwrap();
    assert_eq!(token.repository, "RustGrid/example");
    let request = request.recv().unwrap();
    assert!(request.starts_with("POST /agent-runs/run-1/github-token HTTP/1.1"));
    assert!(!request.to_ascii_lowercase().contains("content-length:"));
}

#[test]
fn retries_github_token_gateway_timeouts_with_one_idempotency_key() {
    let Some((url, requests)) = retrying_server(json!({
        "token": "ghs_secret", "expires_at": "2026-07-11T12:00:00Z",
        "repository": "RustGrid/example", "permissions": {"contents": "write"}
    })) else {
        return;
    };
    RustGridClient::new(&context(url))
        .unwrap()
        .issue_github_token("run-1")
        .unwrap();
    let requests = requests.recv().unwrap();
    assert_eq!(requests.len(), 2);
    assert_eq!(
        header_value(&requests[0], "idempotency-key"),
        header_value(&requests[1], "idempotency-key")
    );
    assert!(header_value(&requests[0], "idempotency-key").is_some());
}

#[test]
fn publishes_a_sequenced_progress_event() {
    let Some((url, request)) = server(json!({
        "sequence": 9, "run_id": "run-1", "event_type": "progress",
        "data": {"sequence": 4}, "created_at": "2026-07-11T12:00:00Z"
    })) else {
        return;
    };
    let event = LifecycleEvent::new(
        4,
        RunPhase::Executing,
        "step.codex.running",
        "info",
        "Running",
        None,
    );
    let published = RustGridClient::new(&context(url))
        .unwrap()
        .publish_run_event("run-1", "progress", &event)
        .unwrap();
    assert_eq!(published.sequence, 9);
    let request = request.recv().unwrap();
    assert!(request.starts_with("POST /agent-runs/run-1/events HTTP/1.1"));
    assert!(
        request
            .to_ascii_lowercase()
            .contains("idempotency-key: progress-run-1-4")
    );
    assert!(request.contains("\"event_type\":\"progress\""));
}

#[test]
fn lists_tenant_wide_assigned_runs_for_worker_recovery() {
    let Some((url, request)) = server(json!({
        "items": [{
            "id": "run-1", "ticket_id": "ticket-1", "project_id": "project-1",
            "worker_id": "worker-1", "status": "running", "row_version": 3
        }],
        "page": 1, "size": 100, "total": 1
    })) else {
        return;
    };
    let runs = RustGridClient::new(&context(url))
        .unwrap()
        .active_runs("worker-1")
        .unwrap();
    assert_eq!(runs[0].id, "run-1");
    let request = request.recv().unwrap();
    assert!(
        request.starts_with(
            "GET /agent-workers/worker-1/runs?status=running&page=1&size=100 HTTP/1.1"
        )
    );
}

#[test]
fn rejects_worker_recovery_records_outside_the_bound_worker() {
    let Some((url, _request)) = server(json!({
        "items": [{
            "id": "run-1", "ticket_id": "ticket-1", "project_id": "project-1",
            "worker_id": "different-worker", "status": "running", "row_version": 3
        }],
        "page": 1, "size": 100, "total": 1
    })) else {
        return;
    };

    let error = RustGridClient::new(&context(url))
        .unwrap()
        .active_runs("worker-1")
        .unwrap_err();
    assert!(error.to_string().contains("outside worker worker-1"));
}

#[test]
fn lifecycle_side_effects_use_stable_idempotency_keys() {
    let Some((url, request)) = server(json!({})) else {
        return;
    };
    RustGridClient::new(&context(url))
        .unwrap()
        .create_comment("ticket-1", "progress", "agent-comment-run-1-message")
        .unwrap();
    let request = request.recv().unwrap().to_ascii_lowercase();
    assert!(request.contains("idempotency-key: agent-comment-run-1-message"));

    let Some((url, request)) = server(json!({})) else {
        return;
    };
    RustGridClient::new(&context(url))
        .unwrap()
        .append_step(
            "run-1",
            7,
            "codex",
            rustgrid_agent::lifecycle::StepStatus::Completed,
            "done",
            None,
        )
        .unwrap();
    let request = request.recv().unwrap().to_ascii_lowercase();
    assert!(request.contains("idempotency-key: step-run-1-7-"));

    let Some((url, request)) = server(json!({
        "id": "run-1", "ticket_id": "ticket-1", "row_version": 4
    })) else {
        return;
    };
    RustGridClient::new(&context(url))
        .unwrap()
        .update_run(
            "run-1",
            3,
            rustgrid_agent::lifecycle::AgentRunStatus::Succeeded,
            Some("complete"),
            None,
        )
        .unwrap();
    let request = request.recv().unwrap().to_ascii_lowercase();
    assert!(request.contains("idempotency-key: run-status-run-1-succeeded-3"));
}

#[test]
fn reads_a_linked_tickets_description() {
    let Some((url, request)) = server(json!({
        "id": "5145bdf2-ae11-4696-9195-5037d023f67e",
        "project_key": "AGENT",
        "title": "Show the full ticket",
        "description": "Pull the **description**.",
        "status": "in_progress",
        "priority": "high",
        "type": "task",
        "row_version": 3
    })) else {
        return;
    };
    let ticket = RustGridClient::new(&context(url))
        .unwrap()
        .fetch_ticket_details("5145bdf2-ae11-4696-9195-5037d023f67e")
        .unwrap();
    let request = request.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(request.starts_with("GET /tickets/5145bdf2-ae11-4696-9195-5037d023f67e HTTP/1.1"));
    assert_eq!(ticket.title, "Show the full ticket");
    assert_eq!(
        ticket.description.as_deref(),
        Some("Pull the **description**.")
    );
    assert_eq!(ticket.kind.as_deref(), Some("task"));
}

/// The project of a linked ticket, whose autonomy level decides whether its
/// prompts look for an L1 cycle: `project_id` of `TicketResponse` (RustGrid
/// API 3.37.0; this repository's snapshot predates the field).
#[test]
fn reads_a_linked_tickets_project() {
    let spec: serde_json::Value =
        serde_json::from_str(include_str!("../openapi.current.json")).expect("valid OpenAPI JSON");
    assert!(spec["paths"]["/api/v1/tickets/{id}"]["get"].is_object());
    let Some((url, request)) = server(json!({
        "id": "5145bdf2-ae11-4696-9195-5037d023f67e",
        "project_id": "5d4c3b2a-1f0e-4d9c-8b7a-6f5e4d3c2b1a",
        "title": "Show the full ticket",
        "row_version": 3
    })) else {
        return;
    };
    let project_id = RustGridClient::new(&context(url))
        .unwrap()
        .ticket_project_id("5145bdf2-ae11-4696-9195-5037d023f67e")
        .unwrap();
    let request = request.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(request.starts_with("GET /tickets/5145bdf2-ae11-4696-9195-5037d023f67e HTTP/1.1"));
    assert_eq!(project_id, "5d4c3b2a-1f0e-4d9c-8b7a-6f5e4d3c2b1a");
}

#[test]
fn lists_a_linked_tickets_attachments() {
    let Some((url, request)) = server(json!({
        "items": [{
            "id": "a1", "ticket_id": "t-1", "filename": "shot.png",
            "media_family": "image", "mime": "image/png", "size_bytes": 2048,
            "sha256": "ab", "status": "ready", "virus_status": "clean",
            "variants": [], "can_preview": true
        }]
    })) else {
        return;
    };
    let attachments = RustGridClient::new(&context(url))
        .unwrap()
        .list_ticket_attachments("t-1")
        .unwrap();
    let request = request.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(request.starts_with("GET /tickets/t-1/attachments HTTP/1.1"));
    assert_eq!(attachments.len(), 1);
    assert_eq!(attachments[0].filename, "shot.png");
    assert_eq!(attachments[0].size_bytes, Some(2048));
    assert_eq!(attachments[0].virus_status.as_deref(), Some("clean"));
}

/// The L1 part of RustGrid's OpenAPI document (3.38.0), copied unchanged
/// into `tests/fixtures/rustgrid_l1_openapi.json`.
fn l1_contract() -> serde_json::Value {
    serde_json::from_str(include_str!("fixtures/rustgrid_l1_openapi.json"))
        .expect("the L1 contract fixture is JSON")
}

/// The contract's example of `schema`.
fn l1_example(schema: &str) -> serde_json::Value {
    let example = l1_contract()["components"]["schemas"][schema]["example"].clone();
    assert!(example.is_object(), "{schema} has no example");
    example
}

/// The path template of the contract that `line` (a request line) calls
/// with `method`, when the contract has that operation.
fn l1_operation(line: &str) -> Option<String> {
    let mut parts = line.split_whitespace();
    let method = parts.next()?.to_ascii_lowercase();
    let path = parts.next()?;
    let contract = l1_contract();
    contract["paths"]
        .as_object()?
        .iter()
        .find(|(template, operations)| {
            let template = template.trim_start_matches("/api/v1");
            let wanted: Vec<&str> = template.split('/').collect();
            let given: Vec<&str> = path.split('/').collect();
            operations[&method].is_object()
                && wanted.len() == given.len()
                && wanted
                    .iter()
                    .zip(&given)
                    .all(|(want, got)| want.starts_with('{') || want == got)
        })
        .map(|(template, _)| template.clone())
}

const L1_RUN: &str = "0b5c9d3e-1f2a-4c7b-8e6d-5a4b3c2d1e0f";
const L1_CYCLE: &str = "6f1d1c2a-6a43-4f0e-9a51-2a8f4f7f0b11";

/// The worker's half of an L1 cycle goes to the contract's paths with the
/// worker credential: `context` holds what `rustgrid-agent login` stored
/// (`rgk_test` here), the only credential `RustGridClient` ever sends.
/// RustGrid's handlers for these calls ask for exactly that
/// (`require_worker`, `crates/ticket-http/src/l1_cycles.rs`).
#[test]
fn l1_reports_go_to_the_contracts_paths_with_the_worker_credential() {
    use rustgrid_agent::api::L1Answer;
    type Call = fn(&RustGridClient) -> anyhow::Result<L1Answer>;
    let calls: [(&str, Call); 4] = [
        (
            "/api/v1/agent-runs/{run_id}/l1-cycles/{cycle_id}/action",
            |client| client.report_l1_action(L1_RUN, L1_CYCLE, l1_example("ReportL1ActionRequest")),
        ),
        (
            "/api/v1/agent-runs/{run_id}/l1-cycles/{cycle_id}/result",
            |client| client.report_l1_result(L1_RUN, L1_CYCLE, l1_example("ReportL1ResultRequest")),
        ),
        (
            "/api/v1/agent-runs/{run_id}/l1-cycles/{cycle_id}/clarification",
            |client| {
                client.request_l1_clarification(
                    L1_RUN,
                    L1_CYCLE,
                    "Which of the two failing tests should the comment cover?",
                )
            },
        ),
        (
            "/api/v1/agent-runs/{run_id}/l1-cycles/{cycle_id}/close",
            |client| client.close_l1_cycle(L1_RUN, L1_CYCLE),
        ),
    ];
    for (template, call) in calls {
        let Some((url, request)) = server(l1_example("L1CycleResponse")) else {
            return;
        };
        let answer = call(&RustGridClient::new(&context(url)).unwrap()).unwrap();
        let L1Answer::Cycle(cycle) = answer else {
            panic!("{template}: the contract's example cycle is not a refusal");
        };
        assert_eq!(cycle.id, L1_CYCLE);
        assert_eq!(cycle.state, "returned");
        assert_eq!(cycle.mode, "execute");
        assert_eq!(cycle.termination_reason.as_deref(), Some("completed"));
        let request = request.recv_timeout(Duration::from_secs(5)).unwrap();
        let line = request.lines().next().unwrap();
        assert!(line.starts_with("POST "), "{line}");
        assert_eq!(l1_operation(line).as_deref(), Some(template), "{line}");
        assert_eq!(
            header_value(&request, "authorization"),
            Some("Bearer rgk_test"),
            "{template} is sent with the worker credential"
        );
        let body = request.split("\r\n\r\n").nth(1).unwrap_or_default();
        if template.ends_with("/close") {
            assert!(body.is_empty(), "closing has no body: {body}");
        } else if template.ends_with("/clarification") {
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(body).unwrap(),
                l1_example("RequestL1ClarificationRequest")
            );
        }
    }
}

/// What the worker credential may read, by the contract: the L1 contract
/// text and the cycles of its own run, and the project's autonomy level.
#[test]
fn l1_reads_match_the_contract() {
    let Some((url, request)) = server(l1_example("L1ContractResponse")) else {
        return;
    };
    let contract = RustGridClient::new(&context(url))
        .unwrap()
        .l1_contract(L1_RUN)
        .unwrap();
    assert_eq!(contract.version, "rustgrid.l1.contract.v1");
    assert!(contract.text.starts_with("You perform or recommend"));
    let request = request.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(
        l1_operation(request.lines().next().unwrap()).as_deref(),
        Some("/api/v1/agent-runs/{run_id}/l1-contract")
    );

    let Some((url, request)) = server(json!({"items": [l1_example("L1CycleResponse")]})) else {
        return;
    };
    let cycles = RustGridClient::new(&context(url))
        .unwrap()
        .l1_cycles(L1_RUN)
        .unwrap();
    assert_eq!(cycles.len(), 1);
    assert_eq!(cycles[0].sequence, 1);
    assert_eq!(
        cycles[0].chosen_action_kind.as_deref(),
        Some("ticket_comment")
    );
    let request = request.recv_timeout(Duration::from_secs(5)).unwrap();
    let line = request.lines().next().unwrap();
    assert!(line.starts_with("GET "), "{line}");
    assert_eq!(
        l1_operation(line).as_deref(),
        Some("/api/v1/agent-runs/{run_id}/l1-cycles")
    );

    let Some((url, request)) = server(l1_example("L1CycleResponse")) else {
        return;
    };
    let cycle = RustGridClient::new(&context(url))
        .unwrap()
        .l1_cycle(L1_RUN, L1_CYCLE)
        .unwrap();
    assert_eq!(cycle.id, L1_CYCLE);
    assert_eq!(cycle.action_class.as_deref(), Some("write_ticket"));
    // RustGrid API 3.38.0: the kind the person chose when opening it.
    assert_eq!(cycle.chosen_action_kind.as_deref(), Some("ticket_comment"));
    let request = request.recv_timeout(Duration::from_secs(5)).unwrap();
    let line = request.lines().next().unwrap();
    assert!(line.starts_with("GET "), "{line}");
    assert_eq!(
        l1_operation(line).as_deref(),
        Some("/api/v1/agent-runs/{run_id}/l1-cycles/{cycle_id}")
    );
    assert_eq!(
        header_value(&request, "authorization"),
        Some("Bearer rgk_test")
    );

    // The confirmation a held action waits for is read, never decided.
    let Some((url, request)) = server(l1_example("L1ConfirmationResponse")) else {
        return;
    };
    let confirmation = RustGridClient::new(&context(url))
        .unwrap()
        .l1_confirmation(L1_RUN, L1_CYCLE)
        .unwrap();
    assert_eq!(confirmation.permission, "comments:create");
    assert_eq!(confirmation.action_kind, "ticket_comment");
    assert_eq!(confirmation.decision, None);
    let request = request.recv_timeout(Duration::from_secs(5)).unwrap();
    let line = request.lines().next().unwrap();
    assert!(line.starts_with("GET "), "{line}");
    assert_eq!(
        l1_operation(line).as_deref(),
        Some("/api/v1/agent-runs/{run_id}/l1-cycles/{cycle_id}/confirmation")
    );

    let Some((url, request)) = server(l1_example("ProjectAutonomyResponse")) else {
        return;
    };
    let autonomy = RustGridClient::new(&context(url))
        .unwrap()
        .project_autonomy("5d4c3b2a-1f0e-4d9c-8b7a-6f5e4d3c2b1a")
        .unwrap();
    assert_eq!(autonomy.autonomy_level, "l1");
    let request = request.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(
        l1_operation(request.lines().next().unwrap()).as_deref(),
        Some("/api/v1/projects/{project_id}/autonomy")
    );
}

/// RustGrid API 3.38.0: the person may choose the action's kind when
/// opening a cycle, every cycle returns it as `chosen_action_kind`, and the
/// worker must declare exactly that kind (409 `l1_action_kind_mismatch`).
#[test]
fn the_contract_has_the_worker_declare_the_kind_the_person_chose() {
    let contract = l1_contract();
    let schemas = &contract["components"]["schemas"];
    assert_eq!(
        schemas["L1CycleResponse"]["properties"]["chosen_action_kind"]["type"],
        json!(["string", "null"])
    );
    assert!(schemas["OpenL1CycleRequest"]["properties"]["action_kind"].is_object());
    let action =
        &contract["paths"]["/api/v1/agent-runs/{run_id}/l1-cycles/{cycle_id}/action"]["post"];
    assert!(
        action["responses"]["409"]["description"]
            .as_str()
            .unwrap()
            .contains("l1_action_kind_mismatch")
    );
}

/// The contract leaves opening a cycle, and confirming or declining its
/// action, to a person's signed-in session. `rustgrid-agent` holds a worker
/// credential and a personal API key, and the contract refuses both, so the
/// client has no call for any of them.
#[test]
fn the_contract_keeps_opening_and_confirming_a_cycle_for_a_person() {
    let contract = l1_contract();
    let paths = &contract["paths"];
    let open = &paths["/api/v1/agent-runs/{run_id}/l1-cycles"]["post"];
    assert!(
        open["description"]
            .as_str()
            .unwrap()
            .contains("Only a person's session can instruct: API keys and worker credentials get 403 `l1_person_required`")
    );
    for operation in ["confirm", "decline"] {
        let decide = &paths
            [format!("/api/v1/agent-runs/{{run_id}}/l1-cycles/{{cycle_id}}/{operation}")]["post"];
        assert!(
            decide["responses"]["403"]["description"]
                .as_str()
                .unwrap()
                .contains("l1_person_required"),
            "{operation}"
        );
    }
    for operation in ["action", "result", "clarification", "close"] {
        let report = &paths
            [format!("/api/v1/agent-runs/{{run_id}}/l1-cycles/{{cycle_id}}/{operation}")]["post"];
        assert!(
            report["description"]
                .as_str()
                .unwrap()
                .contains("Requires the run's worker credential"),
            "{operation}"
        );
    }
}
