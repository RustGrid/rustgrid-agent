use std::{
    fs,
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    path::Path,
    process::Command,
    thread,
};

fn write_worker_credential_sidecar(config: &Path, worker_id: &str, api_key: &str) {
    let name = config
        .file_name()
        .and_then(|name| name.to_str())
        .expect("config should have a UTF-8 filename");
    let sidecar = config.with_file_name(format!("{name}.credentials"));
    fs::write(
        sidecar,
        serde_json::json!({"worker_id": worker_id, "api_key": api_key}).to_string(),
    )
    .expect("worker credential sidecar should be written");
}

#[test]
fn version_reports_package_name_and_version() {
    let output = Command::new(env!("CARGO_BIN_EXE_rustgrid-agent"))
        .arg("--version")
        .output()
        .expect("rustgrid-agent should run");

    assert!(output.status.success());
    assert_eq!(
        String::from_utf8(output.stdout).expect("version output should be UTF-8"),
        format!("rustgrid-agent {}\n", env!("CARGO_PKG_VERSION"))
    );
    assert!(output.stderr.is_empty());
}

#[test]
fn removed_github_actions_commands_are_rejected() {
    for command in ["execute", "report-emergency-failure"] {
        let output = Command::new(env!("CARGO_BIN_EXE_rustgrid-agent"))
            .args([command, "--help"])
            .output()
            .expect("rustgrid-agent should run");
        assert!(
            !output.status.success(),
            "{command} should not be a command"
        );
    }
}

#[test]
fn setup_writes_a_host_sized_production_configuration() {
    let directory = tempfile::tempdir().expect("temporary directory should be created");
    let config = directory.path().join("config.json");
    let output = Command::new(env!("CARGO_BIN_EXE_rustgrid-agent"))
        .env("RUSTGRID_AGENT_CONFIG", &config)
        .args(["setup", "--max-concurrency", "1"])
        .output()
        .expect("rustgrid-agent setup should run");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains(config.to_str().unwrap()));

    let stored: serde_json::Value = serde_json::from_slice(&fs::read(&config).unwrap()).unwrap();
    assert_eq!(stored["max_concurrency"], 1);
    assert_eq!(stored["executor"]["kind"], "docker_sandbox");
    assert!(stored["executor"]["cpus"].as_u64().unwrap() >= 1);
    assert!(
        stored["executor"]["memory"]
            .as_str()
            .unwrap()
            .ends_with('m')
    );
    assert!(stored["executor"]["capacity_cpus"].as_u64().unwrap() >= 1);
    assert!(
        stored["executor"]["capacity_memory"]
            .as_str()
            .unwrap()
            .ends_with('m')
    );
    uuid::Uuid::parse_str(stored["installation_id"].as_str().unwrap()).unwrap();
}

#[test]
fn setup_imports_existing_login_metadata_into_the_stable_config() {
    let directory = tempfile::tempdir().expect("temporary directory should be created");
    let stable = directory.path().join("stable.json");
    fs::write(
        directory.path().join(".rustgrid-agent.json"),
        r#"{
          "installation_id":"00000000-0000-4000-8000-000000000010",
          "worker_id":"00000000-0000-4000-8000-000000000001",
          "tenant_id":"00000000-0000-4000-8000-000000000002",
          "worker_name":"existing-worker",
          "max_concurrency":1,
          "executor":{"kind":"docker_sandbox"}
        }"#,
    )
    .unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_rustgrid-agent"))
        .current_dir(directory.path())
        .env("RUSTGRID_AGENT_CONFIG", &stable)
        .args(["setup", "--max-concurrency", "1"])
        .output()
        .expect("rustgrid-agent setup should run");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains("Imported existing"));
    let stored: serde_json::Value = serde_json::from_slice(&fs::read(&stable).unwrap()).unwrap();
    assert_eq!(
        stored["installation_id"],
        "00000000-0000-4000-8000-000000000010"
    );
    assert_eq!(stored["worker_id"], "00000000-0000-4000-8000-000000000001");
    assert_eq!(stored["worker_name"], "existing-worker");
}

#[test]
fn login_and_logout_complete_the_device_credential_lifecycle() {
    let directory = tempfile::tempdir().expect("temporary directory should be created");
    let config = directory.path().join("agent.json");
    let listener = match TcpListener::bind("127.0.0.1:0") {
        Ok(listener) => listener,
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => return,
        Err(error) => panic!("device login server should bind: {error}"),
    };
    let address = listener.local_addr().unwrap();
    let verification_uri = format!("http://{address}/device");
    let start_response = format!(
        r#"{{"device_code":"abcdefghijklmnopqrstuvwxyz0123456789ABCDEFG","user_code":"ABCD-EFGH","verification_uri":"{verification_uri}","verification_uri_complete":"{verification_uri}?code=ABCD-EFGH","expires_in":30,"interval":1}}"#
    );
    let server = thread::spawn(move || {
        for (expected_path, body) in [
            ("/api/v1/agent-workers/device-authorizations ", start_response),
            (
                "/api/v1/agent-workers/device-authorizations/token ",
                r#"{"access_token":"test-worker-credential-00000000000000000000000000000000","token_type":"Bearer","expires_in":2592000,"worker":{"id":"00000000-0000-4000-8000-000000000001","name":"test-worker","tenant_id":"00000000-0000-4000-8000-000000000002"},"instance":{"url":"http://127.0.0.1/device"},"scopes":["agents:workers:heartbeat"]}"#.into(),
            ),
            (
                "/api/v1/agent-workers/00000000-0000-4000-8000-000000000001/credentials/current/revoke ",
                r#"{"revoked":true}"#.into(),
            ),
        ] {
            let (mut stream, _) = listener.accept().unwrap();
            let request = read_http_request(&mut stream);
            assert!(request.starts_with(&format!("POST {expected_path}")), "{request}");
            if expected_path.contains("device-authorizations/token") {
                assert!(request.contains("\"client_id\":\"rustgrid-agent\""));
            }
            if expected_path.contains("credentials/current/revoke") {
                assert!(request.contains("authorization: Bearer test-worker-credential-"));
            }
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            )
            .unwrap();
        }
    });

    let output = Command::new(env!("CARGO_BIN_EXE_rustgrid-agent"))
        .current_dir(directory.path())
        .env("RUSTGRID_API_URL", format!("http://{address}"))
        .env("RUSTGRID_CREDENTIAL_STORE", "file")
        .env(
            "RUSTGRID_CREDENTIALS_DIR",
            directory.path().join("credentials"),
        )
        .args([
            "--config",
            config.to_str().unwrap(),
            "login",
            "--no-browser",
        ])
        .output()
        .expect("rustgrid-agent login should run");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("ABCD-EFGH"));
    assert!(!stdout.contains("test-worker-credential-"));
    assert!(!directory.path().join("agent.json.credentials").exists());
    let stored_config: serde_json::Value =
        serde_json::from_slice(&fs::read(&config).unwrap()).unwrap();
    assert_eq!(
        stored_config["worker_id"],
        "00000000-0000-4000-8000-000000000001"
    );
    assert_eq!(
        stored_config["tenant_id"],
        "00000000-0000-4000-8000-000000000002"
    );
    assert_eq!(stored_config["max_concurrency"], 1);
    assert_eq!(stored_config["executor"]["kind"], "docker_sandbox");
    assert!(
        stored_config["credential_expires_at_unix"]
            .as_u64()
            .unwrap()
            > 0
    );
    assert!(stored_config.get("api_key").is_none());
    let credential_files = fs::read_dir(directory.path().join("credentials"))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(credential_files.len(), 1);

    let logout = Command::new(env!("CARGO_BIN_EXE_rustgrid-agent"))
        .current_dir(directory.path())
        .env("RUSTGRID_API_URL", format!("http://{address}"))
        .env("RUSTGRID_CREDENTIAL_STORE", "file")
        .env(
            "RUSTGRID_CREDENTIALS_DIR",
            directory.path().join("credentials"),
        )
        .args(["--config", config.to_str().unwrap(), "logout"])
        .output()
        .expect("rustgrid-agent logout should run");
    server.join().unwrap();
    assert!(
        logout.status.success(),
        "{}",
        String::from_utf8_lossy(&logout.stderr)
    );
    assert!(String::from_utf8_lossy(&logout.stdout).contains("credential revoked"));
    assert_eq!(
        fs::read_dir(directory.path().join("credentials"))
            .unwrap()
            .count(),
        0
    );
    let logged_out_config: serde_json::Value =
        serde_json::from_slice(&fs::read(&config).unwrap()).unwrap();
    assert!(logged_out_config["credential_expires_at_unix"].is_null());
    assert!(logged_out_config["worker_id"].is_null());
    assert!(logged_out_config.get("api_key").is_none());
}

fn read_http_request(stream: &mut TcpStream) -> String {
    let mut request = Vec::new();
    loop {
        let mut chunk = [0_u8; 4096];
        let count = stream.read(&mut chunk).unwrap();
        if count == 0 {
            break;
        }
        request.extend_from_slice(&chunk[..count]);
        let Some(header_end) = request.windows(4).position(|window| window == b"\r\n\r\n") else {
            continue;
        };
        let headers = String::from_utf8_lossy(&request[..header_end]);
        let content_length = headers
            .lines()
            .find_map(|line| {
                line.to_ascii_lowercase()
                    .strip_prefix("content-length: ")
                    .map(str::to_owned)
            })
            .and_then(|value| value.parse::<usize>().ok())
            .unwrap_or_default();
        if request.len() >= header_end + 4 + content_length {
            break;
        }
    }
    String::from_utf8(request).unwrap()
}

#[test]
fn login_reports_an_incompatible_server_without_falling_back_to_registration() {
    let directory = tempfile::tempdir().expect("temporary directory should be created");
    let config = directory.path().join("agent.json");
    fs::write(&config, r#"{"max_concurrency":1}"#).expect("configuration should be written");
    let listener = match TcpListener::bind("127.0.0.1:0") {
        Ok(listener) => listener,
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => return,
        Err(error) => panic!("compatibility server should bind: {error}"),
    };
    let address = listener.local_addr().unwrap();
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut request = [0u8; 4096];
        let _ = stream.read(&mut request).unwrap();
        let body = r#"{"error":"not_found"}"#;
        write!(
            stream,
            "HTTP/1.1 404 Not Found\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        )
        .unwrap();
    });
    let output = Command::new(env!("CARGO_BIN_EXE_rustgrid-agent"))
        .current_dir(directory.path())
        .env("RUSTGRID_API_URL", format!("http://{address}"))
        .env("RUSTGRID_CREDENTIAL_STORE", "file")
        .env(
            "RUSTGRID_CREDENTIALS_DIR",
            directory.path().join("credentials"),
        )
        .args([
            "--config",
            config.to_str().unwrap(),
            "login",
            "--no-browser",
        ])
        .output()
        .expect("rustgrid-agent login should run");
    server.join().unwrap();
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr)
            .contains("does not support worker device authentication")
    );
}

/// A fake `sbx` whose Claude Code sandboxes report `claude_version`. It logs
/// every invocation to `sbx.log` next to itself.
#[cfg(unix)]
fn fake_sbx(directory: &Path, claude_version: &str) -> std::ffi::OsString {
    use std::os::unix::fs::PermissionsExt;
    let bin = directory.join("bin");
    fs::create_dir_all(&bin).unwrap();
    let script = bin.join("sbx");
    let log = bin.join("sbx.log");
    fs::write(
        &script,
        format!(
            r#"#!/bin/sh
echo "$*" >> '{log}'
case "$1" in
  version) echo "sbx version 0.40.0" ;;
  ls) echo "[]" ;;
  policy) echo "network allow example.com" ;;
  exec) echo "{claude_version} (Claude Code)" ;;
esac
exit 0
"#,
            log = log.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    let mut path = std::ffi::OsString::from(&bin);
    path.push(":");
    path.push(std::env::var_os("PATH").unwrap_or_default());
    path
}

#[cfg(unix)]
fn setup_with_fake_sbx(
    config: &Path,
    path: &std::ffi::OsStr,
    args: &[&str],
) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_rustgrid-agent"))
        .env("RUSTGRID_AGENT_CONFIG", config)
        .env("PATH", path)
        .args(["setup", "--max-concurrency", "1"])
        .args(args)
        .output()
        .expect("rustgrid-agent setup should run")
}

#[cfg(unix)]
fn status_json(config: &Path, path: &std::ffi::OsStr) -> serde_json::Value {
    let output = Command::new(env!("CARGO_BIN_EXE_rustgrid-agent"))
        .current_dir(config.parent().unwrap())
        .env("PATH", path)
        .env("RUSTGRID_CREDENTIAL_STORE", "file")
        .env(
            "RUSTGRID_CREDENTIALS_DIR",
            config.with_file_name("credentials"),
        )
        .args(["--config", config.to_str().unwrap(), "status", "--json"])
        .output()
        .expect("rustgrid-agent status should run");
    serde_json::from_slice(&output.stdout).expect("status should emit JSON")
}

#[cfg(unix)]
#[test]
fn setup_with_claude_validates_the_template_and_status_reports_ready() {
    let directory = tempfile::tempdir().unwrap();
    let config = directory.path().join("config.json");
    let path = fake_sbx(directory.path(), "2.1.306");

    let output = setup_with_fake_sbx(&config, &path, &["--claude"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stored: serde_json::Value = serde_json::from_slice(&fs::read(&config).unwrap()).unwrap();
    let template = stored["executor"]["claude_template"].as_str().unwrap();
    assert!(template.contains("@sha256:"), "{template}");
    assert_eq!(stored["executor"]["claude_version"], "2.1.306");
    let log = fs::read_to_string(directory.path().join("bin/sbx.log")).unwrap();
    assert!(log.contains(&format!("--template {template}")), "{log}");
    assert!(log.contains("claude --version"), "{log}");
    assert!(log.contains("rm --force rgsetup-claude-"), "{log}");

    let status = status_json(&config, &path);
    assert_eq!(status["claude_code_ready"], true, "{status}");
    assert!(status["claude_code_fix"].is_null());

    // Rerunning setup keeps the validated pins without checking them again.
    let output = setup_with_fake_sbx(&config, &path, &[]);
    assert!(output.status.success());
    let rerun: serde_json::Value = serde_json::from_slice(&fs::read(&config).unwrap()).unwrap();
    assert_eq!(rerun["executor"]["claude_template"], template);
    assert_eq!(rerun["executor"]["claude_version"], "2.1.306");
}

#[cfg(unix)]
#[test]
fn setup_without_claude_leaves_it_unset_and_status_names_the_fix() {
    let directory = tempfile::tempdir().unwrap();
    let config = directory.path().join("config.json");
    let path = fake_sbx(directory.path(), "2.1.306");

    let output = setup_with_fake_sbx(&config, &path, &["--no-claude"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stored: serde_json::Value = serde_json::from_slice(&fs::read(&config).unwrap()).unwrap();
    assert!(stored["executor"].get("claude_template").is_none());
    assert!(stored["executor"].get("claude_version").is_none());
    let log = fs::read_to_string(directory.path().join("bin/sbx.log")).unwrap_or_default();
    assert!(!log.contains("create"), "{log}");

    let status = status_json(&config, &path);
    assert_eq!(status["claude_code_ready"], false, "{status}");
    assert!(
        status["claude_code_error"]
            .as_str()
            .unwrap()
            .contains("executor.claude_template")
    );
    assert_eq!(
        status["claude_code_fix"],
        format!(
            "rustgrid-agent setup --claude --max-concurrency 1 --config {}",
            config.display()
        )
    );
}

#[cfg(unix)]
#[test]
fn setup_does_not_write_a_claude_template_that_fails_validation() {
    let directory = tempfile::tempdir().unwrap();
    let config = directory.path().join("config.json");
    let path = fake_sbx(directory.path(), "2.1.200");

    let output = setup_with_fake_sbx(&config, &path, &["--claude"]);
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("Claude Code was not configured"),
        "{stderr}"
    );
    assert!(stderr.contains("2.1.200 (Claude Code)"), "{stderr}");
    assert!(stderr.contains("rustgrid-agent setup --claude"), "{stderr}");
    let stored: serde_json::Value = serde_json::from_slice(&fs::read(&config).unwrap()).unwrap();
    assert_eq!(stored["executor"]["kind"], "docker_sandbox");
    assert!(stored["executor"].get("claude_template").is_none());
    assert!(stored["executor"].get("claude_version").is_none());
    let log = fs::read_to_string(directory.path().join("bin/sbx.log")).unwrap();
    assert!(log.contains("rm --force rgsetup-claude-"), "{log}");
}

#[test]
fn status_ignores_legacy_worker_environment_credentials() {
    let directory = tempfile::tempdir().expect("temporary directory should be created");
    let config = directory.path().join("agent.json");
    fs::write(&config, r#"{"max_concurrency":1}"#).expect("configuration should be written");
    write_worker_credential_sidecar(&config, "00000000-0000-4000-8000-000000000001", "test-key");
    let listener = match TcpListener::bind("127.0.0.1:0") {
        Ok(listener) => listener,
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => return,
        Err(error) => panic!("health server should bind: {error}"),
    };
    let address = listener.local_addr().unwrap();
    let server = thread::spawn(move || {
        let body = r#"{"items":[{"id":"00000000-0000-4000-8000-000000000001","name":"test-worker","status":"online","last_seen_at":"2026-07-18T12:00:00Z","agent_version":"0.1.0"}]}"#;
        let (mut stream, _) = listener.accept().unwrap();
        let mut request = [0u8; 4096];
        let _ = stream.read(&mut request).unwrap();
        write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        )
        .unwrap();
    });
    let output = Command::new(env!("CARGO_BIN_EXE_rustgrid-agent"))
        .current_dir(directory.path())
        .env("RUSTGRID_WORKER_API_KEY", "stale-environment-key")
        .env("RUSTGRID_WORKER_ID", "00000000-0000-4000-8000-000000000009")
        .env("RUSTGRID_API_URL", format!("http://{address}"))
        .env("RUSTGRID_CREDENTIAL_STORE", "file")
        .env(
            "RUSTGRID_CREDENTIALS_DIR",
            directory.path().join("credentials"),
        )
        .args(["--config", config.to_str().unwrap(), "status", "--json"])
        .output()
        .expect("rustgrid-agent status should run");
    server.join().unwrap();
    assert!(!output.status.success());
    let value: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("status should emit JSON");
    assert_eq!(value["schema_version"], 1);
    assert_eq!(value["agent_version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(value["healthy"], false);
    assert_eq!(value["max_concurrency"], 1);
    assert_eq!(value["executor"], "local");
    assert_eq!(value["executor_ready"], true);
    assert_eq!(value["production_safe_concurrency"], true);
    assert_eq!(value["rustgrid_reachable"], true);
    assert_eq!(value["scope"], "tenant");
    assert_eq!(value["credential_expired"], false);
    assert_eq!(value["worker_id"], "00000000-0000-4000-8000-000000000001");
    assert_eq!(value["credential_source"], "private_file_fallback");
    assert!(value.get("credential_expires_at_unix").is_some());
}

#[test]
fn serve_fails_closed_with_local_executor() {
    let directory = tempfile::tempdir().expect("temporary directory should be created");
    let config = directory.path().join("agent.json");
    fs::write(&config, r#"{"max_concurrency":1}"#).expect("configuration should be written");
    let output = Command::new(env!("CARGO_BIN_EXE_rustgrid-agent"))
        .current_dir(directory.path())
        .args(["--config", config.to_str().unwrap(), "serve"])
        .output()
        .expect("rustgrid-agent serve should run");
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("executor.kind=docker_sandbox"));
}

#[test]
fn local_executor_rejects_shared_process_concurrency() {
    let directory = tempfile::tempdir().expect("temporary directory should be created");
    let config = directory.path().join("agent.json");
    std::fs::write(&config, r#"{"max_concurrency":2}"#).expect("configuration should be written");
    let output = Command::new(env!("CARGO_BIN_EXE_rustgrid-agent"))
        .current_dir(directory.path())
        .args(["--config", config.to_str().unwrap(), "serve"])
        .output()
        .expect("rustgrid-agent serve should run");
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr)
            .contains("local executor requires max_concurrency=1")
    );
}

#[test]
fn watch_once_fails_closed_with_multiple_run_capacity() {
    let directory = tempfile::tempdir().expect("temporary directory should be created");
    let config = directory.path().join("agent.json");
    fs::write(&config, r#"{"max_concurrency":2}"#).expect("configuration should be written");
    let output = Command::new(env!("CARGO_BIN_EXE_rustgrid-agent"))
        .current_dir(directory.path())
        .args(["--config", config.to_str().unwrap(), "watch", "--once"])
        .output()
        .expect("rustgrid-agent watch should run");
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("max_concurrency=1"));
}

#[test]
fn api_calls_use_the_stored_personal_key_without_printing_it() {
    let directory = tempfile::tempdir().expect("temporary directory should be created");
    let config = directory.path().join("agent.json");
    let credentials = directory.path().join("credentials");
    let listener = match TcpListener::bind("127.0.0.1:0") {
        Ok(listener) => listener,
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => return,
        Err(error) => panic!("API server should bind: {error}"),
    };
    let address = listener.local_addr().unwrap();
    // Not credential-shaped, so the repository's secret scan stays clean; the
    // test checks the key is never echoed, not that it is redacted.
    let key = "test-personal-api-key";
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let request = read_http_request(&mut stream);
        let body = r#"{"key":"ADD-1","title":"Ship it"}"#;
        write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        )
        .unwrap();
        request
    });
    let agent = |args: &[&str], stdin: Option<&str>| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_rustgrid-agent"));
        command
            .current_dir(directory.path())
            .env("RUSTGRID_API_URL", format!("http://{address}"))
            .env("RUSTGRID_CREDENTIAL_STORE", "file")
            .env("RUSTGRID_CREDENTIALS_DIR", &credentials)
            .arg("--config")
            .arg(&config)
            .args(args)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        let mut child = command.spawn().expect("rustgrid-agent should run");
        child
            .stdin
            .take()
            .unwrap()
            .write_all(stdin.unwrap_or_default().as_bytes())
            .unwrap();
        child.wait_with_output().unwrap()
    };

    let missing = agent(&["api", "GET", "/tickets/ADD-1"], None);
    assert!(!missing.status.success());
    assert!(String::from_utf8_lossy(&missing.stderr).contains("rustgrid-agent api-key set"));

    let set = agent(&["api-key", "set"], Some(&format!("{key}\n")));
    assert!(
        set.status.success(),
        "{}",
        String::from_utf8_lossy(&set.stderr)
    );
    assert!(!String::from_utf8_lossy(&set.stdout).contains(key));

    let status = agent(&["api-key", "status"], None);
    assert!(String::from_utf8_lossy(&status.stdout).contains("is stored"));
    assert!(!String::from_utf8_lossy(&status.stdout).contains(key));

    let call = agent(&["api", "GET", "/tickets/ADD-1"], None);
    let request = server.join().unwrap();
    assert!(
        call.status.success(),
        "{}",
        String::from_utf8_lossy(&call.stderr)
    );
    assert!(
        request.starts_with("GET /api/v1/tickets/ADD-1 "),
        "{request}"
    );
    assert!(request.contains(&format!("authorization: Bearer {key}")));
    let stdout = String::from_utf8_lossy(&call.stdout);
    assert!(stdout.contains("\"title\": \"Ship it\""));
    assert!(!stdout.contains(key) && !String::from_utf8_lossy(&call.stderr).contains(key));

    let refused = agent(&["api", "GET", "https://elsewhere.example/steal"], None);
    assert!(!refused.status.success());

    let remove = agent(&["api-key", "remove"], None);
    assert!(remove.status.success());
    let status = agent(&["api-key", "status"], None);
    assert!(String::from_utf8_lossy(&status.stdout).contains("No RustGrid API key"));
}

/// `--json` sends the body given on the command line, with no file and no
/// pipe, and is refused beside `--input` or when it is not JSON.
#[test]
fn api_sends_an_inline_json_body() {
    let directory = tempfile::tempdir().expect("temporary directory should be created");
    let config = directory.path().join("agent.json");
    let credentials = directory.path().join("credentials");
    let listener = match TcpListener::bind("127.0.0.1:0") {
        Ok(listener) => listener,
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => return,
        Err(error) => panic!("API server should bind: {error}"),
    };
    let address = listener.local_addr().unwrap();
    let key = "test-personal-api-key";
    fs::write(directory.path().join("body.json"), r#"{"body":"file"}"#).unwrap();
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let request = read_http_request(&mut stream);
        let body = r#"{"id":"c-1"}"#;
        write!(
            stream,
            "HTTP/1.1 201 Created\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .unwrap();
        // Nothing else arrives: the refused calls send nothing.
        listener.set_nonblocking(true).unwrap();
        thread::sleep(std::time::Duration::from_millis(200));
        assert!(listener.accept().is_err(), "a refused call was sent");
        request
    });
    let agent = |args: &[&str], stdin: Option<&str>| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_rustgrid-agent"));
        command
            .current_dir(directory.path())
            .env("RUSTGRID_API_URL", format!("http://{address}"))
            .env("RUSTGRID_CREDENTIAL_STORE", "file")
            .env("RUSTGRID_CREDENTIALS_DIR", &credentials)
            .arg("--config")
            .arg(&config)
            .args(args)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        let mut child = command.spawn().expect("rustgrid-agent should run");
        child
            .stdin
            .take()
            .unwrap()
            .write_all(stdin.unwrap_or_default().as_bytes())
            .unwrap();
        child.wait_with_output().unwrap()
    };
    let set = agent(&["api-key", "set"], Some(&format!("{key}\n")));
    assert!(
        set.status.success(),
        "{}",
        String::from_utf8_lossy(&set.stderr)
    );

    let comment = r#"{"body":"It's `done`: $(not run)\nline two"}"#;
    let both = agent(
        &[
            "api",
            "POST",
            "/tickets/t-1/comments",
            "--json",
            comment,
            "--input",
            "body.json",
        ],
        None,
    );
    assert!(!both.status.success());
    assert!(
        String::from_utf8_lossy(&both.stderr).contains("cannot be used with"),
        "{}",
        String::from_utf8_lossy(&both.stderr)
    );
    let malformed = agent(
        &["api", "POST", "/tickets/t-1/comments", "--json", "done"],
        None,
    );
    assert!(!malformed.status.success());
    assert!(
        String::from_utf8_lossy(&malformed.stderr).contains("the --json request body must be JSON")
    );

    let posted = agent(
        &["api", "POST", "/tickets/t-1/comments", "--json", comment],
        None,
    );
    assert!(
        posted.status.success(),
        "{}",
        String::from_utf8_lossy(&posted.stderr)
    );
    assert!(String::from_utf8_lossy(&posted.stdout).contains("\"id\": \"c-1\""));
    let request = server.join().unwrap();
    assert!(
        request.starts_with("POST /api/v1/tickets/t-1/comments "),
        "{request}"
    );
    assert!(request.contains("idempotency-key: "), "{request}");
    let sent: serde_json::Value =
        serde_json::from_str(request.split("\r\n\r\n").nth(1).unwrap()).unwrap();
    assert_eq!(
        sent,
        serde_json::json!({"body": "It's `done`: $(not run)\nline two"})
    );
}

#[test]
fn api_updates_send_if_match_and_report_conflicts() {
    let directory = tempfile::tempdir().expect("temporary directory should be created");
    let config = directory.path().join("agent.json");
    let credentials = directory.path().join("credentials");
    let listener = match TcpListener::bind("127.0.0.1:0") {
        Ok(listener) => listener,
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => return,
        Err(error) => panic!("API server should bind: {error}"),
    };
    let address = listener.local_addr().unwrap();
    let key = "test-personal-api-key";
    fs::write(
        directory.path().join("body.json"),
        r#"{"assignee_id":"me"}"#,
    )
    .unwrap();
    let server = thread::spawn(move || {
        let replies = [
            ("200 OK", Some("\"ticket:t-1:7\""), r#"{"id":"t-1"}"#),
            (
                "200 OK",
                Some("\"ticket:t-1:8\""),
                r#"{"id":"t-1","assignee_id":"me"}"#,
            ),
            (
                "412 Precondition Failed",
                None,
                r#"{"code":"precondition_failed"}"#,
            ),
        ];
        let mut requests = Vec::new();
        for (status, etag, body) in replies {
            let (mut stream, _) = listener.accept().unwrap();
            requests.push(read_http_request(&mut stream));
            let etag = etag
                .map(|etag| format!("ETag: {etag}\r\n"))
                .unwrap_or_default();
            write!(
                stream,
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\n{etag}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        }
        requests
    });
    let agent = |args: &[&str], stdin: Option<&str>| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_rustgrid-agent"));
        command
            .current_dir(directory.path())
            .env("RUSTGRID_API_URL", format!("http://{address}"))
            .env("RUSTGRID_CREDENTIAL_STORE", "file")
            .env("RUSTGRID_CREDENTIALS_DIR", &credentials)
            .arg("--config")
            .arg(&config)
            .args(args)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        let mut child = command.spawn().expect("rustgrid-agent should run");
        child
            .stdin
            .take()
            .unwrap()
            .write_all(stdin.unwrap_or_default().as_bytes())
            .unwrap();
        child.wait_with_output().unwrap()
    };

    let set = agent(&["api-key", "set"], Some(&format!("{key}\n")));
    assert!(
        set.status.success(),
        "{}",
        String::from_utf8_lossy(&set.stderr)
    );

    let both = agent(
        &[
            "api",
            "PATCH",
            "/tickets/t-1",
            "--if-match",
            "\"ticket:t-1:1\"",
            "--if-match-from",
            "/tickets/t-1",
        ],
        None,
    );
    assert!(!both.status.success());

    let assign = agent(
        &[
            "api",
            "POST",
            "/tickets/t-1/assign",
            "--input",
            "body.json",
            "--if-match-from",
            "/tickets/t-1",
            "--show-etag",
        ],
        None,
    );
    assert!(
        assign.status.success(),
        "{}",
        String::from_utf8_lossy(&assign.stderr)
    );
    assert!(String::from_utf8_lossy(&assign.stdout).contains("\"assignee_id\": \"me\""));
    assert!(String::from_utf8_lossy(&assign.stderr).contains("ETag: \"ticket:t-1:8\""));

    let stale = agent(
        &[
            "api",
            "PATCH",
            "/tickets/t-1",
            "--input",
            "body.json",
            "--if-match",
            "\"ticket:t-1:7\"",
        ],
        None,
    );
    assert!(!stale.status.success());
    let stderr = String::from_utf8_lossy(&stale.stderr);
    assert!(stderr.contains("conflict:"), "{stderr}");
    assert!(stderr.contains("Re-read it"), "{stderr}");
    assert!(!stderr.contains(key));

    let requests = server.join().unwrap();
    assert!(
        requests[0].starts_with("GET /api/v1/tickets/t-1 "),
        "{}",
        requests[0]
    );
    assert!(!requests[0].to_ascii_lowercase().contains("if-match"));
    assert!(
        requests[1].starts_with("POST /api/v1/tickets/t-1/assign "),
        "{}",
        requests[1]
    );
    assert!(
        requests[1].contains("if-match: \"ticket:t-1:7\"\r\n"),
        "{}",
        requests[1]
    );
    assert!(requests[1].contains(r#"{"assignee_id":"me"}"#));
    assert!(requests[2].starts_with("PATCH /api/v1/tickets/t-1 "));
    assert!(
        requests[2].contains("if-match: \"ticket:t-1:7\"\r\n"),
        "{}",
        requests[2]
    );
}

#[cfg(unix)]
fn git(cwd: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .args(args)
        .current_dir(cwd)
        .output()
        .expect("git should run");
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

#[cfg(unix)]
fn verify(directory: &Path, sha: &str, remote: &Path, commands: &[&str]) -> std::process::Output {
    let config = directory.join("config.json");
    fs::write(
        &config,
        serde_json::json!({"workspace_root": directory.join("workspaces")}).to_string(),
    )
    .unwrap();
    Command::new(env!("CARGO_BIN_EXE_rustgrid-agent"))
        .env("RUSTGRID_AGENT_CONFIG", &config)
        .env("RUSTGRID_CREDENTIAL_STORE", "file")
        .env("RUSTGRID_CREDENTIALS_DIR", directory.join("credentials"))
        .args([
            "verify",
            "--repository",
            "acme/widget",
            "--sha",
            sha,
            "--remote",
            remote.to_str().unwrap(),
            "--",
        ])
        .args(commands)
        .output()
        .expect("rustgrid-agent verify should run")
}

/// The JSON result `verify` prints after its progress lines.
#[cfg(unix)]
fn printed_result(output: &std::process::Output) -> serde_json::Value {
    let stdout = String::from_utf8_lossy(&output.stdout);
    let start = if stdout.starts_with('{') {
        0
    } else {
        stdout.rfind("\n{").expect("a JSON result") + 1
    };
    serde_json::from_str(&stdout[start..]).expect("the result is JSON")
}

#[cfg(unix)]
#[test]
fn verify_prints_the_verification_result() {
    let directory = tempfile::tempdir().unwrap();
    let origin = directory.path().join("origin");
    fs::create_dir_all(&origin).unwrap();
    git(&origin, &["init", "--quiet"]);
    git(&origin, &["config", "user.name", "Test"]);
    git(&origin, &["config", "user.email", "test@example.com"]);
    fs::write(origin.join("README.md"), "verified\n").unwrap();
    git(&origin, &["add", "README.md"]);
    git(&origin, &["commit", "--quiet", "-m", "verified"]);
    let sha = git(&origin, &["rev-parse", "HEAD"]);

    let output = verify(directory.path(), &sha, &origin, &["cat README.md", "true"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let result = printed_result(&output);
    assert_eq!(result["head_sha"], sha);
    assert_eq!(result["passed"], true);
    assert_eq!(result["agent_version"], env!("CARGO_PKG_VERSION"));
    assert!(result["worker_id"].is_string());
    assert!(result.get("error").is_none());
    let commands = result["commands"].as_array().unwrap();
    assert_eq!(commands.len(), 2);
    assert_eq!(commands[0]["command"], "cat README.md");
    assert_eq!(commands[0]["exit_code"], 0);
    assert_eq!(commands[0]["log_tail"], "verified");
    assert!(commands[0]["duration_ms"].is_u64());
    assert_eq!(commands[0]["log_sha256"].as_str().unwrap().len(), 64);

    let output = verify(directory.path(), &sha, &origin, &["false", "true"]);
    assert!(!output.status.success());
    let result = printed_result(&output);
    assert_eq!(result["passed"], false);
    assert_eq!(result["commands"].as_array().unwrap().len(), 1);
    assert_eq!(result["commands"][0]["exit_code"], 1);
}

#[test]
fn the_agents_api_session_command_needs_the_workers_environment_and_reports_a_turn_failure() {
    // Run without the worker's settings (and without any worker config): the
    // command loads no configuration or credential, and fails as an agent
    // turn would, so the session loop classifies it like any other.
    let output = Command::new(env!("CARGO_BIN_EXE_rustgrid-agent"))
        .arg("agents-api-session")
        .env_remove("RUSTGRID_AGENTS_API_URL")
        .env_remove("RUSTGRID_MODEL_GATEWAY_TOKEN")
        .env("HOME", "/nonexistent")
        .stdin(std::process::Stdio::null())
        .output()
        .expect("rustgrid-agent should run");
    assert_eq!(output.status.code(), Some(1));
    let stdout = String::from_utf8(output.stdout).unwrap();
    let event: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap();
    assert_eq!(event["type"], "turn.failed");
    assert!(
        event["error"]["message"]
            .as_str()
            .unwrap()
            .contains("RUSTGRID_AGENTS_API_URL is not set")
    );
}

#[test]
fn the_agents_api_session_command_is_hidden_from_help() {
    let output = Command::new(env!("CARGO_BIN_EXE_rustgrid-agent"))
        .arg("--help")
        .output()
        .expect("rustgrid-agent should run");
    assert!(
        !String::from_utf8(output.stdout)
            .unwrap()
            .contains("agents-api-session")
    );
}
